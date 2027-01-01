//! Night Relay's headless fixed-step replay probe.

use std::{
    env,
    error::Error,
    ffi::OsString,
    fs::File,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use nara::{
    asset::{AssetProductRef, NpakEntryKind, cooked::NpakArchive},
    ecs::schedule::IntoScheduleConfigs,
    input::{
        ActionContext, ActionEdge, ActionId, ActionPhase, ActionValue, InputSeatId,
        replay::{
            CanonicalDigest, NARA_REPLAY_LOG_ENV, RecordedActions, ReplayLog, ReplayMetadata,
            ReplayObservation, ReplayQuantity, ReplaySample, ReplaySampleError,
            ReplayTolerancePolicy, ReplayVerification, ReplayVerificationStatus, run_app_replay,
        },
    },
    physics2d::PHYSICS_PROVENANCE,
    prelude::*,
};
#[cfg(feature = "replay-probe")]
use nara::{
    input::replay::{
        NARA_REPLAY_REPORT_ENV, NARA_REPLAY_VERIFICATION_ENV, ReplayAppError, read_replay_json,
    },
    reflect::runtime_wire::{decode_json, encode_json},
};

use crate::{
    GamePlugin, PilotInput, Round,
    campaign::Sector,
    route::{STEP, exercise_round},
    scene_roles::register_scene_roles,
    simulation::{ReplayTrace, read_pilot_actions},
};

type GameResult<T> = Result<T, Box<dyn Error>>;
const COOK_DIGEST_DOMAIN: &str = "nara.replay.npak.v1";

/// Handles the standalone probe flags and the trusted Nara replay exchange.
pub fn dispatch(arguments: &[OsString]) -> GameResult<bool> {
    let input = env::var_os(NARA_REPLAY_LOG_ENV);
    let first = arguments.first().and_then(|arg| arg.to_str());
    if input.is_none() && !matches!(first, Some("--verify-replay" | "--record-replay")) {
        return Ok(false);
    }
    let (record, remaining) = match first {
        Some("--record-replay") if input.is_none() => (
            Some(Path::new(
                arguments
                    .get(1)
                    .ok_or("--record-replay requires an output path")?,
            )),
            &arguments[2..],
        ),
        Some("--verify-replay") => (None, &arguments[1..]),
        _ => (None, arguments),
    };
    if !cfg!(feature = "replay-probe") && (input.is_some() || record.is_some()) {
        return Err("JSON replay requires a build with --features replay-probe".into());
    }
    let archive = match remaining {
        [] => {
            let cooked = nara::scene::cooked::boot::project_cooked_archive(Path::new("."));
            if cooked.is_file() {
                cooked
            } else {
                env::current_exe()?.with_file_name("game.npak")
            }
        }
        [flag, path] if flag == "--archive" => PathBuf::from(path),
        _ => return Err("replay expects [--archive <game.npak>]".into()),
    };
    let (source, metadata) = open_archive(&archive)?;
    #[cfg(feature = "replay-probe")]
    if let Some(input) = input {
        let expected = decode_json(&read_replay_json(Path::new(&input))?)?;
        let verification = env::var(NARA_REPLAY_VERIFICATION_ENV)
            .ok()
            .map(|rules| decode_json(rules.as_bytes()))
            .transpose()?
            .unwrap_or_default();
        let report = match play(&source, &expected, &metadata) {
            Ok((actual, _)) => expected.compare_with(&actual, &verification),
            Err(error) => error
                .downcast_ref::<ReplayAppError>()
                .and_then(|failure| failure.verification_report(&expected, &verification))
                .ok_or(error)?,
        };
        let path = env::var_os(NARA_REPLAY_REPORT_ENV).ok_or("missing replay report path")?;
        std::fs::write(path, encode_json(&report)?)?;
        if report.status != ReplayVerificationStatus::Matched {
            return Err("Night Relay playback diverged".into());
        }
        return Ok(true);
    }
    #[cfg(feature = "replay-probe")]
    if let Some(path) = record {
        use std::io::Write as _;
        let bytes = encode_json(&record_route(&source, &metadata)?.0)?;
        File::create_new(path)?.write_all(&bytes)?;
        return Ok(true);
    }
    verify(&source, &metadata)?;
    Ok(true)
}

fn open_archive(path: &Path) -> GameResult<(RuntimeAssetSource, ReplayMetadata)> {
    if !path.metadata()?.is_file() {
        return Err("expected a regular cooked archive".into());
    }
    let mut file = File::open(path)?;
    let mut cook = CanonicalDigest::new(COOK_DIGEST_DOMAIN);
    cook.push_bytes_from_reader(file.metadata()?.len(), &mut file)?;
    let archive = NpakArchive::from_file(file)
        .map_err(|error| format!("could not open {}: {error}", path.display()))?;
    let source = RuntimeAssetSource::from_npak_archive(Arc::new(archive));
    let metadata = metadata(&source, cook.finish_hex())?;
    Ok((source, metadata))
}

fn app(source: &RuntimeAssetSource) -> GameResult<App> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::headless())?;
    register_scene_roles(&mut app)?;
    app.set_asset_source(source.clone())?;
    switch_scene_sync(app.world_mut()?, Sector::One.asset()?)?;
    app.add_plugins(GamePlugin)?;
    app.init_resource::<ReplayTrace>()?;
    Ok(app)
}

#[cfg(all(
    feature = "editor-play",
    any(target_os = "linux", target_os = "macos", windows)
))]
pub(crate) fn register_observer(app: &mut App) -> GameResult<()> {
    use nara::dev_runtime::DevRuntimeProviders;
    if app.world().contains_resource::<DevRuntimeProviders>() {
        app.init_resource::<ReplayTrace>()?;
        app.world_mut()?
            .resource_mut::<DevRuntimeProviders>()
            .set_replay_observer(|world| {
                let obs = observe(world).map_err(|e| e.to_string())?;
                let events = obs
                    .sample
                    .into_iter()
                    .flat_map(|sample| sample.events)
                    .map(|e| (e.kind, e.actor, e.target, e.payload))
                    .collect();
                Ok((obs.digest, events))
            });
    }
    Ok(())
}

fn observe(world: &World) -> Result<ReplayObservation, ReplaySampleError> {
    let round = world.resource::<Round>();
    let trace = world.resource::<ReplayTrace>();
    Ok(ReplayObservation::new(
        round.replay_digest(trace)?,
        ReplaySample {
            events: trace.events.clone(),
            quantities: vec![
                ReplayQuantity::new("pilot.position", "px", round.position()),
                ReplayQuantity::new("pilot.velocity", "px/s", trace.velocity),
            ],
        },
    ))
}

fn metadata(source: &RuntimeAssetSource, cook_fingerprint: String) -> GameResult<ReplayMetadata> {
    let fingerprint = |label, bytes: &[u8]| {
        let mut digest = CanonicalDigest::new(label);
        digest.push_bytes(bytes);
        digest.finish_hex()
    };
    let scene_id = Sector::One.asset()?;
    let backend = source.backend();
    let bytes = backend.read_asset(scene_id, Some(NpakEntryKind::Scene))?;
    let scene_fingerprint = fingerprint("night-relay.scene.v1", &bytes);
    let scene = SceneAsset::from_cooked(bytes)?;
    let mut asset_fingerprints = std::collections::BTreeMap::from([(
        AssetProductRef::primary(scene_id).to_string(),
        scene_fingerprint.clone(),
    )]);
    for &reference in scene.asset_dependencies() {
        let bytes = backend.read_resident(reference, None)?.bytes;
        asset_fingerprints.insert(
            reference.to_string(),
            fingerprint("night-relay.asset.v1", &bytes),
        );
    }
    let physics = PHYSICS_PROVENANCE;
    Ok(ReplayMetadata {
        scene_fingerprint: Some(scene_fingerprint),
        cook_fingerprint: Some(cook_fingerprint),
        physics_engine: Some(physics.engine.into()),
        physics_version: Some(physics.version.into()),
        physics_features: physics
            .features
            .iter()
            .map(|feature| (*feature).into())
            .collect(),
        physics_math: Some(physics.math.into()),
        physics_solver_lanes: Some(physics.solver_lanes),
        target_triple: Some(physics.target_triple.into()),
        build_profile: Some(physics.build_profile.into()),
        asset_fingerprints,
        ..ReplayMetadata::default()
    })
}

fn script_actions(
    movement: Vec2,
    restart: bool,
    previous_restart: bool,
) -> GameResult<RecordedActions> {
    let seat = InputSeatId::PRIMARY;
    let context = ActionContext::gameplay();
    let restart_id = ActionId::new(PilotInput::RESTART)?;
    let restart_value = ActionValue::Button(restart);
    let edge = (restart != previous_restart).then(|| ActionEdge {
        seat,
        action: restart_id.clone(),
        context: context.clone(),
        phase: if restart {
            ActionPhase::Started
        } else {
            ActionPhase::Released
        },
        value: restart_value,
        binding: None,
    });
    Ok(RecordedActions::from_resolved(
        [
            (
                seat,
                ActionId::new(PilotInput::MOVE)?,
                context.clone(),
                ActionValue::Axis2d(movement),
            ),
            (seat, restart_id, context, restart_value),
        ],
        edge,
    )?)
}

fn record_route(
    source: &RuntimeAssetSource,
    metadata: &ReplayMetadata,
) -> GameResult<(ReplayLog, Duration)> {
    let mut app = app(source)?;
    let mut log = ReplayLog::default().with_metadata(metadata.clone())?;
    let mut elapsed = Duration::ZERO;
    let mut previous_restart = false;
    let mut state = ActionState::default();
    let zone = RadialDeadZone::default();
    exercise_round(&mut app, |app, input| {
        let desired_magnitude = input.movement.length().min(1.0);
        let raw_magnitude = zone.inner + (zone.outer - zone.inner) * desired_magnitude;
        let raw_movement = input.movement.normalize_or_zero() * raw_magnitude;
        let actions = script_actions(raw_movement, input.restart, previous_restart)?;
        previous_restart = input.restart;
        actions.load_input(&mut state);
        app.world_mut()?
            .resource_mut::<PilotInput>()
            .read_actions(&state);
        let start = Instant::now();
        app.step_fixed(STEP)?;
        elapsed += start.elapsed();
        let world = app.world();
        log.push_tick(
            world.resource::<FixedTime>().tick(),
            STEP,
            actions,
            observe(world)?,
        )?;
        Ok(())
    })?;
    app.finish()
        .map_err(|_| "could not retire the recording app")?;
    Ok((log, elapsed))
}

fn play(
    source: &RuntimeAssetSource,
    log: &ReplayLog,
    metadata: &ReplayMetadata,
) -> GameResult<(ReplayLog, Duration)> {
    let mut app = app(source)?;
    app.add_systems(
        FixedUpdate,
        read_pilot_actions.in_set(FixedUpdateSet::Prepare),
    )?;
    let start = Instant::now();
    let actual = run_app_replay(&mut app, log.clone(), metadata.clone(), observe);
    let elapsed = start.elapsed();
    app.finish()
        .map_err(|_| "could not retire the playback app")?;
    Ok((actual?, elapsed))
}

fn tolerance() -> ReplayVerification {
    let mut policy = ReplayTolerancePolicy::default();
    policy
        .add_quantity("pilot.position".into(), Some("px".into()), 0.05)
        .expect("valid pilot position budget");
    policy
        .add_quantity("pilot.velocity".into(), Some("px/s".into()), 0.5)
        .expect("valid pilot velocity budget");
    ReplayVerification::CrossIsaTolerance(policy)
}

fn verify(source: &RuntimeAssetSource, metadata: &ReplayMetadata) -> GameResult<()> {
    let (expected, fixed_time) = record_route(source, metadata)?;
    let (actual, replay_time) = play(source, &expected, metadata)?;
    for verification in [ReplayVerification::BitExact, tolerance()] {
        let report = expected.compare_with(&actual, &verification);
        if report.status != ReplayVerificationStatus::Matched {
            return Err(format!(
                "Night Relay {:?} replay failed at {:?}",
                report.tier, report.divergence
            )
            .into());
        }
    }
    let count = expected.ticks().len();
    println!(
        "Night Relay verified both tiers across {count} fixed ticks. Recording steps {:.3} us/tick, playback {:.3} us/tick.",
        fixed_time.as_secs_f64() * 1e6 / count as f64,
        replay_time.as_secs_f64() * 1e6 / count as f64
    );
    Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) fn test_app() -> GameResult<App> {
    let (source, _) = tests::cooked_arena(b"test")?;
    app(&source)
}

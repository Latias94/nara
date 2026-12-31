//! Relay Vault's fixed-step route and replay observations.

#[cfg(feature = "replay-probe")]
use std::{env, fs, io::Write as _};
use std::{fs::File, path::Path, sync::Arc, time::Instant};

use nara::{
    asset::{AssetProductRef, NpakEntryKind, cooked::NpakArchive},
    input::replay::{
        CanonicalDigest, FixedInputReplay, ReplayLog, ReplayMetadata, ReplayObservation,
        ReplayQuantity, ReplaySample, ReplaySampleError, ReplayTolerancePolicy, ReplayVerification,
        ReplayVerificationStatus, run_app_replay,
    },
    physics3d::PHYSICS_PROVENANCE,
    scene::SceneAsset,
};
#[cfg(feature = "replay-probe")]
use nara::{
    input::replay::{
        NARA_REPLAY_REPORT_ENV, NARA_REPLAY_VERIFICATION_ENV, ReplayAppError, read_replay_json,
    },
    reflect::runtime_wire::{decode_json, encode_json},
};

use super::{
    App, BevyError, CoreStage, Duration, FixedTime, FixedUpdateSet, GameResult,
    IntoScheduleConfigs, Joint3d, Phase, Query, ReplayTrace, Res, Run, RuntimeAssetSource,
    Transform, VAULT_SCENE, Vec3, Velocity3d, World, headless_app, prove_route, require,
    resolve_sensor_overlaps,
};

pub(super) const COOK_DIGEST_DOMAIN: &str = "nara.replay.npak.v1";

pub(crate) fn open_archive(path: &Path) -> GameResult<(RuntimeAssetSource, ReplayMetadata)> {
    if !path.metadata()?.is_file() {
        return Err("expected a regular cooked archive".into());
    }
    let mut file = File::open(path)?;
    let mut cook = CanonicalDigest::new(COOK_DIGEST_DOMAIN);
    cook.push_bytes_from_reader(file.metadata()?.len(), &mut file)?;
    let archive = NpakArchive::from_file(file).map_err(|error| {
        format!(
            "{}: {error}. Cook Relay Vault or pass --archive <game.npak>",
            path.display()
        )
    })?;
    let source = RuntimeAssetSource::from_npak_archive(Arc::new(archive));
    let metadata = metadata(&source, cook.finish_hex())?;
    Ok((source, metadata))
}

#[cfg(feature = "replay-probe")]
pub(crate) fn record(
    source: &RuntimeAssetSource,
    metadata: &ReplayMetadata,
    out: &Path,
) -> GameResult<()> {
    let bytes = encode_json(&record_route(source, metadata)?.0)?;
    File::create_new(out)?.write_all(&bytes)?;
    Ok(())
}

#[cfg(feature = "replay-probe")]
pub(crate) fn play_recording(
    source: &RuntimeAssetSource,
    metadata: &ReplayMetadata,
    input: &Path,
) -> GameResult<()> {
    let expected = decode_json(&read_replay_json(input)?)?;
    let verification = env::var(NARA_REPLAY_VERIFICATION_ENV)
        .ok()
        .map(|rules| decode_json(rules.as_bytes()))
        .transpose()?
        .unwrap_or_default();
    let report = match play(app(source)?, &expected, metadata) {
        Ok((actual, _)) => expected.compare_with(&actual, &verification),
        Err(error) => error
            .downcast_ref::<ReplayAppError>()
            .and_then(|failure| failure.verification_report(&expected, &verification))
            .ok_or(error)?,
    };
    let path = env::var_os(NARA_REPLAY_REPORT_ENV).ok_or("missing replay report path")?;
    fs::write(path, encode_json(&report)?)?;
    if report.status != ReplayVerificationStatus::Matched {
        return Err("Relay Vault playback diverged".into());
    }
    Ok(())
}

pub(super) fn app(source: &RuntimeAssetSource) -> GameResult<App> {
    let mut app = headless_app(source)?;
    app.init_resource::<ReplayTrace>()?;
    Ok(app)
}

pub(super) fn record_route(
    source: &RuntimeAssetSource,
    metadata: &ReplayMetadata,
) -> GameResult<(ReplayLog, Duration)> {
    let mut record = app(source)?;
    record
        .world_mut()?
        .resource_mut::<FixedInputReplay>()
        .start_recording_with_metadata(observe, metadata.clone())?;
    let start = Instant::now();
    prove_route(&mut record)?;
    let elapsed = start.elapsed();
    let log = record
        .world_mut()?
        .resource_mut::<FixedInputReplay>()
        .finish_recording()
        .ok_or("Relay Vault did not record its fixed input")?;
    require(
        &record,
        log.ticks().len() == 348,
        "the fixed input route changed length",
    )?;
    record
        .finish()
        .map_err(|_| "could not retire the recording app")?;
    Ok((log, elapsed))
}

pub(super) fn play(
    mut app: App,
    log: &ReplayLog,
    metadata: &ReplayMetadata,
) -> GameResult<(ReplayLog, Duration)> {
    let start = Instant::now();
    let actual = run_app_replay(&mut app, log.clone(), metadata.clone(), observe);
    let elapsed = start.elapsed();
    app.finish()
        .map_err(|_| "could not retire the playback app")?;
    Ok((actual?, elapsed))
}

pub(super) fn tolerance() -> ReplayVerification {
    let mut policy = ReplayTolerancePolicy::default();
    for (name, unit, absolute) in [
        ("pilot.position", "m", 0.04),
        ("pilot.velocity", "m/s", 0.05),
        ("gate.axis", "1", 0.01),
        ("gate.hinge_position", "m", 0.04),
        ("gate.angular_velocity", "rad/s", 0.02),
    ] {
        policy
            .add_quantity(name.into(), Some(unit.into()), absolute)
            .expect("valid Relay Vault replay budget");
    }
    ReplayVerification::CrossIsaTolerance(policy)
}

pub(crate) fn verify(source: &RuntimeAssetSource, metadata: &ReplayMetadata) -> GameResult<()> {
    let (expected, elapsed) = record_route(source, metadata)?;
    let mut playback = app(source)?;
    playback.add_systems(
        CoreStage::FixedUpdate,
        check_checkpoint
            .after(resolve_sensor_overlaps)
            .in_set(FixedUpdateSet::Finalize),
    )?;
    let (actual, replay_time) = play(playback, &expected, metadata)?;
    for verification in [ReplayVerification::BitExact, tolerance()] {
        let report = expected.compare_with(&actual, &verification);
        if report.status != ReplayVerificationStatus::Matched {
            return Err(format!(
                "Relay Vault {:?} replay failed at {:?}",
                report.tier, report.divergence
            )
            .into());
        }
    }
    let count = expected.ticks().len();
    println!(
        "Relay Vault verified both tiers across {count} fixed ticks. Recording route {:.3} us/tick, playback {:.3} us/tick.",
        elapsed.as_secs_f64() * 1e6 / count as f64,
        replay_time.as_secs_f64() * 1e6 / count as f64
    );
    Ok(())
}

fn check_checkpoint(
    time: Res<FixedTime>,
    run: Res<Run>,
    poses: Query<&Transform>,
) -> Result<(), BevyError> {
    let checkpoints = [
        (51, Phase::FindCell, Vec3::new(0.0, 0.851, 2.920), Vec3::X),
        (70, Phase::FindCell, Vec3::new(0.0, 1.632, 1.737), Vec3::X),
        (
            135,
            Phase::ChargeGate,
            Vec3::new(0.0, 0.851, -1.794),
            Vec3::X,
        ),
        (155, Phase::Escape, Vec3::new(0.0, 0.850, -0.444), Vec3::X),
        (
            258,
            Phase::Escape,
            Vec3::new(0.0, 0.851, -0.444),
            Vec3::NEG_Z,
        ),
        (348, Phase::Won, Vec3::new(0.0, 0.851, -4.917), Vec3::NEG_Z),
    ];
    let Some((tick, phase, position, gate_axis)) = checkpoints
        .into_iter()
        .find(|(tick, ..)| *tick == time.tick())
    else {
        return Ok(());
    };
    let player = poses.get(run.actors.player)?.translation;
    let gate = poses.get(run.actors.gate)?.rotation * Vec3::X;
    let tolerance = if phase == Phase::Won {
        Vec3::new(0.02, 0.02, 0.04)
    } else {
        Vec3::splat(0.02)
    };
    if run.phase != phase
        || !(player - position).abs().cmple(tolerance).all()
        || !gate.abs_diff_eq(gate_axis, 0.01)
    {
        return Err(BevyError::error(std::io::Error::other(format!(
            "Relay Vault checkpoint {tick} expected {phase:?} at {position:?} \
             with gate axis {gate_axis:?}, got {:?} at {player:?} with gate axis {gate:?}",
            run.phase,
        ))));
    }
    Ok(())
}

pub(super) fn metadata(
    source: &RuntimeAssetSource,
    cook_fingerprint: String,
) -> GameResult<ReplayMetadata> {
    let fingerprint = |label, bytes: &[u8]| {
        let mut digest = CanonicalDigest::new(label);
        digest.push_bytes(bytes);
        digest.finish_hex()
    };
    let scene_id = VAULT_SCENE.parse()?;
    let backend = source.backend();
    let bytes = backend.read_asset(scene_id, Some(NpakEntryKind::Scene))?;
    let scene_fingerprint = fingerprint("relay-vault.scene.v1", &bytes);
    let scene = SceneAsset::from_cooked(bytes)?;
    let mut asset_fingerprints = std::collections::BTreeMap::from([(
        AssetProductRef::primary(scene_id).to_string(),
        scene_fingerprint.clone(),
    )]);
    for &reference in scene.asset_dependencies() {
        let bytes = backend.read_resident(reference, None)?.bytes;
        asset_fingerprints.insert(
            reference.to_string(),
            fingerprint("relay-vault.asset.v1", &bytes),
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
    let run = world.resource::<Run>();
    let actors = run.actors;
    let trace = world.resource::<ReplayTrace>();
    let pose = |entity| {
        world
            .get::<Transform>(entity)
            .ok_or(ReplaySampleError::MissingState("run actor pose"))
    };
    let gate = pose(actors.gate)?;
    let gate_velocity = world
        .get::<Velocity3d>(actors.gate)
        .ok_or(ReplaySampleError::MissingState("gate velocity"))?;
    let hinge = world
        .get::<Joint3d>(actors.gate)
        .ok_or(ReplaySampleError::MissingState("gate hinge"))?;
    let mut digest = CanonicalDigest::new("relay-vault.fixed-step.v1");
    digest.push_u8(match run.phase {
        Phase::FindCell => 0,
        Phase::ChargeGate => 1,
        Phase::Escape => 2,
        Phase::Won => 3,
    });
    for value in [run.grounded, run.running, run.paused, run.pending_jump]
        .into_iter()
        .chain(run.held_buttons)
    {
        digest.push_bool(value);
    }
    digest.push_f32(run.vertical_speed)?;
    digest.push_vec3(trace.velocity)?;
    digest.push_bool(run.pulse.is_some());
    if let Some(pulse) = run.pulse {
        digest.push_u64(pulse.remaining.as_secs());
        digest.push_u32(pulse.remaining.subsec_nanos());
    }
    for entity in [
        actors.player,
        actors.station,
        actors.gate,
        actors.cell,
        actors.relay,
        actors.exit,
    ]
    .into_iter()
    .chain(run.pulse.map(|pulse| pulse.entity))
    {
        let pose = pose(entity)?;
        digest.push_vec3(pose.translation)?;
        digest.push_quat(pose.rotation)?;
        let velocity = world.get::<Velocity3d>(entity);
        if velocity.is_none() && run.pulse.is_some_and(|pulse| pulse.entity == entity) {
            return Err(ReplaySampleError::MissingState("pulse velocity"));
        }
        digest.push_bool(velocity.is_some());
        if let Some(velocity) = velocity {
            digest.push_vec3(velocity.linear)?;
            digest.push_vec3(velocity.angular)?;
        }
    }
    Ok(ReplayObservation::new(
        digest.finish(),
        ReplaySample {
            events: trace.events.clone(),
            quantities: vec![
                ReplayQuantity::new("pilot.position", "m", pose(actors.player)?.translation),
                ReplayQuantity::new("pilot.velocity", "m/s", trace.velocity),
                ReplayQuantity::new("gate.axis", "1", gate.rotation * Vec3::X),
                ReplayQuantity::new(
                    "gate.hinge_position",
                    "m",
                    gate.translation + gate.rotation * hinge.second_frame.translation,
                ),
                ReplayQuantity::new("gate.angular_velocity", "rad/s", gate_velocity.angular),
            ],
        },
    ))
}

#[test]
fn display_quality_and_pressure_leave_every_fixed_digest_unchanged() -> GameResult<()> {
    use super::{STEP, send_key};
    use nara::{
        core::MemoryPressureLevel,
        input::{
            ButtonTransitionPhase::{Pressed, Released},
            KeyCode,
        },
        prelude::{
            BloomSettings, FramePacingConfig, GtaoSettings, HostDynamicResolutionPolicy,
            RenderQualityTier, RenderTarget, ShadowConfig3d, SsrSettings, VolumetricFog3d,
        },
        render_host::desktop::DesktopGpuHealth,
        render_wgpu::RenderMemoryPressure,
    };

    let source = crate::test_support::cooked_room()?;
    let mut baseline = app(&source)?;
    let mut live = app(&source)?;
    crate::presentation::install_camera(&mut baseline, RenderTarget::PrimaryWindow)?;
    baseline.insert_resource(RenderQualityTier::Ultra)?;
    let camera = crate::presentation::install_camera(&mut live, RenderTarget::PrimaryWindow)?;
    live.insert_resource(RenderQualityTier::Ultra)?;
    for frame in 0..72 {
        if frame == 10 {
            for game in [&mut baseline, &mut live] {
                send_key(game, KeyCode::KeyW, Pressed)?;
            }
        }
        if frame < 8 {
            send_key(
                &mut live,
                KeyCode::F6,
                if frame % 2 == 0 { Pressed } else { Released },
            )?;
        }
        if frame == 8 {
            live.insert_resource(DesktopGpuHealth {
                drs_scale: Some(0.875),
                ..Default::default()
            })?;
        }
        if frame == 68 {
            live.insert_resource(RenderMemoryPressure(MemoryPressureLevel::Critical))?;
        }
        for game in [&mut baseline, &mut live] {
            assert_eq!(game.update_with_delta(STEP)?.status.fixed_steps, 1);
        }
        let world = live.world();
        assert_eq!(
            observe(world)?.digest,
            observe(baseline.world())?.digest,
            "frame {frame}"
        );
        let tier = RenderQualityTier::ALL[(frame / 2).min(3)];
        assert_eq!(*world.resource::<RenderQualityTier>(), tier);
        let drs = world.resource::<HostDynamicResolutionPolicy>().0;
        assert!(drs.enabled);
        assert_eq!(drs.min_scale, tier.dynamic_resolution_defaults().min_scale);
        assert_eq!(
            world.resource::<FramePacingConfig>().effective_limit(),
            if tier == RenderQualityTier::Low { 1 } else { 2 }
        );
        assert_eq!(
            world.get::<GtaoSettings>(camera).unwrap().half_resolution,
            tier != RenderQualityTier::Ultra || frame >= 67
        );
        assert_eq!(
            world.get::<SsrSettings>(camera).unwrap().enabled,
            tier >= RenderQualityTier::High && frame < 37
        );
        assert_eq!(
            world.get::<BloomSettings>(camera).unwrap().enabled,
            frame < 68
        );
        assert_eq!(
            world.get::<VolumetricFog3d>(camera).unwrap().enabled,
            frame < 68
        );
        let scale = match frame {
            0..=66 => 1.0,
            67 => 0.75,
            _ => 0.5,
        };
        assert_eq!(
            world.resource::<ShadowConfig3d>().cascade_resolution,
            (1024.0 * tier.shadow_resolution_scale() * scale) as u32
        );
    }
    Ok(())
}

#[test]
fn full_escape_replays_identically_across_display_policy_changes() -> GameResult<()> {
    use super::{STEP, drive_escape};
    use nara::{
        core::MemoryPressureLevel,
        prelude::{RenderQualityTier, RenderTarget},
        render_host::desktop::DesktopGpuHealth,
        render_wgpu::RenderMemoryPressure,
    };
    let source = crate::test_support::cooked_room()?;
    let metadata = metadata(&source, "display-cadence".into())?;
    let install = || -> GameResult<App> {
        let mut game = app(&source)?;
        crate::presentation::install_camera(&mut game, RenderTarget::PrimaryWindow)?;
        game.insert_resource(RenderQualityTier::High)?;
        Ok(game)
    };
    let record = |adaptive: bool| -> GameResult<_> {
        let mut game = install()?;
        game.world_mut()?
            .resource_mut::<FixedInputReplay>()
            .start_recording_with_metadata(observe, metadata.clone())?;
        let mut frame = 0;
        let mut pulse = None;
        drive_escape(&mut game, |game, mut ticks| {
            while ticks > 0 {
                // Exercise retained input across a zero-step frame and batches of two ticks.
                let count = match frame % 4 {
                    0 => 0,
                    1 => ticks.min(2),
                    _ => 1,
                };
                if adaptive {
                    let world = game.world_mut()?;
                    *world.resource_mut::<RenderQualityTier>() =
                        RenderQualityTier::ALL[(frame / 48) % 4];
                    world.resource_mut::<DesktopGpuHealth>().drs_scale =
                        Some(if frame < 96 { 0.75 } else { 1.0 });
                    world.resource_mut::<RenderMemoryPressure>().0 = match frame {
                        102..=110 => MemoryPressureLevel::Elevated,
                        141..=155 => MemoryPressureLevel::Critical,
                        _ => MemoryPressureLevel::Nominal,
                    };
                }
                let status = game.update_with_delta(STEP * count as u32)?.status;
                assert_eq!(status.fixed_steps as usize, count);
                if let Some(shot) = game.world().resource::<Run>().pulse {
                    pulse = Some(shot.entity);
                }
                ticks -= count;
                frame += 1;
            }
            Ok(())
        })?;
        let pulse = pulse.ok_or("missing pulse")?;
        assert!(game.world().get_entity(pulse).is_err());
        let log = game
            .world_mut()?
            .resource_mut::<FixedInputReplay>()
            .finish_recording()
            .unwrap();
        Ok((log, pulse))
    };
    let (baseline, original_pulse) = record(false)?;
    let (adaptive, pulse) = record(true)?;
    assert_eq!(original_pulse, pulse);
    assert_eq!(baseline.ticks().len(), 348);
    assert!(baseline.ticks().iter().any(|t| t.same_frame_continuation));
    assert!(
        baseline
            .ticks()
            .iter()
            .any(|t| !t.preceding_empty_frames.is_empty())
    );
    for kind in ["pulse-fired", "relay-hit", "paused", "resumed", "escaped"] {
        assert!(
            baseline
                .ticks()
                .iter()
                .flat_map(|t| &t.sample.as_ref().unwrap().events)
                .any(|event| event.kind == kind),
            "{kind}"
        );
    }
    let (replayed, _) = play(install()?, &adaptive, &metadata)?;
    for log in [adaptive, replayed] {
        assert_eq!(log.ticks().len(), baseline.ticks().len());
        for (expected, actual) in baseline.ticks().iter().zip(log.ticks()) {
            // RecordedTick equality includes the complete action snapshot, events,
            // physics samples, digest, tick clock and preceding display boundaries.
            assert_eq!(actual, expected, "fixed tick {}", expected.tick);
        }
    }
    Ok(())
}

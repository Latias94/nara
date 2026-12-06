use std::{env, fs, process::ExitCode};

use nara_app::{App, CoreStage, FixedTime, FixedUpdateSet};
use nara_ecs::{IntoScheduleConfigs, Res, ResMut, Resource, World};
use nara_input::{
    InputPlugin,
    replay::{
        FixedInputReplayPlugin, NARA_REPLAY_LOG_ENV, NARA_REPLAY_REPORT_ENV,
        NARA_REPLAY_VERIFICATION_ENV, ReplayCausalEvent, ReplayLog, ReplayMetadata,
        ReplayObservation, ReplayQuantity, ReplaySample, ReplaySampleError, ReplayVerification,
        ReplayVerificationStatus, run_app_replay,
    },
};

#[derive(Resource)]
struct Simulation {
    diverge: bool,
    invalid_sample: bool,
    score: u8,
}

fn simulate(time: Res<FixedTime>, mut state: ResMut<Simulation>) {
    state.score += if state.diverge && time.tick() == 3 {
        2
    } else {
        1
    };
}

fn observe(world: &World) -> Result<ReplayObservation, ReplaySampleError> {
    let state = world.resource::<Simulation>();
    let score = state.score;
    let events = if world.resource::<FixedTime>().tick() == 3 {
        if state.invalid_sample {
            return Err(ReplaySampleError::MissingState("fixture position"));
        }
        vec![ReplayCausalEvent::new("checkpoint")]
    } else {
        Vec::new()
    };
    Ok(ReplayObservation::new(
        [score; 32],
        ReplaySample {
            events,
            quantities: vec![ReplayQuantity::new("position", "m", f64::from(score))],
        },
    ))
}

fn main() -> Result<ExitCode, Box<dyn std::error::Error>> {
    let log_path = env::var_os(NARA_REPLAY_LOG_ENV).ok_or("missing replay log path")?;
    let report_path = env::var_os(NARA_REPLAY_REPORT_ENV).ok_or("missing replay report path")?;
    let expected: ReplayLog = serde_json::from_slice(&fs::read(log_path)?)?;
    let mut app = App::new();
    app.add_plugins((InputPlugin, FixedInputReplayPlugin))?;
    app.insert_resource(Simulation {
        diverge: env::args().any(|arg| arg == "--diverge"),
        invalid_sample: env::args().any(|arg| arg == "--invalid-sample"),
        score: 0,
    })?;
    app.add_systems(
        CoreStage::FixedUpdate,
        simulate.in_set(FixedUpdateSet::Simulate),
    )?;
    let metadata = ReplayMetadata {
        seed: Some(11),
        scene_fingerprint: Some("room-v1".into()),
        ..ReplayMetadata::default()
    };
    let rules: ReplayVerification = serde_json::from_str(&env::var(NARA_REPLAY_VERIFICATION_ENV)?)?;
    let report = match run_app_replay(&mut app, expected.clone(), metadata, observe) {
        Ok(actual) => expected.compare_with(&actual, &rules),
        Err(error) => error.verification_report(&expected, &rules).ok_or(error)?,
    };
    fs::write(&report_path, serde_json::to_vec(&report)?)?;
    println!("fixture stdout");
    eprintln!("fixture stderr");
    eprintln!("replay report path: {}", report_path.to_string_lossy());
    if env::args().any(|arg| arg == "--fail-after-report") {
        return Ok(ExitCode::from(42));
    }
    Ok(if report.status == ReplayVerificationStatus::Matched {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

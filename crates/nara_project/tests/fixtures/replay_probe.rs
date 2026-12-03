use std::{env, fs, process::ExitCode};

use nara_app::{App, CoreStage, FixedTime, FixedUpdateSet};
use nara_ecs::{IntoScheduleConfigs, Res, ResMut, Resource, World};
use nara_input::{
    InputPlugin,
    replay::{
        FixedInputReplay, FixedInputReplayPlugin, NARA_REPLAY_LOG_ENV, NARA_REPLAY_REPORT_ENV,
        ReplayLog, ReplayMetadata, ReplayVerificationStatus,
    },
};

#[derive(Resource)]
struct Simulation {
    diverge: bool,
    score: u8,
}

fn simulate(time: Res<FixedTime>, mut state: ResMut<Simulation>) {
    state.score += if state.diverge && time.tick() == 3 {
        2
    } else {
        1
    };
}

fn digest(world: &World) -> [u8; 32] {
    [world.resource::<Simulation>().score; 32]
}

fn main() -> Result<ExitCode, Box<dyn std::error::Error>> {
    let log_path = env::var_os(NARA_REPLAY_LOG_ENV).ok_or("missing replay log path")?;
    let report_path = env::var_os(NARA_REPLAY_REPORT_ENV).ok_or("missing replay report path")?;
    let expected: ReplayLog = serde_json::from_slice(&fs::read(log_path)?)?;
    let steps: Vec<_> = expected.ticks().iter().map(|tick| tick.delta).collect();
    let mut app = App::new();
    app.add_plugins((InputPlugin, FixedInputReplayPlugin))?;
    app.insert_resource(Simulation {
        diverge: env::args().any(|arg| arg == "--diverge"),
        score: 0,
    })?;
    app.add_systems(
        CoreStage::FixedUpdate,
        simulate.in_set(FixedUpdateSet::Simulate),
    )?;
    app.world_mut()?
        .resource_mut::<FixedInputReplay>()
        .start_playback(expected, digest)?;
    for step in steps {
        if let Err(error) = app.step_fixed(step) {
            eprintln!("Fixture fixed step stopped: {error}");
            break;
        }
    }
    let metadata = ReplayMetadata {
        seed: Some(11),
        scene_fingerprint: Some("room-v1".into()),
        cook_fingerprint: None,
    };
    let report = app
        .world()
        .resource::<FixedInputReplay>()
        .verification_report(metadata)
        .ok_or("no active playback")?;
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

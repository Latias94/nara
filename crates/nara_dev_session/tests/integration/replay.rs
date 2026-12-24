use nara_app::{App, CoreStage, FixedTime, FixedUpdateSet};
use nara_dev_protocol::{
    rebuild::{ReplayDriveMode as Drive, ReplayExecutionMode as Mode},
    session_rpc::*,
};
use nara_dev_runtime::{DevLaunchPlugin, DevRuntimeProviders, SimulationRunner};
use nara_dev_session::{
    DevLaunchConfig, DevLaunchMode, DevSession, DevSessionSpec,
    replay::{ReplayDriveError, drive_resumable_replay},
};
use nara_ecs::{IntoScheduleConfigs, Res, ResMut, Resource, World};
use nara_input::{
    ActionBinding, ActionId, ActionMap, ActionMaps, ButtonTransitionPhase, FixedActionState,
    InputEdge, InputEdgeKind, InputPlugin, KeyCode, replay::*,
};
use std::{env, path::Path, time::Duration};

#[derive(Resource, Default)]
struct Score(u32);
fn game() -> App {
    let mut app = App::new();
    app.add_plugins((InputPlugin, FixedInputReplayPlugin))
        .unwrap();
    app.init_resource::<Score>().unwrap();
    app.insert_resource(ActionMaps::new(
        ActionMap::from_bindings([ActionBinding::key(
            ActionId::new("fire").unwrap(),
            KeyCode::Space,
        )])
        .unwrap(),
    ))
    .unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        (|input: Res<FixedActionState>, mut score: ResMut<Score>| {
            score.0 += 1
                + u32::from(input.button("fire")) * 2
                + u32::from(input.just_pressed("fire")) * 10;
        })
        .in_set(FixedUpdateSet::Simulate),
    )
    .unwrap();
    app
}
fn digest(w: &World) -> [u8; 32] {
    let mut out = [0; 32];
    out[..4].copy_from_slice(&w.resource::<Score>().0.to_le_bytes());
    out
}
fn baseline(w: &World) -> Result<ReplayObservation, ReplaySampleError> {
    let events = if w.resource::<FixedTime>().tick() == 2 {
        vec![ReplayCausalEvent::new("hit")]
    } else {
        vec![]
    };
    Ok(ReplayObservation::new(
        digest(w),
        ReplaySample {
            events,
            quantities: vec![],
        },
    ))
}
pub(super) fn recording() -> ReplayLog {
    let mut app = game();
    let w = app.world_mut().unwrap();
    w.resource_mut::<FixedInputReplay>()
        .start_recording(baseline);
    w.write_message(InputEdge::primary(InputEdgeKind::Key {
        key: KeyCode::Space,
        phase: ButtonTransitionPhase::Pressed,
    }))
    .unwrap();
    for steps in [0, 3, 2, 1] {
        app.update_with_delta(FixedTime::DEFAULT_TIMESTEP * steps)
            .unwrap();
    }
    let log = app
        .world_mut()
        .unwrap()
        .resource_mut::<FixedInputReplay>()
        .finish_recording()
        .unwrap();
    assert_eq!(log.ticks().len(), 6);
    assert!(log.ticks()[1].same_frame_continuation);
    assert_eq!(log.ticks()[0].digest[0], 13);
    log
}
#[test]
fn game_child() {
    if env::var_os("NARA_REPLAY_FIXTURE").is_none() {
        return;
    }
    if Path::new("fail_handshake").exists() {
        return;
    }
    let launch = nara_dev_runtime::DevLaunchConfig::from_env()
        .unwrap()
        .unwrap();
    let mut app = game();
    app.add_plugin(DevLaunchPlugin::new(Ok(launch), None, |_| true))
        .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<DevRuntimeProviders>()
        .set_replay_observer(|w| {
            let tick = w.resource::<FixedTime>().tick();
            let mut d = digest(w);
            if tick == 3 && Path::new("changed").exists() {
                d[0] ^= 1;
            }
            let events = if tick == 2 && !Path::new("missing_event").exists() {
                vec![("hit".into(), None, None, vec![])]
            } else {
                vec![]
            };
            Ok((d, events))
        });
    // Exercise the real launch handshake for all modes without a GPU in CI.
    app.world_mut()
        .unwrap()
        .resource_mut::<DevRuntimeProviders>()
        .set_output(|w: &World| Some(w.resource::<nara_app::RuntimeFrameStatus>().frame));
    let host = nara_dev_runtime::DevRuntimeHost::connect_from_env(launch.mode).unwrap();
    SimulationRunner::start(app, host).unwrap().run().unwrap();
}
pub(super) fn spec(root: &Path) -> DevSessionSpec {
    let mut launch = DevLaunchConfig::new(DevLaunchMode::Headless);
    launch.initially_paused = true;
    DevSessionSpec {
        executable: env::current_exe().unwrap(),
        working_dir: root.into(),
        launch,
        args: vec!["--exact".into(), "replay::game_child".into()],
        extra_env: vec![("NARA_REPLAY_FIXTURE".into(), "1".into())],
        startup_timeout: Duration::from_secs(15),
    }
}
fn session(root: &Path) -> DevSession {
    let mut s = DevSession::spawn(spec(root)).unwrap();
    s.acquire_mutation_lease("test").unwrap();
    s
}
pub(super) fn stamp(s: &mut DevSession) -> SessionSampleStamp {
    s.observe(ObserveRequest {
        view: ObserveView::Status,
        filter: Default::default(),
        fence: None,
        max_bytes: None,
    })
    .unwrap()
    .stamp
}
#[test]
fn resolved_inputs_and_fresh_continuation_match_across_all_cadences() {
    let dir = tempfile::tempdir().unwrap();
    let log = recording();
    for drive in [Drive::Batch, Drive::PerTick, Drive::HostFrame] {
        let mut s = session(dir.path());
        let r = drive_resumable_replay(&mut s, &log, 4, Mode::Regression, drive).unwrap();
        assert_eq!(r.reached_tick, 4);
        assert_eq!(r.continuation_tick, 5);
        assert!(r.t_plus_one_verified && r.diverged_ticks.is_empty());
        assert_eq!(r.matched_ticks, 4);
        assert_eq!(r.target_state_digest, digest_hex(log.ticks()[3].digest));
        let mut expected = [0; 32];
        expected[0] = 23;
        assert_eq!(r.final_state_digest, digest_hex(expected));
        assert_ne!(r.final_state_digest, digest_hex(log.ticks()[4].digest));
        assert!(stamp(&mut s).paused);
        s.step_fixed(1).unwrap();
        assert_eq!(stamp(&mut s).fixed_tick, 6);
        s.stop().unwrap();
    }
}
#[test]
fn regression_stops_at_first_bad_tick_and_reconstruction_records_delta() {
    for (file, k) in [("changed", 3), ("missing_event", 2)] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(file), []).unwrap();
        let log = recording();
        let mut strict = session(dir.path());
        let e = drive_resumable_replay(&mut strict, &log, 6, Mode::Regression, Drive::Batch)
            .unwrap_err();
        assert!(
            matches!(e,ReplayDriveError::Diverged{tick,..} if tick==k),
            "{e}"
        );
        assert_eq!(stamp(&mut strict).fixed_tick, k);
        let mut changed = session(dir.path());
        let r = drive_resumable_replay(
            &mut changed,
            &log,
            6,
            Mode::Reconstruction,
            Drive::HostFrame,
        )
        .unwrap();
        assert_eq!(r.diverged_ticks, [k]);
        assert_eq!(r.matched_ticks, 5);
        assert_eq!(r.continuation_tick, 7);
    }
}
#[test]
fn discarded_buffer_commands_require_a_lossless_source() {
    use nara_input::{ActionContext, ActionMapBuilder, InputContextLayer, ModalPolicy};
    let mut app = game();
    let mut builder = ActionMapBuilder::gameplay();
    let menu = ActionContext::new("menu").unwrap();
    builder
        .bind_key("fire", KeyCode::Space)
        .unwrap()
        .declare_context(menu.clone(), false)
        .unwrap();
    app.insert_resource(ActionMaps::new(builder.build().unwrap()))
        .unwrap();
    let w = app.world_mut().unwrap();
    w.resource_mut::<FixedInputReplay>()
        .start_recording(baseline);
    w.write_message(InputEdge::primary(InputEdgeKind::Key {
        key: KeyCode::Space,
        phase: ButtonTransitionPhase::Pressed,
    }))
    .unwrap();
    app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<ActionMaps>()
        .push_context(InputContextLayer::new(menu, 10, ModalPolicy::BlockLower))
        .unwrap();
    app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let w = app.world_mut().unwrap();
    let clears = w
        .resource::<FixedActionState>()
        .snapshot()
        .buffer_discards()
        .iter()
        .map(|s| s.get())
        .collect::<Vec<_>>();
    assert!(!clears.is_empty());
    let log = w
        .resource_mut::<FixedInputReplay>()
        .finish_recording()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path());
    let err =
        drive_resumable_replay(&mut s, &log, 2, Mode::Reconstruction, Drive::Batch).unwrap_err();
    assert!(matches!(err, ReplayDriveError::InvalidStep { tick: 2, .. }));
    assert_eq!(stamp(&mut s).fixed_tick, 0);
    let data = serde_json::json!({"ticks":[{"tick":1,"actions":{}},{"tick":2,"actions":{"buffer_discards":clears}}]});
    let recording =
        nara_dev_session::replay::Recording::decode(&serde_json::to_vec(&data).unwrap(), |_| {
            Ok(log)
        })
        .unwrap();
    let receipt = recording
        .drive(&mut s, 2, Mode::Regression, Drive::Batch)
        .unwrap();
    assert_eq!(receipt.continuation_tick, 3);
}

use nara_app::{App, CoreStage, FixedTime, FixedUpdateSet};
use nara_dev_protocol::{
    rebuild::{ReplayDriveMode as Drive, ReplayExecutionMode as Mode},
    session_rpc::*,
};
use nara_dev_runtime::{DevLaunchPlugin, DevRuntimeProviders, SimulationRunner};
use nara_ecs::{IntoScheduleConfigs, Res, ResMut, Resource, World};
use nara_input::{
    ActionBinding, ActionId, ActionMap, ActionMaps, ButtonTransitionPhase, FixedActionState,
    InputEdge, InputEdgeKind, InputPlugin, KeyCode, replay::*,
};
use nara_project::dev_session::{
    DevLaunchConfig, DevLaunchMode, DevSession, DevSessionSpec,
    replay::{ReplayDriveError, drive_resumable_replay},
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
    if Path::new("hold_initial_observe").exists() {
        use nara_dev_protocol::dev_channel::{
            DevChannelClient, DevControlCommand as Cmd, DevControlEvent as Event,
            DevControlRequest, SessionReadiness, TOPIC_CONTROL,
        };
        let peer = DevChannelClient::connect_from_env().unwrap().unwrap();
        let ready = SessionReadiness {
            simulation_ready: true,
            content_ready: true,
            ..SessionReadiness::starting(nara_project::dev_session::DevLaunchMode::Headless)
        };
        peer.sender()
            .send_frame(Event::Readiness(ready).into_frame(0))
            .unwrap();
        loop {
            let Some(frame) = peer.try_recv().unwrap() else {
                std::thread::park_timeout(Duration::from_millis(1));
                continue;
            };
            if frame.topic != TOPIC_CONTROL {
                std::fs::write("observing_candidate", []).unwrap();
                continue;
            }
            let response = match DevControlRequest::from_frame(&frame).unwrap().command {
                Cmd::AcquireLease { .. } => Event::LeaseGranted { lease_id: 8 },
                Cmd::QueryReadiness => Event::Readiness(ready),
                other => panic!("unexpected {other:?}"),
            };
            peer.sender()
                .send_frame(response.into_frame(frame.sequence))
                .unwrap();
        }
    }
    if Path::new("fail_handshake").exists() {
        return;
    }
    let launch = nara_dev_runtime::DevLaunchConfig::from_env()
        .unwrap()
        .unwrap();
    let mut app = game();
    if Path::new("frame").exists() {
        frame_systems(&mut app);
    }
    if Path::new("buffer").exists() {
        app.add_systems(
            CoreStage::FixedUpdate,
            (|time: Res<FixedTime>,
              mut buffer: ResMut<nara_input::ActionBuffer>,
              mut score: ResMut<Score>| {
                match time.tick() {
                    1 => buffer.record("leftover", Duration::from_secs(1)),
                    2 => {
                        assert!(!buffer.consume("leftover"));
                        buffer.record("fresh", Duration::from_secs(1));
                    }
                    3 if buffer.consume("fresh") => score.0 += 50,
                    _ => (),
                }
            })
            .after(FixedUpdateSet::Simulate),
        )
        .unwrap();
    }
    app.add_plugin(DevLaunchPlugin::new(Ok(launch), None, |_| true))
        .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<DevRuntimeProviders>()
        .set_replay_observer(|w| {
            let tick = w.resource::<FixedTime>().tick();
            if tick == 2 && Path::new("discards").exists() {
                assert_eq!(
                    w.resource::<FixedActionState>()
                        .snapshot()
                        .buffer_discards(),
                    &[nara_input::InputSeatId::PRIMARY]
                );
            }
            let mut d = digest(w);
            if tick == 3 && Path::new("changed").exists() {
                d[0] ^= 1;
            }
            let events = if Path::new("large").exists() {
                vec![("x".repeat(100 * 1024), None, None, vec![])]
            } else if tick == 2 && !Path::new("missing_event").exists() {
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
    if Path::new("hold_retirement").exists()
        && env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .ends_with("gen-1")
    {
        std::fs::write("retiring", []).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while Path::new("hold_retirement").exists() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
    }
}
pub(super) fn spec(root: &Path) -> DevSessionSpec {
    let mut launch = DevLaunchConfig::new(DevLaunchMode::Headless);
    launch.initially_paused = true;
    DevSessionSpec {
        executable: env::current_exe().unwrap(),
        working_dir: root.into(),
        launch,
        args: vec!["--exact".into(), "dev_session::replay::game_child".into()],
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
fn discarded_buffer_commands_are_published_from_memory() {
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
    std::fs::write(dir.path().join("discards"), []).unwrap();
    let receipt = drive_resumable_replay(&mut s, &log, 2, Mode::Regression, Drive::Batch).unwrap();
    assert_eq!(receipt.continuation_tick, 3);
}

fn frame_systems(app: &mut App) {
    app.add_systems(CoreStage::PreUpdate, |mut score: ResMut<Score>| {
        score.0 += 10
    })
    .unwrap();
    app.add_systems(
        CoreStage::Update,
        |time: Res<FixedTime>, mut score: ResMut<Score>| {
            score.0 += 100 + time.steps_this_frame() * 10
        },
    )
    .unwrap();
    app.add_systems(CoreStage::PostUpdate, |mut score: ResMut<Score>| {
        score.0 += 1000
    })
    .unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        (|time: Res<FixedTime>, mut score: ResMut<Score>| score.0 += time.steps_this_frame())
            .in_set(FixedUpdateSet::Simulate),
    )
    .unwrap();
}
#[test]
fn host_frames_preserve_pauses_updates_and_tick_boundaries() {
    let mut app = game();
    frame_systems(&mut app);
    app.world_mut()
        .unwrap()
        .resource_mut::<FixedInputReplay>()
        .start_recording(baseline);
    app.update_display_boundary(true).unwrap();
    app.update_display_boundary(false).unwrap();
    for steps in [3, 2, 1] {
        app.update_with_delta(FixedTime::DEFAULT_TIMESTEP * steps)
            .unwrap();
    }
    let log = app
        .world_mut()
        .unwrap()
        .resource_mut::<FixedInputReplay>()
        .finish_recording()
        .unwrap();
    assert_eq!(
        log.ticks()[0].preceding_empty_frames,
        [ReplayEmptyFrame::Paused, ReplayEmptyFrame::Active]
    );
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("frame"), []).unwrap();
    let mut s = session(dir.path());
    let r = drive_resumable_replay(&mut s, &log, 6, Mode::Regression, Drive::HostFrame).unwrap();
    assert_eq!(r.matched_ticks, 6);
}
#[test]
fn digest_only_ignores_observer_events_and_second_continuation_keeps_gameplay_input() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("buffer"), []).unwrap();
    let mut log = ReplayLog::new();
    for tick in 1..=2 {
        let mut d = [0; 32];
        d[0] = tick as u8;
        log.push_tick(
            tick,
            FixedTime::DEFAULT_TIMESTEP,
            Default::default(),
            ReplayObservation::digest_only(d),
        )
        .unwrap();
    }
    let mut s = session(dir.path());
    let result = drive_resumable_replay(&mut s, &log, 1, Mode::Regression, Drive::Batch).unwrap();
    assert_eq!(result.continuation_tick, 2);
    let epoch = stamp(&mut s).session_epoch;
    let final_digest =
        nara_project::dev_session::replay::continue_tick(&mut s, epoch, 3, false, &mut || false)
            .unwrap();
    let mut d = [0; 32];
    d[0] = 53;
    assert_eq!(final_digest, digest_hex(d));
    std::fs::remove_file(dir.path().join("buffer")).unwrap();
    let mut s = session(dir.path());
    let result = drive_resumable_replay(&mut s, &log, 2, Mode::Regression, Drive::Batch).unwrap();
    assert_eq!(result.matched_ticks, 2);
}
#[test]
fn reconstruction_resumes_short_batches_with_large_events() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("large"), []).unwrap();
    let mut s = session(dir.path());
    let result =
        drive_resumable_replay(&mut s, &recording(), 6, Mode::Reconstruction, Drive::Batch)
            .unwrap();
    assert_eq!(result.diverged_ticks, [1, 2, 3, 4, 5, 6]);
    assert_eq!(result.continuation_tick, 7);
}

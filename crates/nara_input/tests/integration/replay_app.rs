use nara_ecs::{Resource, World};
use nara_input::{ActionContext, ActionId, replay::*};
use std::time::Duration;
#[path = "../support/replay.rs"]
mod support;
use nara_app::{App, CoreStage, FixedTime, FixedUpdateSet};
use nara_ecs::{IntoScheduleConfigs, Res, ResMut};
use support::*;

use nara_input::{
    ActionBinding, ActionMap, ActionMaps, ButtonTransitionPhase, InputEdge, InputEdgeKind,
    InputPlugin, KeyCode,
};

#[test]
fn playback_reports_incomplete_matched_and_exhausted_sessions() {
    let expected = sample_log();
    let mut app = fixture();
    edit(&mut app)
        .start_playback(expected.clone(), digest)
        .unwrap();
    let report = |app: &App| {
        app.world()
            .resource::<FixedInputReplay>()
            .verification_report(expected.metadata().clone())
            .unwrap()
    };
    assert_eq!(report(&app).status, ReplayVerificationStatus::Incomplete);
    for _ in expected.ticks() {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    }
    assert_eq!(report(&app), expected.compare(&expected));
    assert!(app.step_fixed(FixedTime::DEFAULT_TIMESTEP).is_err());
    let report = report(&app);
    assert_eq!(report.status, ReplayVerificationStatus::Exhausted);
    assert_eq!(report.divergence.unwrap().tick, Some(5));
}

#[test]
fn fixed_replay_reproduces_held_actions_edges_and_checksums() {
    let tick = Duration::from_millis(16);
    let mut recorder = fixture();
    edit(&mut recorder).start_recording(digest);
    for phase in [
        Some(ButtonTransitionPhase::Pressed),
        None,
        Some(ButtonTransitionPhase::Released),
    ] {
        if let Some(phase) = phase {
            send_space(&mut recorder, phase);
        }
        recorder.step_fixed(tick).unwrap();
    }
    assert_eq!(recorder.world().resource::<Score>().0, 12);
    let log = edit(&mut recorder).finish_recording().unwrap();
    assert_eq!(log.ticks().len(), 3);
    #[cfg(feature = "serde")]
    let log: ReplayLog = serde_json::from_str(&serde_json::to_string(&log).unwrap()).unwrap();

    let mut playback = fixture();
    edit(&mut playback)
        .start_playback(log.clone(), digest)
        .unwrap();
    for _ in 0..3 {
        playback.step_fixed(tick).unwrap();
    }
    assert_eq!(playback.world().resource::<Score>().0, 12);
    assert_eq!(
        playback
            .world()
            .resource::<FixedInputReplay>()
            .playback_progress(),
        Some((3, 3))
    );

    let mut different = fixture();
    different.insert_resource(Score(1)).unwrap();
    edit(&mut different).start_playback(log, digest).unwrap();
    assert!(different.step_fixed(tick).is_err());
    assert!(matches!(
        different.world().resource::<FixedInputReplay>().error(),
        Some(ReplayError::Diverged { tick: 1, .. })
    ));
}

#[test]
fn fixed_replay_restores_native_vectors_and_incomplete_hold_progress() {
    use nara_core::{ByteLimit, Vec2};
    use nara_input::{ActionMapBuilder, ActionMapLimits, Axis2dBinding, MouseAxis, RadialDeadZone};

    fn replay_app() -> App {
        let mut app = App::new();
        app.add_plugins((InputPlugin, FixedInputReplayPlugin))
            .unwrap();
        app
    }

    fn vector_and_hold_digest(world: &World) -> Result<ReplayObservation, ReplaySampleError> {
        let inputs = world.resource::<FixedActionState>();
        let vector = inputs.axis_2d("look");
        let mut digest = [0; 32];
        digest[..4].copy_from_slice(&vector.x.to_le_bytes());
        digest[4..8].copy_from_slice(&vector.y.to_le_bytes());
        digest[8..12].copy_from_slice(&inputs.trigger_progress("hold").to_le_bytes());
        digest[12] = u8::from(inputs.just_pressed("hold"));
        Ok(ReplayObservation::digest_only(digest))
    }

    let mut builder = ActionMapBuilder::new(ActionMapLimits::default());
    builder
        .declare_context(ActionContext::gameplay(), true)
        .unwrap();
    builder
        .bind(
            ActionBinding::key(ActionId::new("hold").unwrap(), KeyCode::Space)
                .with_hold(Duration::from_millis(32)),
        )
        .unwrap();
    builder
        .bind_axis_2d(
            ActionId::new("look").unwrap(),
            Axis2dBinding::MouseMotion {
                x: MouseAxis::X,
                y: MouseAxis::Y,
                dead_zone: RadialDeadZone::NONE,
            },
        )
        .unwrap();
    let map = ActionMap::new(
        builder.compile().unwrap().into_bindings(),
        ByteLimit::new(ActionMap::required_state_bytes()).unwrap(),
    )
    .unwrap();
    let mut recorder = replay_app();
    recorder.insert_resource(ActionMaps::new(map)).unwrap();
    edit(&mut recorder).start_recording(vector_and_hold_digest);
    send_space(&mut recorder, ButtonTransitionPhase::Pressed);
    let step = Duration::from_millis(16);
    recorder.step_fixed(step).unwrap();
    recorder
        .world_mut()
        .unwrap()
        .write_message(InputEdge::primary(InputEdgeKind::MouseMotion {
            pointer: nara_input::InputPointerId::PRIMARY,
            delta: Vec2::new(0.75, -0.25),
        }))
        .unwrap();
    recorder.step_fixed(step).unwrap();
    let input = recorder.world().resource::<FixedActionState>();
    assert_eq!(input.axis_2d("look"), Vec2::new(0.75, -0.25));
    assert_eq!(input.trigger_progress("hold"), 0.5);
    recorder.step_fixed(step).unwrap();
    let log = edit(&mut recorder).finish_recording().unwrap();
    assert_eq!(log.ticks()[2].digest[12], 1);
    #[cfg(feature = "serde")]
    let log: ReplayLog = serde_json::from_str(&serde_json::to_string(&log).unwrap()).unwrap();

    let mut playback = replay_app();
    edit(&mut playback)
        .start_playback(log, vector_and_hold_digest)
        .unwrap();
    for _ in 0..3 {
        playback.step_fixed(step).unwrap();
    }
    assert_eq!(edit(&mut playback).playback_progress(), Some((3, 3)));
}

#[test]
fn stop_playback_clears_buffered_replay_actions() {
    let mut recorder = fixture();
    edit(&mut recorder).start_recording(digest);
    send_space(&mut recorder, ButtonTransitionPhase::Pressed);
    recorder.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    recorder.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let log = edit(&mut recorder).finish_recording().unwrap();

    // Baseline: without stopping playback, the buffered press survives into tick 2.
    let mut baseline = fixture();
    baseline
        .insert_resource(
            nara_input::ActionBuffer::default()
                .with_window("fire", FixedTime::DEFAULT_TIMESTEP * 4),
        )
        .unwrap();
    edit(&mut baseline)
        .start_playback(log.clone(), digest)
        .unwrap();
    baseline.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    baseline.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(
        baseline
            .world_mut()
            .unwrap()
            .resource_mut::<nara_input::ActionBuffer>()
            .consume("fire")
    );

    // Stopping playback after tick 1 must clear replay-buffered presses on the next fixed tick.
    let mut playback = fixture();
    playback
        .insert_resource(
            nara_input::ActionBuffer::default()
                .with_window("fire", FixedTime::DEFAULT_TIMESTEP * 4),
        )
        .unwrap();
    edit(&mut playback).start_playback(log, digest).unwrap();
    playback.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();

    let world = playback.world_mut().unwrap();
    world.resource_scope(|world, mut replay: nara_ecs::Mut<FixedInputReplay>| {
        let mut fixed = world.resource_mut::<FixedActionState>();
        replay.stop(&mut fixed);
    });
    playback.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(
        !playback
            .world_mut()
            .unwrap()
            .resource_mut::<nara_input::ActionBuffer>()
            .consume("fire")
    );
}
#[test]
fn simulation_digests_survive_opposite_completion_orders_and_batch_splits() {
    use std::{
        num::NonZeroU32,
        sync::{Mutex, mpsc},
        thread,
    };

    let simulate = |order: [u32; 2], batches: [u32; 2]| {
        let mut app = fixture();
        let (send, receive) = mpsc::channel();
        let completions = Mutex::new(receive);
        app.add_systems(CoreStage::TaskUpdate, move |mut score: ResMut<Score>| {
            for result in completions.lock().unwrap().try_iter() {
                score.0 = score.0 * 10 + result;
            }
        })
        .unwrap();
        app.add_systems(
            CoreStage::FixedUpdate,
            (|mut score: ResMut<Score>| score.0 += 1).in_set(FixedUpdateSet::Finalize),
        )
        .unwrap();
        edit(&mut app).start_recording(digest);
        for (completion, steps) in order.into_iter().zip(batches) {
            let send = send.clone();
            thread::spawn(move || send.send(completion).unwrap())
                .join()
                .unwrap();
            app.step_fixed_simulation_batch(
                FixedTime::DEFAULT_TIMESTEP,
                NonZeroU32::new(steps).unwrap(),
            )
            .unwrap();
        }
        let trace = edit(&mut app).finish_recording().unwrap();
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert_eq!(
            app.world().resource::<Score>().0,
            401 + order[0] * 10 + order[1]
        );
        trace
            .ticks()
            .iter()
            .map(|tick| tick.digest)
            .collect::<Vec<_>>()
    };

    let first = simulate([2, 7], [1, 3]);
    let second = simulate([7, 2], [2, 2]);
    assert_eq!(first, second);
    assert!(first.iter().map(|digest| digest[0]).eq(1..=4));
}

#[test]
fn app_replay_reproduces_fixed_work_and_boundaries_without_host_frame_deltas() {
    use nara_app::{FixedPreStep, FrameCleanup, RuntimeFrameStatus, VirtualTime};

    #[derive(Default, Resource)]
    struct DisplayTrace {
        pre_update_deltas: Vec<Duration>,
        updates: usize,
        cleanups: Vec<u32>,
    }

    let app = || {
        let mut app = fixture();
        app.init_resource::<DisplayTrace>().unwrap();
        app.add_systems(FixedPreStep, |mut score: ResMut<Score>| score.0 += 1)
            .unwrap();
        app.add_systems(
            CoreStage::PreUpdate,
            |time: Res<VirtualTime>, mut trace: ResMut<DisplayTrace>| {
                trace.pre_update_deltas.push(time.delta());
            },
        )
        .unwrap();
        app.add_systems(CoreStage::Update, |mut trace: ResMut<DisplayTrace>| {
            trace.updates += 1
        })
        .unwrap();
        app.add_systems(
            FrameCleanup,
            |status: Res<RuntimeFrameStatus>, mut trace: ResMut<DisplayTrace>| {
                trace.cleanups.push(status.fixed_steps);
            },
        )
        .unwrap();
        app
    };
    let step = FixedTime::DEFAULT_TIMESTEP;
    let deltas = [step * 2, step / 2, step - step / 2];
    let mut live = app();
    edit(&mut live).start_recording(digest);
    for delta in deltas {
        live.update_with_delta(delta).unwrap();
    }
    let log = edit(&mut live).finish_recording().unwrap();
    let mut replayed = app();
    let observed = run_app_replay(
        &mut replayed,
        log.clone(),
        ReplayMetadata::default(),
        digest,
    )
    .unwrap();
    assert_eq!(
        log.compare_execution(&observed, &ReplayVerification::BitExact)
            .status,
        ReplayVerificationStatus::Matched
    );
    assert_eq!(replayed.world().resource::<Score>().0, 3);
    let live = live.world().resource::<DisplayTrace>();
    let replayed = replayed.world().resource::<DisplayTrace>();
    assert_eq!(live.cleanups, [2, 0, 1]);
    assert_eq!(replayed.cleanups, live.cleanups);
    assert_eq!(live.pre_update_deltas, deltas);
    assert_eq!(live.updates, 3);
    assert_eq!(replayed.pre_update_deltas, [Duration::ZERO]);
    assert_eq!(replayed.updates, 1);
}

#[test]
fn app_replay_applies_state_transitions_once_per_recorded_frame() {
    use nara_app::{FrameCleanup, NextState, State};

    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    enum Phase {
        Before,
        After,
    }

    #[derive(Default, Resource)]
    struct Cleanups(u32);

    let app = || {
        let mut app = fixture();
        app.insert_state(Phase::Before).unwrap();
        app.init_resource::<Cleanups>().unwrap();
        app.add_systems(FrameCleanup, |mut cleanups: ResMut<Cleanups>| {
            cleanups.0 += 1
        })
        .unwrap();
        app.add_systems(
            CoreStage::FixedUpdate,
            (|time: Res<FixedTime>,
              state: Res<State<Phase>>,
              mut next: ResMut<NextState<Phase>>,
              mut score: ResMut<Score>| {
                if time.tick() == 1 {
                    next.set(Phase::After);
                }
                score.0 = u32::from(*state.get() == Phase::After);
            })
            .in_set(FixedUpdateSet::Finalize),
        )
        .unwrap();
        app
    };
    let step = FixedTime::DEFAULT_TIMESTEP;
    let mut recorder = app();
    edit(&mut recorder).start_recording(digest);
    assert_eq!(
        recorder
            .update_with_delta(step * 2)
            .unwrap()
            .status
            .fixed_steps,
        2
    );
    recorder.update_with_delta(step).unwrap();
    let expected = edit(&mut recorder).finish_recording().unwrap();
    assert!(
        expected
            .ticks()
            .iter()
            .map(|tick| tick.digest[0])
            .eq([0, 0, 1])
    );
    assert!(
        expected
            .ticks()
            .iter()
            .map(|tick| tick.same_frame_continuation)
            .eq([false, true, false])
    );
    #[cfg(feature = "serde")]
    let expected: ReplayLog =
        serde_json::from_slice(&serde_json::to_vec(&expected).unwrap()).unwrap();

    let mut player = app();
    let observed = run_app_replay(
        &mut player,
        expected.clone(),
        ReplayMetadata::default(),
        digest,
    )
    .unwrap();
    assert_eq!(
        expected.compare(&observed).status,
        ReplayVerificationStatus::Matched
    );
    assert_eq!(player.world().resource::<Cleanups>().0, 2);
}

#[test]
fn app_replay_stops_at_exit_and_returns_only_the_completed_ticks() {
    use nara_app::AppExitRequests;

    let step = FixedTime::DEFAULT_TIMESTEP;
    let mut recorder = fixture();
    edit(&mut recorder).start_recording(digest);
    recorder.update_with_delta(step * 3).unwrap();
    recorder.update_with_delta(step).unwrap();
    let expected = edit(&mut recorder).finish_recording().unwrap();

    let mut playback = fixture();
    playback
        .add_systems(
            CoreStage::FixedUpdate,
            |time: Res<FixedTime>, mut exit: ResMut<AppExitRequests>| {
                if time.tick() == 2 {
                    exit.request_exit();
                }
            },
        )
        .unwrap();
    let observed = run_app_replay(
        &mut playback,
        expected.clone(),
        ReplayMetadata::default(),
        digest,
    )
    .unwrap();
    assert_eq!(playback.world().resource::<FixedTime>().tick(), 2);
    assert_eq!(observed.ticks().len(), 2);
    let report = expected.compare(&observed);
    assert_eq!(report.status, ReplayVerificationStatus::LengthMismatch);
    assert_eq!(report.verified_ticks, 2);
}

#[test]
fn invalid_observations_report_an_attempted_tick_in_both_app_drivers() {
    fn observe(world: &World) -> Result<ReplayObservation, ReplaySampleError> {
        if world.resource::<FixedTime>().tick() == 2 {
            return Err(ReplaySampleError::MissingState("pilot velocity"));
        }
        digest(world)
    }
    let expected = sample_log();
    let mut live = fixture();
    edit(&mut live)
        .start_playback(expected.clone(), observe)
        .unwrap();
    live.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(live.step_fixed(FixedTime::DEFAULT_TIMESTEP).is_err());
    let live_report = edit(&mut live)
        .verification_report(ReplayMetadata::default())
        .unwrap();
    let error = run_app_replay(
        &mut fixture(),
        expected.clone(),
        ReplayMetadata::default(),
        observe,
    )
    .unwrap_err();
    let report = error
        .verification_report(&expected, &ReplayVerification::BitExact)
        .unwrap();
    assert_eq!(report, live_report);
    assert_eq!(report.status, ReplayVerificationStatus::InvalidSample);
    assert_eq!((report.verified_ticks, report.actual_tick_count), (1, 2));
    let entry = report.divergence.unwrap();
    assert_eq!(entry.tick, Some(2));
    assert_eq!(
        entry.detail,
        Some(ReplayDivergenceDetail::InvalidSample {
            reason: "missing simulation state for pilot velocity".into()
        })
    );
}

#[test]
fn pulses_survive_zero_steps_and_replay_only_on_the_first_catchup_tick() {
    use nara_input::{
        ActionContext, ActionState, ActionValue, AxisValue, InputSeatId, VirtualActionPulse,
    };
    let mut app = fixture();
    edit(&mut app).start_recording(digest);
    let seat = InputSeatId::new(1);
    let context = ActionContext::new("menu").unwrap();
    let mut live = app.world_mut().unwrap().resource_mut::<ActionState>();
    assert!(live.pulse(VirtualActionPulse::new(
        InputSeatId::PRIMARY,
        ActionId::new("fire").unwrap()
    )));
    assert!(
        live.pulse(
            VirtualActionPulse::new(seat, ActionId::new("scroll").unwrap())
                .with_context(context.clone())
                .with_value(ActionValue::Axis(AxisValue::new(-0.5).unwrap()))
        )
    );
    for _ in 0..4 {
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(app.world().resource::<Score>().0, 0);
    }
    let dt = FixedTime::DEFAULT_TIMESTEP;
    app.update_with_delta(dt).unwrap();
    let fixed = app.world().resource::<FixedActionState>();
    assert_eq!(fixed.for_seat(seat).axis_in(&context, "scroll"), -0.5);
    assert_eq!(fixed.edges().len(), 2);
    assert!(fixed.snapshot().continuous().is_empty());
    app.world_mut()
        .unwrap()
        .resource_mut::<ActionState>()
        .pulse(VirtualActionPulse::new(
            InputSeatId::PRIMARY,
            ActionId::new("fire").unwrap(),
        ));
    app.update_with_delta(dt * 3).unwrap();
    assert_eq!(app.world().resource::<Score>().0, 22);
    assert!(
        app.world()
            .resource::<FixedActionState>()
            .edges()
            .is_empty()
    );
    let log = edit(&mut app).finish_recording().unwrap();
    let mut replay = fixture();
    run_app_replay(&mut replay, log, ReplayMetadata::default(), digest).unwrap();
    assert_eq!(replay.world().resource::<Score>().0, 22);
}

#[test]
fn failed_capture_preserves_stop_clear_and_recovers_without_stale_pulses() {
    use nara_input::{ActionState, InputSeatId, VirtualActionPulse};
    let mut app = fixture();
    edit(&mut app)
        .start_playback(recording_with_buffered_press(), digest)
        .unwrap();
    app.world_mut().unwrap().resource_scope(
        |world, mut replay: nara_ecs::Mut<FixedInputReplay>| {
            replay.stop(&mut world.resource_mut::<FixedActionState>())
        },
    );
    let mut live = app.world_mut().unwrap().resource_mut::<ActionState>();
    let pulse = VirtualActionPulse::new(InputSeatId::PRIMARY, ActionId::new("fire").unwrap());
    for _ in 0..=ReplayLog::MAX_EDGES_PER_TICK {
        live.pulse(pulse.clone());
    }
    assert!(app.step_fixed(FixedTime::DEFAULT_TIMESTEP).is_err());
    assert!(edit(&mut app).buffer_clear_pending());
    let mut recovered = fixture();
    let world = app.world_mut().unwrap();
    recovered
        .insert_resource(world.remove_resource::<ActionState>().unwrap())
        .unwrap();
    recovered
        .insert_resource(world.remove_resource::<FixedInputReplay>().unwrap())
        .unwrap();
    recovered.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(!edit(&mut recovered).buffer_clear_pending());
    assert_eq!(recovered.world().resource::<Score>().0, 0);
}

#[test]
fn log_constructors_and_validation_require_the_current_version() {
    assert_eq!(
        ReplayLog::default().schema_version,
        REPLAY_LOG_SCHEMA_VERSION
    );
    assert_eq!(ReplayLog::new().schema_version, REPLAY_LOG_SCHEMA_VERSION);
    let mut log = sample_log();
    for version in [0, 99] {
        log.schema_version = version;
        #[cfg(feature = "serde")]
        assert!(serde_json::to_vec(&log).is_err());
        assert_eq!(
            log.validate(),
            Err(ReplayError::UnsupportedSchemaVersion(version))
        );
        assert_eq!(
            log.compare(&log).status,
            ReplayVerificationStatus::InvalidLog
        );
    }
}

#[cfg(feature = "serde")]
#[test]
fn log_json_requires_an_explicit_supported_schema_version() {
    let log = sample_log();
    let json = serde_json::to_value(&log).unwrap();
    assert_eq!(json["schema_version"], 1);
    assert_eq!(serde_json::from_value::<ReplayLog>(json).unwrap(), log);
    for invalid in [
        r#"{"ticks":[]}"#,
        r#"{"schema_version":0,"ticks":[]}"#,
        r#"{"ticks":[],"schema_version":99}"#,
    ] {
        let error = serde_json::from_str::<ReplayLog>(invalid).unwrap_err();
        assert!(error.to_string().contains("schema_version"));
    }
}

#[test]
fn compares_each_provenance_field_independently_of_the_simulation() {
    let mut expected = sample_log();
    expected
        .set_metadata(ReplayMetadata {
            seed: Some(42),
            scene_fingerprint: Some("scene-a".into()),
            cook_fingerprint: Some("cook-a".into()),
            ..ReplayMetadata::default()
        })
        .unwrap();
    let metadata = ReplayMetadata {
        seed: Some(21),
        scene_fingerprint: Some("scene-b".into()),
        cook_fingerprint: None,
        ..ReplayMetadata::default()
    };
    let report = expected.compare(&expected.clone().with_metadata(metadata.clone()).unwrap());
    assert_eq!(report.status, ReplayVerificationStatus::Matched);
    assert_eq!(
        report.metadata_mismatches,
        ["seed", "scene_fingerprint", "cook_fingerprint"]
    );
    assert_eq!(&report.expected_metadata, expected.metadata());
    assert_eq!(report.actual_metadata, metadata);
}

#[cfg(feature = "serde")]
#[test]
fn json_object_can_omit_provenance_and_rejects_bare_tick_arrays() {
    let log = sample_log();
    let json = serde_json::json!({"schema_version": 1, "ticks": log.ticks()});
    let decoded: ReplayLog = serde_json::from_value(json).unwrap();
    assert_eq!(decoded.ticks(), log.ticks());
    assert_eq!(decoded.metadata(), &ReplayMetadata::default());
    assert!(serde_json::from_value::<ReplayLog>(serde_json::json!(log.ticks())).is_err());
}

#[test]
fn fixed_buffers_replay_exact_remaining_lifetimes_and_modal_discards() {
    use nara_input::{ActionBuffer, InputContextLayer, ModalPolicy};
    let step = FixedTime::DEFAULT_TIMESTEP;
    let build = || {
        let mut app = fixture();
        app.insert_resource(ActionBuffer::default().with_window("fire", step * 4))
            .unwrap();
        app
    };
    let mut recorder = build();
    edit(&mut recorder).start_recording(digest);
    send_space(&mut recorder, ButtonTransitionPhase::Pressed);
    let mut snapshots = Vec::new();
    for i in 0..3 {
        if i == 2 {
            let mut maps = recorder.world_mut().unwrap().resource_mut::<ActionMaps>();
            let token = maps
                .push_context(InputContextLayer::new(
                    ActionContext::navigation(),
                    10,
                    ModalPolicy::BlockLower,
                ))
                .unwrap();
            assert!(maps.pop_context(token));
        }
        recorder.step_fixed(step).unwrap();
        snapshots.push(recorder.world().resource::<ActionBuffer>().snapshot());
    }
    assert_eq!(snapshots[1].presses().next().unwrap().2, step * 3);
    assert_eq!(snapshots[2].presses().count(), 0);
    let log = edit(&mut recorder).finish_recording().unwrap();
    let mut playback = build();
    edit(&mut playback).start_playback(log, digest).unwrap();
    for snapshot in snapshots {
        playback.step_fixed(step).unwrap();
        assert_eq!(
            snapshot,
            playback.world().resource::<ActionBuffer>().snapshot()
        );
    }
}

#[test]
fn live_barriers_do_not_rewrite_loaded_replay_edges() {
    use nara_input::{ActionState, InputContextLayer, ModalPolicy, RecordedActions};
    let log = recording_with_buffered_press();
    let recorded = &log.ticks()[0];
    let mut state = ActionState::default();
    recorded.load_input(&mut state);
    let before = RecordedActions::from_state(&state);
    assert!(!before.edges().is_empty());
    let mut maps = ActionMaps::default();
    maps.push_context(InputContextLayer::new(
        ActionContext::navigation(),
        300,
        ModalPolicy::BlockLower,
    ))
    .unwrap();
    state.invalidate_mappings(&maps);
    assert_eq!(RecordedActions::from_state(&state), before);
}

#[test]
fn overlay_cancels_live_recording_without_filtering_playback() {
    use nara_app::{PauseOwnerId, PausePolicy, PauseReason, PauseReasonSet, SessionPauseMode};
    let overlay = |app: &mut App| {
        let world = app.world_mut().unwrap();
        world.resource_mut::<PausePolicy>().mode = SessionPauseMode::MultiplayerKeepSim;
        world
            .resource_mut::<PauseReasonSet>()
            .acquire(PauseReason::PlatformOverlay, PauseOwnerId(1));
    };
    let mut app = fixture();
    edit(&mut app).start_recording(digest);
    send_space(&mut app, ButtonTransitionPhase::Pressed);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    overlay(&mut app);
    for _ in 0..2 {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    }
    let score = app.world().resource::<Score>().0;
    let log = edit(&mut app).finish_recording().unwrap();
    assert_eq!(log.ticks().len(), 3);
    let mut playback = fixture();
    overlay(&mut playback);
    edit(&mut playback).start_playback(log, digest).unwrap();
    for _ in 0..3 {
        playback.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    }
    assert_eq!(playback.world().resource::<Score>().0, score);
    assert_eq!(score, 11);
}

#[test]
fn loaded_discard_only_snapshot_survives_fixed_capture_once() {
    use nara_input::{ActionState, InputSeatId, RecordedActions, VirtualActionPulse};
    let seat = InputSeatId::new(17);
    let maps = ActionMaps::default();
    let step = FixedTime::DEFAULT_TIMESTEP;
    for with_edges in [false, true] {
        let mut state = ActionState::default();
        let snapshot = if with_edges {
            assert!(state.pulse(VirtualActionPulse::new(seat, ActionId::new("old").unwrap())));
            let mut recorded = ActionState::default();
            recording_with_buffered_press().ticks()[0].load_input(&mut recorded);
            RecordedActions::from_state(&recorded)
        } else {
            RecordedActions::default()
        }
        .with_buffer_discards([seat])
        .unwrap();
        snapshot.load_input(&mut state);
        assert_eq!(RecordedActions::from_state(&state), snapshot);
        let captured = state.capture_fixed_input(&maps, None, step, 1).unwrap();
        assert_eq!(captured.buffer_discards(), [seat]);
        assert_eq!(captured.edges(), snapshot.edges());
        let next = state.capture_fixed_input(&maps, None, step * 2, 2).unwrap();
        assert!(next.buffer_discards().is_empty() && next.edges().is_empty());
    }
}

#[test]
fn replay_discards_unmapped_virtual_presses_after_modal_transitions() {
    use nara_input::{
        ActionBuffer, ActionState, InputContextLayer, InputSeatId, ModalPolicy, VirtualActionPulse,
    };
    let step = FixedTime::DEFAULT_TIMESTEP;
    let seat = InputSeatId::new(17);
    let build = || {
        let mut app = fixture();
        app.insert_resource(ActionBuffer::default().with_window("jump", step * 8))
            .unwrap();
        app
    };
    for global in [false, true] {
        let mut app = build();
        edit(&mut app).start_recording(digest);
        assert!(
            app.world_mut()
                .unwrap()
                .resource_mut::<ActionState>()
                .pulse(VirtualActionPulse::new(
                    seat,
                    ActionId::new("jump").unwrap()
                ))
        );
        app.step_fixed(step).unwrap();
        let mut layer =
            InputContextLayer::new(ActionContext::navigation(), 30, ModalPolicy::BlockLower);
        if !global {
            layer = layer.for_seat(seat);
        }
        {
            let mut maps = app.world_mut().unwrap().resource_mut::<ActionMaps>();
            let token = maps.push_context(layer).unwrap();
            assert!(maps.pop_context(token));
        }
        app.step_fixed(step).unwrap();
        let log = edit(&mut app).finish_recording().unwrap();
        let mut recorded = ActionState::default();
        log.ticks()[1].load_input(&mut recorded);
        assert!(
            nara_input::RecordedActions::from_state(&recorded)
                .buffer_discards()
                .contains(&seat)
        );
        let mut playback = build();
        edit(&mut playback).start_playback(log, digest).unwrap();
        for count in [1, 0] {
            playback.step_fixed(step).unwrap();
            assert_eq!(
                playback
                    .world()
                    .resource::<ActionBuffer>()
                    .snapshot()
                    .presses()
                    .count(),
                count
            );
        }
    }
}

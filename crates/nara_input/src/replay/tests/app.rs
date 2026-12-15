use super::*;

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
fn completed_and_interrupted_app_replays_clear_buffered_actions_before_live_ticks() {
    use nara_app::AppExitRequests;

    let log = recording_with_buffered_press();
    for exit_early in [false, true] {
        let mut app = app_with_buffer();
        app.add_systems(
            CoreStage::FixedUpdate,
            move |time: Res<FixedTime>, mut exit: ResMut<AppExitRequests>| {
                if exit_early && time.tick() == 2 {
                    exit.request_exit();
                }
            },
        )
        .unwrap();
        let observed =
            run_app_replay(&mut app, log.clone(), ReplayMetadata::default(), digest).unwrap();
        assert_eq!(observed.ticks().len(), if exit_early { 2 } else { 3 });
        assert!(
            app.world()
                .resource::<FixedInputReplay>()
                .accepts_live_input()
        );
        check_first_live_tick(&mut app);
    }
}

#[test]
fn failed_app_replay_clears_buffered_actions_before_reusing_input_in_a_live_app() {
    fn observe(world: &World) -> Result<ReplayObservation, ReplaySampleError> {
        if world.resource::<FixedTime>().tick() == 2 {
            return Err(ReplaySampleError::MissingState("test observation"));
        }
        digest(world)
    }

    let mut app = app_with_buffer();
    let error = run_app_replay(
        &mut app,
        recording_with_buffered_press(),
        ReplayMetadata::default(),
        observe,
    )
    .unwrap_err();
    assert!(matches!(
        error,
        ReplayAppError::FixedStep {
            source: ReplayError::InvalidSample { tick: 2, .. },
            ..
        }
    ));
    assert!(app.step_fixed(FixedTime::DEFAULT_TIMESTEP).is_err());
    let world = app.world_mut().unwrap();
    let mut buffer = world.remove_resource::<crate::ActionBuffer>().unwrap();
    assert!(!buffer.consume("fire"));
    let replay = world.remove_resource::<FixedInputReplay>().unwrap();
    assert!(replay.accepts_live_input());

    // A system fault stops the original app. Reuse its input resources on the next live tick.
    let mut recovered = fixture();
    recovered.insert_resource(buffer).unwrap();
    recovered.insert_resource(replay).unwrap();
    check_first_live_tick(&mut recovered);
}

fn recording_with_buffered_press() -> ReplayLog {
    let mut recorder = fixture();
    edit(&mut recorder).start_recording(digest);
    send_space(&mut recorder, ButtonTransitionPhase::Pressed);
    recorder
        .update_with_delta(FixedTime::DEFAULT_TIMESTEP * 3)
        .unwrap();
    edit(&mut recorder).finish_recording().unwrap()
}

fn app_with_buffer() -> App {
    use crate::ActionBuffer;

    let step = FixedTime::DEFAULT_TIMESTEP;
    let mut app = fixture();
    app.insert_resource(ActionBuffer::default().with_window("fire", step * 10))
        .unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        move |time: Res<FixedTime>, mut buffer: ResMut<ActionBuffer>| {
            if time.tick() == 1 {
                assert!(buffer.consume("fire"));
                buffer.record("fire", step * 10);
            }
        },
    )
    .unwrap();
    app
}

fn check_first_live_tick(app: &mut App) {
    assert!(
        app.world()
            .resource::<FixedActionState>()
            .edges()
            .is_empty()
    );
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(
        !app.world_mut()
            .unwrap()
            .resource_mut::<crate::ActionBuffer>()
            .consume("fire")
    );
}

#[test]
fn step_failure_reports_keep_the_clock_and_verified_prefix() {
    let step = FixedTime::DEFAULT_TIMESTEP;
    let expected = sample_log();
    let mut live = fixture();
    edit(&mut live)
        .start_playback(expected.clone(), digest)
        .unwrap();
    live.step_fixed(step).unwrap();
    assert!(live.step_fixed(step * 2).is_err());
    let report = edit(&mut live)
        .verification_report(ReplayMetadata::default())
        .unwrap();
    assert_eq!(report.status, ReplayVerificationStatus::TimeMismatch);
    assert_eq!((report.verified_ticks, report.actual_tick_count), (1, 2));
    let entry = report.divergence.unwrap();
    assert_eq!(entry.kind, ReplayDivergenceKind::Delta);
    assert_eq!((entry.expected_tick, entry.actual_tick), (Some(2), Some(2)));
    assert_eq!(entry.expected_delta_ns, Some(step.as_nanos()));
    assert_eq!(entry.actual_delta_ns, Some((step * 2).as_nanos()));

    let mut offset = expected;
    for entry in &mut offset.ticks {
        entry.tick += 1;
    }
    let error = run_app_replay(
        &mut fixture(),
        offset.clone(),
        ReplayMetadata::default(),
        digest,
    )
    .unwrap_err();
    let report = error
        .verification_report(&offset, &ReplayVerification::BitExact)
        .unwrap();
    assert_eq!(report.status, ReplayVerificationStatus::TimeMismatch);
    assert_eq!((report.verified_ticks, report.actual_tick_count), (0, 1));
    let entry = report.divergence.unwrap();
    assert_eq!(entry.kind, ReplayDivergenceKind::Tick);
    assert_eq!((entry.expected_tick, entry.actual_tick), (Some(2), Some(1)));
    assert_eq!(entry.actual_delta_ns, Some(step.as_nanos()));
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
    use crate::{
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
    use crate::{ActionState, InputSeatId, VirtualActionPulse};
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
    for _ in 0..=crate::fixed::MAX_FIXED_EDGES {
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

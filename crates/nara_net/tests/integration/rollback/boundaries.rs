use nara_app::{
    AppExit, AppExitRequests, FixedCatchUpPolicy, FixedCheckpointRequirement, OnEnter,
    RuntimeTimeSettings,
};
use nara_core::Vec2;
use nara_ecs::{Changed, DetectChanges, Query};
use nara_input::{
    InputPointerId, MouseAxis, PausePolicy,
    replay::{
        FixedInputReplay, FixedInputReplayPlugin, ReplayLog, ReplayObservation, SimulationObserver,
    },
};

use super::*;

fn app_with_input() -> App {
    let mut app = App::new();
    app.add_plugins(InputPlugin).unwrap();
    app
}

fn drain_exit(session: &mut crate::scenario::Scenario) -> Option<(u64, nara_app::AppFrameOutcome)> {
    let mut effects = session.core.drain_confirmed_effects();
    let exit = effects.next();
    assert!(effects.next().is_none());
    exit.map(|(id, e)| (id.frame.get() + 1, e.exit_outcome().unwrap()))
}
fn session(app: App) -> crate::scenario::Scenario {
    crate::scenario::Scenario::start(config(), RollbackWorldRunner::new(app).unwrap()).unwrap()
}

fn submit_neutral(session: &mut crate::scenario::Scenario, tick: u64) {
    assert_eq!(
        session.send_local(RecordedActions::default()).unwrap(),
        tick
    );
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Resource)]
struct ObservedChanges([u64; 3]);

#[derive(Clone, PartialEq, Resource)]
struct Constant(u8);

fn change_observer() -> crate::scenario::Scenario {
    let mut app = app_with_input();
    app.world_mut().unwrap().spawn(Score { value: 1 });
    app.insert_resource(Constant(19))
        .unwrap()
        .insert_fixed_state(Phase::Ready)
        .unwrap()
        .init_resource::<ObservedChanges>()
        .unwrap()
        .add_systems(
            CoreStage::FixedUpdate,
            |scores: Query<(), Changed<Score>>,
             constant: Res<Constant>,
             state: Res<State<Phase>>,
             mut seen: ResMut<ObservedChanges>| {
                seen.0[0] += scores.iter().count() as u64;
                seen.0[1] += u64::from(constant.is_changed());
                seen.0[2] += u64::from(state.is_changed());
            },
        )
        .unwrap();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    runner
        .register_component::<Score>()
        .unwrap()
        .register_resource::<Constant>("constant.v1", |value, digest| {
            digest.push_u8(value.0);
            Ok(())
        })
        .unwrap()
        .register_resource::<ObservedChanges>("changes.v1", |seen, digest| {
            for value in seen.0 {
                digest.push_u64(value);
            }
            Ok(())
        })
        .unwrap();
    crate::scenario::Scenario::start(config(), runner).unwrap()
}

#[test]
fn unchanged_registered_components_resources_and_states_do_not_trigger_replay_changes() {
    let mut lockstep = change_observer();
    let mut delayed = change_observer();
    replay_late_input(&mut lockstep, &mut delayed);
    assert_eq!(
        lockstep.app().world().resource::<ObservedChanges>().0,
        [1, 1, 1]
    );
    assert_eq!(
        delayed.app().world().resource::<ObservedChanges>().0,
        [1, 1, 1]
    );
    assert_eq!(delayed.settled(3), lockstep.settled(3));
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Resource)]
struct StartupMessages(u64);

#[test]
fn initial_on_enter_and_host_messages_commit_again_after_rewinding_to_tick_zero() {
    let mut app = app_with_input();
    app.insert_fixed_state(Phase::Ready)
        .unwrap()
        .add_rollback_message::<Move>()
        .unwrap()
        .init_resource::<StartupMessages>()
        .unwrap()
        .add_systems(OnEnter(Phase::Ready), |mut writer: MessageWriter<Move>| {
            writer.write(Move(7));
        })
        .unwrap()
        .add_systems(
            CoreStage::FixedUpdate,
            |time: Res<FixedTime>,
             log: Res<FixedEventLog<Move>>,
             mut seen: ResMut<StartupMessages>| {
                seen.0 += log
                    .at(time.tick() - 1)
                    .iter()
                    .map(|message| message.0)
                    .sum::<u64>();
            },
        )
        .unwrap();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    runner
        .register_resource::<StartupMessages>("initial-messages.v1", |seen, digest| {
            digest.push_u64(seen.0);
            Ok(())
        })
        .unwrap();
    let mut session = move_session(runner);
    session.sim.queue_fixed_message(Move(4)).unwrap();
    for tick in 1..=2 {
        submit_neutral(&mut session, tick);
        session.step().unwrap();
        assert_eq!(
            session.app().world().resource::<StartupMessages>().0,
            if tick == 2 { 11 } else { 0 }
        );
    }
    assert_eq!(
        session
            .confirm(REMOTE, 1, held(REMOTE, "corrected"))
            .unwrap(),
        Some(1)
    );
    assert_eq!(session.app().world().resource::<StartupMessages>().0, 11);
    session.step().unwrap();
    assert_eq!(session.app().world().resource::<StartupMessages>().0, 11);
}

fn write_input(app: &mut App, seat: InputSeatId, kind: InputEdgeKind) {
    let mut edge = InputEdge::primary(kind);
    edge.seat = seat;
    app.world_mut().unwrap().write_message(edge).unwrap();
}

#[test]
fn sequential_capture_preserves_both_seats_edges_pulses_and_motion() {
    let map = || {
        let mut map = ActionMapBuilder::gameplay();
        map.bind_key("jump", KeyCode::Space)
            .unwrap()
            .bind(ActionBinding::key(ActionId::new("tap").unwrap(), KeyCode::KeyT).with_tap(STEP))
            .unwrap()
            .bind(ActionBinding::mouse_motion_axis(
                ActionId::new("look").unwrap(),
                MouseAxis::X,
            ))
            .unwrap();
        map.build().unwrap()
    };
    let mut app = app_with_input();
    let mut maps = ActionMaps::new(map());
    maps.insert(REMOTE, map()).unwrap();
    app.insert_resource(maps).unwrap();
    let mut session = session(app);
    for phase in [
        ButtonTransitionPhase::Pressed,
        ButtonTransitionPhase::Released,
    ] {
        for seat in [LOCAL, REMOTE] {
            for key in [KeyCode::Space, KeyCode::KeyT] {
                write_input(session.app_mut(), seat, InputEdgeKind::Key { key, phase });
            }
        }
        session.app_mut().update_with_delta(Duration::ZERO).unwrap();
    }
    for (seat, amount) in [(LOCAL, 0.25), (REMOTE, -0.5)] {
        write_input(
            session.app_mut(),
            seat,
            InputEdgeKind::MouseMotion {
                pointer: InputPointerId::PRIMARY,
                delta: Vec2::new(amount, 0.0),
            },
        );
    }
    session.app_mut().update_with_delta(Duration::ZERO).unwrap();

    for seat in [LOCAL, REMOTE] {
        let (tick, captured) = sample(&mut session, &[seat]).unwrap();
        assert_eq!(tick, 1);
        let actions = &captured[&seat];
        assert_eq!(
            actions
                .edges()
                .iter()
                .filter(|edge| edge.action.as_str() == "jump")
                .map(|edge| edge.phase)
                .collect::<Vec<_>>(),
            [ActionPhase::Started, ActionPhase::Released]
        );
        assert!(
            actions
                .held()
                .iter()
                .any(|entry| entry.1.as_str() == "tap" && entry.3 == ActionValue::pressed())
        );
        assert!(predict_next_tick_input(actions).held().is_empty());
    }
    session.step().unwrap();
    let published = session.app().world().resource::<FixedActionState>();
    assert!((published.axis("look") - 0.25).abs() < 0.001);
    assert!((published.for_seat(REMOTE).axis("look") + 0.5).abs() < 0.001);
    let (_, next) = sample(&mut session, &[LOCAL, REMOTE]).unwrap();
    assert!(
        next.values()
            .all(|actions| *actions == RecordedActions::default())
    );
}

fn press(name: &str) -> RecordedActions {
    RecordedActions::from_parts([], [edge(LOCAL, name, ActionPhase::Started)], []).unwrap()
}

fn buffered(session: &crate::scenario::Scenario) -> Vec<String> {
    session
        .app()
        .world()
        .resource::<ActionBuffer>()
        .snapshot()
        .presses()
        .map(|(_, action, _)| action.to_owned())
        .collect()
}

#[test]
fn pause_discard_clears_the_same_buffer_at_the_same_tick_during_replay() {
    let mut app = app_with_input();
    let mut map = ActionMapBuilder::gameplay();
    map.set_pause_policy(&ActionContext::gameplay(), PausePolicy::Discard)
        .unwrap();
    app.insert_resource(ActionMaps::new(map.build().unwrap()))
        .unwrap()
        .insert_resource(ActionBuffer::default().with_window("jump", STEP * 8))
        .unwrap();
    let mut session = session(app);
    session.send_local(press("jump")).unwrap();
    session.step().unwrap();
    assert_eq!(buffered(&session), ["jump"]);
    session
        .app_mut()
        .world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_paused(true);
    assert_eq!(
        session
            .app_mut()
            .update_with_delta(STEP * 2)
            .unwrap()
            .status
            .fixed_steps,
        0
    );
    assert_eq!(buffered(&session), ["jump"]);
    session
        .app_mut()
        .world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_paused(false);
    let (tick, captured) = sample(&mut session, &[LOCAL]).unwrap();
    assert_eq!(tick, 2);
    assert_eq!(captured[&LOCAL].buffer_discards(), [LOCAL]);
    let bytes = postcard::to_stdvec(&captured[&LOCAL]).unwrap();
    assert_eq!(
        postcard::from_bytes::<RecordedActions>(&bytes).unwrap(),
        captured[&LOCAL]
    );
    assert!(
        predict_next_tick_input(&captured[&LOCAL])
            .buffer_discards()
            .is_empty()
    );
    session.step().unwrap();
    assert!(buffered(&session).is_empty());
    assert_eq!(
        session
            .confirm(REMOTE, 1, held(REMOTE, "corrected"))
            .unwrap(),
        Some(1)
    );
    assert!(buffered(&session).is_empty());
}

#[test]
fn speculative_exits_are_hidden_and_replayed_confirmed_exits_are_delivered_once() {
    for exits_when_pressed in [false, true] {
        let mut app = app_with_input();
        app.add_systems(
            CoreStage::FixedUpdate,
            move |time: Res<FixedTime>,
                  input: Res<FixedActionState>,
                  mut exits: ResMut<AppExitRequests>| {
                if time.tick() == 1
                    && input.for_seat(REMOTE).pressed("exit-control") == exits_when_pressed
                {
                    exits.request_exit();
                }
            },
        )
        .unwrap();
        let mut session = session(app);
        for tick in 1..=2 {
            submit_neutral(&mut session, tick);
            session.step().unwrap();
            assert!(drain_exit(&mut session).is_none());
        }
        assert!(drain_exit(&mut session).is_none());
        assert_eq!(
            session
                .confirm(REMOTE, 1, held(REMOTE, "exit-control"))
                .unwrap(),
            Some(1)
        );
        if exits_when_pressed {
            let (tick, outcome) = drain_exit(&mut session).unwrap();
            assert_eq!(tick, 1);
            assert_eq!(outcome.exit, Some(AppExit::Requested));
            assert_eq!(outcome.status.fixed_steps, 1);
        }
        assert!(drain_exit(&mut session).is_none());
        session.step().unwrap();
        assert!(drain_exit(&mut session).is_none());
    }
}

#[test]
fn replay_stop_clears_playback_presses_before_override_and_is_replayed_once() {
    let observe: SimulationObserver = |_| Ok(ReplayObservation::digest_only([0; 32]));
    let mut log = ReplayLog::default();
    log.push_tick(
        1,
        STEP,
        press("jump"),
        ReplayObservation::digest_only([0; 32]),
    )
    .unwrap();
    let mut app = app_with_input();
    app.add_plugins(FixedInputReplayPlugin).unwrap();
    app.insert_resource(
        ActionBuffer::default()
            .with_window("jump", STEP * 8)
            .with_window("dash", STEP * 8),
    )
    .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<FixedInputReplay>()
        .start_playback(log, observe)
        .unwrap();
    app.step_fixed_simulation(STEP).unwrap();
    let mut session = session(app);
    assert_eq!(buffered(&session), ["jump"]);
    session.step().unwrap();
    assert_eq!(session.fixed_tick(), 2);
    session.app_mut().world_mut().unwrap().resource_scope(
        |world, mut replay: nara_ecs::Mut<FixedInputReplay>| {
            replay.stop(&mut world.resource_mut::<FixedActionState>());
        },
    );
    session.send_local(press("dash")).unwrap();
    session.step().unwrap();
    assert_eq!(buffered(&session), ["dash"]);
    assert_eq!(
        session
            .confirm(REMOTE, 2, held(REMOTE, "corrected"))
            .unwrap(),
        Some(2)
    );
    assert_eq!(buffered(&session), ["dash"]);
    session.app_mut().step_fixed_simulation(STEP).unwrap();
    assert_eq!(buffered(&session), ["dash"]);
}

#[test]
fn equal_fixed_timelines_have_equal_digests_despite_display_debt_and_rounding() {
    let mut displayed = app_with_input();
    displayed
        .insert_resource(
            FixedTime::new(STEP)
                .unwrap()
                .with_max_steps_per_frame(1)
                .unwrap()
                .with_catch_up_policy(FixedCatchUpPolicy::PreserveDebt),
        )
        .unwrap();
    displayed
        .insert_resource(RuntimeTimeSettings::default().with_time_scale(0.5).unwrap())
        .unwrap();
    let mut exact = app_with_input();
    exact
        .insert_resource(FixedTime::new(STEP).unwrap())
        .unwrap();
    exact.step_fixed_simulation(STEP).unwrap();
    displayed
        .update_with_delta(STEP * 4 + Duration::from_nanos(3))
        .unwrap();
    let time = displayed.world().resource::<FixedTime>();
    assert_eq!(time.tick(), 1);
    assert!(!time.remainder().is_zero() && !time.debt().is_zero());
    assert_ne!(
        time.scaled_remainder(),
        exact.world().resource::<FixedTime>().scaled_remainder()
    );
    let exact = RollbackWorldRunner::new(exact).unwrap();
    let displayed = RollbackWorldRunner::new(displayed).unwrap();
    assert_eq!(
        exact.canonical_digest().unwrap(),
        displayed.canonical_digest().unwrap()
    );
}

#[derive(Resource)]
#[require(FixedCheckpointRequirement("unhandled test solver"))]
struct UnhandledSolver;

#[test]
fn duplicate_confirmation_cannot_consume_an_identical_new_message() {
    let mut app = app_with_input();
    app.add_rollback_message::<Move>().unwrap();
    let mut session = move_session(RollbackWorldRunner::new(app).unwrap());
    let sim = &mut session.sim;
    let frame = reelback_core::BeforeFrame(0);
    sim.queue_fixed_message(Move(7)).unwrap();
    let first = sim.local_frame(Default::default()).unwrap();
    assert!(sim.commit_local_at(&first, REMOTE, frame).is_err());
    assert!(
        sim.commit_local_at(&first, LOCAL, reelback_core::BeforeFrame(1))
            .is_err()
    );
    sim.commit_local_at(&first, LOCAL, frame).unwrap();
    sim.queue_fixed_message(Move(7)).unwrap();
    assert!(sim.commit_local_at(&first, LOCAL, frame).is_err());
    let second = sim.local_frame(Default::default()).unwrap();
    assert_eq!(first, second);
    assert!(sim.commit_local_at(&first, LOCAL, frame).is_err());
    sim.commit_local_at(&second, LOCAL, frame).unwrap();
    assert!(
        sim.local_frame(Default::default())
            .unwrap()
            .host_messages
            .is_empty()
    );
}

#[test]
fn gate_rejecting_published_messages_restores_the_buffer_before_retry() {
    #[derive(Resource)]
    struct Closed;
    let mut app = app_with_input();
    app.add_rollback_message::<Move>().unwrap();
    app.add_fixed_tick_gate(|w| {
        !w.contains_resource::<Closed>() || w.resource::<nara_ecs::Messages<Move>>().is_empty()
    });
    let mut session = move_session(RollbackWorldRunner::new(app).unwrap());
    let sim = &mut session.sim;
    sim.queue_fixed_message(Move(7)).unwrap();
    let inputs = [sim.local_frame(Default::default()).unwrap()];
    let frame = reelback_core::BeforeFrame(0);
    sim.runner_mut()
        .app_mut()
        .world_mut()
        .unwrap()
        .insert_resource(Closed);
    assert!(matches!(
        sim.step_standalone(frame, &inputs),
        Err(NetError::FixedTickBlocked)
    ));
    let world = sim.runner_mut().app_mut().world_mut().unwrap();
    assert!(world.resource::<nara_ecs::Messages<Move>>().is_empty());
    world.remove_resource::<Closed>();
    sim.step_standalone(frame, &inputs).unwrap();
    assert!(matches!(
        sim.runner()
            .app()
            .world()
            .resource::<FixedEventLog<Move>>()
            .at(1),
        [Move(7)]
    ));
}

#[test]
fn rejected_override_restores_both_generations_with_monotonic_ids() {
    use nara_ecs::Messages;
    let mut app = app_with_input();
    app.add_rollback_message::<Move>().unwrap();
    app.add_fixed_tick_gate(|w| !w.contains_resource::<nara_input::FixedInputOverride>());
    let mut session = move_session(RollbackWorldRunner::new(app).unwrap());
    let sim = &mut session.sim;
    let mut messages = sim
        .runner_mut()
        .app_mut()
        .world_mut()
        .unwrap()
        .resource_mut::<Messages<Move>>();
    messages.write(Move(0));
    messages.clear();
    messages.write(Move(1));
    messages.update();
    messages.write_batch([Move(2), Move(3)]);
    let mut cursor = messages.get_cursor_current();
    sim.queue_fixed_message(Move(7)).unwrap();
    sim.queue_fixed_message(Move(8)).unwrap();
    let inputs = [sim.local_frame(Default::default()).unwrap()];
    assert!(matches!(
        sim.step_standalone(reelback_core::BeforeFrame(0), &inputs),
        Err(NetError::FixedTickBlocked)
    ));
    let messages = sim.runner().app().world().resource::<Messages<Move>>();
    // Neither the original IDs (1..=3) nor the aborted writes (4..=5) may be reused.
    assert_eq!(messages.oldest_message_count(), 6);
    assert_eq!(
        messages
            .get_cursor()
            .read(messages)
            .map(|m| m.0)
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert_eq!(
        messages
            .iter_current_update_messages()
            .map(|m| m.0)
            .collect::<Vec<_>>(),
        [2, 3]
    );
    assert_eq!(
        cursor.read(messages).map(|m| m.0).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert_eq!(cursor.read(messages).count(), 0);
    let messages = &mut *sim
        .runner_mut()
        .app_mut()
        .world_mut()
        .unwrap()
        .resource_mut::<Messages<Move>>();
    messages.write(Move(9));
    assert_eq!(cursor.read(messages).map(|m| m.0).collect::<Vec<_>>(), [9]);
}

#[test]
fn failed_checkpoint_admission_does_not_publish_fixed_messages_before_retry() {
    let mut app = app_with_input();
    app.add_rollback_message::<Move>().unwrap();
    let mut session = move_session(RollbackWorldRunner::new(app).unwrap());
    let sim = &mut session.sim;
    sim.queue_fixed_message(Move(7)).unwrap();
    let inputs = [sim.local_frame(Default::default()).unwrap()];
    let frame = reelback_core::BeforeFrame(0);
    sim.runner_mut()
        .app_mut()
        .world_mut()
        .unwrap()
        .insert_resource(UnhandledSolver);
    assert!(matches!(
        sim.step_standalone(frame, &inputs),
        Err(NetError::UnsupportedRollbackResource(_))
    ));
    let world = sim.runner_mut().app_mut().world_mut().unwrap();
    assert!(world.resource::<nara_ecs::Messages<Move>>().is_empty());
    world.remove_resource::<UnhandledSolver>();
    sim.step_standalone(frame, &inputs).unwrap();
    let log = sim.runner().app().world().resource::<FixedEventLog<Move>>();
    assert!(matches!(log.at(1), [Move(7)]));
}

#[test]
fn runner_refuses_an_installed_solver_without_a_checkpoint_hook() {
    let mut app = app_with_input();
    let world = app.world_mut().unwrap();
    world.insert_resource(UnhandledSolver);
    assert!(matches!(
        RollbackWorldRunner::new(app),
        Err(NetError::UnsupportedRollbackResource(
            "unhandled test solver"
        ))
    ));

    let mut app = app_with_input();
    let world = app.world_mut().unwrap();
    world.insert_resource(UnhandledSolver);
    world.remove_resource::<UnhandledSolver>();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    runner
        .app_mut()
        .world_mut()
        .unwrap()
        .insert_resource(UnhandledSolver);
    assert!(matches!(
        runner.capture_checkpoint(),
        Err(NetError::UnsupportedRollbackResource(
            "unhandled test solver"
        ))
    ));
}

#[derive(Resource)]
#[require(FixedCheckpointRequirement("custom fixed solver"))]
struct CustomFixedSolver(u64);

#[test]
fn custom_required_resource_registers_its_checkpoint_before_startup_validation() {
    let mut app = app_with_input();
    app.insert_resource(CustomFixedSolver(6)).unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        |mut solver: nara_ecs::ResMut<CustomFixedSolver>| {
            solver.0 *= 2;
        },
    )
    .unwrap();
    let mut runner = RollbackWorldRunner::new_with(app, |runner| {
        runner.register_resource_checkpoint(
            "custom.doubling-solver",
            |solver: &CustomFixedSolver| solver.0,
            |world, &value| {
                world.insert_resource(CustomFixedSolver(value));
            },
            |solver, digest| {
                digest.push_u64(solver.0);
                Ok(())
            },
        )?;
        Ok(())
    })
    .unwrap();
    assert!(runner.audit_rollback_plan().is_ready());
    let checkpoint = runner.capture_checkpoint().unwrap();
    runner.step(STEP, RecordedActions::default()).unwrap();
    assert_eq!(runner.app().world().resource::<CustomFixedSolver>().0, 12);
    let expected = runner.canonical_digest().unwrap();
    runner.restore_checkpoint(&checkpoint).unwrap();
    assert_eq!(runner.app().world().resource::<CustomFixedSolver>().0, 6);
    runner.step(STEP, RecordedActions::default()).unwrap();
    assert_eq!(runner.canonical_digest().unwrap(), expected);
}

#[derive(Clone, Component)]
struct FixedEncodingFailure(bool);

impl nara_app::FixedCheckpoint for FixedEncodingFailure {
    const KEY: &'static str = "test.encoding-failure";
    fn same_fixed_state(&self, saved: &Self) -> bool {
        self.0 == saved.0
    }

    fn encode(&self, _: &nara_ecs::World, _: nara_ecs::Entity, out: &mut nara_app::FixedBytes<'_>) {
        if self.0 {
            out.fail(nara_app::FixedDigestError::NonFinite);
        } else {
            out.encoded_bytes(Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "test codec error",
            )));
        }
    }
}

#[test]
fn fixed_digest_propagates_nonfinite_and_codec_errors() {
    for nonfinite in [true, false] {
        let mut app = app_with_input();
        app.register_fixed_checkpoint::<FixedEncodingFailure>()
            .unwrap();
        app.world_mut()
            .unwrap()
            .spawn(FixedEncodingFailure(nonfinite));
        let runner = RollbackWorldRunner::new(app).unwrap();
        let error = runner.canonical_digest().unwrap_err();
        if nonfinite {
            assert!(matches!(error, NetError::NonFinite));
        } else {
            let NetError::FixedDigest(nara_app::FixedDigestError::Encoding(source)) = error else {
                panic!("expected the original codec error: {error:?}");
            };
            assert_eq!(
                source.downcast_ref::<std::io::Error>().unwrap().kind(),
                std::io::ErrorKind::InvalidData
            );
        }
    }
}

#[test]
fn rejected_digest_does_not_commit_playback_stop() {
    let mut app = app_with_input();
    app.add_plugins(FixedInputReplayPlugin).unwrap();
    stop_replay(&mut app);
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    #[derive(Resource)]
    struct Reject;
    runner.app_mut().insert_resource(Reject).unwrap();
    runner
        .register_digest("reject-once", move |world, _| {
            if world.resource::<FixedTime>().tick() > 0 && world.contains_resource::<Reject>() {
                return Err(NetError::NonFinite);
            }
            Ok(())
        })
        .unwrap();
    let mut session = crate::scenario::Scenario::start(config(), runner).unwrap();
    session.send_local(RecordedActions::default()).unwrap();
    let Err(NetError::Rollback(abort)) = session.step() else {
        panic!("missing abort")
    };
    assert!(matches!(
        abort.reason,
        reelback_core::RollbackAbortReason::Backend(NetError::NonFinite)
    ));
    assert_eq!(
        abort.disposition,
        reelback_core::AbortDisposition::RescuedToPrePlan
    );
    assert!(
        session
            .app()
            .world()
            .resource::<FixedInputReplay>()
            .buffer_clear_pending()
    );
    session
        .app_mut()
        .world_mut()
        .unwrap()
        .remove_resource::<Reject>();
    session.step().unwrap();
    assert!(
        !session
            .app()
            .world()
            .resource::<FixedInputReplay>()
            .buffer_clear_pending()
    );
}

fn replay_late_input(
    lockstep: &mut crate::scenario::Scenario,
    delayed: &mut crate::scenario::Scenario,
) {
    for tick in 1..=3 {
        let input = if tick == 2 {
            held(REMOTE, "corrected")
        } else {
            RecordedActions::default()
        };
        lockstep.confirm(REMOTE, tick, input).unwrap();
        if tick != 2 {
            delayed
                .confirm(REMOTE, tick, RecordedActions::default())
                .unwrap();
        }
        for session in [&mut *lockstep, &mut *delayed] {
            submit_neutral(session, tick);
            session.step().unwrap();
        }
    }
    assert_eq!(
        delayed
            .confirm(REMOTE, 2, held(REMOTE, "corrected"))
            .unwrap(),
        Some(2)
    );
}

#[derive(Component, Clone, Debug, PartialEq, Eq, Schema)]
#[schema(id = "test.Counter", version = 1)]
struct Counter {
    value: u64,
}

impl nara_app::FixedCheckpoint for Counter {
    const KEY: &'static str = "test.counter.fixed";
    fn same_fixed_state(&self, saved: &Self) -> bool {
        self.value == saved.value
    }
    fn encode(&self, _: &nara_ecs::World, _: nara_ecs::Entity, out: &mut nara_app::FixedBytes<'_>) {
        out.u64(self.value);
    }
}

#[derive(Resource, Clone, Default, PartialEq)]
struct Seen(u64);

fn counter_runner(fixed: bool) -> (RollbackWorldRunner, nara_ecs::Entity) {
    let mut app = app_with_input();
    let owner = app.world_mut().unwrap().spawn(Counter { value: 42 }).id();
    app.init_resource::<Seen>()
        .unwrap()
        .add_systems(
            CoreStage::FixedUpdate,
            |changed: Query<(), Changed<Counter>>, mut seen: ResMut<Seen>| {
                seen.0 += changed.iter().count() as u64;
            },
        )
        .unwrap();
    if fixed {
        app.register_fixed_checkpoint::<Counter>().unwrap();
    }
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    if !fixed {
        runner.register_component::<Counter>().unwrap();
    }
    runner
        .register_resource::<Seen>("test.seen", |seen, digest| {
            digest.push_u64(seen.0);
            Ok(())
        })
        .unwrap();
    (runner, owner)
}

#[test]
fn equal_counter_replay_preserves_changed_and_confirmed_digest_for_both_registrations() {
    for fixed in [false, true] {
        let peer = || crate::scenario::Scenario::start(config(), counter_runner(fixed).0).unwrap();
        let mut on_time = peer();
        let mut delayed = peer();
        replay_late_input(&mut on_time, &mut delayed);
        for peer in [&on_time, &delayed] {
            assert_eq!(peer.app().world().resource::<Seen>().0, 1);
        }
        let confirmed = |peer: &crate::scenario::Scenario| peer.settled(3).unwrap();
        assert_eq!(confirmed(&on_time), confirmed(&delayed));
    }
}

#[test]
fn restoring_a_different_or_missing_counter_is_a_change() {
    for fixed in [false, true] {
        for missing in [false, true] {
            let (mut runner, owner) = counter_runner(fixed);
            runner.step(STEP, RecordedActions::default()).unwrap();
            let snapshot = runner.capture_checkpoint().unwrap();
            let mut row = runner.app_mut().world_mut().unwrap().entity_mut(owner);
            if missing {
                row.remove::<Counter>();
            } else {
                row.get_mut::<Counter>().unwrap().value = 7;
            }
            // Consume the forward write before testing the restore's change tick.
            runner.step(STEP, RecordedActions::default()).unwrap();
            runner.restore_checkpoint(&snapshot).unwrap();
            assert_eq!(
                runner.app().world().get::<Counter>(owner).unwrap().value,
                42
            );
            runner.step(STEP, RecordedActions::default()).unwrap();
            assert_eq!(runner.app().world().resource::<Seen>().0, 2);
        }
    }
}

mod admission {
    use super::*;
    use nara_app::{
        Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId, RollbackCompatibility,
    };
    use nara_net::rollback::{RollbackAdmissionPolicy, RollbackPlan};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    const UNKNOWN: PluginId = PluginId::new("test.unknown");
    const EXTERNAL: PluginId = PluginId::new("test.external");
    const SAVE: PluginId = PluginId::new("test.save");
    const HISTORY: PluginId = PluginId::new("test.history");
    static DECLARATIONS: [PluginDeclaration; 4] = [
        PluginDeclaration::new(UNKNOWN, PluginCategory::Runtime),
        PluginDeclaration::new(EXTERNAL, PluginCategory::Runtime).with_rollback_compatibility(
            RollbackCompatibility::Incompatible {
                reason: "wall clock",
            },
        ),
        PluginDeclaration::new(SAVE, PluginCategory::Service)
            .with_rollback_compatibility(RollbackCompatibility::ConfirmedTickOnly),
        PluginDeclaration::new(HISTORY, PluginCategory::Runtime)
            .with_rollback_compatibility(RollbackCompatibility::Checkpointable),
    ];
    struct Example<const N: usize>;
    impl<const N: usize> Plugin for Example<N> {
        fn declaration() -> &'static PluginDeclaration {
            &DECLARATIONS[N]
        }
        fn build(&self, _: &mut App) -> Result<(), PluginError> {
            Ok(())
        }
    }

    #[test]
    fn admission_rejects_before_startup_and_defaults_to_permissive() {
        use RollbackAdmissionPolicy::*;
        for (policy, unknown, reject) in [
            (RejectIncompatible, false, true),
            (Strict, false, true),
            (Strict, true, true),
            (RejectIncompatible, true, false),
            (Permissive, false, false),
        ] {
            let starts = Arc::new(AtomicUsize::new(0));
            let counter = starts.clone();
            let mut app = app_with_input();
            app.add_systems(nara_app::StartupStage::Scene, move || {
                counter.fetch_add(1, Ordering::SeqCst);
            })
            .unwrap();
            if unknown {
                app.add_plugin(Example::<0>).unwrap();
            } else {
                app.add_plugin(Example::<1>).unwrap();
            }
            let result = if policy == Permissive {
                RollbackWorldRunner::new(app)
            } else {
                RollbackWorldRunner::new_with_policy(app, policy)
            };
            if reject {
                assert!(matches!(
                    result,
                    Err(NetError::RollbackAdmissionRejected { .. })
                ));
            } else {
                result.unwrap();
            }
            assert_eq!(starts.load(Ordering::SeqCst), usize::from(!reject));
        }
    }

    #[test]
    fn audit_shares_fixed_timeline_coverage_without_assuming_driver_hooks() {
        let mut app = app_with_input();
        app.add_plugin(Example::<3>).unwrap();
        assert_eq!(
            RollbackPlan::audit_app(&app).uncovered_checkpointable_plugins,
            [nara_input::INPUT_PLUGIN_ID, HISTORY]
        );
        app.register_fixed_checkpoint_for_plugin::<Counter>(HISTORY)
            .unwrap();
        let audit = RollbackPlan::audit_app(&app);
        assert_eq!(audit.covered_checkpointable_plugins, [HISTORY]);
        assert_eq!(
            audit.uncovered_checkpointable_plugins,
            [nara_input::INPUT_PLUGIN_ID]
        );
        assert_eq!(
            audit.uncovered_checkpointable_plugins,
            app.rollback_admission().uncovered_checkpointable_plugins
        );
    }

    #[test]
    fn audit_covers_contracts_and_independent_resource_gaps() {
        let mut app = app_with_input();
        let audit = RollbackPlan::audit_app(&app);
        assert!(audit.is_ready());
        assert!(!audit.has_app_coverage());
        let report = audit.to_string();
        assert!(report.contains("Static plan ready = true"));
        assert!(report.contains("coverage_audit().is_same_world_ready()"));
        assert!(!report.contains("Runner ready = true"));
        assert_eq!(audit.checkpointable_plugins, [nara_input::INPUT_PLUGIN_ID]);
        app.add_plugins((Example::<0>, Example::<1>, Example::<2>))
            .unwrap();
        app.insert_resource(CustomFixedSolver(2))
            .unwrap()
            .insert_resource(UnhandledSolver)
            .unwrap();
        let mut plan = RollbackPlan::default();
        plan.register_capture::<CustomFixedSolver>()
            .register_digest::<UnhandledSolver>();
        let audit = plan.audit(&app);
        assert_eq!(audit.unknown_plugins, [UNKNOWN]);
        assert_eq!(audit.incompatible_plugins, [(EXTERNAL, "wall clock")]);
        assert_eq!(audit.confirmed_tick_only_plugins, [SAVE]);
        assert_eq!(audit.missing_capture, ["unhandled test solver"]);
        assert_eq!(audit.missing_digest, ["custom fixed solver"]);
        assert!(audit.to_string().contains("wall clock"));
        assert!(audit.has_incompatible());
        assert!(!audit.is_ready());
    }
}

fn stop_replay(app: &mut App) {
    app.world_mut().unwrap().resource_scope(
        |world, mut replay: nara_ecs::Mut<FixedInputReplay>| {
            let mut log = ReplayLog::default();
            log.push_tick(
                1,
                STEP,
                press("jump"),
                ReplayObservation::digest_only([0; 32]),
            )
            .unwrap();
            replay
                .start_playback(log, |_| Ok(ReplayObservation::digest_only([0; 32])))
                .unwrap();
            replay.stop(&mut world.resource_mut::<FixedActionState>());
        },
    );
}

#[test]
fn delayed_clear_acknowledges_only_the_frozen_submission() {
    use reelback_core::BeforeFrame;
    for delay in [0u8, 1, 3] {
        let mut app = app_with_input();
        app.add_plugins(FixedInputReplayPlugin).unwrap();
        stop_replay(&mut app);
        let mut session = session(app);
        let target = BeforeFrame(delay.into());
        let frozen = session.sim.sample_local(delay, &[LOCAL]).unwrap();
        assert!(frozen.replay_buffer_clear);
        assert_eq!(session.sim.sample_local(delay, &[LOCAL]).unwrap(), frozen);
        let active = if delay == 0 {
            frozen.clone()
        } else {
            Default::default()
        };
        session
            .sim
            .step_standalone(BeforeFrame(0), &[active])
            .unwrap();
        assert!(
            session
                .sim
                .commit_local_at(&frozen, REMOTE, target)
                .is_err()
        );
        assert!(
            session
                .sim
                .commit_local_at(&frozen, LOCAL, BeforeFrame(9))
                .is_err()
        );
        session.sim.commit_local_at(&frozen, LOCAL, target).unwrap();
        assert!(
            !session
                .sim
                .sample_local(delay, &[LOCAL])
                .unwrap()
                .replay_buffer_clear
        );
        session
            .sim
            .step_standalone(BeforeFrame(1), &[Default::default()])
            .unwrap();
        stop_replay(session.app_mut());
        let second = session.sim.sample_local(delay, &[LOCAL]).unwrap();
        stop_replay(session.app_mut());
        session
            .sim
            .step_standalone(BeforeFrame(2), &[Default::default()])
            .unwrap();
        session
            .sim
            .commit_local_at(&second, LOCAL, BeforeFrame(2 + u64::from(delay)))
            .unwrap();
        assert!(
            session
                .sim
                .sample_local(delay, &[LOCAL])
                .unwrap()
                .replay_buffer_clear
        );
    }
}
#[test]
fn player_clear_leaves_another_seats_press_buffered() {
    use nara_net::input::QuantizedInputFrame as Frame;
    use reelback_core::BeforeFrame;
    let mut app = app_with_input();
    app.insert_resource(ActionBuffer::default().with_window("jump", STEP * 8))
        .unwrap();
    let mut s = session(app);
    let both = [LOCAL, REMOTE].map(|seat| {
        Frame::from_recorded_actions(
            &RecordedActions::from_parts([], [edge(seat, "jump", ActionPhase::Started)], [])
                .unwrap(),
            false,
            vec![],
        )
        .unwrap()
    });
    s.sim.step_standalone(BeforeFrame(0), &both).unwrap();
    assert_eq!(buffered(&s).len(), 2);
    let mut clear = Frame {
        replay_buffer_clear: true,
        ..Default::default()
    };
    assert!(
        s.sim
            .step_standalone(BeforeFrame(1), &[clear.clone(), Frame::default()])
            .is_err()
    );
    clear.buffer_discards.push(LOCAL.get());
    s.sim
        .step_standalone(BeforeFrame(1), &[clear, Frame::default()])
        .unwrap();
    let snapshot = s.app().world().resource::<ActionBuffer>().snapshot();
    assert_eq!(
        snapshot
            .presses()
            .map(|(seat, _, _)| seat)
            .collect::<Vec<_>>(),
        [REMOTE]
    );
}

#[test]
fn non_arena_reset_replays_exact_empty_seats_at_delayed_boundary() {
    use reelback_core::{BeforeFrame, RollbackBackend};
    for seats in [vec![REMOTE], vec![REMOTE, InputSeatId::new(3)]] {
        let mut app = app_with_input();
        app.add_plugins(FixedInputReplayPlugin).unwrap();
        stop_replay(&mut app);
        let mut sim = session(app);
        let frozen = sim.sim.sample_local(2, &seats).unwrap();
        assert_eq!(
            frozen.buffer_discards,
            seats.iter().map(|seat| seat.get()).collect::<Vec<_>>()
        );
        sim.sim
            .step_standalone(BeforeFrame(0), &[Default::default()])
            .unwrap();
        sim.sim
            .commit_local_at(&frozen, REMOTE, BeforeFrame(2))
            .unwrap();
        sim.sim
            .step_standalone(BeforeFrame(1), &[Default::default()])
            .unwrap();
        let mut anchor = None;
        sim.sim.capture(&mut anchor).unwrap();
        for _ in 0..2 {
            sim.sim
                .step_standalone(BeforeFrame(2), std::slice::from_ref(&frozen))
                .unwrap();
            let reset = sim
                .sim
                .runner()
                .app()
                .world()
                .resource::<FixedActionState>()
                .buffer_reset();
            assert!(!reset.all);
            assert_eq!(reset.seats, seats.as_slice());
            sim.sim.restore(anchor.as_ref().unwrap()).unwrap();
        }
        sim.sim.recycle_slot(&mut anchor);
    }
}

#[test]
fn explicit_frame_shares_reset_with_sample_and_rejects_unfrozen_credentials() {
    use reelback_core::BeforeFrame;
    let mut app = app_with_input();
    app.add_plugins(FixedInputReplayPlugin).unwrap();
    stop_replay(&mut app);
    let mut sim = session(app);
    let delayed = sim.sim.sample_local(2, &[REMOTE]).unwrap();
    let explicit = sim.sim.local_frame(Default::default()).unwrap();
    assert!(explicit.replay_buffer_clear);
    assert_eq!(explicit.buffer_discards, [LOCAL.get()]);
    let mut forged = explicit.clone();
    forged.buffer_discards.clear();
    assert!(sim.sim.commit_local(&forged).is_err());
    assert_eq!(sim.sim.sample_local(2, &[REMOTE]).unwrap(), delayed);
    assert_eq!(sim.sim.local_frame(Default::default()).unwrap(), explicit);
    sim.sim
        .commit_local_at(&explicit, LOCAL, BeforeFrame(0))
        .unwrap();
    assert!(sim.sim.commit_local(&explicit).is_err());
    assert!(
        !sim.sim
            .sample_local(0, &[LOCAL])
            .unwrap()
            .replay_buffer_clear
    );
}

#[test]
fn persistent_message_cursor_receives_each_committed_host_batch_even_after_restore() {
    use nara_ecs::Messages;
    use reelback_core::BeforeFrame;
    let mut app = app_with_input();
    app.add_rollback_message::<Move>().unwrap();
    let mut session = move_session(RollbackWorldRunner::new(app).unwrap());
    let sim = &mut session.sim;
    let mut queue = sim
        .runner_mut()
        .app_mut()
        .world_mut()
        .unwrap()
        .resource_mut::<Messages<Move>>();
    queue.write_batch((0..10).map(Move));
    let mut cursor = queue.get_cursor();
    assert_eq!(cursor.read(&queue).count(), 10);
    queue.clear();
    let checkpoint = sim.runner_mut().capture_checkpoint().unwrap();
    for (frame, value) in [(0, 11), (1, 12), (0, 13)] {
        if value == 13 {
            sim.runner_mut().restore_checkpoint(&checkpoint).unwrap();
        }
        sim.queue_fixed_message(Move(value)).unwrap();
        let input = sim.local_frame(Default::default()).unwrap();
        sim.step_standalone(BeforeFrame(frame), std::slice::from_ref(&input))
            .unwrap();
        sim.commit_local(&input).unwrap();
        let messages = sim.runner().app().world().resource::<Messages<Move>>();
        assert_eq!(
            cursor.read(messages).map(|m| m.0).collect::<Vec<_>>(),
            [value]
        );
    }
}

#[test]
fn local_bundles_commit_independently_and_publish_one_host_prefix() {
    use reelback_core::BeforeFrame;
    for first in [LOCAL, REMOTE] {
        let mut app = app_with_input();
        app.add_rollback_message::<Move>()
            .unwrap()
            .add_plugins(FixedInputReplayPlugin)
            .unwrap();
        stop_replay(&mut app);
        let mut session = move_session(RollbackWorldRunner::new(app).unwrap());
        let sim = &mut session.sim;
        sim.queue_fixed_message(Move(7)).unwrap();
        let a = sim.sample_local(0, &[LOCAL, LOCAL]).unwrap();
        assert_eq!(sim.sample_local(0, &[LOCAL]).unwrap(), a);
        let b = sim.sample_local(0, &[REMOTE]).unwrap();
        assert_eq!(a.buffer_discards, [LOCAL.get()]);
        assert_eq!(b.buffer_discards, [REMOTE.get()]);
        assert_eq!(a.host_messages.len(), 1);
        assert!(b.host_messages.is_empty());
        sim.queue_fixed_message(Move(8)).unwrap();
        let inputs = [a, b];
        sim.step_standalone(BeforeFrame(0), &inputs).unwrap();
        for seat in [first, if first == LOCAL { REMOTE } else { LOCAL }] {
            sim.commit_local_at(&inputs[seat.get() as usize], seat, BeforeFrame(0))
                .unwrap();
        }
        assert!(matches!(
            sim.runner()
                .app()
                .world()
                .resource::<FixedEventLog<Move>>()
                .at(1),
            [Move(7)]
        ));
        let next = sim.sample_local(0, &[LOCAL]).unwrap();
        assert_eq!(next.host_messages.len(), 1);
        sim.step_standalone(BeforeFrame(1), &[next]).unwrap();
        assert!(matches!(
            sim.runner()
                .app()
                .world()
                .resource::<FixedEventLog<Move>>()
                .at(2),
            [Move(8)]
        ));
    }
}

#[test]
fn retained_entity_cannot_become_host_local_during_prediction() {
    use nara_net::rollback::RollbackLocal;
    let mut runner = RollbackWorldRunner::new(app_with_input()).unwrap();
    runner.register_component::<Score>().unwrap();
    let entity = runner
        .app_mut()
        .world_mut()
        .unwrap()
        .spawn(Score { value: 1 })
        .id();
    let snapshot = runner.capture_checkpoint().unwrap();
    runner
        .app_mut()
        .world_mut()
        .unwrap()
        .entity_mut(entity)
        .insert((Score { value: 2 }, RollbackLocal));
    assert!(
        matches!(runner.restore_checkpoint(&snapshot), Err(NetError::ComponentRestoreMismatch{entity:e,component}) if e==entity && component == std::any::type_name::<RollbackLocal>())
    );
    assert!(!runner.is_tainted());
    runner
        .app_mut()
        .world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<RollbackLocal>();
    runner.restore_checkpoint(&snapshot).unwrap();
    assert_eq!(runner.app().world().get::<Score>(entity).unwrap().value, 1);
}

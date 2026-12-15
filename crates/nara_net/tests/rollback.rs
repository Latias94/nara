#![cfg(feature = "rollback")]

use std::time::Duration;

use nara_app::{App, CoreStage, FixedEventLog, FixedTime, FrameIntent, NextState, RealTime, State};
use nara_core::{ByteLimit, DeterministicRng};
use nara_ecs::{Component, Message, MessageWriter, Res, ResMut, Resource};
use nara_input::{
    ActionBinding, ActionBuffer, ActionContext, ActionEdge, ActionId, ActionMap, ActionMapBuilder,
    ActionMapLimits, ActionMaps, ActionPhase, ActionValue, ButtonTransitionPhase, FixedActionState,
    InputEdge, InputEdgeKind, InputPlugin, InputSeatId, KeyCode, RecordedActions,
    predict_next_tick_input,
};
use nara_net::{
    NetError, NetTick,
    rollback::{
        DesyncReport, RollbackConfig, RollbackInput, RollbackInputQueue, RollbackRng,
        RollbackSession, RollbackWorldRunner,
    },
};
use nara_reflect::Schema;

#[path = "rollback/boundaries.rs"]
mod boundaries;
#[path = "rollback/transactions.rs"]
mod transactions;

const LOCAL: InputSeatId = InputSeatId::PRIMARY;
const REMOTE: InputSeatId = InputSeatId::new(1);
const STEP: Duration = Duration::from_millis(16);

fn config() -> RollbackConfig {
    RollbackConfig {
        fixed_dt: STEP,
        max_rollback_ticks: 12,
        input_delay_ticks: 0,
        seat_count: 2,
    }
}

fn held(seat: InputSeatId, name: &str) -> RecordedActions {
    RecordedActions::from_parts(
        [(
            seat,
            ActionId::new(name).unwrap(),
            ActionContext::gameplay(),
            ActionValue::pressed(),
        )],
        [],
        [],
    )
    .unwrap()
}

fn edge(seat: InputSeatId, name: &str, phase: ActionPhase) -> ActionEdge {
    ActionEdge {
        seat,
        action: ActionId::new(name).unwrap(),
        context: ActionContext::gameplay(),
        phase,
        value: if phase == ActionPhase::Released {
            ActionValue::released()
        } else {
            ActionValue::pressed()
        },
        binding: None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Phase {
    Ready,
    Jumping,
    Braking,
}

#[derive(Clone, Copy, Message)]
struct Move(u64);

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Resource)]
struct Gameplay {
    starts: u32,
    ends: u32,
    jumps: u32,
    held_ticks: u32,
    previous_moves: u64,
}

#[derive(Default, Resource)]
struct DisplayWork(u32);

fn session_with_live_input() -> RollbackSession {
    let mut app = App::new();
    app.add_plugins(InputPlugin).unwrap();
    let mut map = ActionMapBuilder::new(ActionMapLimits::default());
    map.declare_context(ActionContext::gameplay(), true)
        .unwrap();
    map.bind(ActionBinding::key(
        ActionId::new("live").unwrap(),
        KeyCode::KeyL,
    ))
    .unwrap();
    map.bind(ActionBinding::mouse_motion_axis(
        ActionId::new("look").unwrap(),
        nara_input::MouseAxis::X,
    ))
    .unwrap();
    let map = ActionMap::new(
        map.compile().unwrap().into_bindings(),
        ByteLimit::new(ActionMap::required_state_bytes()).unwrap(),
    )
    .unwrap();
    app.insert_resource(ActionMaps::new(map))
        .unwrap()
        .insert_resource(ActionBuffer::default().with_window("jump", STEP * 8))
        .unwrap()
        .init_resource::<Gameplay>()
        .unwrap()
        .init_resource::<DisplayWork>()
        .unwrap()
        .insert_fixed_state(Phase::Ready)
        .unwrap()
        .add_rollback_message::<Move>()
        .unwrap()
        .add_systems(FrameIntent, |mut work: ResMut<DisplayWork>| work.0 += 1)
        .unwrap()
        .add_systems(CoreStage::TaskUpdate, |mut work: ResMut<DisplayWork>| {
            work.0 += 1
        })
        .unwrap()
        .add_systems(
            CoreStage::FixedUpdate,
            |time: Res<FixedTime>,
             actions: Res<FixedActionState>,
             mut buffer: ResMut<ActionBuffer>,
             mut gameplay: ResMut<Gameplay>,
             mut next: ResMut<NextState<Phase>>,
             previous: Res<FixedEventLog<Move>>,
             mut messages: MessageWriter<Move>| {
                let seat = actions.for_seat(REMOTE);
                for edge in seat.edges() {
                    gameplay.starts += u32::from(edge.phase == ActionPhase::Started);
                    gameplay.ends += u32::from(edge.phase == ActionPhase::Released);
                }
                gameplay.previous_moves += previous
                    .at(time.tick() - 1)
                    .iter()
                    .map(|event| event.0)
                    .sum::<u64>();
                if seat.pressed("move") {
                    gameplay.held_ticks += 1;
                    messages.write(Move(time.tick()));
                }
                if seat.just_pressed("jump") {
                    next.set(Phase::Jumping);
                }
                if seat.just_released("move") {
                    next.set(Phase::Braking);
                }
                if time.tick() >= 4 && buffer.consume_for_seat(REMOTE, "jump") {
                    gameplay.jumps += 1;
                }
            },
        )
        .unwrap();
    let world = app.world_mut().unwrap();
    world
        .write_message(InputEdge::primary(InputEdgeKind::Key {
            key: KeyCode::KeyL,
            phase: ButtonTransitionPhase::Pressed,
        }))
        .unwrap();
    world
        .write_message(InputEdge::primary(InputEdgeKind::MouseMotion {
            pointer: nara_input::InputPointerId::PRIMARY,
            delta: nara_core::Vec2::new(0.5, 0.0),
        }))
        .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    runner
        .register_fixed_state("phase.v1", |phase: &Phase, digest| {
            digest.push_u8(*phase as u8);
            Ok(())
        })
        .unwrap()
        .register_resource::<Gameplay>("gameplay.v1", |game, digest| {
            for value in [game.starts, game.ends, game.jumps, game.held_ticks] {
                digest.push_u32(value);
            }
            digest.push_u64(game.previous_moves);
            Ok(())
        })
        .unwrap();
    RollbackSession::new(config(), runner).unwrap()
}

#[test]
fn rollback_rewinds_buffered_jump_fixed_states_and_messages_without_consuming_live_input() {
    let mut session = session_with_live_input();
    let display_work = session.app().world().resource::<DisplayWork>().0;
    let host_time = *session.app().world().resource::<RealTime>();
    let movement = held(REMOTE, "move");
    let first = RecordedActions::from_parts(
        movement
            .held()
            .iter()
            .chain(held(REMOTE, "jump").held())
            .cloned(),
        [
            edge(REMOTE, "move", ActionPhase::Started),
            edge(REMOTE, "jump", ActionPhase::Started),
            edge(REMOTE, "jump", ActionPhase::Released),
        ],
        [],
    )
    .unwrap()
    .with_continuous(movement.held().iter().cloned())
    .unwrap();
    let next = predict_next_tick_input(&first);
    assert_eq!(next, movement);
    assert!(next.edges().is_empty());
    session.submit_input(REMOTE, NetTick(1), first).unwrap();
    for tick in 1..=4 {
        assert_eq!(
            session
                .submit_local_input(LOCAL, RecordedActions::default())
                .unwrap(),
            NetTick(tick)
        );
        session.advance().unwrap();
        if tick == 1 {
            assert_eq!(
                session.app().world().resource::<NextState<Phase>>().get(),
                Some(&Phase::Jumping)
            );
            assert_eq!(
                session
                    .app()
                    .world()
                    .resource::<ActionBuffer>()
                    .snapshot()
                    .presses()
                    .count(),
                1
            );
        }
        if tick == 2 {
            let fixed = session.app().world().resource::<FixedActionState>();
            assert!(fixed.edges().is_empty());
            assert!(fixed.for_seat(REMOTE).pressed("move"));
            assert!(!fixed.for_seat(REMOTE).pressed("jump"));
        }
    }
    let speculative = *session.app().world().resource::<Gameplay>();
    assert_eq!(
        speculative,
        Gameplay {
            starts: 2,
            ends: 1,
            jumps: 1,
            held_ticks: 4,
            previous_moves: 6
        }
    );
    assert_eq!(
        *session.app().world().resource::<State<Phase>>().get(),
        Phase::Jumping
    );
    let released =
        RecordedActions::from_parts([], [edge(REMOTE, "move", ActionPhase::Released)], []).unwrap();
    assert_eq!(
        session
            .submit_inputs([
                (REMOTE, NetTick(4), RecordedActions::default()),
                (REMOTE, NetTick(2), released),
                (REMOTE, NetTick(3), RecordedActions::default()),
            ])
            .unwrap(),
        Some(NetTick(2))
    );
    let world = session.app().world();
    assert_eq!(
        *world.resource::<Gameplay>(),
        Gameplay {
            starts: 2,
            ends: 2,
            jumps: 1,
            held_ticks: 1,
            previous_moves: 1
        }
    );
    assert_eq!(*world.resource::<State<Phase>>().get(), Phase::Braking);
    assert_eq!(world.resource::<NextState<Phase>>().get(), None);
    assert_eq!(
        world
            .resource::<ActionBuffer>()
            .snapshot()
            .presses()
            .count(),
        0
    );
    assert_eq!(world.resource::<DisplayWork>().0, display_work);
    assert_eq!(world.resource::<RealTime>().frame, host_time.frame);
    assert_eq!(world.resource::<RealTime>().elapsed(), host_time.elapsed());
    let digest = session.digest_record(NetTick(2)).unwrap();
    assert!(digest.predicted.is_some() && digest.confirmed.is_some());
    assert_ne!(digest.predicted, digest.confirmed);

    let (tick, local) = session.capture_local_inputs(&[LOCAL]).unwrap();
    assert_eq!(tick, NetTick(5));
    assert!(
        local[&LOCAL]
            .edges()
            .iter()
            .any(|edge| edge.action.as_str() == "live" && edge.phase == ActionPhase::Started)
    );
    let predicted = predict_next_tick_input(&local[&LOCAL]);
    assert!(
        local[&LOCAL]
            .held()
            .iter()
            .any(|entry| entry.1.as_str() == "look")
    );
    assert_eq!(predicted, held(LOCAL, "live"));
    let encoded = postcard::to_stdvec(&local[&LOCAL]).unwrap();
    let decoded: RecordedActions = postcard::from_bytes(&encoded).unwrap();
    assert_eq!(decoded, local[&LOCAL]);
    session.advance().unwrap();
    let (_, next) = session.capture_local_inputs(&[LOCAL]).unwrap();
    assert!(next[&LOCAL].edges().is_empty());
    assert_eq!(next[&LOCAL], held(LOCAL, "live"));
}

#[derive(Component, Clone, Debug, PartialEq, Eq, Schema)]
#[schema(id = "test.Score", version = 1)]
struct Score {
    value: u32,
}

fn score_runner() -> (RollbackWorldRunner, nara_ecs::Entity) {
    let mut app = App::new();
    app.add_plugins(InputPlugin).unwrap();
    let entity = app.world_mut().unwrap().spawn(Score { value: 1 }).id();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    runner.register_component::<Score>().unwrap();
    (runner, entity)
}

#[test]
fn disabled_nonspatial_entities_have_distinct_digests_and_restore() {
    use nara_ecs::Disabled;

    let (mut runner, entity) = score_runner();
    let enabled = runner.canonical_digest().unwrap();
    runner
        .app_mut()
        .world_mut()
        .unwrap()
        .entity_mut(entity)
        .insert(Disabled);
    let disabled = runner.canonical_digest().unwrap();
    assert_ne!(disabled, enabled);
    let checkpoint = runner.capture_checkpoint().unwrap();
    runner
        .app_mut()
        .world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<Disabled>();
    assert_eq!(runner.canonical_digest().unwrap(), enabled);
    runner.restore_checkpoint(&checkpoint).unwrap();
    assert_eq!(runner.canonical_digest().unwrap(), disabled);
}

#[test]
fn desync_reports_the_first_confirmed_divergence_when_digests_arrive_out_of_order() {
    let (local, _) = score_runner();
    let (remote, entity) = score_runner();
    let mut local = RollbackSession::new(config(), local).unwrap();
    let mut remote = RollbackSession::new(config(), remote).unwrap();
    let mut truth = Vec::new();
    for tick in 1..=3 {
        if tick == 2 {
            remote
                .app_mut()
                .world_mut()
                .unwrap()
                .get_mut::<Score>(entity)
                .unwrap()
                .value += 1;
        }
        local
            .submit_local_input(LOCAL, RecordedActions::default())
            .unwrap();
        local.advance().unwrap();
        remote
            .submit_inputs(
                [LOCAL, REMOTE].map(|seat| (seat, NetTick(tick), RecordedActions::default())),
            )
            .unwrap();
        remote.advance().unwrap();
        truth.push(
            remote
                .digest_record(NetTick(tick))
                .unwrap()
                .confirmed
                .unwrap(),
        );
    }
    local
        .receive_authoritative_digest(NetTick(3), truth[2])
        .unwrap();
    local
        .receive_authoritative_digest(NetTick(2), truth[1])
        .unwrap();
    local
        .receive_authoritative_digest(NetTick(1), truth[0])
        .unwrap();
    assert!(local.desync().is_none());
    local
        .submit_input(REMOTE, NetTick(3), RecordedActions::default())
        .unwrap();
    local
        .submit_input(REMOTE, NetTick(1), RecordedActions::default())
        .unwrap();
    assert_eq!(local.confirmed_through(), NetTick(1));
    let expected = DesyncReport {
        tick: NetTick(2),
        local_digest: local.digest_record(NetTick(2)).unwrap().predicted.unwrap(),
        remote_digest: truth[1],
    };
    assert_ne!(expected.local_digest, expected.remote_digest);
    assert!(
        matches!(local.submit_input(REMOTE, NetTick(2), RecordedActions::default()), Err(NetError::DesyncDetected(report)) if report == expected)
    );
    assert_eq!(local.desync(), Some(expected));
    assert_eq!(
        local.digest_record(NetTick(2)).unwrap().confirmed,
        Some(expected.local_digest)
    );
}

#[test]
fn native_checkpoint_restores_schema_components_and_every_rng_word() {
    let (mut runner, entity) = score_runner();
    let rng = DeterministicRng::from_state([9, 8, 7, 6]);
    runner.app_mut().insert_resource(RollbackRng(rng)).unwrap();
    let checkpoint = runner.capture_checkpoint().unwrap();
    let digest = runner.canonical_digest().unwrap();
    runner
        .app_mut()
        .insert_resource(RollbackRng(DeterministicRng::from_state([9, 8, 7, 5])))
        .unwrap();
    assert_ne!(runner.canonical_digest().unwrap(), digest);
    runner
        .app_mut()
        .world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<Score>();
    runner.step(STEP, RecordedActions::default()).unwrap();
    runner.restore_checkpoint(&checkpoint).unwrap();
    assert_eq!(
        runner.app().world().get::<Score>(entity),
        Some(&Score { value: 1 })
    );
    assert_eq!(
        runner.app().world().resource::<RollbackRng>().0.state(),
        [9, 8, 7, 6]
    );
    assert_eq!(runner.canonical_digest().unwrap(), digest);

    runner.app_mut().world_mut().unwrap().despawn(entity);
    runner.step(STEP, RecordedActions::default()).unwrap();
    let before = runner.canonical_digest().unwrap();
    assert!(
        matches!(runner.restore_checkpoint(&checkpoint), Err(NetError::MissingCheckpointEntity(value)) if value == entity)
    );
    assert_eq!(runner.canonical_digest().unwrap(), before);
}

#[test]
fn delayed_inputs_start_neutral_and_queue_memory_advances_with_the_window() {
    let config = RollbackConfig {
        max_rollback_ticks: 2,
        input_delay_ticks: 2,
        ..config()
    };
    let (runner, _) = score_runner();
    let mut session = RollbackSession::new(config, runner).unwrap();
    assert_eq!(
        session
            .submit_local_input(LOCAL, held(LOCAL, "move"))
            .unwrap(),
        NetTick(3)
    );
    for tick in 1..=2 {
        session.advance().unwrap();
        assert_eq!(session.confirmed_through(), NetTick(tick));
        assert!(
            session
                .app()
                .world()
                .resource::<FixedActionState>()
                .snapshot()
                .held()
                .is_empty()
        );
    }
    session.advance().unwrap();
    assert!(
        session
            .app()
            .world()
            .resource::<FixedActionState>()
            .pressed("move")
    );
    session.advance().unwrap();
    assert!(matches!(
        session.advance(),
        Err(NetError::RollbackWindowExceeded {
            tick: NetTick(3),
            oldest: NetTick(4)
        })
    ));
    assert_eq!(session.current_tick(), NetTick(4));
    assert!(matches!(
        session.submit_input(REMOTE, NetTick(2), RecordedActions::default()),
        Err(NetError::RollbackWindowExceeded { .. })
    ));
    session
        .submit_input(REMOTE, NetTick(3), RecordedActions::default())
        .unwrap();
    session.advance().unwrap();
    assert!(session.digest_record(NetTick(3)).is_none());

    let mut queue = RollbackInputQueue::new(config, NetTick(20)).unwrap();
    queue
        .confirm(REMOTE, NetTick(23), held(REMOTE, "move"))
        .unwrap();
    assert!(matches!(
        queue.confirm(REMOTE, NetTick(30), RecordedActions::default()),
        Err(NetError::FutureInput { .. })
    ));
    for tick in 21..=25 {
        queue.resolve_tick(NetTick(tick)).unwrap();
    }
    assert!(queue.input(REMOTE, NetTick(23)).is_none());
    assert!(
        matches!(queue.input(REMOTE, NetTick(25)), Some(RollbackInput::Predicted(input)) if input == &held(REMOTE, "move"))
    );
}
#[path = "rollback/wire.rs"]
mod wire;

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
    NetError,
    rollback::{RollbackRng, RollbackWorldRunner},
};
use nara_reflect::Schema;

mod boundaries;
mod transactions;

const LOCAL: InputSeatId = InputSeatId::PRIMARY;
const REMOTE: InputSeatId = InputSeatId::new(1);
const STEP: Duration = Duration::from_millis(16);

fn config() -> (Duration, reelback_core::RollbackConfig) {
    crate::scenario::setup(STEP, 2, 12, 0)
}

#[test]
fn raw_reelback_session_observation_batches_reuse_the_protocol_digest() {
    use nara_net::{
        input::{NaraInputPredictor, QuantizedInputFrame},
        rollback::ForensicsConfig,
    };
    use reelback_core::{
        BeforeFrame, CompletedTick, NoopTelemetrySink, ReconcileOutcome, SimulationPass,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Resource, Default)]
    struct DigestCalls(AtomicUsize);

    let mut app = App::new();
    app.add_plugins(InputPlugin)
        .unwrap()
        .init_resource::<DigestCalls>()
        .unwrap();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    runner
        .register_digest("encode-count", |world, _| {
            world
                .resource::<DigestCalls>()
                .0
                .fetch_add(1, Ordering::Relaxed);
            Ok(())
        })
        .unwrap();
    let mut scenario = crate::scenario::Scenario::start(config(), runner).unwrap();
    scenario.sim.enable_forensics(ForensicsConfig::default());
    scenario.sim.set_step_observer(|_, tick| tick.nara_tick);
    for _ in 0..3 {
        scenario
            .core
            .submit_local_input(QuantizedInputFrame::default())
            .unwrap();
        scenario
            .sim
            .advance_session(
                &mut scenario.core,
                &NaraInputPredictor,
                &mut NoopTelemetrySink,
            )
            .unwrap();
    }
    let encodes = |scenario: &crate::scenario::Scenario| {
        scenario
            .app()
            .world()
            .resource::<DigestCalls>()
            .0
            .load(Ordering::Relaxed)
    };
    assert_eq!(encodes(&scenario), 3);
    assert!(scenario.sim.drain_step_observations::<u32>().is_err());
    assert_eq!(
        scenario
            .sim
            .drain_step_observations::<u64>()
            .unwrap()
            .into_iter()
            .map(|step| step.value)
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );

    let remote =
        QuantizedInputFrame::from_recorded_actions(&held(REMOTE, "move"), false, vec![]).unwrap();
    for frame in 0..3 {
        scenario
            .core
            .receive_remote_input(1, BeforeFrame(frame), remote.clone())
            .unwrap();
    }
    let outcome = scenario
        .sim
        .reconcile_session(
            &mut scenario.core,
            &NaraInputPredictor,
            &mut NoopTelemetrySink,
        )
        .unwrap();
    assert!(matches!(
        outcome,
        ReconcileOutcome::Replayed {
            restore_frame: BeforeFrame(0),
            replayed_steps: 3,
            ..
        }
    ));
    assert_eq!(encodes(&scenario), 6);
    let steps = scenario.sim.drain_step_observations::<u64>().unwrap();
    assert_eq!(steps.len(), 3);
    for (index, step) in steps.iter().enumerate() {
        assert_eq!(step.tick.completed_tick, CompletedTick(index as u64));
        assert_eq!(step.tick.pass, SimulationPass::Replay);
        assert_eq!(step.tick.restore_generation, 1);
        assert_eq!(step.value, index as u64 + 1);
    }
    let recorder = scenario.sim.forensics().unwrap();
    assert_eq!(recorder.records().len(), 3);
    for record in recorder.records() {
        assert_eq!(
            record.digest.as_ref().unwrap().root,
            scenario
                .core
                .settled_log()
                .get(record.tick.completed_tick)
                .unwrap()
                .state_digest
        );
    }
}

fn sample(
    session: &mut crate::scenario::Scenario,
    seats: &[InputSeatId],
) -> Result<
    (
        u64,
        std::collections::BTreeMap<InputSeatId, RecordedActions>,
    ),
    NetError,
> {
    use nara_net::input::NetworkInput;
    let frame = session
        .sim
        .sample_local(session.core.input_delay(), seats)?;
    let a = frame.to_recorded_actions()?;
    let tick = session.fixed_tick() + 1;
    for &seat in seats {
        session.confirm(seat, tick, a.for_seat(seat))?;
    }
    Ok((tick, seats.iter().map(|&s| (s, a.for_seat(s))).collect()))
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

#[derive(Clone, Copy, Message, serde::Serialize, serde::Deserialize)]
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

fn session_with_live_input() -> crate::scenario::Scenario {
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
    move_session(runner)
}

fn move_session(runner: RollbackWorldRunner) -> crate::scenario::Scenario {
    crate::scenario::Scenario::start_with(config(), runner, |sim| {
        sim.register_message::<Move>(1, "move")
    })
    .unwrap()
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
    session.confirm(REMOTE, 1, first).unwrap();
    let mut speculative_digest = None;
    for tick in 1..=4 {
        assert_eq!(
            session.send_local(RecordedActions::default()).unwrap(),
            tick
        );
        let digest = session.step().unwrap();
        if tick == 2 {
            speculative_digest = Some(digest)
        }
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
            .confirm_batch([
                (REMOTE, 4, RecordedActions::default()),
                (REMOTE, 2, released),
                (REMOTE, 3, RecordedActions::default()),
            ])
            .unwrap(),
        Some(2)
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
    assert_ne!(speculative_digest.unwrap(), session.settled(2).unwrap());
    let (tick, local) = sample(&mut session, &[LOCAL]).unwrap();
    assert_eq!(tick, 5);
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
    session.step().unwrap();
    let (_, next) = sample(&mut session, &[LOCAL]).unwrap();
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
    let mut local = crate::scenario::Scenario::start(config(), local).unwrap();
    let mut remote = crate::scenario::Scenario::start(config(), remote).unwrap();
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
        local.send_local(RecordedActions::default()).unwrap();
        local.step().unwrap();
        remote
            .confirm_batch([LOCAL, REMOTE].map(|seat| (seat, tick, RecordedActions::default())))
            .unwrap();
        remote.step().unwrap();
        truth.push(remote.settled(tick).unwrap());
    }
    use reelback_core::{DigestVerifyOutcome, SessionStatus};
    for tick in [3, 2, 1] {
        assert_eq!(
            local.verify(tick, truth[tick as usize - 1]),
            DigestVerifyOutcome::MissingLocalEntry
        );
    }
    for tick in [3, 1] {
        local
            .confirm(REMOTE, tick, RecordedActions::default())
            .unwrap();
    }
    assert_eq!(local.committed(), 1);
    assert_eq!(local.verify(1, truth[0]), DigestVerifyOutcome::Match);
    local
        .confirm(REMOTE, 2, RecordedActions::default())
        .unwrap();
    let DigestVerifyOutcome::Diverged(report) = local.verify(2, truth[1]) else {
        panic!("missing divergence")
    };
    assert_eq!(report.detected_tick.get(), 1);
    assert_eq!(report.local_digest, local.settled(2).unwrap());
    assert_eq!(report.remote_digest, truth[1]);
    assert_ne!(report.local_digest, report.remote_digest);
    assert_eq!(local.core.status(), SessionStatus::Halted);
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
    let config = crate::scenario::setup(STEP, 2, 2, 2);
    let (runner, _) = score_runner();
    let mut session = crate::scenario::Scenario::start(config, runner).unwrap();
    assert_eq!(session.send_local(held(LOCAL, "move")).unwrap(), 3);
    // Each peer seeds only its own neutral delay prefix.
    for tick in 1..=2 {
        session
            .confirm(REMOTE, tick, RecordedActions::default())
            .unwrap();
        session.step().unwrap();
        assert_eq!(session.committed(), tick);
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
    session.step().unwrap();
    assert!(
        session
            .app()
            .world()
            .resource::<FixedActionState>()
            .pressed("move")
    );
    session.step().unwrap();
    use nara_net::input::NaraInputPredictor;
    use reelback_core::{AdvanceOutcome, BeforeFrame, NoopTelemetrySink, RemoteInputError};
    assert_eq!(
        session
            .core
            .execute_advance(
                &mut session.sim,
                &NaraInputPredictor,
                &mut NoopTelemetrySink
            )
            .unwrap(),
        AdvanceOutcome::WaitingForInputs
    );
    assert_eq!(session.fixed_tick(), 4);
    assert_eq!(
        session
            .core
            .receive_remote_input(1, BeforeFrame(1), Default::default()),
        Err(RemoteInputError::Committed)
    );
    assert_eq!(
        session
            .core
            .receive_remote_input(1, BeforeFrame(30), Default::default()),
        Err(RemoteInputError::OutOfWindow)
    );
    session
        .confirm(REMOTE, 3, RecordedActions::default())
        .unwrap();
    session.step().unwrap();
    // Reelback retains at least 16 settled prefixes, even with a two-frame prediction window.
    for tick in 4..=20 {
        session
            .confirm_batch([
                (LOCAL, tick, RecordedActions::default()),
                (REMOTE, tick, held(REMOTE, "move")),
            ])
            .unwrap();
        session.step().unwrap();
    }
    assert!(session.settled(3).is_none());
    assert!(
        session
            .app()
            .world()
            .resource::<FixedActionState>()
            .for_seat(REMOTE)
            .pressed("move")
    );
    let bridge = session.core.increase_input_delay(4, &Default::default());
    assert_eq!(bridge.len(), 2);
    assert_eq!(session.core.input_delay(), 4);
}

#[test]
fn static_transform_parent_rollback_propagates_to_untracked_child_and_ticks() {
    use nara_core::Vec3;
    use nara_ecs::{ChildOf, DetectChanges};
    use nara_net::rollback::RollbackTracked;
    use nara_scene_data::spatial::{
        GlobalRenderOrder2d, GlobalTransform, InheritedVisibility, RenderOrder2d, SpatialPlugin,
        StaticTransform, Transform, Visibility,
    };

    let mut app = App::new();
    app.add_plugins((InputPlugin, SpatialPlugin)).unwrap();
    let (hidden_grandparent, parent, child) = {
        let world = app.world_mut().unwrap();
        let hidden_grandparent = world
            .spawn((
                StaticTransform,
                Transform::from_xyz(100.0, 0.0, 0.0),
                Visibility::Hidden,
                RenderOrder2d {
                    layer: 3,
                    sub_order: 50.0,
                    ..Default::default()
                },
            ))
            .id();
        // Parent A is rollback-tracked and carries StaticTransform.
        let parent = world
            .spawn((
                RollbackTracked,
                StaticTransform,
                Transform::from_xyz(1.0, 2.0, 3.0),
                Visibility::Inherited,
                RenderOrder2d {
                    layer: 2,
                    sub_order: 5.0,
                    ..Default::default()
                },
            ))
            .id();
        // Child B is intentionally UNTRACKED (not in rollback snapshot scope!).
        let child = world
            .spawn((
                ChildOf(parent),
                Transform::from_xyz(0.0, 4.0, 0.0),
                Visibility::Inherited,
                RenderOrder2d {
                    layer: 1,
                    sub_order: 2.0,
                    ..Default::default()
                },
            ))
            .id();
        (hidden_grandparent, parent, child)
    };

    let mut runner = RollbackWorldRunner::new(app).unwrap();
    runner.step(STEP, RecordedActions::default()).unwrap();
    {
        let world = runner.app().world();
        assert_eq!(
            world.get::<GlobalTransform>(child).unwrap().translation(),
            Vec3::new(1.0, 6.0, 3.0)
        );
        assert!(world.get::<InheritedVisibility>(child).unwrap().get());
        assert_eq!(
            world.get::<GlobalRenderOrder2d>(child).unwrap().sub_order,
            7.0
        );
    }

    let checkpoint = runner.capture_checkpoint().unwrap();

    // Mutate tracked StaticTransform parent A: move, change RenderOrder2d, and reparent under hidden grandparent.
    {
        let world = runner.app_mut().world_mut().unwrap();
        world.get_mut::<Transform>(parent).unwrap().translation = Vec3::new(11.0, 2.0, 3.0);
        world.get_mut::<RenderOrder2d>(parent).unwrap().sub_order = 20.0;
        world.entity_mut(parent).insert(ChildOf(hidden_grandparent));
    }
    runner.step(STEP, RecordedActions::default()).unwrap();

    // Confirm untracked child B followed all three derived channels.
    let (tick_global_before, tick_vis_before, tick_order_before) = {
        let world = runner.app().world();
        assert_eq!(
            world.get::<GlobalTransform>(child).unwrap().translation(),
            Vec3::new(111.0, 6.0, 3.0)
        );
        assert!(!world.get::<InheritedVisibility>(child).unwrap().get());
        assert_eq!(
            world.get::<GlobalRenderOrder2d>(child).unwrap().sub_order,
            72.0
        );
        (
            world
                .entity(child)
                .get_ref::<GlobalTransform>()
                .unwrap()
                .last_changed(),
            world
                .entity(child)
                .get_ref::<InheritedVisibility>()
                .unwrap()
                .last_changed(),
            world
                .entity(child)
                .get_ref::<GlobalRenderOrder2d>()
                .unwrap()
                .last_changed(),
        )
    };

    // Restore checkpoint: untracked child B must NOT have been restored by snapshot directly.
    runner.restore_checkpoint(&checkpoint).unwrap();
    {
        let world = runner.app().world();
        assert_eq!(
            world.get::<GlobalTransform>(child).unwrap().translation(),
            Vec3::new(111.0, 6.0, 3.0)
        );
        assert!(!world.get::<InheritedVisibility>(child).unwrap().get());
        assert_eq!(
            world.get::<GlobalRenderOrder2d>(child).unwrap().sub_order,
            72.0
        );
    }

    // First spatial propagation pass after rollback restore must restore B through StaticTransform parent A!
    runner.step(STEP, RecordedActions::default()).unwrap();
    {
        let world = runner.app().world();
        let now = world.read_change_tick();
        assert_eq!(
            world.get::<GlobalTransform>(child).unwrap().translation(),
            Vec3::new(1.0, 6.0, 3.0)
        );
        assert!(world.get::<InheritedVisibility>(child).unwrap().get());
        assert_eq!(
            world.get::<GlobalRenderOrder2d>(child).unwrap().sub_order,
            7.0
        );
        assert!(
            world
                .entity(child)
                .get_ref::<GlobalTransform>()
                .unwrap()
                .last_changed()
                .is_newer_than(tick_global_before, now)
        );
        assert!(
            world
                .entity(child)
                .get_ref::<InheritedVisibility>()
                .unwrap()
                .last_changed()
                .is_newer_than(tick_vis_before, now)
        );
        assert!(
            world
                .entity(child)
                .get_ref::<GlobalRenderOrder2d>()
                .unwrap()
                .last_changed()
                .is_newer_than(tick_order_before, now)
        );
    }
}

#[test]
fn static_transform_insert_remove_and_reparent_survive_rollback() {
    use nara_core::Vec3;
    use nara_ecs::ChildOf;
    use nara_net::rollback::RollbackTracked;
    use nara_scene_data::spatial::{GlobalTransform, SpatialPlugin, StaticTransform, Transform};

    let mut app = App::new();
    app.add_plugins((InputPlugin, SpatialPlugin)).unwrap();
    let (anchor, parent_a, parent_b, child) = {
        let world = app.world_mut().unwrap();
        let anchor = world
            .spawn((
                RollbackTracked,
                StaticTransform,
                Transform::from_xyz(50.0, 0.0, 0.0),
            ))
            .id();
        let parent_a = world
            .spawn((
                RollbackTracked,
                StaticTransform,
                Transform::from_xyz(2.0, 0.0, 0.0),
            ))
            .id();
        let parent_b = world
            .spawn((RollbackTracked, Transform::from_xyz(10.0, 0.0, 0.0)))
            .id();
        let child = world
            .spawn((ChildOf(parent_a), Transform::from_xyz(0.0, 3.0, 0.0)))
            .id();
        (anchor, parent_a, parent_b, child)
    };

    let mut runner = RollbackWorldRunner::new(app).unwrap();
    runner.step(STEP, RecordedActions::default()).unwrap();
    let checkpoint = runner.capture_checkpoint().unwrap();
    let checkpoint_digest = runner.canonical_digest().unwrap();

    // Remove StaticTransform from parent_a, add StaticTransform to parent_b, reparent parent_a under anchor, and move both.
    {
        let world = runner.app_mut().world_mut().unwrap();
        world.entity_mut(parent_a).remove::<StaticTransform>();
        world.entity_mut(parent_a).insert(ChildOf(anchor));
        world.get_mut::<Transform>(parent_a).unwrap().translation = Vec3::new(7.0, 0.0, 0.0);
        world.entity_mut(parent_b).insert(StaticTransform);
        world.get_mut::<Transform>(parent_b).unwrap().translation = Vec3::new(25.0, 0.0, 0.0);
    }
    runner.step(STEP, RecordedActions::default()).unwrap();
    {
        let world = runner.app().world();
        assert!(world.get::<StaticTransform>(parent_a).is_none());
        assert!(world.get::<StaticTransform>(parent_b).is_some());
        assert_eq!(
            world.get::<GlobalTransform>(child).unwrap().translation(),
            Vec3::new(57.0, 3.0, 0.0)
        );
        assert_eq!(
            world
                .get::<GlobalTransform>(parent_b)
                .unwrap()
                .translation(),
            Vec3::new(25.0, 0.0, 0.0)
        );
    }
    assert_ne!(runner.canonical_digest().unwrap(), checkpoint_digest);

    // Restore checkpoint and verify StaticTransform marker presence is restored automatically
    // (without manually re-inserting it) before stepping spatial propagation.
    runner.restore_checkpoint(&checkpoint).unwrap();
    {
        let world = runner.app().world();
        assert!(
            world.get::<StaticTransform>(anchor).is_some(),
            "anchor must retain StaticTransform after rollback restore"
        );
        assert!(
            world.get::<StaticTransform>(parent_a).is_some(),
            "parent_a must have StaticTransform restored by rollback checkpoint"
        );
        assert!(
            world.get::<StaticTransform>(parent_b).is_none(),
            "parent_b must have StaticTransform removed by rollback checkpoint"
        );
        assert!(world.get::<ChildOf>(parent_a).is_none());
    }
    assert_eq!(runner.canonical_digest().unwrap(), checkpoint_digest);

    runner.step(STEP, RecordedActions::default()).unwrap();
    {
        let world = runner.app().world();
        assert!(world.get::<StaticTransform>(parent_a).is_some());
        assert!(world.get::<StaticTransform>(parent_b).is_none());
        assert_eq!(
            world.get::<GlobalTransform>(child).unwrap().translation(),
            Vec3::new(2.0, 3.0, 0.0)
        );
        assert_eq!(
            world
                .get::<GlobalTransform>(parent_b)
                .unwrap()
                .translation(),
            Vec3::new(10.0, 0.0, 0.0)
        );
    }

    // Move restored StaticTransform parent_a (without manually re-inserting the marker) and
    // dynamic parent_b, and confirm both propagate cleanly.
    {
        let world = runner.app_mut().world_mut().unwrap();
        world.get_mut::<Transform>(parent_a).unwrap().translation = Vec3::new(4.0, 0.0, 0.0);
        world.get_mut::<Transform>(parent_b).unwrap().translation = Vec3::new(12.0, 0.0, 0.0);
    }
    runner.step(STEP, RecordedActions::default()).unwrap();
    {
        let world = runner.app().world();
        assert!(world.get::<StaticTransform>(parent_a).is_some());
        assert!(world.get::<StaticTransform>(parent_b).is_none());
        assert_eq!(
            world.get::<GlobalTransform>(child).unwrap().translation(),
            Vec3::new(4.0, 3.0, 0.0)
        );
        assert_eq!(
            world
                .get::<GlobalTransform>(parent_b)
                .unwrap()
                .translation(),
            Vec3::new(12.0, 0.0, 0.0)
        );
    }
}

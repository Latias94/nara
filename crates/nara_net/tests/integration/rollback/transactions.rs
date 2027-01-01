use nara_app::SpatialDiscontinuity;
use nara_ecs::{
    Messages,
    bevy_ecs::{lifecycle::HookContext, world::DeferredWorld},
};
use nara_input::{
    ActionState, MAX_SEAT_ACTION_MAPS, RecordedActionProgress, RecordedActionsError,
    RecordedHeldAction, replay::ReplayLog,
};
use nara_net::rollback::RollbackTracked;

use super::*;

fn app_with_input() -> App {
    let mut app = App::new();
    app.add_plugins(InputPlugin).unwrap();
    app
}

#[derive(Component, Clone, Default, Debug, PartialEq, Schema)]
#[schema(id = "test.RequiredLeaf", version = 1)]
struct RequiredLeaf {
    value: u32,
}

#[derive(Component, Clone, Default, Debug, PartialEq, Schema)]
#[require(RequiredLeaf)]
#[schema(id = "test.RequiredMiddle", version = 1)]
struct RequiredMiddle {
    value: u32,
}

#[derive(Component, Clone, Debug, PartialEq, Schema)]
#[require(RequiredMiddle)]
#[schema(id = "test.RequiringRoot", version = 1)]
struct RequiringRoot {
    value: u32,
}

#[test]
fn checkpoint_restores_required_component_chains_in_both_registration_orders() {
    for root_first in [false, true] {
        let mut app = app_with_input();
        let world = app.world_mut().unwrap();
        let absent = world
            .spawn(RequiringRoot { value: 1 })
            .remove::<(RequiredMiddle, RequiredLeaf)>()
            .id();
        let present = world
            .spawn((
                RequiringRoot { value: 2 },
                RequiredMiddle { value: 3 },
                RequiredLeaf { value: 4 },
            ))
            .id();
        let extra = world.spawn_empty().id();
        let mut runner = RollbackWorldRunner::new(app).unwrap();
        if root_first {
            runner.register_component::<RequiringRoot>().unwrap();
            runner.register_component::<RequiredMiddle>().unwrap();
            runner.register_component::<RequiredLeaf>().unwrap();
        } else {
            runner.register_component::<RequiredLeaf>().unwrap();
            runner.register_component::<RequiredMiddle>().unwrap();
            runner.register_component::<RequiringRoot>().unwrap();
        }
        let checkpoint = runner.capture_checkpoint().unwrap();
        let digest = runner.canonical_digest().unwrap();
        let world = runner.app_mut().world_mut().unwrap();
        world.entity_mut(absent).remove::<RequiringRoot>();
        world
            .entity_mut(present)
            .remove::<(RequiringRoot, RequiredMiddle, RequiredLeaf)>();
        world.entity_mut(extra).insert(RequiringRoot { value: 5 });

        runner.restore_checkpoint(&checkpoint).unwrap();
        let world = runner.app().world();
        assert_eq!(
            world.get::<RequiringRoot>(absent),
            Some(&RequiringRoot { value: 1 })
        );
        assert!(world.get::<RequiredMiddle>(absent).is_none());
        assert!(world.get::<RequiredLeaf>(absent).is_none());
        assert_eq!(
            world.get::<RequiringRoot>(present),
            Some(&RequiringRoot { value: 2 })
        );
        assert_eq!(
            world.get::<RequiredMiddle>(present),
            Some(&RequiredMiddle { value: 3 })
        );
        assert_eq!(
            world.get::<RequiredLeaf>(present),
            Some(&RequiredLeaf { value: 4 })
        );
        assert!(world.get::<RequiringRoot>(extra).is_none());
        assert!(world.get::<RequiredMiddle>(extra).is_none());
        assert!(world.get::<RequiredLeaf>(extra).is_none());
        assert_eq!(runner.canonical_digest().unwrap(), digest);
    }
}

#[derive(Component, Clone, PartialEq, Schema)]
#[component(on_remove = reinsert_leaf)]
#[schema(id = "test.ReinsertsLeaf", version = 1)]
struct ReinsertsLeaf {
    value: u32,
}

fn reinsert_leaf(mut world: DeferredWorld, context: HookContext) {
    world
        .commands()
        .entity(context.entity)
        .insert(RequiredLeaf { value: 9 });
}

#[test]
fn checkpoint_verifies_managed_components_after_all_removals() {
    let mut app = app_with_input();
    let entity = app.world_mut().unwrap().spawn(RollbackTracked).id();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    runner.register_component::<RequiredLeaf>().unwrap();
    runner.register_component::<ReinsertsLeaf>().unwrap();
    let checkpoint = runner.capture_checkpoint().unwrap();
    runner
        .app_mut()
        .world_mut()
        .unwrap()
        .entity_mut(entity)
        .insert((RequiredLeaf { value: 2 }, ReinsertsLeaf { value: 4 }));
    assert!(matches!(
        runner.restore_checkpoint(&checkpoint),
        Err(NetError::ComponentRestoreMismatch { entity: actual, component })
            if actual == entity && component.ends_with("::RequiredLeaf")
    ));
}

#[test]
fn runner_requires_the_input_plugin_even_with_its_resources_installed() {
    let mut app = App::new();
    app.init_resource::<ActionMaps>()
        .unwrap()
        .init_resource::<ActionState>()
        .unwrap()
        .init_resource::<FixedActionState>()
        .unwrap()
        .init_resource::<ActionBuffer>()
        .unwrap();
    assert!(matches!(
        RollbackWorldRunner::new(app),
        Err(NetError::InvalidConfig("rollback requires InputPlugin"))
    ));
}

#[test]
fn checkpoint_restores_spatial_discontinuities_without_physics() {
    let mut app = app_with_input();
    let mut baseline = SpatialDiscontinuity::default();
    baseline.bump();
    let world = app.world_mut().unwrap();
    let absent = world.spawn(RollbackTracked).id();
    let present = world.spawn((RollbackTracked, baseline)).id();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    let checkpoint = runner.capture_checkpoint().unwrap();
    let world = runner.app_mut().world_mut().unwrap();
    world.entity_mut(absent).insert(baseline);
    world
        .get_mut::<SpatialDiscontinuity>(present)
        .unwrap()
        .bump();
    runner.restore_checkpoint(&checkpoint).unwrap();
    let world = runner.app().world();
    assert!(world.get::<SpatialDiscontinuity>(absent).is_none());
    assert_eq!(world.get::<SpatialDiscontinuity>(present), Some(&baseline));
}

#[test]
fn recovery_diagnostic_identifies_the_unsupported_ragdoll_plugin() {
    let error = NetError::UnsupportedRollbackResource("RagdollBodies3d").to_string();
    assert!(error.contains("Disable Ragdoll3dPlugin"));
    assert!(error.contains("deterministic rigid bodies"));
}

#[derive(Clone, Copy, Debug)]
enum InputField {
    Held,
    Continuous,
    Progress,
    Edges,
}

const VALUE_LIMIT: usize = ReplayLog::MAX_HELD_ACTIONS_PER_TICK;

fn held_rows(seat: InputSeatId, count: usize) -> impl Iterator<Item = RecordedHeldAction> {
    (0..count).map(move |index| {
        (
            seat,
            ActionId::new(format!("a{index}")).unwrap(),
            ActionContext::gameplay(),
            ActionValue::pressed(),
        )
    })
}

fn capacity_input(seat: InputSeatId, field: InputField, count: usize) -> RecordedActions {
    match field {
        InputField::Held => RecordedActions::from_parts(held_rows(seat, count), [], []),
        InputField::Continuous => {
            RecordedActions::default().with_continuous(held_rows(seat, count))
        }
        InputField::Progress => RecordedActions::from_parts(
            [],
            [],
            held_rows(seat, count).map(|(seat, action, context, _)| (seat, action, context, 0.5)),
        ),
        InputField::Edges => RecordedActions::from_parts(
            [],
            std::iter::repeat_n(edge(seat, "edge", ActionPhase::Started), count),
            [],
        ),
    }
    .unwrap()
}

#[test]
fn capacity_is_checked_before_materializing_any_player_actions() {
    use nara_net::{
        NetError,
        input::QuantizedInputFrame,
        reelback_core::{BeforeFrame, InputQueue},
    };
    let frame = BeforeFrame(1);
    let queues = [(); 2].map(|_| InputQueue::new(12, BeforeFrame::ZERO));
    let mut batch = [(0, VALUE_LIMIT), (1, 1)].map(|(player, count)| {
        let actions = capacity_input(
            nara_input::InputSeatId::new(player as u32),
            InputField::Held,
            count,
        );
        (
            player,
            frame,
            QuantizedInputFrame::from_recorded_actions(&actions, false, vec![]).unwrap(),
        )
    });
    // Materializing even the first player would fail on this invalid identifier.
    batch[0].2.held[0].action.clear();
    assert!(matches!(
        QuantizedInputFrame::preflight_input_batch(&queues, &batch, frame),
        Err(NetError::Input(RecordedActionsError::InvalidSnapshot))
    ));
}

#[test]
fn confirming_a_batch_rejects_overflow_in_each_merged_input_field() {
    use nara_input::{FixedActionState, InputSeatId, RecordedActions};
    use nara_net::{
        NetError,
        input::{NaraInputPredictor, QuantizedInputFrame},
        reelback_core::{BeforeFrame, InputQueue, InsertInputOutcome, RollbackBackend},
        rollback::{NaraSimulation, RollbackWorldRunner},
    };

    let frame = BeforeFrame(1);
    for field in [
        InputField::Held,
        InputField::Continuous,
        InputField::Progress,
        InputField::Edges,
    ] {
        let runner = RollbackWorldRunner::new(app_with_input()).unwrap();
        let mut sim = NaraSimulation::<QuantizedInputFrame>::new(runner).unwrap();
        let mut queues = [(); 2].map(|_| InputQueue::new(12, BeforeFrame::ZERO));
        let limit = match field {
            InputField::Edges => ReplayLog::MAX_EDGES_PER_TICK,
            _ => VALUE_LIMIT,
        };
        let oversized = [(0, limit), (1, 1)].map(|(player, count)| {
            let actions = capacity_input(InputSeatId::new(player as u32), field, count);
            let input =
                QuantizedInputFrame::from_recorded_actions(&actions, false, vec![]).unwrap();
            (player, frame, input)
        });
        assert!(
            matches!(
                QuantizedInputFrame::preflight_input_batch(&queues, &oversized, frame),
                Err(NetError::Input(RecordedActionsError::InvalidSnapshot))
            ),
            "{field:?}"
        );
        assert!(queues.iter().all(|q| q.get_confirmed(frame).is_none()));
        assert_eq!(sim.tick().unwrap(), BeforeFrame::ZERO);
        let empty = QuantizedInputFrame::default();
        let retry = [0, 1].map(|player| (player, frame, empty.clone()));
        QuantizedInputFrame::preflight_input_batch(&queues, &retry, frame).unwrap();
        for (player, at, input) in retry {
            assert_eq!(
                queues[player].insert_confirmed(at, input),
                InsertInputOutcome::Inserted {
                    mispredicted: false
                }
            );
        }
        for at in [BeforeFrame::ZERO, frame] {
            let inputs = [0usize, 1].map(|i| {
                queues[i]
                    .resolve_for_sim(i, at, &NaraInputPredictor, &empty)
                    .unwrap()
            });
            sim.step_standalone(at, &inputs).unwrap();
        }
        assert_eq!(
            sim.runner()
                .app()
                .world()
                .resource::<FixedActionState>()
                .snapshot(),
            RecordedActions::default()
        );
    }
}

#[test]
fn late_confirmation_checks_predictions_at_sparse_future_ticks_before_replaying() {
    use nara_input::{FixedActionState, InputSeatId, RecordedActions};
    use nara_net::{
        NetError,
        input::{NaraInputPredictor, QuantizedInputFrame},
        reelback_core::{BeforeFrame, InputQueue, InsertInputOutcome, RollbackBackend},
        rollback::{NaraSimulation, RollbackWorldRunner},
    };

    let early = BeforeFrame::ZERO;
    let later = BeforeFrame(4);
    let mut queues = [(); 2].map(|_| InputQueue::new(12, early));
    let mut sim = NaraSimulation::<QuantizedInputFrame>::new(
        RollbackWorldRunner::new(app_with_input()).unwrap(),
    )
    .unwrap();
    let quantize = |actions: &RecordedActions| {
        QuantizedInputFrame::from_recorded_actions(actions, false, vec![]).unwrap()
    };
    let remote = capacity_input(InputSeatId::new(1), InputField::Held, 1);
    assert_eq!(
        queues[1].insert_confirmed(later, quantize(&remote)),
        InsertInputOutcome::Inserted {
            mispredicted: false
        }
    );
    let empty = QuantizedInputFrame::default();
    let advance = |sim: &mut NaraSimulation<QuantizedInputFrame>,
                   queues: &mut [InputQueue<QuantizedInputFrame>; 2],
                   frame| {
        let inputs = [0usize, 1].map(|i| {
            queues[i]
                .resolve_for_sim(i, frame, &NaraInputPredictor, &empty)
                .unwrap()
        });
        sim.step_standalone(frame, &inputs).unwrap();
    };
    let mut slot = None;
    sim.capture(&mut slot).unwrap();
    advance(&mut sim, &mut queues, early);
    let before = sim.state_digest().unwrap();
    let full = capacity_input(InputSeatId::PRIMARY, InputField::Continuous, VALUE_LIMIT);
    let batch = [
        (0, early, quantize(&full)),
        (0, BeforeFrame(1), empty.clone()),
    ];
    assert!(matches!(
        QuantizedInputFrame::preflight_input_batch(&queues, &batch[..1], later),
        Err(NetError::Input(RecordedActionsError::InvalidSnapshot))
    ));
    assert_eq!(sim.tick().unwrap(), BeforeFrame(1));
    assert_eq!(sim.state_digest().unwrap(), before);
    assert_eq!(sim.restore_generation(), 0);
    assert!(queues[0].get_confirmed(early).is_none());
    assert_eq!(
        sim.runner()
            .app()
            .world()
            .resource::<FixedActionState>()
            .snapshot(),
        RecordedActions::default()
    );

    // A second confirmation ends the carried continuous input before the sparse remote frame.
    QuantizedInputFrame::preflight_input_batch(&queues, &batch, later).unwrap();
    for (player, at, input) in batch {
        assert_eq!(
            queues[player].insert_confirmed(at, input),
            InsertInputOutcome::Inserted {
                mispredicted: at == early
            }
        );
    }
    sim.restore(slot.as_ref().unwrap()).unwrap();
    sim.recycle_slot(&mut slot);
    for raw in early.get()..=later.get() {
        advance(&mut sim, &mut queues, BeforeFrame(raw));
    }
    assert_eq!(
        sim.runner()
            .app()
            .world()
            .resource::<FixedActionState>()
            .snapshot(),
        remote
    );
}

#[test]
fn direct_input_queue_confirmation_leaves_previously_confirmed_seats_intact_on_overflow() {
    use nara_input::InputSeatId;
    use nara_net::{
        NetError,
        input::{NaraInputPredictor, QuantizedInputFrame},
        reelback_core::{BeforeFrame, InputQueue, InsertInputOutcome},
    };

    let mut queues = [(); 2].map(|_| InputQueue::new(12, BeforeFrame::ZERO));
    let frame = BeforeFrame(1);
    let remote = capacity_input(InputSeatId::new(1), InputField::Held, 1);
    let confirmed = QuantizedInputFrame::from_recorded_actions(&remote, false, vec![]).unwrap();
    assert_eq!(
        queues[1].insert_confirmed(frame, confirmed.clone()),
        InsertInputOutcome::Inserted {
            mispredicted: false
        }
    );
    let full = capacity_input(InputSeatId::PRIMARY, InputField::Held, VALUE_LIMIT);
    let proposed = QuantizedInputFrame::from_recorded_actions(&full, false, vec![]).unwrap();
    assert!(matches!(
        QuantizedInputFrame::preflight_input_batch(&queues, &[(0, frame, proposed)], frame),
        Err(NetError::Input(RecordedActionsError::InvalidSnapshot))
    ));
    assert!(queues[0].get_confirmed(frame).is_none());
    assert_eq!(queues[1].get_confirmed(frame), Some(&confirmed));
    let empty = QuantizedInputFrame::default();
    for at in [BeforeFrame::ZERO, frame] {
        let inputs = [0usize, 1].map(|i| {
            queues[i]
                .resolve_for_sim(i, at, &NaraInputPredictor, &empty)
                .unwrap()
        });
        let merged = QuantizedInputFrame::merge_to_recorded_actions(&inputs).unwrap();
        if at == frame {
            assert_eq!(merged, remote);
        } else {
            assert!(merged.held().is_empty());
        }
    }
}

#[test]
fn confirmations_can_merge_one_buffer_discard_per_seat_at_capacity() {
    use nara_input::{InputSeatId, RecordedActions};
    use nara_net::{
        input::{NaraInputPredictor, QuantizedInputFrame},
        reelback_core::{BeforeFrame, InputCodec, InputQueue, InsertInputOutcome},
    };

    let frame = BeforeFrame::ZERO;
    let seats: Vec<_> = (0..MAX_SEAT_ACTION_MAPS as u32)
        .map(InputSeatId::new)
        .collect();
    let mut queues: Vec<_> = seats.iter().map(|_| InputQueue::new(12, frame)).collect();
    let mut batch = Vec::new();
    for (player, &seat) in seats.iter().enumerate().rev() {
        let actions = RecordedActions::from_parts([], [], Vec::<RecordedActionProgress>::new())
            .unwrap()
            .with_buffer_discards([seat])
            .unwrap();
        let input = QuantizedInputFrame::from_recorded_actions(&actions, false, vec![]).unwrap();
        let mut bytes = Vec::new();
        QuantizedInputFrame::encode_input(&input, &mut bytes).unwrap();
        batch.push((
            player,
            frame,
            QuantizedInputFrame::decode_input(&bytes).unwrap(),
        ));
    }
    QuantizedInputFrame::preflight_input_batch(&queues, &batch, frame).unwrap();
    for (player, at, input) in batch {
        assert_eq!(
            queues[player].insert_confirmed(at, input),
            InsertInputOutcome::Inserted {
                mispredicted: false
            }
        );
    }
    let empty = QuantizedInputFrame::default();
    let inputs: Vec<_> = queues
        .iter_mut()
        .enumerate()
        .map(|(i, queue)| {
            queue
                .resolve_for_sim(i, frame, &NaraInputPredictor, &empty)
                .unwrap()
        })
        .collect();
    assert_eq!(
        QuantizedInputFrame::merge_to_recorded_actions(&inputs)
            .unwrap()
            .buffer_discards(),
        seats.as_slice()
    );
}

#[test]
fn queued_host_messages_survive_replay_at_past_and_current_boundaries() {
    #[derive(Clone, Default, PartialEq, Resource)]
    struct ConsumedMoves(u64);

    let mut app = app_with_input();
    app.add_rollback_message::<Move>().unwrap();
    app.init_resource::<ConsumedMoves>().unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        |time: Res<FixedTime>,
         input: Res<FixedActionState>,
         log: Res<FixedEventLog<Move>>,
         mut consumed: ResMut<ConsumedMoves>,
         mut writer: MessageWriter<Move>| {
            consumed.0 += log
                .at(time.tick() - 1)
                .iter()
                .map(|event| event.0)
                .sum::<u64>();
            if time.tick() == 1 && input.for_seat(REMOTE).pressed("correction") {
                writer.write(Move(10));
            }
        },
    )
    .unwrap();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    runner
        .register_resource::<ConsumedMoves>("consumed-moves.v1", |consumed, digest| {
            digest.push_u64(consumed.0);
            Ok(())
        })
        .unwrap();
    let mut session = crate::scenario::Scenario::start(config(), runner).unwrap();
    session.sim.register_message::<Move>(1, "move").unwrap();
    let events = |session: &crate::scenario::Scenario, tick| {
        session
            .app()
            .world()
            .resource::<FixedEventLog<Move>>()
            .at(tick)
            .iter()
            .map(|event| event.0)
            .collect::<Vec<_>>()
    };
    let consumed =
        |session: &crate::scenario::Scenario| session.app().world().resource::<ConsumedMoves>().0;
    session.step().unwrap();
    session.sim.queue_fixed_message(Move(4)).unwrap();
    session.sim.queue_fixed_message(Move(6)).unwrap();
    assert_eq!(session.send_local(Default::default()).unwrap(), 2);
    session.step().unwrap();
    assert_eq!(events(&session, 2), [4, 6]);
    assert_eq!(consumed(&session), 0);
    session.sim.queue_fixed_message(Move(8)).unwrap();

    assert_eq!(
        session
            .confirm(REMOTE, 1, held(REMOTE, "correction"))
            .unwrap(),
        Some(1)
    );
    assert_eq!(events(&session, 2), [4, 6]);
    assert_eq!(consumed(&session), 10);
    assert_eq!(
        session
            .confirm(REMOTE, 2, held(REMOTE, "another-correction"))
            .unwrap(),
        Some(2)
    );
    assert_eq!(events(&session, 2), [4, 6]);
    assert_eq!(consumed(&session), 10);
    assert_eq!(session.send_local(Default::default()).unwrap(), 3);
    session.step().unwrap();
    assert_eq!(events(&session, 3), [8]);
    assert_eq!(consumed(&session), 20);
    session.step().unwrap();
    assert!(events(&session, 4).is_empty());
    assert_eq!(consumed(&session), 28);
}

#[test]
fn host_fixed_message_requires_a_rollback_message_log() {
    let mut app = app_with_input();
    app.add_fixed_message::<Move>().unwrap();
    let mut session =
        crate::scenario::Scenario::start(config(), RollbackWorldRunner::new(app).unwrap()).unwrap();
    assert!(
        matches!(session.sim.queue_fixed_message(Move(7)), Err(NetError::UnregisteredHostFixedMessage { message }) if message.ends_with("::Move"))
    );
    session.step().unwrap();
    assert!(
        session
            .app()
            .world()
            .resource::<Messages<Move>>()
            .is_empty()
    );
}

#[test]
fn fixed_lifetime_replays_through_expiry_without_despawn_or_host_clock_drift() {
    use nara_scene_data::{DespawnAfter, SpatialPlugin};
    let mut app = app_with_input();
    app.add_plugin(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let fixed = world
        .spawn(DespawnAfter::new(STEP * 2).with_fixed_time(true))
        .id();
    let host = world
        .spawn(DespawnAfter::new(STEP * 2).with_real_time(true))
        .id();
    let mut runner = RollbackWorldRunner::new(app).unwrap();
    let saved = runner.capture_checkpoint().unwrap();
    let initial = runner.canonical_digest().unwrap();
    let timer = |runner: &mut RollbackWorldRunner, entity| {
        runner
            .app_mut()
            .world_mut()
            .unwrap()
            .get_mut::<DespawnAfter>(entity)
            .unwrap()
            .timer_mut()
            .tick(STEP);
    };
    timer(&mut runner, host);
    assert_eq!(runner.canonical_digest().unwrap(), initial);
    timer(&mut runner, fixed);
    assert_ne!(runner.canonical_digest().unwrap(), initial);
    let mut expected = Vec::new();
    for pass in 0..2 {
        runner.restore_checkpoint(&saved).unwrap();
        assert_eq!(runner.canonical_digest().unwrap(), initial);
        for (index, remaining) in [STEP, Duration::ZERO, Duration::ZERO]
            .into_iter()
            .enumerate()
        {
            runner.step(STEP, RecordedActions::default()).unwrap();
            let world = runner.app().world();
            let lifetime = world.get::<DespawnAfter>(fixed).unwrap();
            assert_eq!(lifetime.remaining(), remaining);
            assert_eq!(lifetime.timer().just_finished(), index == 1);
            assert_eq!(world.get::<DespawnAfter>(host).unwrap().remaining(), STEP);
            let digest = runner.canonical_digest().unwrap();
            if pass == 0 {
                expected.push(digest);
            } else {
                assert_eq!(digest, expected[index]);
            }
        }
    }
}

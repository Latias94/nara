use std::time::Duration;

use nara_app::{App, FixedTime};
use nara_core::{Quat, Vec2, Vec3};
use nara_ecs::Messages;

use super::{Tween2d, Tween3d, TweenEvent, TweenPlugin, TweenRepeat, TweenSequence, Tweens};
use crate::{Easing, PropertyAnimationError, SimClock};
use nara_scene::spatial::Transform;

fn test_app() -> App {
    let mut app = App::new();
    app.insert_resource(FixedTime::new(Duration::from_millis(100)).unwrap())
        .unwrap();
    app.add_plugin(TweenPlugin).unwrap();
    app
}

#[test]
fn tween_3d_interpolates_translation_rotation_scale_and_overshoots_on_back_out() {
    let mut app = test_app();
    let target_rot = Quat::from_rotation_y(std::f32::consts::FRAC_PI_2);
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::IDENTITY,
            Tween3d::new(Duration::from_millis(400), Easing::BackOut)
                .with_translation(Vec3::ZERO, Vec3::new(0.0, 10.0, 0.0))
                .with_rotation(Quat::IDENTITY, target_rot)
                .with_scale(Vec3::ONE, Vec3::splat(2.0)),
        ))
        .id();

    app.update_with_delta(Duration::from_millis(200)).unwrap();
    let mid = *app.world().get::<Transform>(entity).unwrap();
    assert!(
        mid.translation.y > 10.0,
        "BackOut should overshoot above 10.0 at t=0.5, got {}",
        mid.translation.y
    );

    app.update_with_delta(Duration::from_millis(200)).unwrap();
    let end = *app.world().get::<Transform>(entity).unwrap();
    assert!((end.translation - Vec3::new(0.0, 10.0, 0.0)).length() < 1e-4);
    assert!(end.rotation.dot(target_rot).abs() > 0.9999);
    assert!((end.scale - Vec3::splat(2.0)).length() < 1e-4);
    assert!(app.world().get::<Tween3d>(entity).unwrap().is_finished());
    assert_eq!(
        app.world()
            .resource::<nara_ecs::Messages<TweenEvent>>()
            .len(),
        1
    );
}

#[test]
fn concurrent_tweens_run_independently_and_named_replacement_preserves_siblings() {
    let mut app = test_app();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::IDENTITY,
            Tweens::new()
                .with_named_2d(
                    "move",
                    Tween2d::new(Duration::from_millis(200), Easing::Linear)
                        .with_translation(Vec2::ZERO, Vec2::new(20.0, 0.0)),
                )
                .with_named_2d(
                    "scale",
                    Tween2d::new(Duration::from_millis(400), Easing::Linear)
                        .with_scale(Vec2::ONE, Vec2::splat(3.0)),
                ),
        ))
        .id();

    app.update_with_delta(Duration::from_millis(100)).unwrap();
    let mid = *app.world().get::<Transform>(entity).unwrap();
    assert!((mid.translation.x - 10.0).abs() < 1e-3);
    assert!((mid.scale.x - 1.5).abs() < 1e-3);

    // Replacing "move" keeps "scale" advancing without reset.
    app.world_mut()
        .unwrap()
        .get_mut::<Tweens>(entity)
        .unwrap()
        .set_named_2d(
            "move",
            Tween2d::new(Duration::from_millis(200), Easing::Linear)
                .with_translation(Vec2::new(10.0, 0.0), Vec2::new(10.0, 10.0)),
        );

    app.update_with_delta(Duration::from_millis(100)).unwrap();
    let after = *app.world().get::<Transform>(entity).unwrap();
    assert!((after.xy() - Vec2::new(10.0, 5.0)).length() < 1e-3);
    assert!((after.scale.x - 2.0).abs() < 1e-3);
}

#[test]
fn concurrent_slots_publish_individual_terminal_outcomes_once() {
    let mut app = test_app();
    let step = Duration::from_millis(100);
    let clock = SimClock::Fixed;
    let mut tweens = Tweens::new();
    tweens.add_2d(Tween2d::new(step * 2, Easing::Linear).with_translation(Vec2::ZERO, Vec2::X));
    tweens.add_2d(Tween2d::new(step * 2, Easing::Linear).with_scale(Vec2::ONE, Vec2::splat(2.0)));
    tweens.set_named_2d("flash", Tween2d::new(step * 3, Easing::Linear));
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((Transform::IDENTITY, tweens))
        .id();
    app.step_fixed(step).unwrap();
    let mut tweens = app.world_mut().unwrap().get_mut::<Tweens>(entity).unwrap();
    let [moved, scaled, removed] = tweens.ids().collect::<Vec<_>>()[..] else {
        panic!("all scheduled slots have an ID");
    };
    assert!(tweens.remove_named("flash"));
    assert!(!tweens.cancel(removed));
    tweens.add_2d(Tween2d::new(step, Easing::Linear).with_speed(f32::NAN));
    let mut cursor = app
        .world()
        .resource::<Messages<TweenEvent>>()
        .get_cursor_current();
    app.step_fixed(step).unwrap();
    let failed = app
        .world()
        .get::<Tweens>(entity)
        .unwrap()
        .ids()
        .last()
        .unwrap();
    let messages = app.world().resource::<Messages<TweenEvent>>();
    assert_eq!(
        cursor.read(messages).cloned().collect::<Vec<_>>(),
        [
            TweenEvent::Cancelled {
                id: removed,
                entity,
                clock
            },
            TweenEvent::Completed {
                id: moved,
                entity,
                clock
            },
            TweenEvent::Completed {
                id: scaled,
                entity,
                clock
            },
            TweenEvent::Failed {
                id: failed,
                entity,
                clock,
                error: PropertyAnimationError::InvalidSpeed
            },
        ]
    );
    let pose = app.world().get::<Transform>(entity).unwrap();
    assert_eq!(pose.translation, Vec3::X);
    assert_eq!(pose.scale, Vec3::new(2.0, 2.0, 1.0));
    app.world_mut().unwrap().despawn(entity);
    app.step_fixed(step).unwrap();
    assert_eq!(cursor.read(app.world().resource()).count(), 0);
}

#[test]
fn cancellations_wait_for_the_clock_that_owns_the_run() {
    use nara_app::FixedMessage;

    let mut app = test_app();
    let step = Duration::from_millis(100);
    let entity = app
        .world_mut()
        .unwrap()
        .spawn(
            Tweens::new()
                .with_named_2d("fixed", Tween2d::new(step * 10, Easing::Linear))
                .with_named_2d(
                    "real",
                    Tween2d::new(step * 10, Easing::Linear).with_clock(SimClock::Real),
                ),
        )
        .id();
    app.update_with_delta(step).unwrap();
    let mut cursor = app
        .world()
        .resource::<Messages<TweenEvent>>()
        .get_cursor_current();
    let mut tweens = app.world_mut().unwrap().get_mut::<Tweens>(entity).unwrap();
    let [fixed, real] = tweens.ids().collect::<Vec<_>>()[..] else {
        panic!("both clocks ran")
    };
    tweens.clear();

    app.step_fixed(step).unwrap();
    let cancellation = TweenEvent::Cancelled {
        entity,
        id: fixed,
        clock: SimClock::Fixed,
    };
    assert_eq!(
        cursor.read(app.world().resource()).collect::<Vec<_>>(),
        [&cancellation]
    );
    let fixed_messages = app.world().resource::<Messages<FixedMessage<TweenEvent>>>();
    assert_eq!(
        fixed_messages
            .get_cursor()
            .read(fixed_messages)
            .cloned()
            .collect::<Vec<_>>(),
        [FixedMessage(cancellation)]
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        cursor
            .read(app.world().resource())
            .cloned()
            .collect::<Vec<_>>(),
        [TweenEvent::Cancelled {
            entity,
            id: real,
            clock: SimClock::Real
        }]
    );
    assert_eq!(
        app.world()
            .resource::<Messages<FixedMessage<TweenEvent>>>()
            .len(),
        1
    );
}

#[test]
fn fixed_cancellation_in_a_real_slot_survives_restoring_removed_tweens() {
    use nara_app::{FixedEventLog, FixedMessage};

    let mut app = test_app();
    let step = Duration::from_millis(100);
    let allocated = app
        .world_mut()
        .unwrap()
        .spawn(Tween2d::new(step * 10, Easing::Linear))
        .id();
    app.step_fixed_simulation(step).unwrap();
    let mut tween = app.world().get::<Tween2d>(allocated).unwrap().clone();
    let id = tween.id().unwrap();
    tween.cancel();
    let tweens = Tweens::new()
        .with_2d(tween.with_clock(SimClock::Real))
        .with_2d(Tween2d::new(step * 10, Easing::Linear));
    let owner = app.world_mut().unwrap().spawn(tweens).id();
    let snapshot = app.capture_fixed_timeline().unwrap();
    let events = |app: &App| {
        let world = app.world();
        world
            .resource::<FixedEventLog<FixedMessage<TweenEvent>>>()
            .at(world.resource::<FixedTime>().tick())
            .to_vec()
    };

    app.step_fixed_simulation(step).unwrap();
    let direct = events(&app);
    assert_eq!(
        direct,
        [FixedMessage(TweenEvent::Cancelled {
            id,
            entity: owner,
            clock: SimClock::Fixed
        })]
    );

    // Removing this allocated run during rollback must not publish its cancellation.
    let abandoned = app
        .world_mut()
        .unwrap()
        .spawn(Tween2d::new(step * 10, Easing::Linear))
        .id();
    app.step_fixed_simulation(step).unwrap();
    assert!(
        app.world()
            .get::<Tween2d>(abandoned)
            .unwrap()
            .id()
            .is_some()
    );
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .remove::<Tweens>();
    app.restore_fixed_timeline(&snapshot).unwrap();
    assert!(app.world().get::<Tween2d>(abandoned).is_none());
    assert_eq!(app.world().get::<Tweens>(owner).unwrap().len(), 1);
    app.step_fixed_simulation(step).unwrap();
    assert_eq!(events(&app), direct);
}

#[test]
fn tween_sequence_chains_steps_and_ping_pong_repeats() {
    let mut app = test_app();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::IDENTITY,
            TweenSequence::new()
                .with_clock(SimClock::Fixed)
                .then_3d(
                    Tween3d::new(Duration::from_millis(100), Easing::Linear)
                        .with_translation(Vec3::ZERO, Vec3::X * 5.0),
                )
                .then_3d(
                    Tween3d::new(Duration::from_millis(100), Easing::Linear)
                        .with_translation(Vec3::X * 5.0, Vec3::Y * 3.0),
                ),
        ))
        .id();

    app.update_with_delta(Duration::from_millis(100)).unwrap();
    assert_eq!(
        app.world().get::<Transform>(entity).unwrap().translation,
        Vec3::X * 5.0
    );
    assert_eq!(
        app.world()
            .get::<TweenSequence>(entity)
            .unwrap()
            .current_step(),
        1
    );
    assert!(
        !app.world()
            .get::<TweenSequence>(entity)
            .unwrap()
            .is_finished()
    );

    app.update_with_delta(Duration::from_millis(100)).unwrap();
    assert_eq!(
        app.world().get::<Transform>(entity).unwrap().translation,
        Vec3::Y * 3.0
    );
    assert!(
        app.world()
            .get::<TweenSequence>(entity)
            .unwrap()
            .is_finished()
    );

    // PingPong twice: forward -> back to start -> finished
    let pp = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::IDENTITY,
            Tween2d::new(Duration::from_millis(100), Easing::Linear)
                .with_repeat(TweenRepeat::ping_pong_times(2))
                .with_translation(Vec2::ZERO, Vec2::new(10.0, 0.0)),
        ))
        .id();
    app.update_with_delta(Duration::from_millis(100)).unwrap();
    assert!(!app.world().get::<Tween2d>(pp).unwrap().is_finished());
    app.update_with_delta(Duration::from_millis(100)).unwrap();
    assert!(app.world().get::<Tween2d>(pp).unwrap().is_finished());
    assert!(
        app.world()
            .get::<Transform>(pp)
            .unwrap()
            .translation
            .length()
            < 1e-4
    );

    // Sequence PingPong reverses steps back to A and zero-count finishes immediately.
    let seq_pp = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::IDENTITY,
            TweenSequence::new()
                .with_clock(SimClock::Fixed)
                .with_repeat(TweenRepeat::ping_pong_times(2))
                .then_3d(
                    Tween3d::new(Duration::from_millis(100), Easing::Linear)
                        .with_translation(Vec3::ZERO, Vec3::X * 4.0),
                )
                .then_3d(
                    Tween3d::new(Duration::from_millis(100), Easing::Linear)
                        .with_translation(Vec3::X * 4.0, Vec3::X * 10.0),
                ),
        ))
        .id();
    app.update_with_delta(Duration::from_millis(200)).unwrap();
    assert!(
        (app.world().get::<Transform>(seq_pp).unwrap().translation - Vec3::X * 10.0).length()
            < 1e-3
    );
    app.update_with_delta(Duration::from_millis(200)).unwrap();
    assert!(
        app.world()
            .get::<TweenSequence>(seq_pp)
            .unwrap()
            .is_finished()
    );
    assert!(
        app.world()
            .get::<Transform>(seq_pp)
            .unwrap()
            .translation
            .length()
            < 1e-3
    );

    // Extreme finite speed saturates without panicking.
    let fast = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform::IDENTITY,
            Tween2d::new(Duration::from_millis(100), Easing::Linear)
                .with_speed(f32::MAX)
                .with_translation(Vec2::ZERO, Vec2::X),
        ))
        .id();
    app.update_with_delta(Duration::from_millis(100)).unwrap();
    assert!(app.world().get::<Tween2d>(fast).unwrap().is_finished());
}

#[test]
fn fixed_cancel_then_clock_switch_replays_all_runs() {
    use nara_app::{FixedEventLog, FixedMessage};
    let mut app = test_app();
    let dt = Duration::from_millis(100);
    let owner = app
        .world_mut()
        .unwrap()
        .spawn((
            Tween2d::new(dt * 10, Easing::Linear),
            Tween3d::new(dt * 10, Easing::Linear),
            TweenSequence::new()
                .with_clock(SimClock::Fixed)
                .then_2d(Tween2d::new(dt * 10, Easing::Linear)),
        ))
        .id();
    app.step_fixed_simulation(dt).unwrap();
    macro_rules! cancel {
        ($ty:ty) => {{
            let mut run = app.world_mut().unwrap().get_mut::<$ty>(owner).unwrap();
            run.cancel();
            run.clock = SimClock::Real;
        }};
    }
    cancel!(Tween2d);
    cancel!(Tween3d);
    cancel!(TweenSequence);
    let saved = app.capture_fixed_timeline().unwrap();
    let play = |app: &mut App| {
        app.step_fixed_simulation(dt).unwrap();
        app.world()
            .resource::<FixedEventLog<FixedMessage<TweenEvent>>>()
            .at(2)
            .to_vec()
    };
    let events = play(&mut app);
    assert_eq!(events.len(), 3);
    app.restore_fixed_timeline(&saved).unwrap();
    assert_eq!(play(&mut app), events);
}

#[test]
fn exact_boundary_finishes_zero_steps_and_restored_names_are_unique() {
    use nara_app::FixedCheckpoint;
    let mut app = test_app();
    let dt = Duration::from_millis(100);
    let tween = |d| Tween3d::new(d, Easing::Linear).with_translation(Vec3::ZERO, Vec3::Y);
    let seq = TweenSequence::new()
        .with_clock(SimClock::Fixed)
        .then_3d(tween(dt))
        .then_3d(tween(Duration::ZERO).with_translation(Vec3::Y, Vec3::Z));
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((Transform::IDENTITY, seq))
        .id();
    app.step_fixed_simulation(dt).unwrap();
    assert!(
        app.world()
            .get::<TweenSequence>(entity)
            .unwrap()
            .is_finished()
    );
    assert_eq!(
        app.world().get::<Transform>(entity).unwrap().translation,
        Vec3::Z
    );
    let fixed = Tweens::new().with_named_3d("move", tween(dt));
    let mut live = Tweens::new().with_named_3d("move", tween(dt).with_clock(SimClock::Real));
    live.restore(&fixed);
    assert_eq!(live.len(), 1);
    assert!(live.same_fixed_state(&fixed));
}

#[test]
fn clock_switch_cancel_restore_keeps_single_and_sequence_on_allocated_clock() {
    let mut app = test_app();
    let step = Duration::from_millis(100);
    let tween = Tween2d::new(step * 2, Easing::Linear).with_clock(SimClock::Real);
    let seq = TweenSequence::new()
        .with_clock(SimClock::Real)
        .then_2d(tween.clone());
    let single = app.world_mut().unwrap().spawn(tween).id();
    let sequence = app.world_mut().unwrap().spawn(seq).id();
    app.update_with_delta(step).unwrap();
    let world = app.world_mut().unwrap();
    let mut tween = world.get_mut::<Tween2d>(single).unwrap();
    let a = tween.id().unwrap();
    tween.clock = SimClock::Fixed;
    let mut seq = world.get_mut::<TweenSequence>(sequence).unwrap();
    let b = seq.id().unwrap();
    seq.clock = SimClock::Fixed;
    let saved = app.capture_fixed_timeline().unwrap();
    let world = app.world_mut().unwrap();
    world.get_mut::<Tween2d>(single).unwrap().cancel();
    world.get_mut::<TweenSequence>(sequence).unwrap().cancel();
    app.restore_fixed_timeline(&saved).unwrap();
    let mut cursor = app
        .world()
        .resource::<Messages<TweenEvent>>()
        .get_cursor_current();
    app.update_with_delta(step).unwrap();
    let events = cursor
        .read(app.world().resource())
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(events.len(), 2, "{events:?}");
    for (entity, id) in [(single, a), (sequence, b)] {
        assert!(events.contains(&TweenEvent::Cancelled {
            entity,
            id,
            clock: SimClock::Real
        }));
    }
    app.update_with_delta(step).unwrap();
    assert_eq!(cursor.read(app.world().resource()).count(), 0);
}

#[test]
fn fixed_slot_restore_cancels_colliding_real_slot_once() {
    let mut app = test_app();
    let step = Duration::from_millis(100);
    let tween = Tween2d::new(step * 10, Easing::Linear);
    let entity = app
        .world_mut()
        .unwrap()
        .spawn(Tweens::new().with_named_2d("move", tween.clone()))
        .id();
    app.step_fixed(step).unwrap();
    let saved = app.capture_fixed_timeline().unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<Tweens>(entity)
        .unwrap()
        .set_named_2d("move", tween.with_clock(SimClock::Real));
    app.update_with_delta(step).unwrap();
    let id = app
        .world()
        .get::<Tweens>(entity)
        .unwrap()
        .ids()
        .next()
        .unwrap();
    app.restore_fixed_timeline(&saved).unwrap();
    let mut cursor = app
        .world()
        .resource::<Messages<TweenEvent>>()
        .get_cursor_current();
    app.update_with_delta(step).unwrap();
    assert_eq!(
        cursor
            .read(app.world().resource())
            .cloned()
            .collect::<Vec<_>>(),
        [TweenEvent::Cancelled {
            entity,
            id,
            clock: SimClock::Real
        }]
    );
    app.update_with_delta(step).unwrap();
    assert_eq!(cursor.read(app.world().resource()).count(), 0);
}

#[test]
fn simultaneous_despawn_preserves_authored_order_in_both_spawn_orders() {
    use nara_app::{FixedBytes, FixedCheckpoint};
    use nara_scene_data::EntityIdentity;
    let mut reference = None;
    for ids in [[1, 2], [2, 1]] {
        let mut app = test_app();
        let step = Duration::from_millis(100);
        let entities = ids.map(|n| {
            app.world_mut()
                .unwrap()
                .spawn((
                    EntityIdentity(
                        nara_core::EntityUuid::try_from_uuid(uuid::Uuid::from_u128(n)).unwrap(),
                    ),
                    Tween2d::new(step * 10, Easing::Linear),
                ))
                .id()
        });
        app.step_fixed(step).unwrap();
        let mut cursor = app
            .world()
            .resource::<Messages<TweenEvent>>()
            .get_cursor_current();
        for e in entities {
            app.world_mut().unwrap().despawn(e);
        }
        // Dead entities have no current ordinal. The saved authored order must survive.
        let mut bytes = FixedBytes::new(&|_| None);
        Tweens::encode_shared(app.world(), &mut bytes);
        let bytes = bytes.finish();
        assert_eq!(reference.get_or_insert_with(|| bytes.clone()), &bytes);
        app.step_fixed(step).unwrap();
        let order = cursor
            .read(app.world().resource())
            .map(|event| {
                let TweenEvent::Cancelled { entity, .. } = event else {
                    panic!("{event:?}")
                };
                ids[entities.iter().position(|e| e == entity).unwrap()]
            })
            .collect::<Vec<_>>();
        assert_eq!(order, [1, 2]);
    }
}

#[test]
fn ping_pong_crosses_consecutive_instant_steps_in_both_directions() {
    let step = Duration::from_millis(100);
    for split in [false, true] {
        let mut app = test_app();
        let mut sequence = TweenSequence::new()
            .with_clock(SimClock::Real)
            .with_repeat(TweenRepeat::PingPong(Some(2)));
        for i in 0..4 {
            sequence = sequence.then_3d(
                Tween3d::new(if i == 0 { step } else { Duration::ZERO }, Easing::Linear)
                    .with_translation(Vec3::X * i as f32, Vec3::X * (i + 1) as f32),
            );
        }
        let e = app
            .world_mut()
            .unwrap()
            .spawn((Transform::IDENTITY, sequence))
            .id();
        if split {
            app.update_with_delta(step).unwrap();
            assert_eq!(
                app.world().get::<Transform>(e).unwrap().translation,
                Vec3::X
            );
            assert_eq!(
                app.world().get::<TweenSequence>(e).unwrap().current_step(),
                0
            );
        }
        app.update_with_delta(if split { step } else { step * 2 })
            .unwrap();
        assert_eq!(
            app.world().get::<Transform>(e).unwrap().translation,
            Vec3::ZERO
        );
        assert!(app.world().get::<TweenSequence>(e).unwrap().is_finished());
    }
}

#[test]
fn restoring_fixed_runs_cancels_displaced_frame_runs_once() {
    let mut app = test_app();
    let dt = Duration::from_millis(100);
    let world = app.world_mut().unwrap();
    let two = Tween2d::new(dt * 10, Easing::Linear).with_clock(SimClock::Fixed);
    let three = Tween3d::new(dt * 10, Easing::Linear).with_clock(SimClock::Fixed);
    let seq = TweenSequence::new()
        .with_clock(SimClock::Fixed)
        .then_2d(two.clone());
    let a = world.spawn(two.clone()).id();
    let b = world.spawn(three.clone()).id();
    let c = world.spawn(seq.clone()).id();
    let saved = app.capture_fixed_timeline().unwrap();
    let world = app.world_mut().unwrap();
    world.entity_mut(a).insert(two.with_clock(SimClock::Real));
    world.entity_mut(b).insert(three.with_clock(SimClock::Real));
    world.entity_mut(c).insert(seq.with_clock(SimClock::Real));
    app.update_with_delta(dt).unwrap();
    let world = app.world();
    let ids = [
        (a, world.get::<Tween2d>(a).unwrap().id().unwrap()),
        (b, world.get::<Tween3d>(b).unwrap().id().unwrap()),
        (c, world.get::<TweenSequence>(c).unwrap().id().unwrap()),
    ];
    let mut cursor = world
        .resource::<Messages<TweenEvent>>()
        .get_cursor_current();
    app.restore_fixed_timeline(&saved).unwrap();
    app.update_with_delta(dt).unwrap();
    let events = cursor
        .read(app.world().resource())
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(events.len(), 3);
    for (entity, id) in ids {
        assert!(events.contains(&TweenEvent::Cancelled {
            entity,
            id,
            clock: SimClock::Real
        }));
    }
    app.update_with_delta(dt).unwrap();
    assert_eq!(cursor.read(app.world().resource()).count(), 0);
}

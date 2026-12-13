use nara_app::App;
use nara_core::{Vec2, Vec3};
use nara_ecs::Messages;

use super::*;
use crate::{Easing, Tween2d, Tween3d, TweenPlugin};
use nara_scene::spatial::{Transform2d, Transform3d};

#[test]
fn short_updates_do_not_scan_the_steps_of_a_looping_sequence() {
    let mut app = App::new();
    app.add_plugin(TweenPlugin).unwrap();
    let sequence = (0..4096).fold(
        TweenSequence::new().with_repeat(TweenRepeat::Loop(None)),
        |sequence, _| {
            sequence.then_2d(
                Tween2d::new(Duration::from_secs(1), Easing::Linear)
                    .with_translation(Vec2::ZERO, Vec2::X),
            )
        },
    );
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((Transform2d::IDENTITY, sequence))
        .id();
    PERIOD_DETECTIONS.with(|count| count.set(0));
    for _ in 0..4 {
        app.step_fixed(Duration::from_millis(1)).unwrap();
        assert_eq!(PERIOD_DETECTIONS.with(std::cell::Cell::get), 0);
    }
    let sequence = app.world().get::<TweenSequence>(entity).unwrap();
    assert_eq!(sequence.current_step(), 0);
    assert_eq!(sequence.steps[0].elapsed, Duration::from_millis(4));
}

#[test]
fn nanosecond_sequences_reduce_cycles_and_finish_at_the_correct_endpoint() {
    let mut app = App::new();
    app.add_plugin(TweenPlugin).unwrap();
    let cases = [
        (TweenRepeat::Loop(None), 16_000_000, false, false, Vec2::X),
        (
            TweenRepeat::PingPong(None),
            16_000_000,
            false,
            false,
            Vec2::ZERO,
        ),
        (
            TweenRepeat::Loop(Some(2_000_001)),
            2_000_001,
            false,
            true,
            Vec2::X,
        ),
        (
            TweenRepeat::PingPong(Some(2_000_000)),
            2_000_000,
            true,
            true,
            Vec2::ZERO,
        ),
    ];
    let entities: Vec<_> = cases
        .iter()
        .map(|&(repeat, ..)| {
            app.world_mut()
                .unwrap()
                .spawn((
                    Transform2d::IDENTITY,
                    TweenSequence::new().with_repeat(repeat).then_2d(
                        Tween2d::new(Duration::from_nanos(1), Easing::Linear)
                            .with_translation(Vec2::ZERO, Vec2::X),
                    ),
                ))
                .id()
        })
        .collect();
    app.step_fixed(Duration::from_millis(16)).unwrap();
    for (&entity, &(_, cycles, reverse, finished, translation)) in entities.iter().zip(&cases) {
        let sequence = app.world().get::<TweenSequence>(entity).unwrap();
        assert_eq!(sequence.completed_cycles, cycles);
        assert_eq!(sequence.reverse, reverse);
        assert_eq!(sequence.finished, finished);
        assert_eq!(sequence.current_step(), 0);
        assert_eq!(sequence.pending_delta, Duration::ZERO);
        assert_eq!(
            app.world().get::<Transform2d>(entity).unwrap().translation,
            translation
        );
    }
    let messages = app.world().resource::<Messages<TweenEvent>>();
    let finished: Vec<_> = messages
        .get_cursor()
        .read(messages)
        .map(|event| match event {
            TweenEvent::Completed { entity, .. } => *entity,
            event => panic!("unexpected tween event {event:?}"),
        })
        .collect();
    assert_eq!(finished.len(), 2);
    assert!(finished.contains(&entities[2]));
    assert!(finished.contains(&entities[3]));

    app.step_fixed(Duration::from_nanos(1)).unwrap();
    let sequence = app.world().get::<TweenSequence>(entities[1]).unwrap();
    assert_eq!(sequence.completed_cycles, 16_000_001);
    assert!(sequence.reverse);
    assert_eq!(
        app.world()
            .get::<Transform2d>(entities[1])
            .unwrap()
            .translation,
        Vec2::X
    );
}

#[test]
fn custom_writes_are_bounded_and_receive_carried_time_in_order() {
    use crate::{KeyframeValue, PreparedPropertyWrite, PropertyAppliers};
    use nara_ecs::Resource;

    #[derive(Default, Resource)]
    struct Writes(usize);

    let mut app = App::new();
    app.add_plugin(TweenPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world.init_resource::<Writes>();
    world.resource_mut::<PropertyAppliers>().register_prepared(
        "test.Counter",
        |_, _, _, _| {
            Ok(PreparedPropertyWrite::reversible(
                |world| {
                    world.resource_mut::<Writes>().0 += 1;
                    true
                },
                |world| world.resource_mut::<Writes>().0 -= 1,
            ))
        },
        |_, _, _| Ok(true),
    );
    let total = MAX_SEQUENCE_STEPS_PER_UPDATE + 5;
    let entity = world
        .spawn(
            TweenSequence::new()
                .with_repeat(TweenRepeat::times(total as u32))
                .then_2d(
                    Tween2d::new(Duration::from_nanos(1), Easing::Linear).with_property(
                        "test.Counter",
                        "value",
                        KeyframeValue::F32(0.0),
                        KeyframeValue::F32(1.0),
                    ),
                ),
        )
        .id();
    app.step_fixed(Duration::from_nanos(total as u64)).unwrap();
    let sequence = app.world().get::<TweenSequence>(entity).unwrap();
    assert_eq!(sequence.pending_delta, Duration::from_nanos(5));
    assert_eq!(
        app.world().resource::<Writes>().0,
        MAX_SEQUENCE_STEPS_PER_UPDATE
    );
    assert!(!sequence.is_finished());
    app.step_fixed(Duration::from_nanos(1)).unwrap();
    assert_eq!(app.world().resource::<Writes>().0, total);
    assert!(
        app.world()
            .get::<TweenSequence>(entity)
            .unwrap()
            .is_finished()
    );
}

#[test]
fn bounded_repeats_finish_and_carry_unused_time_to_the_next_step() {
    let mut app = App::new();
    app.add_plugin(TweenPlugin).unwrap();
    let mut entities = Vec::new();
    for repeat in [TweenRepeat::Loop(Some(2)), TweenRepeat::PingPong(Some(2))] {
        entities.push(
            app.world_mut()
                .unwrap()
                .spawn((
                    Transform2d::IDENTITY,
                    TweenSequence::new()
                        .then_2d(
                            Tween2d::new(Duration::from_millis(100), Easing::Linear)
                                .with_delay(Duration::from_millis(50))
                                .with_speed(2.0)
                                .with_repeat(repeat)
                                .with_translation(Vec2::ZERO, Vec2::X * 4.0),
                        )
                        .then_2d(
                            Tween2d::new(Duration::from_millis(100), Easing::Linear)
                                .with_scale(Vec2::ONE, Vec2::splat(3.0)),
                        ),
                ))
                .id(),
        );
    }

    app.step_fixed(Duration::from_millis(75)).unwrap();
    for (entity, x) in [(entities[0], 0.0), (entities[1], 4.0)] {
        assert_eq!(
            app.world()
                .get::<TweenSequence>(entity)
                .unwrap()
                .current_step(),
            0
        );
        assert_eq!(
            app.world()
                .get::<Transform2d>(entity)
                .unwrap()
                .translation
                .x,
            x
        );
    }
    app.step_fixed(Duration::from_millis(100)).unwrap();
    for (entity, x) in [(entities[0], 4.0), (entities[1], 0.0)] {
        let transform = app.world().get::<Transform2d>(entity).unwrap();
        assert_eq!(transform.translation.x, x);
        assert_eq!(transform.scale, Vec2::splat(2.0));
        assert_eq!(
            app.world()
                .get::<TweenSequence>(entity)
                .unwrap()
                .current_step(),
            1
        );
    }
    app.step_fixed(Duration::from_millis(50)).unwrap();
    assert!(entities.iter().all(|&entity| {
        app.world()
            .get::<TweenSequence>(entity)
            .unwrap()
            .is_finished()
    }));
    assert_eq!(app.world().resource::<Messages<TweenEvent>>().len(), 2);
}

#[test]
fn infinite_steps_play_once_and_the_sequence_continues() {
    let mut app = App::new();
    app.add_plugin(TweenPlugin).unwrap();
    let duration = Duration::from_millis(100);
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform2d::IDENTITY,
            Transform3d::IDENTITY,
            TweenSequence::new()
                .then_2d(
                    Tween2d::new(duration, Easing::Linear)
                        .with_repeat(TweenRepeat::forever())
                        .with_translation(Vec2::ZERO, Vec2::X),
                )
                .then_3d(
                    Tween3d::new(duration, Easing::Linear)
                        .with_repeat(TweenRepeat::ping_pong_forever())
                        .with_translation(Vec3::ZERO, Vec3::Y),
                ),
        ))
        .id();

    app.step_fixed(duration).unwrap();
    assert_eq!(
        app.world()
            .get::<TweenSequence>(entity)
            .unwrap()
            .current_step(),
        1
    );
    assert_eq!(
        app.world().get::<Transform2d>(entity).unwrap().translation,
        Vec2::X
    );
    app.step_fixed(duration).unwrap();
    assert!(
        app.world()
            .get::<TweenSequence>(entity)
            .unwrap()
            .is_finished()
    );
    assert_eq!(
        app.world().get::<Transform3d>(entity).unwrap().translation,
        Vec3::Y
    );
}

use nara_app::App;
use nara_core::{Vec2, Vec3};

use super::*;
use crate::{Easing, TweenPlugin};
use nara_scene::spatial::{Transform2d, Transform3d};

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
    assert_eq!(app.world().resource::<Messages<TweenFinished>>().len(), 2);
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

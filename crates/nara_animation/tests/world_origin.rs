#![cfg(feature = "runtime")]

use std::time::Duration;

use nara_app::App;
use nara_core::Vec3;
use nara_scene::{
    FloatingOrigin3d,
    spatial::{ChildOf, Spatial3dPlugin, Transform3d},
};

#[test]
fn root_translation_tracks_keep_their_basis_while_delayed_and_queued() {
    use nara_animation::{Easing, KeyframeValue, Tween3d, TweenPlugin, TweenSequence, Tweens};
    use nara_reflect::{ComponentFieldPath, Schema};

    let half = Duration::from_millis(20);
    let duration = 2 * half;
    let mut app = App::new();
    app.add_plugins((Spatial3dPlugin, TweenPlugin)).unwrap();
    let world = app.world_mut().unwrap();
    let anchor = world.spawn(FloatingOrigin3d).id();
    let tween = |from, to| {
        Tween3d::new(duration, Easing::Linear).with_translation(Vec3::X * from, Vec3::X * to)
    };
    let moving = world
        .spawn((
            Transform3d::from_xyz(50000.0, 0.0, 0.0),
            tween(50000.0, 50004.0),
        ))
        .id();
    let queue = TweenSequence::new()
        .then_3d(Tween3d::new(duration, Easing::Linear).with_scale(Vec3::ONE, Vec3::splat(2.0)))
        .then_3d(tween(50000.0, 50008.0));
    let queued = world
        .spawn((Transform3d::from_xyz(50000.0, 0.0, 0.0), queue))
        .id();
    let child = world
        .spawn((ChildOf(moving), Transform3d::IDENTITY, tween(0.0, 4.0)))
        .id();
    let delayed = world
        .spawn((
            Transform3d::from_xyz(50000.0, 0.0, 0.0),
            Tweens::new().with_3d(
                Tween3d::new(duration, Easing::Linear)
                    .with_delay(duration)
                    .with_field_path(
                        Transform3d::COMPONENT_ID,
                        ComponentFieldPath::from_fields(["translation", "x"]),
                        KeyframeValue::F32(50000.0),
                        KeyframeValue::F32(50016.0),
                    ),
            ),
        ))
        .id();
    app.step_fixed(half).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<Transform3d>(anchor)
        .unwrap()
        .translation
        .x = 50000.0;
    app.update_with_delta(Duration::ZERO).unwrap();
    app.step_fixed(half).unwrap();
    app.step_fixed(half).unwrap();
    let world = app.world();
    let x = |entity| world.get::<Transform3d>(entity).unwrap().translation.x;
    assert_eq!(x(moving), 4.0);
    assert_eq!(x(child), 4.0);
    assert_eq!(x(queued), 4.0);
    assert_eq!(x(delayed), 8.0);
}

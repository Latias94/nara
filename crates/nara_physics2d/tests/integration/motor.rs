use std::time::Duration;

use nara_app::{App, FixedTime};
use nara_core::Vec2;
use nara_physics2d::{
    CharacterMotor2d, CharacterMovement2d, CharacterState2d, Collider2d, Physics2dPlugin,
    PhysicsInterpolation, PhysicsWorld2d, PlatformerCharacter, PlatformerConfig, TopDownCharacter,
};
use nara_scene::spatial::Transform2d;

#[test]
fn both_ecs_controllers_submit_and_publish_kinematic_motion() {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    let step = Duration::from_millis(10);
    app.insert_resource(FixedTime::new(step).unwrap()).unwrap();
    let world = app.world_mut().unwrap();
    let circle = Collider2d::Circle { radius: 0.5 };
    let motor = CharacterMotor2d {
        velocity: Vec2::X * 2.0,
        ..Default::default()
    };
    let top_down = world
        .spawn((
            TopDownCharacter::new(circle, 0.01).unwrap(),
            motor,
            circle,
            PhysicsInterpolation::Interpolate,
        ))
        .id();
    let platformer = world
        .spawn((
            PlatformerCharacter::new(circle, PlatformerConfig::default()).unwrap(),
            motor,
            Transform2d::from_xy(0.0, 3.0),
        ))
        .id();

    app.update_with_delta(step * 2 + step / 2).unwrap();
    let world = app.world();
    let read = |entity| {
        world
            .get::<CharacterState2d>(entity)
            .unwrap()
            .movement
            .unwrap()
            .unwrap()
    };
    assert!(matches!(read(top_down), CharacterMovement2d::TopDown(_)));
    assert!(matches!(
        read(platformer),
        CharacterMovement2d::Platformer(_)
    ));
    let visible = world.get::<Transform2d>(top_down).unwrap().translation;
    assert!(visible.abs_diff_eq(Vec2::X * 0.03, 1.0e-5));
    assert!(
        world
            .resource::<PhysicsWorld2d>()
            .body_pose(top_down)
            .unwrap()
            .translation
            .abs_diff_eq(Vec2::X * 0.04, 1.0e-5)
    );

    app.world_mut()
        .unwrap()
        .get_mut::<Transform2d>(top_down)
        .unwrap()
        .rotation = 0.5;
    // An edit to rotation leaves the translation channel's interpolation history intact.
    app.update_with_delta(Duration::ZERO).unwrap();
    app.update_with_delta(step).unwrap();
    let world = app.world();
    let pose = world
        .resource::<PhysicsWorld2d>()
        .body_pose(top_down)
        .unwrap();
    assert!(pose.translation.abs_diff_eq(Vec2::X * 0.06, 1.0e-5));
    assert!((pose.rotation - 0.5).abs() < 1.0e-5);
    assert_eq!(
        world.get::<Transform2d>(top_down).unwrap().translation,
        pose.translation
    );
}

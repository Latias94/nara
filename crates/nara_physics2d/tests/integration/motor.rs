use std::time::Duration;

use nara_app::{App, FixedTime};
use nara_core::Vec2;
use nara_physics2d::{
    CharacterMotor2d, CharacterMotorMode2d, CharacterMovement2d, CharacterState2d, Collider2d,
    Physics2dPlugin, PhysicsInterpolation, PhysicsWorld2d, PlatformerCharacter, PlatformerConfig,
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
        .spawn((motor, circle.clone(), PhysicsInterpolation::Interpolate))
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

#[test]
fn motor_uses_the_live_collider_and_reports_resolved_motion() {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world.spawn((
        Collider2d::rect(Vec2::new(6.0, 1.0)),
        Transform2d::from_xy(0.0, -0.5),
    ));
    world.spawn((
        Collider2d::rect(Vec2::new(1.0, 6.0)),
        Transform2d::from_xy(2.5, 2.0),
    ));
    let character = world
        .spawn((
            Collider2d::circle(0.5),
            CharacterMotor2d::default()
                .with_mode(CharacterMotorMode2d::Platformer(PlatformerConfig::default())),
            Transform2d::from_xy(0.0, 0.52),
        ))
        .id();
    let step = Duration::from_millis(100);
    app.step_fixed(step).unwrap();
    let world = app.world_mut().unwrap();
    world
        .get_mut::<CharacterMotor2d>(character)
        .unwrap()
        .velocity = Vec2::new(30.0, -0.5);
    app.step_fixed(step).unwrap();
    let pose = app.world().get::<Transform2d>(character).unwrap();
    let state = app.world().get::<CharacterState2d>(character).unwrap();
    assert!(state.is_grounded());
    assert!(state.on_wall());
    assert!(state.wall_normal().unwrap().dot(Vec2::NEG_X) > 0.99);
    assert!((1.4..1.5).contains(&pose.translation.x), "{pose:?}");
    assert!(state.velocity().x > 0.0 && state.velocity().x < 30.0);

    let world = app.world_mut().unwrap();
    world.entity_mut(character).insert(Collider2d::circle(0.25));
    app.step_fixed(step).unwrap();
    let pose = app.world().get::<Transform2d>(character).unwrap();
    assert!((1.65..1.75).contains(&pose.translation.x), "{pose:?}");
}

#[test]
fn platformer_rebuilds_its_sweep_and_committed_geometry_for_every_collider() {
    use nara_physics2d::{PhysicsPose2d, PhysicsQueryFilter2d};
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    let actor = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform2d::IDENTITY,
            CharacterMotor2d {
                velocity: Vec2::X,
                mode: CharacterMotorMode2d::Platformer(PlatformerConfig::default()),
                ..Default::default()
            },
        ))
        .id();
    let step = FixedTime::DEFAULT_TIMESTEP;
    for shape in [
        Collider2d::rect(Vec2::ONE),
        Collider2d::circle(0.5),
        Collider2d::capsule_x(0.25, 0.25),
        Collider2d::capsule_y(0.25, 0.25),
        Collider2d::segment(Vec2::NEG_X, Vec2::X),
        Collider2d::polyline([Vec2::NEG_X, Vec2::ZERO, Vec2::ONE]),
        Collider2d::convex_polygon([Vec2::NEG_X, Vec2::X, Vec2::Y]),
    ] {
        app.world_mut()
            .unwrap()
            .entity_mut(actor)
            .insert(shape.clone());
        app.step_fixed(step).unwrap();
        let world = app.world();
        let state = world.get::<CharacterState2d>(actor).unwrap();
        let CharacterMovement2d::Platformer(motion) = state.movement.unwrap().unwrap() else {
            panic!("expected a platformer sweep")
        };
        assert!(
            motion
                .translation
                .abs_diff_eq(Vec2::X * step.as_secs_f32(), 1e-5),
            "{shape:?}"
        );
        let physics = world.resource::<PhysicsWorld2d>();
        let committed = physics.colliders().next().unwrap();
        assert_eq!(committed.entity, actor);
        assert_eq!(committed.shape, &shape);
        let filter = PhysicsQueryFilter2d::default();
        let pose = PhysicsPose2d::new(committed.pose.translation, 0.0);
        assert_eq!(
            physics
                .overlap_shape(Collider2d::circle(0.1), pose, filter)
                .unwrap(),
            [actor]
        );
        assert!(
            physics
                .cast_ray(pose.translation + Vec2::Y * 2.0, Vec2::NEG_Y, 4.0, filter)
                .unwrap()
                .is_some_and(|hit| hit.entity == actor)
        );
    }
}

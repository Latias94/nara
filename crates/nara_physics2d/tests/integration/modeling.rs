use std::time::Duration;

use nara_app::App;
use nara_core::Vec2;
use nara_physics2d::{
    Collider2d, ExternalForceAtPoint2d, ExternalImpulseAtPoint2d, MassProperties2d,
    Physics2dPlugin, PhysicsError2d, PhysicsPose2d, PhysicsQueryFilter2d, PhysicsWorld2d,
    RigidBody2d, TopDownCharacter, Velocity2d,
};
use nara_scene::spatial::Transform;

#[test]
fn authored_collider_bakes_local_scale_once_and_rejects_invalid_dimensions() {
    use nara_physics2d::resolve_authored_collider;
    use nara_scene::components::ColliderSource;

    let rect = ColliderSource {
        half_extents: Vec2::ONE,
        radius: None,
    };
    let circle = ColliderSource {
        radius: Some(0.5),
        ..rect
    };
    let mut pose = Transform {
        scale: Vec2::new(2.0, 3.0).extend(1.0),
        ..Default::default()
    };
    let shape = resolve_authored_collider(&rect, &pose).unwrap();
    let expected = Collider2d::Box {
        half_extents: Vec2::new(2.0, 3.0),
    };
    assert_eq!(shape, expected);
    assert_eq!(
        resolve_authored_collider(&circle, &pose),
        Ok(Collider2d::circle(1.5))
    );
    pose.scale = Vec2::new(-2.0, -3.0).extend(1.0);
    assert_eq!(resolve_authored_collider(&rect, &pose), Ok(shape.clone()));
    assert_eq!(
        resolve_authored_collider(&circle, &pose),
        Ok(Collider2d::circle(1.5))
    );
    pose.scale = Vec2::splat(4.0).extend(1.0);
    assert_eq!(
        resolve_authored_collider(&circle, &pose),
        Ok(Collider2d::circle(2.0))
    );
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    app.world_mut().unwrap().spawn((shape, pose));
    app.step_fixed(Duration::from_millis(10)).unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    let hit = physics
        .cast_ray(
            Vec2::X * 5.0,
            Vec2::NEG_X,
            6.0,
            PhysicsQueryFilter2d::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(hit.distance, 3.0);
    for invalid in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::MAX] {
        for source in [
            ColliderSource {
                half_extents: Vec2::new(invalid, 1.0),
                ..rect
            },
            ColliderSource {
                radius: Some(invalid),
                ..circle
            },
        ] {
            assert_eq!(
                resolve_authored_collider(&source, &pose),
                Err(PhysicsError2d::InvalidCollider)
            );
        }
    }
    for invalid in [0.0, f32::NAN, f32::INFINITY] {
        pose.scale = Vec2::new(invalid, 3.0).extend(1.0);
        for source in [rect, circle] {
            assert_eq!(
                resolve_authored_collider(&source, &pose),
                Err(PhysicsError2d::InvalidCollider)
            );
        }
    }
}

#[test]
fn sweeps_reject_finite_displacements_with_overflowing_squared_length() {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert_eq!(
        physics.cast_shape(
            Collider2d::circle(1.0),
            PhysicsPose2d::IDENTITY,
            Vec2::X * 1e20,
            PhysicsQueryFilter2d::default()
        ),
        Err(PhysicsError2d::InvalidDisplacement)
    );
}

#[test]
fn polyline_rejects_overflowing_bounds_even_when_each_edge_is_valid() {
    let shape = Collider2d::polyline([Vec2::ZERO, Vec2::X * 1e19, Vec2::X * 2e19]);
    assert!(matches!(
        nara_physics2d::PreparedShape2d::new(shape),
        Err(PhysicsError2d::InvalidCollider)
    ));
}

#[test]
fn lines_and_polygons_participate_in_rays_sweeps_and_point_projections() {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let line = world.spawn(Collider2d::segment(Vec2::NEG_X, Vec2::X)).id();
    let path = world
        .spawn((
            Collider2d::polyline([Vec2::NEG_X, Vec2::ZERO, Vec2::new(1.0, 0.25)]),
            Transform::from_xy(0.0, -2.0),
        ))
        .id();
    let polygon = world
        .spawn((
            Collider2d::convex_polygon([Vec2::NEG_X, Vec2::X, Vec2::Y]),
            Transform::from_xy(0.0, -4.0),
        ))
        .id();
    let malformed = world.spawn(Collider2d::segment(Vec2::X, Vec2::X)).id();
    app.step_fixed(Duration::from_millis(10)).unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    let filter = PhysicsQueryFilter2d::default();
    let hits = physics
        .cast_ray_all(Vec2::new(-0.5, 2.0), Vec2::NEG_Y, 6.0, filter)
        .unwrap();
    assert_eq!(
        hits.iter().map(|hit| hit.entity).collect::<Vec<_>>(),
        [line, path, polygon]
    );
    assert_eq!(hits[0].point, Vec2::new(-0.5, 0.0));
    assert_eq!(
        physics.body_error(malformed),
        Some(PhysicsError2d::InvalidCollider)
    );

    let hit = physics
        .cast_shape(
            Collider2d::Circle { radius: 0.3 },
            PhysicsPose2d::new(Vec2::Y, 0.0),
            Vec2::NEG_Y,
            filter,
        )
        .unwrap()
        .unwrap();
    assert_eq!(hit.entity, line);
    assert!(hit.normal.abs_diff_eq(Vec2::Y, 1.0e-4));
    assert!(hit.point.y.abs() < 1.0e-4);
    let point = physics
        .project_point(Vec2::new(0.0, -3.8), true, filter)
        .unwrap()
        .unwrap();
    assert_eq!(point.entity, polygon);
    assert!(point.is_inside && point.distance == 0.0);
    assert_eq!(
        physics.project_point(Vec2::splat(f32::NAN), false, filter),
        Err(PhysicsError2d::InvalidQueryPoint)
    );
}

#[test]
fn mass_override_and_world_force_points_update_linear_and_angular_velocity() {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    let actor = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::Circle { radius: 0.5 },
            Velocity2d::default(),
            MassProperties2d::mass(2.0),
            ExternalImpulseAtPoint2d {
                impulse: Vec2::X * 2.0,
                point: Vec2::Y,
            },
        ))
        .id();
    let delta = Duration::from_millis(20);
    app.step_fixed(delta).unwrap();
    let world = app.world();
    let first = *world.get::<Velocity2d>(actor).unwrap();
    assert!((first.linear.x - 1.0).abs() < 1.0e-5 && first.angular < -1.0);
    assert_eq!(
        *world.get::<ExternalImpulseAtPoint2d>(actor).unwrap(),
        ExternalImpulseAtPoint2d::default()
    );

    app.world_mut().unwrap().entity_mut(actor).insert((
        MassProperties2d::mass(4.0),
        ExternalForceAtPoint2d {
            force: Vec2::X * 4.0,
            point: Vec2::Y,
        },
    ));
    app.step_fixed(delta).unwrap();
    let second = *app.world().get::<Velocity2d>(actor).unwrap();
    assert!((second.linear.x - first.linear.x - 0.02).abs() < 1.0e-4);
    assert!(second.angular < first.angular);
}

#[test]
fn degenerate_convex_polygons_return_invalid_collider_without_panicking() {
    let coincident = Collider2d::convex_polygon([Vec2::ZERO; 3]);
    assert_eq!(
        TopDownCharacter::new(coincident, 0.01).unwrap_err(),
        PhysicsError2d::InvalidCollider
    );

    let collinear = Collider2d::convex_polygon([
        Vec2::new(0.0, 0.0),
        Vec2::new(1.0, 2.0),
        Vec2::new(2.0, 4.0),
    ]);
    assert_eq!(
        TopDownCharacter::new(collinear, 0.01).unwrap_err(),
        PhysicsError2d::InvalidCollider
    );

    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn(Collider2d::convex_polygon([Vec2::ZERO; 3]))
        .id();
    app.step_fixed(Duration::from_millis(10)).unwrap();
    assert!(
        app.world()
            .resource::<PhysicsWorld2d>()
            .body_pose(entity)
            .is_none()
    );
}

#[test]
fn lines_can_land_on_a_floor_but_cannot_supply_dynamic_mass() {
    use nara_physics2d::{PlatformerCharacter, PlatformerConfig};

    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world.spawn(Collider2d::rect(Vec2::new(8.0, 1.0)));
    let lines = [
        Collider2d::segment(Vec2::NEG_X, Vec2::X),
        Collider2d::polyline([Vec2::NEG_X, Vec2::ZERO, Vec2::ONE]),
    ];
    let bodies = lines
        .each_ref()
        .map(|line| world.spawn((RigidBody2d::Dynamic, line.clone())).id());
    let step = Duration::from_millis(16);
    app.step_fixed(step).unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    for (line, body) in lines.into_iter().zip(bodies) {
        assert_eq!(
            physics.body_error(body),
            Some(PhysicsError2d::MasslessDynamicCollider)
        );
        let character = PlatformerCharacter::new(line, PlatformerConfig::default()).unwrap();
        let motion = physics
            .move_platformer(
                &character,
                PhysicsPose2d::new(Vec2::Y * 2.0, 0.0),
                Vec2::NEG_Y * 3.0,
                step,
                PhysicsQueryFilter2d::default(),
            )
            .unwrap();
        assert!(motion.grounded, "{motion:?}");
        assert!((motion.translation.y + 1.49).abs() < 0.002, "{motion:?}");
    }
}

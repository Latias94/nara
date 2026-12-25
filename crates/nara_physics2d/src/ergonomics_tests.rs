use super::prelude::*;
use nara_app::{App, FixedTime};
use nara_core::Vec2;
use nara_scene::spatial::Transform;

#[test]
fn collider_capsules_preserve_the_cap_distance_on_the_selected_axis() {
    for (shape, size) in [
        (Collider2d::capsule_y(2.0, 0.5), Vec2::new(1.0, 5.0)),
        (Collider2d::capsule_x(2.0, 0.5), Vec2::new(5.0, 1.0)),
    ] {
        let bounds = crate::stateless::shape_collider(&shape, PhysicsPose2d::IDENTITY)
            .unwrap()
            .compute_aabb();
        assert!((bounds.maxs - bounds.mins - size).length() < 1e-4);
    }
    assert!(
        crate::stateless::shape_collider(
            &Collider2d::capsule_x(f32::NAN, 0.5),
            PhysicsPose2d::IDENTITY
        )
        .is_err()
    );
}

#[test]
fn prepared_queries_match_convenience_methods_and_filter_multiple_entities() {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    let ball = Collider2d::Circle { radius: 0.5 };
    let world = app.world_mut().unwrap();
    let [near, excluded, far] = [2.0, 4.0, 6.0].map(|x| {
        world
            .spawn((
                RigidBody2d::Static,
                ball.clone(),
                Transform::from_xy(x, 0.0),
            ))
            .id()
    });
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    let filter = PhysicsQueryFilter2d::default().with_excluded_entities([
        Some(near),
        Some(excluded),
        None,
        None,
    ]);
    let expected = physics
        .cast_ray(Vec2::ZERO, Vec2::X, 5.5, filter)
        .unwrap()
        .unwrap();
    assert_eq!(expected.entity, far);
    assert_eq!(
        physics
            .cast_ray_with_predicate(
                Vec2::ZERO,
                Vec2::X,
                5.5,
                PhysicsQueryFilter2d::default(),
                |entity| entity == far
            )
            .unwrap(),
        Some(expected)
    );
    assert!(
        physics
            .intersects_ray(Vec2::ZERO, Vec2::X, 5.5, filter)
            .unwrap()
    );
    assert!(
        !physics
            .intersects_ray_with_predicate(Vec2::ZERO, Vec2::X, 5.5, filter, |entity| entity
                == near)
            .unwrap()
    );
    let shape = PreparedShape2d::new(ball.clone()).unwrap();
    let start = PhysicsPose2d::new(Vec2::ZERO, 0.0);
    let end = PhysicsPose2d::new(Vec2::X * 6.0, 0.0);
    let displacement = Vec2::X * 6.0;
    assert_eq!(
        physics
            .cast_prepared(&shape, start, displacement, filter)
            .unwrap(),
        physics
            .cast_shape(ball.clone(), start, displacement, filter)
            .unwrap()
    );
    assert!(physics.intersects_shape(ball, end, filter).unwrap());
    let mut hits = vec![excluded, near];
    physics
        .overlap_prepared_into(&shape, end, filter, &mut hits)
        .unwrap();
    assert_eq!(hits, [far]);
    physics
        .overlap_prepared_into(&shape, start, filter, &mut hits)
        .unwrap();
    assert!(hits.is_empty());
}

#[test]
fn dynamics_builders_set_only_the_requested_fields() {
    assert_eq!(
        LockedAxes2d::ROTATION_LOCKED,
        LockedAxes2d {
            lock_rotation: true,
            ..Default::default()
        }
    );
    assert_eq!(
        Velocity2d::linear(Vec2::X),
        Velocity2d {
            linear: Vec2::X,
            angular: 0.0
        }
    );
    let material = PhysicsMaterial::new(0.4, 0.8);
    assert_eq!((material.friction, material.restitution), (0.4, 0.8));
    assert!(material.is_valid());
}

#[test]
fn one_way_and_platformer_defaults_scale_in_scene_units() {
    let scale = 32.0;
    let one_way = OneWayCollider2d::default();
    let platformer = PlatformerConfig::default();
    assert_eq!(
        OneWayCollider2d::for_pixels_per_meter(scale),
        OneWayCollider2d {
            surface_tolerance: one_way.surface_tolerance * scale,
            ..one_way
        }
    );
    assert_eq!(
        PlatformerConfig::for_pixels_per_meter(scale),
        PlatformerConfig {
            margin: platformer.margin * scale,
            ..platformer
        }
    );
}

#[test]
fn starting_scale_survives_replacement_and_custom_gravity_stays_in_scene_units() {
    let mut app = App::new();
    app.add_plugins(Physics2dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let gravity = Vec2::new(0.0, -11.0);
    world
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(gravity)
        .unwrap();
    world.insert_resource(Physics2dConfig::with_pixels_per_meter(32.0).unwrap());
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert_eq!(physics.pixels_per_meter(), 32.0);
    assert_eq!(physics.gravity(), gravity);

    let world = app.world_mut().unwrap();
    world.insert_resource(Physics2dConfig::default());
    world.insert_resource(PhysicsWorld2d::default());
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert_eq!(physics.pixels_per_meter(), 32.0);
    assert_eq!(physics.gravity(), Vec2::NEG_Y * 9.81 * 32.0);
}

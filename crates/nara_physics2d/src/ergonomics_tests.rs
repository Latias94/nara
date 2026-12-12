use super::prelude::*;
use nara_app::{App, FixedTime};
use nara_core::Vec2;

#[test]
fn collider_capsules_preserve_the_cap_distance_on_the_selected_axis() {
    for (shape, size) in [
        (Collider2d::capsule_y(2.0, 0.5), Vec2::new(1.0, 5.0)),
        (Collider2d::capsule_x(2.0, 0.5), Vec2::new(5.0, 1.0)),
    ] {
        let bounds = shape.native_shape().unwrap().compute_local_aabb();
        assert_eq!(super::scene_vector(bounds.maxs - bounds.mins), size);
    }
    assert!(Collider2d::capsule_x(f32::NAN, 0.5).native_shape().is_err());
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
    let material = PhysicsMaterial2d::new(0.4, 0.8);
    assert_eq!((material.friction, material.restitution), (0.4, 0.8));
    assert!(material.validate().is_ok());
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

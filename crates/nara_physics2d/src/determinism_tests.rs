use nara_app::FixedTime;
use nara_input::replay::CanonicalDigest;
use nara_scene::spatial::Transform2d;

use crate::{
    App, Collider2d, Physics2dPlugin, PhysicsError2d, PhysicsMaterial2d, PhysicsWorld2d,
    RigidBody2d, Vec2, Velocity2d,
};

fn simulate(columns: u8, height: u8) -> Vec<[u8; 32]> {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let floor = world
        .spawn((
            Collider2d::Box {
                half_extents: Vec2::new(12.0, 0.5),
            },
            Transform2d::from_xy(0.0, -0.5),
        ))
        .id();
    let mut bodies = Vec::new();
    for column in 0..columns {
        for row in 0..height {
            let x = f32::from(column) * 1.5 + f32::from(row) * 0.0125;
            let y = 0.9 + f32::from(row) * 1.125;
            bodies.push(
                world
                    .spawn((
                        RigidBody2d::Dynamic,
                        Collider2d::Box {
                            half_extents: Vec2::splat(0.5),
                        },
                        Transform2d::from_xy(x, y),
                        Velocity2d::default(),
                    ))
                    .id(),
            );
        }
    }

    let mut digests = Vec::new();
    let mut body_contacts = 0;
    for tick in 1..=240 {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let world = app.world();
        let physics = world.resource::<PhysicsWorld2d>();
        let mut digest = CanonicalDigest::new("nara.physics2d.contact-stack.v1");
        digest.push_u64(tick);
        for &body in &bodies {
            let pose = physics.body_pose(body).unwrap();
            let velocity = world.get::<Velocity2d>(body).unwrap();
            digest.push_vec2(pose.translation).unwrap();
            digest.push_f32(pose.rotation).unwrap();
            digest.push_vec2(velocity.linear).unwrap();
            digest.push_f32(velocity.angular).unwrap();
            let contacts = physics.contacts_with(body);
            digest.push_u32(u32::try_from(contacts.len()).unwrap());
            for contact in contacts {
                let other = if contact.a == body {
                    contact.b
                } else {
                    contact.a
                };
                let slot = if other == floor {
                    0
                } else {
                    body_contacts += 1;
                    u32::try_from(bodies.iter().position(|&entity| entity == other).unwrap())
                        .unwrap()
                        + 1
                };
                digest.push_u32(slot);
                digest.push_vec2(contact.point).unwrap();
                digest.push_vec2(contact.normal).unwrap();
                digest.push_f32(contact.penetration).unwrap();
            }
        }
        digests.push(digest.finish());
    }
    let physics = app.world().resource::<PhysicsWorld2d>();
    assert!(!physics.contacts_with(floor).is_empty());
    assert_eq!(body_contacts > 0, height > 1);
    digests
}

#[test]
fn independent_fixed_step_runs_match_for_a_falling_body() {
    assert_eq!(simulate(1, 1), simulate(1, 1));
}

#[test]
fn independent_contact_stacks_match_every_tick() {
    let baseline = simulate(4, 5);
    for _ in 0..2 {
        assert_eq!(baseline, simulate(4, 5));
    }
}

#[test]
fn pixel_world_configures_gravity_and_rejects_invalid_scales() {
    let mut app = App::new();
    app.insert_resource(crate::Physics2dConfig::with_pixels_per_meter(100.0).unwrap())
        .unwrap();
    app.add_plugin(Physics2dPlugin).unwrap();
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
    assert_eq!(physics.pixels_per_meter(), 100.0);
    assert_eq!(
        physics.gravity(),
        PhysicsWorld2d::default().gravity() * 100.0
    );
    let custom_gravity = Vec2::new(0.0, -720.0);
    physics.set_gravity(custom_gravity).unwrap();
    assert_eq!(physics.gravity(), custom_gravity);
    for scale in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::MAX] {
        assert!(matches!(
            crate::Physics2dConfig::with_pixels_per_meter(scale),
            Err(PhysicsError2d::InvalidPixelsPerMeter)
        ));
    }
}

fn scaled_trajectory(scale: f32) -> Vec<(Vec2, Velocity2d, bool)> {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(crate::Physics2dConfig::with_pixels_per_meter(scale).unwrap());
    let frictionless = PhysicsMaterial2d {
        friction: 0.0,
        ..Default::default()
    };
    world.spawn((
        Collider2d::rect(Vec2::new(20.0, 1.0) * scale),
        Transform2d::from_xy(0.0, -0.5 * scale),
        frictionless,
    ));
    let ball = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(0.5 * scale),
            Transform2d::from_translation(Vec2::new(-1.0, 3.0) * scale),
            Velocity2d {
                linear: Vec2::new(1.25, 1.0) * scale,
                angular: 0.5,
            },
            frictionless,
        ))
        .id();
    (0..120)
        .map(|_| {
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            let world = app.world();
            let physics = world.resource::<PhysicsWorld2d>();
            let position = world.get::<Transform2d>(ball).unwrap().translation / scale;
            let mut velocity = *world.get::<Velocity2d>(ball).unwrap();
            velocity.linear /= scale;
            (position, velocity, !physics.contacts_with(ball).is_empty())
        })
        .collect()
}

#[test]
fn metered_and_pixel_trajectories_match_through_fall_and_contact() {
    let meters = scaled_trajectory(1.0);
    assert!(!meters[0].2);
    assert!(meters.last().unwrap().2);
    assert!((meters.last().unwrap().0.y - 0.5).abs() < 0.005);
    for scale in [16.0, 100.0, 128.0] {
        for (tick, ((position, velocity, contact), (baseline, speed, touches))) in
            scaled_trajectory(scale)
                .into_iter()
                .zip(meters.iter().copied())
                .enumerate()
        {
            assert!(
                position.abs_diff_eq(baseline, 2e-4),
                "scale {scale} at tick {tick}: {position} versus {baseline}"
            );
            assert!(
                velocity.linear.abs_diff_eq(speed.linear, 2e-4),
                "scale {scale} at tick {tick}: {velocity:?} versus {speed:?}"
            );
            assert!((velocity.angular - speed.angular).abs() < 2e-4);
            assert_eq!(contact, touches, "scale {scale} at tick {tick}");
        }
    }
}

#[test]
fn motor_excludes_both_self_and_requested_collider() {
    use crate::{CharacterMotor2d, PhysicsQueryFilter2d};
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let shape = Collider2d::Circle { radius: 0.4 };
    let wall = world
        .spawn((shape.clone(), Transform2d::from_translation(Vec2::X * 1.5)))
        .id();
    let actor = world.spawn((shape, CharacterMotor2d::default())).id();
    let dt = std::time::Duration::from_millis(100);
    app.step_fixed(dt).unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(actor)
        .insert(CharacterMotor2d {
            velocity: Vec2::X * 30.,
            filter: PhysicsQueryFilter2d {
                exclude: Some(wall),
                ..Default::default()
            },
            ..Default::default()
        });
    app.step_fixed(dt).unwrap();
    assert!((app.world().get::<Transform2d>(actor).unwrap().translation.x - 3.).abs() < 1e-4);
}

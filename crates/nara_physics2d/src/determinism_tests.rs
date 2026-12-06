use nara_app::FixedTime;
use nara_input::replay::CanonicalDigest;
use nara_scene::spatial::Transform2d;

use crate::{App, Collider2d, Physics2dPlugin, PhysicsWorld2d, RigidBody2d, Vec2, Velocity2d};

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

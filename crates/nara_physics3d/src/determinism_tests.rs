use nara_app::FixedTime;
use nara_input::replay::CanonicalDigest;
use nara_scene::spatial::Transform3d;

use crate::{App, Collider3d, Physics3dPlugin, PhysicsWorld3d, RigidBody3d, Vec3, Velocity3d};

fn simulate(columns: u8, height: u8) -> Vec<[u8; 32]> {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let floor = world
        .spawn((
            Collider3d::Cuboid {
                half_extents: Vec3::new(12.0, 0.5, 6.0),
            },
            Transform3d::from_translation(Vec3::NEG_Y * 0.5),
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
                        RigidBody3d::Dynamic,
                        Collider3d::Cuboid {
                            half_extents: Vec3::splat(0.5),
                        },
                        Transform3d::from_translation(Vec3::new(x, y, 0.0)),
                        Velocity3d::default(),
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
        let physics = world.resource::<PhysicsWorld3d>();
        let mut digest = CanonicalDigest::new("nara.physics3d.contact-stack.v1");
        digest.push_u64(tick);
        for &body in &bodies {
            let pose = physics.body_pose(body).unwrap();
            let velocity = world.get::<Velocity3d>(body).unwrap();
            digest.push_vec3(pose.translation).unwrap();
            digest.push_quat(pose.rotation).unwrap();
            digest.push_vec3(velocity.linear).unwrap();
            digest.push_vec3(velocity.angular).unwrap();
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
                digest.push_vec3(contact.point).unwrap();
                digest.push_vec3(contact.normal).unwrap();
                digest.push_f32(contact.penetration).unwrap();
            }
        }
        digests.push(digest.finish());
    }
    let physics = app.world().resource::<PhysicsWorld3d>();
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
fn motor_excludes_both_self_and_requested_collider() {
    use crate::{CharacterMotor3d, PhysicsQueryFilter3d};
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let shape = Collider3d::sphere(0.4);
    let wall = world
        .spawn((shape.clone(), Transform3d::from_translation(Vec3::X * 1.5)))
        .id();
    let actor = world.spawn((shape, CharacterMotor3d::default())).id();
    let dt = std::time::Duration::from_millis(100);
    app.step_fixed(dt).unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(actor)
        .insert(CharacterMotor3d {
            velocity: Vec3::X * 30.,
            filter: PhysicsQueryFilter3d {
                exclude: Some(wall),
                ..Default::default()
            },
            ..Default::default()
        });
    app.step_fixed(dt).unwrap();
    assert!((app.world().get::<Transform3d>(actor).unwrap().translation.x - 3.).abs() < 1e-4);
}

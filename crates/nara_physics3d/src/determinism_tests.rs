use nara_app::FixedTime;
use nara_input::replay::CanonicalDigest;
use nara_scene::spatial::Transform;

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
            Transform::from_translation(Vec3::NEG_Y * 0.5),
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
                        Transform::from_translation(Vec3::new(x, y, 0.0)),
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
        .spawn((shape.clone(), Transform::from_translation(Vec3::X * 1.5)))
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
    assert!((app.world().get::<Transform>(actor).unwrap().translation.x - 3.).abs() < 1e-4);
}

fn walking_motor() -> crate::CharacterMotor3d {
    crate::CharacterMotor3d::default()
}

#[test]
fn crouch_preserves_feet_and_retries_standing_without_a_ceiling_hit() {
    use crate::{CharacterMotor3d, CharacterPosture, CharacterState3d};
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world.spawn((
        Collider3d::Cuboid {
            half_extents: Vec3::splat(10.0),
        },
        Transform::from_translation(Vec3::NEG_Y * 10.0),
    ));
    world.spawn((
        Collider3d::Cuboid {
            half_extents: Vec3::splat(0.7),
        },
        Transform::from_translation(Vec3::Y * 2.0),
    ));
    let mut posture = CharacterPosture::new(2.0, 1.0);
    posture.speed = Some(5.0);
    let actor = world
        .spawn((
            walking_motor(),
            posture,
            Collider3d::CapsuleY {
                half_height: 0.75,
                radius: 0.25,
            },
            Transform::from_translation(Vec3::Y * 1.02 - Vec3::X * 2.0),
        ))
        .id();
    let step = std::time::Duration::from_millis(100);
    app.step_fixed(step).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<CharacterPosture>(actor)
        .unwrap()
        .crouching = true;
    for expected in [0.77, 0.52] {
        app.step_fixed(step).unwrap();
        let pose = app
            .world()
            .resource::<PhysicsWorld3d>()
            .body_pose(actor)
            .unwrap();
        assert!((pose.translation.y - expected).abs() < 0.001, "{pose:?}");
        assert!(
            app.world()
                .get::<CharacterState3d>(actor)
                .unwrap()
                .is_grounded()
        );
    }
    let drive = |app: &mut App, speed| {
        app.world_mut()
            .unwrap()
            .get_mut::<CharacterMotor3d>(actor)
            .unwrap()
            .velocity = Vec3::X * speed
    };
    drive(&mut app, 20.0);
    app.step_fixed(step).unwrap();
    drive(&mut app, 0.0);
    app.world_mut()
        .unwrap()
        .get_mut::<CharacterPosture>(actor)
        .unwrap()
        .crouching = false;
    for _ in 0..3 {
        app.step_fixed(step).unwrap();
        let world = app.world();
        assert!(world.get::<CharacterPosture>(actor).unwrap().stand_blocked);
        let state = world.get::<CharacterState3d>(actor).unwrap();
        assert!(state.is_grounded() && !state.hit_ceiling());
        assert!((world.get::<Transform>(actor).unwrap().translation.y - 0.52).abs() < 0.001);
    }
    drive(&mut app, 20.0);
    app.step_fixed(step).unwrap();
    drive(&mut app, 0.0);
    for _ in 0..2 {
        app.step_fixed(step).unwrap();
    }
    assert!(
        !app.world()
            .get::<CharacterPosture>(actor)
            .unwrap()
            .stand_blocked
    );
    assert!((app.world().get::<Transform>(actor).unwrap().translation.y - 1.02).abs() < 0.001);
}

#[test]
fn capped_push_after_crouch_replays_from_checkpoint() {
    use crate::{CharacterMotor3d, CharacterPosture, CharacterPush, CharacterState3d};
    let simulate = |push: CharacterPush| {
        let mut app = App::new();
        app.add_plugin(Physics3dPlugin).unwrap();
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<PhysicsWorld3d>()
            .set_gravity(Vec3::ZERO)
            .unwrap();
        let shape = Collider3d::Cuboid {
            half_extents: Vec3::splat(0.5),
        };
        let actor = world
            .spawn((
                walking_motor(),
                push,
                CharacterPosture::new(1.0, 0.6),
                shape.clone(),
            ))
            .id();
        let block = world
            .spawn((
                RigidBody3d::Dynamic,
                shape.clone(),
                Transform::from_translation(Vec3::X * 1.5),
                Velocity3d::default(),
            ))
            .id();
        let step = std::time::Duration::from_millis(100);
        app.step_fixed(step).unwrap();
        let world = app.world_mut().unwrap();
        let checkpoint = world.resource::<PhysicsWorld3d>().capture_checkpoint();
        let state = *world.get::<CharacterState3d>(actor).unwrap();
        let run = |app: &mut App| {
            let world = app.world_mut().unwrap();
            world.get_mut::<CharacterPosture>(actor).unwrap().crouching = true;
            world.get_mut::<CharacterMotor3d>(actor).unwrap().velocity = Vec3::X * 10.0;
            app.step_fixed(step).unwrap();
            let world = app.world();
            (
                world.resource::<PhysicsWorld3d>().committed_bodies(),
                *world.get::<Velocity3d>(block).unwrap(),
                *world.get::<CharacterState3d>(actor).unwrap(),
            )
        };
        let result = run(&mut app);
        let world = app.world_mut().unwrap();
        world.entity_mut(actor).insert((
            walking_motor(),
            CharacterPosture::new(1.0, 0.6),
            shape,
            Transform::default(),
            state,
        ));
        world.entity_mut(block).insert((
            Transform::from_translation(Vec3::X * 1.5),
            Velocity3d::default(),
        ));
        world
            .resource_mut::<PhysicsWorld3d>()
            .restore_checkpoint(&checkpoint);
        assert_eq!(result, run(&mut app));
        result.1.linear.x
    };
    let enabled = CharacterPush::default();
    let speed = simulate(enabled);
    assert!(speed > 0.1 && speed <= 10.0, "{speed}");
    assert_eq!(
        simulate(CharacterPush {
            push_dynamic_bodies: false,
            ..enabled
        }),
        0.0
    );
    assert_eq!(
        simulate(CharacterPush {
            max_push_mass: Some(0.5),
            ..enabled
        }),
        0.0
    );
    assert!(
        (simulate(CharacterPush {
            push_impulse_scale: 0.5,
            ..enabled
        }) - speed * 0.5)
            .abs()
            < 1e-4
    );
}

#[test]
fn standing_ignores_sensors_and_incompatible_layers() {
    use crate::{CharacterPosture, CollisionGroups3d, Sensor3d};
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let ceiling = Collider3d::Cuboid {
        half_extents: Vec3::splat(0.2),
    };
    let pose = Transform::from_translation(Vec3::Y * 1.1);
    world.spawn((ceiling.clone(), pose, Sensor3d));
    world.spawn((ceiling, pose, CollisionGroups3d::new(2, 2)));
    let actor = world
        .spawn((
            walking_motor(),
            CharacterPosture::new(2.0, 1.0),
            CollisionGroups3d::new(1, 1),
            Collider3d::Cuboid {
                half_extents: Vec3::splat(0.5),
            },
        ))
        .id();
    for _ in 0..2 {
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    }
    assert!(
        !app.world()
            .get::<CharacterPosture>(actor)
            .unwrap()
            .stand_blocked
    );
    assert_eq!(
        app.world().get::<Transform>(actor).unwrap().translation.y,
        0.5
    );
}

#[test]
fn stationary_capsule_and_smooth_large_coordinate_posture_preserve_feet() {
    use crate::CharacterPosture;
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    let dt = std::time::Duration::from_millis(10);
    let standing = 1.9_f32;
    let radius = 0.4_f32;
    let half = standing * 0.5 - radius;
    let shape = Collider3d::capsule_y(half, radius);
    let mut posture = CharacterPosture::new(standing, 1.1);
    posture.speed = Some(1.0);
    let world = app.world_mut().unwrap();
    let idle = world
        .spawn((
            walking_motor(),
            shape.clone(),
            posture,
            Transform::from_translation(Vec3::Y * 0.25),
        ))
        .id();
    let start = 131_072.0;
    let actor = world
        .spawn((
            walking_motor(),
            shape,
            posture,
            Transform::from_translation(Vec3::Y * start),
        ))
        .id();
    app.step_fixed(dt).unwrap();
    for crouching in [true, false, true, false] {
        app.world_mut()
            .unwrap()
            .get_mut::<CharacterPosture>(actor)
            .unwrap()
            .crouching = crouching;
        for _ in 0..85 {
            app.step_fixed(dt).unwrap();
            let world = app.world();
            assert_eq!(world.get::<Transform>(idle).unwrap().translation.y, 0.25);
            let Collider3d::CapsuleY { half_height, .. } = world.get::<Collider3d>(actor).unwrap()
            else {
                unreachable!()
            };
            let expected = (f64::from(start) + f64::from(*half_height) - f64::from(half)) as f32;
            assert_eq!(
                world.get::<Transform>(actor).unwrap().translation.y,
                expected
            );
        }
        assert_eq!(
            app.world().get::<Transform>(actor).unwrap().translation.y,
            if crouching { start - 0.4 } else { start }
        );
    }
}

#[test]
fn posture_rejects_misaligned_local_y_even_without_height_change() {
    use crate::{CharacterPosture, CharacterState3d};
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    let actor = app
        .world_mut()
        .unwrap()
        .spawn((
            walking_motor(),
            CharacterPosture::new(2.0, 1.0),
            Collider3d::capsule_y(0.75, 0.25),
            crate::ColliderOffset3d(crate::PhysicsPose3d::new(
                Vec3::ZERO,
                nara_core::Quat::from_rotation_z(0.2),
            )),
        ))
        .id();
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(
        app.world().get::<CharacterState3d>(actor).unwrap().movement,
        Some(Err(crate::PhysicsError3d::InvalidCharacterPosture))
    );
}

#[cfg(feature = "rapier")]
fn push_world() -> App {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin::rapier()).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    app
}

#[cfg(feature = "rapier")]
fn sweep_push(physics: &mut PhysicsWorld3d, start: Vec3, motion: Vec3) {
    let shape = Collider3d::Sphere { radius: 0.25 };
    let controller = crate::CharacterController3d::new(&shape, Default::default()).unwrap();
    let pose = crate::PhysicsPose3d {
        translation: start,
        ..crate::PhysicsPose3d::IDENTITY
    };
    physics
        .move_character_with_push(
            &controller,
            pose,
            motion,
            std::time::Duration::from_millis(100),
            Default::default(),
            Default::default(),
        )
        .unwrap();
}

#[cfg(feature = "rapier")]
#[test]
fn platform_carry_alone_pushes_a_dynamic_body() {
    let mut app = push_world();
    let world = app.world_mut().unwrap();
    world.spawn((
        RigidBody3d::KinematicVelocity,
        Collider3d::Cuboid {
            half_extents: Vec3::splat(5.0),
        },
        Transform::from_translation(Vec3::NEG_Y * 5.0),
        Velocity3d {
            linear: Vec3::X * 10.0,
            ..Default::default()
        },
    ));
    let start = Vec3::Y * 0.27;
    let block = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.25 },
            Transform::from_translation(start + Vec3::X),
        ))
        .id();
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
    sweep_push(&mut physics, start, Vec3::ZERO);
    let rapier = physics.as_rapier_mut();
    assert_eq!(rapier.pending_pushes.len(), 1);
    rapier.apply_character_pushes();
    let body = &rapier.native.bodies[rapier.body_handle(block).unwrap()];
    let expected = 10.0 / (1.0 + body.mass());
    assert!(
        (body.linvel().x - expected).abs() < 0.03,
        "{:?}",
        body.linvel()
    );
}

#[cfg(feature = "rapier")]
#[test]
fn slide_then_hit_uses_projected_velocity_and_pushes_once() {
    let mut app = push_world();
    let world = app.world_mut().unwrap();
    world.spawn((
        Collider3d::Cuboid {
            half_extents: Vec3::splat(4.0),
        },
        Transform::from_translation(Vec3::X * 5.0),
    ));
    let block = world
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.25 },
            Transform::from_translation(Vec3::X * 0.45 + Vec3::Y * 1.7),
        ))
        .id();
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
    sweep_push(&mut physics, Vec3::ZERO, (Vec3::X + Vec3::Y) * 2.0);
    let rapier = physics.as_rapier_mut();
    assert_eq!(rapier.pending_pushes.len(), 1);
    rapier.apply_character_pushes();
    let body = &rapier.native.bodies[rapier.body_handle(block).unwrap()];
    let velocity = body.linvel();
    assert!(velocity.x < -1.0 && velocity.y > 1.0, "{velocity:?}");
    // After sliding up the wall the incident X component is zero.
    let expected = velocity.normalize().y * 20.0 / (1.0 + body.mass());
    assert!(
        (velocity.length() - expected).abs() < 0.04,
        "{velocity:?}, {expected}"
    );
}

#[cfg(feature = "rapier")]
#[test]
fn spinning_obstacle_push_uses_local_witness_across_checkpoint() {
    let mut app = push_world();
    let block = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody3d::Dynamic,
            Collider3d::Cuboid {
                half_extents: Vec3::splat(0.5),
            },
            Transform::from_translation(Vec3::X),
        ))
        .id();
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
    sweep_push(&mut physics, Vec3::Y * 0.25, Vec3::X * 0.5);
    let checkpoint = physics.capture_checkpoint();
    for spin in [24.0, -24.0, 0.0] {
        physics.restore_checkpoint(&checkpoint);
        let rapier = physics.as_rapier_mut();
        let handle = rapier.body_handle(block).unwrap();
        let body = &mut rapier.native.bodies[handle];
        body.set_angvel(rapier3d::math::Vector::Z * spin, true);
        // Moving the body after the query must keep the same lever arm.
        body.set_translation(body.translation() + rapier3d::math::Vector::Y * 2.0, true);
        rapier.apply_character_pushes();
        let body = &rapier.native.bodies[handle];
        let expected = (5.0_f32 + 0.25 * spin).max(0.0) / (1.0 + body.mass());
        assert!(
            (body.linvel().x - expected).abs() < 0.05,
            "{spin}, {:?}, {expected}",
            body.linvel()
        );
        assert_eq!(body.angvel(), rapier3d::math::Vector::Z * spin);
    }
}

#[test]
fn crouch_can_grow_under_a_low_ceiling_and_tiny_steps_accumulate() {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world.spawn((
        Collider3d::Cuboid {
            half_extents: Vec3::splat(0.7),
        },
        Transform::from_xyz(0., 2., 0.),
    ));
    let actor = world
        .spawn((
            walking_motor(),
            Collider3d::Cuboid {
                half_extents: Vec3::splat(0.4),
            },
            Transform::from_xyz(0., 0.4, 0.),
        ))
        .id();
    let dt = std::time::Duration::from_millis(100);
    app.step_fixed(dt).unwrap();
    let mut posture = crate::CharacterPosture::new(2., 1.);
    posture.crouching = true;
    app.world_mut().unwrap().entity_mut(actor).insert(posture);
    app.step_fixed(dt).unwrap();
    let height = |app: &App| match app.world().get::<Collider3d>(actor).unwrap() {
        Collider3d::Cuboid { half_extents } => 2. * half_extents.y,
        _ => unreachable!(),
    };
    assert_eq!(height(&app), 1.0);
    assert!(
        !app.world()
            .get::<crate::CharacterPosture>(actor)
            .unwrap()
            .stand_blocked
    );
    posture.crouched_height = 1.1;
    posture.speed = Some(1e-7);
    app.world_mut().unwrap().entity_mut(actor).insert(posture);
    app.step_fixed(dt).unwrap();
    assert_eq!(height(&app), 1.0);
    for _ in 1..12 {
        app.step_fixed(dt).unwrap();
    }
    assert_eq!(height(&app), 1.0_f32.next_up());
}

#[cfg(feature = "rapier")]
#[test]
fn equal_support_carry_survives_reverse_registration_and_rebuild() {
    let run = |reverse: bool, authored: bool| {
        let mut app = App::new();
        app.add_plugin(Physics3dPlugin).unwrap();
        let world = app.world_mut().unwrap();
        let mut ids = [world.spawn_empty().id(), world.spawn_empty().id()];
        ids.sort_unstable();
        if authored {
            // Authored IDs deliberately reverse ECS allocation order.
            ids.reverse();
            for (id, suffix) in ids.into_iter().zip([1, 2]) {
                world.entity_mut(id).insert(nara_scene::EntityIdentity(
                    format!("0193a100-1111-7000-8000-{suffix:012}")
                        .parse()
                        .unwrap(),
                ));
            }
        }
        let dt = std::time::Duration::from_millis(50);
        for i in if reverse { [1, 0] } else { [0, 1] } {
            app.world_mut().unwrap().entity_mut(ids[i]).insert((
                RigidBody3d::KinematicVelocity,
                Collider3d::Cuboid {
                    half_extents: Vec3::splat(5.),
                },
                Transform::from_xyz(0., -5., 0.),
                Velocity3d {
                    linear: Vec3::X * [2., -3.][i],
                    ..Default::default()
                },
            ));
            app.step_fixed(dt).unwrap();
        }
        let checkpoint = app
            .world()
            .resource::<PhysicsWorld3d>()
            .capture_checkpoint();
        app.world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld3d>()
            .restore_checkpoint(&checkpoint);
        let actor = app
            .world_mut()
            .unwrap()
            .spawn((
                walking_motor(),
                Collider3d::Cuboid {
                    half_extents: Vec3::splat(0.25),
                },
                Transform::from_xyz(0., 0.27, 0.),
            ))
            .id();
        app.step_fixed(dt).unwrap();
        app.world().get::<Transform>(actor).unwrap().translation.x
    };
    let forward = run(false, false);
    assert!((forward - 0.1).abs() < 1e-5, "{forward}");
    assert_eq!(run(true, false), forward);
    assert_eq!(run(false, true), forward);
    assert_eq!(run(true, true), forward);
}

#[test]
fn teleport_preempts_posture_gravity_and_sweep_for_one_tick() {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    let shape = Collider3d::Cuboid {
        half_extents: Vec3::ONE,
    };
    let actor = app
        .world_mut()
        .unwrap()
        .spawn((walking_motor(), shape.clone(), Transform::default()))
        .id();
    let dt = FixedTime::DEFAULT_TIMESTEP;
    app.step_fixed(dt).unwrap();
    let mut motor = walking_motor().with_gravity_scale(1.);
    motor.velocity = Vec3::X * 10.;
    let mut posture = crate::CharacterPosture::new(2., 1.);
    posture.crouching = true;
    let target = Vec3::new(7., 5., 3.);
    app.world_mut().unwrap().entity_mut(actor).insert((
        motor,
        posture,
        Transform::from_translation(target),
        crate::Teleport3d,
    ));
    app.step_fixed(dt).unwrap();
    let world = app.world();
    assert_eq!(
        world
            .resource::<PhysicsWorld3d>()
            .body_pose(actor)
            .unwrap()
            .translation,
        target
    );
    assert_eq!(world.get::<Transform>(actor).unwrap().translation, target);
    assert_eq!(world.get::<Collider3d>(actor), Some(&shape));
    assert_eq!(
        world
            .get::<crate::CharacterState3d>(actor)
            .unwrap()
            .gravity_velocity(),
        Vec3::ZERO
    );
    assert!(world.get::<crate::Teleport3d>(actor).is_none());
    app.step_fixed(dt).unwrap();
    assert!(app.world().get::<Transform>(actor).unwrap().translation.x > target.x);
}

#[test]
fn accepted_teleport_reanchors_crouch_under_low_ceiling() {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    let dt = std::time::Duration::from_millis(50);
    let world = app.world_mut().unwrap();
    world.spawn((
        Collider3d::Cuboid {
            half_extents: Vec3::ONE,
        },
        Transform::from_xyz(0., 3.03125, 0.),
    ));
    let actor = world
        .spawn((
            walking_motor(),
            Collider3d::Cuboid {
                half_extents: Vec3::ONE,
            },
            Transform::from_xyz(0., 1048578., 0.),
        ))
        .id();
    app.step_fixed(dt).unwrap();
    let mut posture = crate::CharacterPosture::new(2., 0.84375);
    posture.crouching = true;
    app.world_mut().unwrap().entity_mut(actor).insert(posture);
    app.step_fixed(dt).unwrap();
    assert_eq!(
        app.world().get::<Transform>(actor).unwrap().translation.y,
        1_048_578.0_f32 - 0.625
    );
    app.world_mut()
        .unwrap()
        .entity_mut(actor)
        .insert((crate::Teleport3d, Transform::from_xyz(0., 0.421875, 0.)));
    app.step_fixed(dt).unwrap();
    assert!(app.world().get::<crate::Teleport3d>(actor).is_none());
    assert_eq!(
        app.world()
            .resource::<PhysicsWorld3d>()
            .posture_residual(actor),
        [0.; 3]
    );
    app.world_mut()
        .unwrap()
        .get_mut::<crate::CharacterPosture>(actor)
        .unwrap()
        .crouching = false;
    app.step_fixed(dt).unwrap();
    assert!(
        !app.world()
            .get::<crate::CharacterPosture>(actor)
            .unwrap()
            .stand_blocked
    );
    assert_eq!(
        app.world().get::<Transform>(actor).unwrap().translation.y,
        1.
    );
    assert_eq!(
        *app.world().get::<Collider3d>(actor).unwrap(),
        Collider3d::Cuboid {
            half_extents: Vec3::ONE
        }
    );
}

#[cfg(feature = "rapier")]
#[test]
fn equal_toi_solids_and_compound_parts_prefer_the_upward_normal() {
    use crate::PhysicsPose3d;
    for compound in [false, true] {
        for reverse in [false, true] {
            let mut app = App::new();
            app.add_plugin(Physics3dPlugin).unwrap();
            let dt = std::time::Duration::from_millis(50);
            let world = app.world_mut().unwrap();
            let ids = [world.spawn_empty().id(), world.spawn_empty().id()];
            let pose = |p| PhysicsPose3d {
                translation: p,
                ..PhysicsPose3d::IDENTITY
            };
            let shape = Collider3d::Cuboid {
                half_extents: Vec3::ONE,
            };
            let centers = [Vec3::X * 3. - Vec3::Y, Vec3::X - Vec3::Y * 3.];
            let order = if reverse { [1, 0] } else { [0, 1] };
            if compound {
                let parts = order.map(|i| (pose(centers[i]), shape.clone()));
                world.entity_mut(ids[1]).insert((
                    crate::CompoundCollider3d::new(parts.to_vec()).unwrap(),
                    Transform::default(),
                ));
                app.step_fixed(dt).unwrap();
            } else {
                for i in order {
                    let p = centers[i];
                    app.world_mut()
                        .unwrap()
                        .entity_mut(ids[i])
                        .insert((shape.clone(), Transform::from_xyz(p.x, p.y, 0.)));
                    app.step_fixed(dt).unwrap();
                }
            }
            let hit = app
                .world()
                .resource::<PhysicsWorld3d>()
                .cast_shape(
                    &shape,
                    pose(Vec3::ZERO),
                    (Vec3::X - Vec3::Y) * 2.,
                    Default::default(),
                )
                .unwrap()
                .unwrap();
            assert_eq!(hit.entity, ids[1]);
            assert!((hit.fraction - 0.5).abs() < 1e-5, "{hit:?}");
            assert!(hit.normal.y > 0.99, "{hit:?}");
        }
    }
}

#[cfg(feature = "rapier")]
#[test]
fn equal_toi_push_uses_the_same_solid_in_both_registration_orders() {
    for reverse in [false, true] {
        let mut app = push_world();
        let world = app.world_mut().unwrap();
        let mut ids = [world.spawn_empty().id(), world.spawn_empty().id()];
        ids.sort_unstable();
        for i in if reverse { [1, 0] } else { [0, 1] } {
            // Separate the bodies from each other while admitting both to the sweep.
            app.world_mut().unwrap().entity_mut(ids[i]).insert((
                RigidBody3d::Dynamic,
                Collider3d::Cuboid {
                    half_extents: Vec3::splat(0.5),
                },
                Transform::from_xyz(2., 0., 0.),
                crate::CollisionGroups3d::new(1 << i, 1 << i),
            ));
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        }
        let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
        sweep_push(&mut physics, Vec3::ZERO, Vec3::X * 4.);
        let rapier = physics.as_rapier_mut();
        assert_eq!(rapier.pending_pushes.len(), 1);
        rapier.apply_character_pushes();
        let speed = |id| {
            rapier.native.bodies[rapier.body_handle(id).unwrap()]
                .linvel()
                .x
        };
        assert!(speed(ids[0]) > 0.);
        assert_eq!(speed(ids[1]), 0.);
    }
}

#[test]
fn growth_checks_the_rounded_center_before_publishing_the_shape() {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world.spawn((
        Collider3d::Cuboid {
            half_extents: Vec3::ONE,
        },
        Transform::from_xyz(0., 3.03125, 0.),
    ));
    let shape = Collider3d::Cuboid {
        half_extents: Vec3::splat(0.421875),
    };
    let actor = world
        .spawn((
            walking_motor(),
            shape.clone(),
            Transform::from_xyz(0., 0.421875, 0.),
        ))
        .id();
    let dt = std::time::Duration::from_millis(50);
    app.step_fixed(dt).unwrap();
    let world = app.world_mut().unwrap();
    world
        .entity_mut(actor)
        .insert(crate::CharacterPosture::new(2., 0.84375));
    // Simulate the position residual carried by a crouched character from a distant location.
    let mut residual = [0.; 3];
    residual[1] = 0.046875;
    world
        .resource_mut::<PhysicsWorld3d>()
        .insert_posture_residual(actor, residual);
    app.step_fixed(dt).unwrap();
    let world = app.world();
    assert!(
        world
            .get::<crate::CharacterPosture>(actor)
            .unwrap()
            .stand_blocked
    );
    assert_eq!(world.get::<Collider3d>(actor), Some(&shape));
    assert_eq!(
        world.get::<Transform>(actor).unwrap().translation.y,
        0.421875
    );
}

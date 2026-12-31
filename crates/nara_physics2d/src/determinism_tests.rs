use nara_app::FixedTime;
use nara_input::replay::CanonicalDigest;
use nara_scene::spatial::Transform;

use crate::{
    App, Collider2d, Physics2dPlugin, PhysicsError2d, PhysicsMaterial, PhysicsWorld2d, RigidBody2d,
    Vec2, Velocity2d,
};

fn simulate(backend: crate::PhysicsBackend, columns: u8, height: u8) -> Vec<[u8; 32]> {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin::with_backend(backend))
        .unwrap();
    let world = app.world_mut().unwrap();
    let floor = world
        .spawn((
            Collider2d::Box {
                half_extents: Vec2::new(12.0, 0.5),
            },
            Transform::from_xy(0.0, -0.5),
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
                        Transform::from_xy(x, y),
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
    for &backend in crate::simulation::TEST_BACKENDS {
        assert_eq!(simulate(backend, 1, 1), simulate(backend, 1, 1));
    }
}

#[test]
fn independent_contact_stacks_match_every_tick() {
    for &backend in crate::simulation::TEST_BACKENDS {
        let baseline = simulate(backend, 4, 5);
        for _ in 0..2 {
            assert_eq!(baseline, simulate(backend, 4, 5));
        }
    }
}

#[test]
fn pixel_world_configures_gravity_and_rejects_invalid_scales() {
    for &backend in crate::simulation::TEST_BACKENDS {
        let mut app = App::new();
        app.insert_resource(crate::Physics2dConfig::with_pixels_per_meter(100.0).unwrap())
            .unwrap();
        app.add_plugin(crate::Physics2dPlugin::with_backend(backend))
            .unwrap();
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
}

fn scaled_trajectory(backend: crate::PhysicsBackend, scale: f32) -> Vec<(Vec2, Velocity2d, bool)> {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin::with_backend(backend))
        .unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(crate::Physics2dConfig::with_pixels_per_meter(scale).unwrap());
    let frictionless = PhysicsMaterial {
        friction: 0.0,
        ..Default::default()
    };
    world.spawn((
        Collider2d::rect(Vec2::new(20.0, 1.0) * scale),
        Transform::from_xy(0.0, -0.5 * scale),
        frictionless,
    ));
    let ball = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(0.5 * scale),
            Transform::from_translation((Vec2::new(-1.0, 3.0) * scale).extend(0.0)),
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
            let position = world.get::<Transform>(ball).unwrap().xy() / scale;
            let mut velocity = *world.get::<Velocity2d>(ball).unwrap();
            velocity.linear /= scale;
            (position, velocity, !physics.contacts_with(ball).is_empty())
        })
        .collect()
}

#[test]
fn metered_and_pixel_trajectories_match_through_fall_and_contact() {
    for &backend in crate::simulation::TEST_BACKENDS {
        let meters = scaled_trajectory(backend, 1.0);
        assert!(!meters[0].2);
        assert!(meters.last().unwrap().2);
        assert!((meters.last().unwrap().0.y - 0.5).abs() < 0.005);
        for scale in [16.0, 100.0, 128.0] {
            for (tick, ((position, velocity, contact), (baseline, speed, touches))) in
                scaled_trajectory(backend, scale)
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
}

#[test]
fn motor_excludes_both_self_and_requested_collider() {
    for &backend in crate::simulation::TEST_BACKENDS {
        use crate::{CharacterMotor2d, PhysicsQueryFilter2d};
        let mut app = App::new();
        app.add_plugin(crate::Physics2dPlugin::with_backend(backend))
            .unwrap();
        let world = app.world_mut().unwrap();
        let shape = Collider2d::Circle { radius: 0.4 };
        let wall = world
            .spawn((
                shape.clone(),
                Transform::from_translation((Vec2::X * 1.5).extend(0.0)),
            ))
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
        assert!((app.world().get::<Transform>(actor).unwrap().translation.x - 3.).abs() < 1e-4);
    }
}

fn walking_motor() -> crate::CharacterMotor2d {
    crate::CharacterMotor2d::default().with_mode(crate::CharacterMotorMode2d::Platformer(
        crate::PlatformerConfig::default(),
    ))
}

#[test]
fn crouch_preserves_feet_and_retries_standing_without_a_ceiling_hit() {
    for &backend in crate::simulation::TEST_BACKENDS {
        use crate::{CharacterMotor2d, CharacterPosture, CharacterState2d};
        let mut app = App::new();
        app.add_plugin(crate::Physics2dPlugin::with_backend(backend))
            .unwrap();
        let world = app.world_mut().unwrap();
        world.spawn((
            Collider2d::Box {
                half_extents: Vec2::splat(10.0),
            },
            Transform::from_translation((Vec2::NEG_Y * 10.0).extend(0.0)),
        ));
        world.spawn((
            Collider2d::Box {
                half_extents: Vec2::splat(0.7),
            },
            Transform::from_translation((Vec2::Y * 2.0).extend(0.0)),
        ));
        let mut posture = CharacterPosture::new(2.0, 1.0);
        posture.speed = Some(5.0);
        let actor = world
            .spawn((
                walking_motor(),
                posture,
                Collider2d::CapsuleY {
                    half_height: 0.75,
                    radius: 0.25,
                },
                Transform::from_translation((Vec2::Y * 1.02 - Vec2::X * 2.0).extend(0.0)),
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
                .resource::<PhysicsWorld2d>()
                .body_pose(actor)
                .unwrap();
            assert!((pose.translation.y - expected).abs() < 0.001, "{pose:?}");
            assert!(
                app.world()
                    .get::<CharacterState2d>(actor)
                    .unwrap()
                    .is_grounded()
            );
        }
        let drive = |app: &mut App, speed| {
            app.world_mut()
                .unwrap()
                .get_mut::<CharacterMotor2d>(actor)
                .unwrap()
                .velocity = Vec2::X * speed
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
            let state = world.get::<CharacterState2d>(actor).unwrap();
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
}

#[test]
fn capped_push_after_crouch_replays_from_checkpoint() {
    for &backend in crate::simulation::TEST_BACKENDS {
        use crate::{CharacterMotor2d, CharacterPosture, CharacterPush, CharacterState2d};
        let simulate = |push: CharacterPush| {
            let mut app = App::new();
            app.add_plugin(crate::Physics2dPlugin::with_backend(backend))
                .unwrap();
            let world = app.world_mut().unwrap();
            world
                .resource_mut::<PhysicsWorld2d>()
                .set_gravity(Vec2::ZERO)
                .unwrap();
            let shape = Collider2d::Box {
                half_extents: Vec2::splat(0.5),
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
                    RigidBody2d::Dynamic,
                    shape.clone(),
                    Transform::from_translation((Vec2::X * 1.5).extend(0.0)),
                    Velocity2d::default(),
                ))
                .id();
            let step = std::time::Duration::from_millis(100);
            app.step_fixed(step).unwrap();
            let world = app.world_mut().unwrap();
            let checkpoint = world.resource::<PhysicsWorld2d>().capture_checkpoint();
            let state = *world.get::<CharacterState2d>(actor).unwrap();
            let run = |app: &mut App| {
                let world = app.world_mut().unwrap();
                world.get_mut::<CharacterPosture>(actor).unwrap().crouching = true;
                world.get_mut::<CharacterMotor2d>(actor).unwrap().velocity = Vec2::X * 10.0;
                app.step_fixed(step).unwrap();
                let world = app.world();
                (
                    world.resource::<PhysicsWorld2d>().committed_bodies(),
                    *world.get::<Velocity2d>(block).unwrap(),
                    *world.get::<CharacterState2d>(actor).unwrap(),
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
                Transform::from_translation((Vec2::X * 1.5).extend(0.0)),
                Velocity2d::default(),
            ));
            world
                .resource_mut::<PhysicsWorld2d>()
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
}

#[test]
fn standing_ignores_sensors_and_incompatible_layers() {
    for &backend in crate::simulation::TEST_BACKENDS {
        use crate::{CharacterPosture, CollisionGroups2d, Sensor2d};
        let mut app = App::new();
        app.add_plugin(crate::Physics2dPlugin::with_backend(backend))
            .unwrap();
        let world = app.world_mut().unwrap();
        let ceiling = Collider2d::Box {
            half_extents: Vec2::splat(0.2),
        };
        let pose = Transform::from_translation((Vec2::Y * 1.1).extend(0.0));
        world.spawn((ceiling.clone(), pose, Sensor2d));
        world.spawn((ceiling, pose, CollisionGroups2d::new(2, 2)));
        let actor = world
            .spawn((
                walking_motor(),
                CharacterPosture::new(2.0, 1.0),
                CollisionGroups2d::new(1, 1),
                Collider2d::Box {
                    half_extents: Vec2::splat(0.5),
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
}

#[test]
fn stationary_capsule_and_smooth_large_coordinate_posture_preserve_feet() {
    for &backend in crate::simulation::TEST_BACKENDS {
        use crate::CharacterPosture;
        let mut app = App::new();
        app.add_plugin(crate::Physics2dPlugin::with_backend(backend))
            .unwrap();
        let dt = std::time::Duration::from_millis(10);
        let standing = 1.9_f32;
        let radius = 0.4_f32;
        let half = standing * 0.5 - radius;
        let shape = Collider2d::capsule_y(half, radius);
        let mut posture = CharacterPosture::new(standing, 1.1);
        posture.speed = Some(1.0);
        let world = app.world_mut().unwrap();
        let idle = world
            .spawn((
                walking_motor(),
                shape.clone(),
                posture,
                Transform::from_translation((Vec2::Y * 0.25).extend(0.0)),
            ))
            .id();
        let start = 131_072.0;
        let actor = world
            .spawn((
                walking_motor(),
                shape,
                posture,
                Transform::from_translation((Vec2::Y * start).extend(0.0)),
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
                let Collider2d::CapsuleY { half_height, .. } =
                    world.get::<Collider2d>(actor).unwrap()
                else {
                    unreachable!()
                };
                let expected =
                    (f64::from(start) + f64::from(*half_height) - f64::from(half)) as f32;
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
}

#[test]
fn posture_rejects_misaligned_local_y_even_without_height_change() {
    for &backend in crate::simulation::TEST_BACKENDS {
        use crate::{CharacterPosture, CharacterState2d};
        let mut app = App::new();
        app.add_plugin(crate::Physics2dPlugin::with_backend(backend))
            .unwrap();
        let actor = app
            .world_mut()
            .unwrap()
            .spawn((
                walking_motor(),
                CharacterPosture::new(2.0, 1.0),
                Collider2d::capsule_y(0.75, 0.25),
                Transform {
                    rotation: nara_core::Quat::from_rotation_z(0.2),
                    ..Default::default()
                },
            ))
            .id();
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        assert_eq!(
            app.world().get::<CharacterState2d>(actor).unwrap().movement,
            Some(Err(crate::PhysicsError2d::InvalidCharacterPosture))
        );
    }
}

fn push_world(backend: crate::PhysicsBackend) -> App {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin::with_backend(backend))
        .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    app
}

fn apply_push(physics: &mut PhysicsWorld2d, entity: nara_ecs::Entity, spin: Option<f32>) {
    match &mut physics.inner {
        #[cfg(feature = "rapier")]
        crate::backend::WorldInner2d::Rapier(w) => {
            assert_eq!(w.pending_pushes.len(), 1);
            if let Some(spin) = spin {
                let handle = w.body_handle(entity).unwrap();
                let body = &mut w.native.bodies[handle];
                body.set_angvel(spin, true);
                // Moving the body after the query must keep the same lever arm.
                body.set_translation(body.translation() + rapier2d::math::Vector::Y * 2., true);
            }
            w.apply_character_pushes();
        }
        #[cfg(feature = "baryx")]
        crate::backend::WorldInner2d::Baryx(w) => w.test_apply_push(entity, spin),
    }
}
fn motion(physics: &PhysicsWorld2d, entity: nara_ecs::Entity) -> (Vec2, f32, f32) {
    match &physics.inner {
        #[cfg(feature = "rapier")]
        crate::backend::WorldInner2d::Rapier(w) => {
            let body = &w.native.bodies[w.body_handle(entity).unwrap()];
            (
                crate::scene_vector(body.linvel()),
                body.angvel(),
                body.mass(),
            )
        }
        #[cfg(feature = "baryx")]
        crate::backend::WorldInner2d::Baryx(w) => w.test_motion(entity),
    }
}
fn sweep_push(physics: &mut PhysicsWorld2d, start: Vec2, motion: Vec2) {
    let shape = Collider2d::Circle { radius: 0.25 };
    let controller = crate::PlatformerCharacter::new(shape, Default::default()).unwrap();
    let pose = crate::PhysicsPose2d {
        translation: start,
        ..crate::PhysicsPose2d::IDENTITY
    };
    physics
        .move_platformer_and_push(
            &controller,
            pose,
            motion,
            std::time::Duration::from_millis(100),
            Default::default(),
            Default::default(),
        )
        .unwrap();
}

#[test]
fn platform_carry_alone_pushes_a_dynamic_body() {
    for &backend in crate::simulation::TEST_BACKENDS {
        let mut app = push_world(backend);
        let world = app.world_mut().unwrap();
        world.spawn((
            RigidBody2d::KinematicVelocity,
            Collider2d::Box {
                half_extents: Vec2::splat(5.0),
            },
            Transform::from_translation((Vec2::NEG_Y * 5.0).extend(0.0)),
            Velocity2d {
                linear: Vec2::X * 10.0,
                ..Default::default()
            },
        ));
        let start = Vec2::Y * 0.27;
        let block = world
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::Circle { radius: 0.25 },
                Transform::from_translation((start + Vec2::X).extend(0.0)),
            ))
            .id();
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
        sweep_push(&mut physics, start, Vec2::ZERO);
        apply_push(&mut physics, block, None);
        let (velocity, _, mass) = motion(&physics, block);
        let expected = 10.0 / (1.0 + mass);
        assert!((velocity.x - expected).abs() < 0.03, "{:?}", velocity);
    }
}

#[test]
fn slide_then_hit_uses_projected_velocity_and_pushes_once() {
    for &backend in crate::simulation::TEST_BACKENDS {
        let mut app = push_world(backend);
        let world = app.world_mut().unwrap();
        world.spawn((
            Collider2d::Box {
                half_extents: Vec2::splat(4.0),
            },
            Transform::from_translation((Vec2::X * 5.0).extend(0.0)),
        ));
        let block = world
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::Circle { radius: 0.25 },
                Transform::from_translation((Vec2::X * 0.45 + Vec2::Y * 1.7).extend(0.0)),
            ))
            .id();
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
        sweep_push(&mut physics, Vec2::ZERO, (Vec2::X + Vec2::Y) * 2.0);
        apply_push(&mut physics, block, None);
        let (velocity, _, mass) = motion(&physics, block);
        assert!(velocity.x < -1.0 && velocity.y > 1.0, "{velocity:?}");
        // After sliding up the wall the incident X component is zero.
        let expected = velocity.normalize().y * 20.0 / (1.0 + mass);
        assert!(
            (velocity.length() - expected).abs() < 0.04,
            "{velocity:?}, {expected}"
        );
    }
}

#[test]
fn spinning_obstacle_push_uses_local_witness_across_checkpoint() {
    for &backend in crate::simulation::TEST_BACKENDS {
        let mut app = push_world(backend);
        let block = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::Box {
                    half_extents: Vec2::splat(0.5),
                },
                Transform::from_translation((Vec2::X).extend(0.0)),
            ))
            .id();
        app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
        sweep_push(&mut physics, Vec2::Y * 0.25, Vec2::X * 0.5);
        let checkpoint = physics.capture_checkpoint();
        for spin in [24.0, -24.0, 0.0] {
            physics.restore_checkpoint(&checkpoint);
            apply_push(&mut physics, block, Some(spin));
            let (velocity, angular, mass) = motion(&physics, block);
            let expected = (5.0_f32 + 0.25 * spin).max(0.0) / (1.0 + mass);
            assert!(
                (velocity.x - expected).abs() < 0.05,
                "{spin}, {:?}, {expected}",
                velocity
            );
            assert_eq!(angular, spin);
        }
    }
}

#[test]
fn standing_through_one_way_respects_facing_and_pass_requests() {
    for &backend in crate::simulation::TEST_BACKENDS {
        use crate::{CharacterPosture, OneWayCollider2d, OneWayPassThrough2d};
        for (normal, timed, named, blocked) in [
            (Vec2::Y, false, false, false),
            (Vec2::NEG_Y, false, false, true),
            (Vec2::NEG_Y, true, false, false),
            (Vec2::NEG_Y, false, true, false),
        ] {
            let mut app = push_world(backend);
            let world = app.world_mut().unwrap();
            let platform = world
                .spawn((
                    Collider2d::Box {
                        half_extents: Vec2::splat(0.15),
                    },
                    OneWayCollider2d {
                        normal,
                        ..Default::default()
                    },
                    Transform::from_xy(0.0, 1.15),
                ))
                .id();
            let mut posture = CharacterPosture::new(2.0, 1.0);
            posture.crouching = true;
            let actor = world
                .spawn((
                    walking_motor(),
                    posture,
                    Collider2d::Box {
                        half_extents: Vec2::splat(0.5),
                    },
                ))
                .id();
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            let world = app.world_mut().unwrap();
            world.get_mut::<CharacterPosture>(actor).unwrap().crouching = false;
            world.entity_mut(actor).insert(OneWayPassThrough2d {
                remaining_seconds: if timed { 1.0 } else { 0.0 },
                ignored_platforms: if named { vec![platform] } else { vec![] },
            });
            app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            let world = app.world();
            assert_eq!(
                world.get::<CharacterPosture>(actor).unwrap().stand_blocked,
                blocked,
                "{normal:?} {timed} {named}"
            );
            assert_eq!(
                world.get::<Transform>(actor).unwrap().translation.y,
                if blocked { 0.0 } else { 0.5 }
            );
        }
    }
}

#[test]
fn crouch_can_grow_under_a_low_ceiling_and_tiny_steps_accumulate() {
    for &backend in crate::simulation::TEST_BACKENDS {
        let mut app = App::new();
        app.add_plugin(crate::Physics2dPlugin::with_backend(backend))
            .unwrap();
        let world = app.world_mut().unwrap();
        world.spawn((
            Collider2d::Box {
                half_extents: Vec2::splat(0.7),
            },
            Transform::from_xyz(0., 2., 0.),
        ));
        let actor = world
            .spawn((
                walking_motor(),
                Collider2d::Box {
                    half_extents: Vec2::splat(0.4),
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
        let height = |app: &App| match app.world().get::<Collider2d>(actor).unwrap() {
            Collider2d::Box { half_extents } => 2. * half_extents.y,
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
}

#[test]
fn equal_support_carry_survives_reverse_registration_and_rebuild() {
    for &backend in crate::simulation::TEST_BACKENDS {
        let run = |reverse: bool, authored: bool| {
            let mut app = App::new();
            app.add_plugin(crate::Physics2dPlugin::with_backend(backend))
                .unwrap();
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
                    RigidBody2d::KinematicVelocity,
                    Collider2d::Box {
                        half_extents: Vec2::splat(5.),
                    },
                    Transform::from_xyz(0., -5., 0.),
                    Velocity2d {
                        linear: Vec2::X * [2., -3.][i],
                        ..Default::default()
                    },
                ));
                app.step_fixed(dt).unwrap();
            }
            let checkpoint = app
                .world()
                .resource::<PhysicsWorld2d>()
                .capture_checkpoint();
            app.world_mut()
                .unwrap()
                .resource_mut::<PhysicsWorld2d>()
                .restore_checkpoint(&checkpoint);
            let actor = app
                .world_mut()
                .unwrap()
                .spawn((
                    walking_motor(),
                    Collider2d::Box {
                        half_extents: Vec2::splat(0.25),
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
}

#[test]
fn accepted_teleport_reanchors_crouch_under_low_ceiling() {
    for &backend in crate::simulation::TEST_BACKENDS {
        let mut app = App::new();
        app.add_plugin(crate::Physics2dPlugin::with_backend(backend))
            .unwrap();
        let dt = std::time::Duration::from_millis(50);
        let world = app.world_mut().unwrap();
        world.spawn((
            Collider2d::Box {
                half_extents: Vec2::ONE,
            },
            Transform::from_xyz(0., 3.03125, 0.),
        ));
        let actor = world
            .spawn((
                walking_motor(),
                Collider2d::Box {
                    half_extents: Vec2::ONE,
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
            .insert((crate::Teleport2d, Transform::from_xyz(0., 0.421875, 0.)));
        app.step_fixed(dt).unwrap();
        assert!(app.world().get::<crate::Teleport2d>(actor).is_none());
        assert_eq!(
            app.world()
                .resource::<PhysicsWorld2d>()
                .posture_residual(actor),
            [0.; 2]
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
            *app.world().get::<Collider2d>(actor).unwrap(),
            Collider2d::Box {
                half_extents: Vec2::ONE
            }
        );
    }
}

#[test]
fn equal_toi_solids_and_compound_parts_prefer_the_upward_normal() {
    for &backend in crate::simulation::TEST_BACKENDS {
        use crate::PhysicsPose2d;
        for compound in [false, true] {
            for reverse in [false, true] {
                let mut app = App::new();
                app.add_plugin(crate::Physics2dPlugin::with_backend(backend))
                    .unwrap();
                let dt = std::time::Duration::from_millis(50);
                let world = app.world_mut().unwrap();
                let ids = [world.spawn_empty().id(), world.spawn_empty().id()];
                let pose = |p| PhysicsPose2d {
                    translation: p,
                    ..PhysicsPose2d::IDENTITY
                };
                let shape = Collider2d::Box {
                    half_extents: Vec2::ONE,
                };
                let centers = [Vec2::X * 3. - Vec2::Y, Vec2::X - Vec2::Y * 3.];
                let order = if reverse { [1, 0] } else { [0, 1] };
                if compound {
                    let parts = order.map(|i| crate::CompoundPart2d {
                        pose: pose(centers[i]),
                        shape: shape.clone(),
                    });
                    world.entity_mut(ids[1]).insert((
                        crate::CompoundCollider2d::from_parts(parts).unwrap(),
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
                    .resource::<PhysicsWorld2d>()
                    .cast_shape(
                        shape,
                        pose(Vec2::ZERO),
                        (Vec2::X - Vec2::Y) * 2.,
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
}

#[test]
fn equal_toi_push_uses_the_same_solid_in_both_registration_orders() {
    for &backend in crate::simulation::TEST_BACKENDS {
        for reverse in [false, true] {
            let mut app = push_world(backend);
            let world = app.world_mut().unwrap();
            let mut ids = [world.spawn_empty().id(), world.spawn_empty().id()];
            ids.sort_unstable();
            for i in if reverse { [1, 0] } else { [0, 1] } {
                // Separate the bodies from each other while admitting both to the sweep.
                app.world_mut().unwrap().entity_mut(ids[i]).insert((
                    RigidBody2d::Dynamic,
                    Collider2d::Box {
                        half_extents: Vec2::splat(0.5),
                    },
                    Transform::from_xyz(2., 0., 0.),
                    crate::CollisionGroups2d::new(1 << i, 1 << i),
                ));
                app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
            }
            let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
            sweep_push(&mut physics, Vec2::ZERO, Vec2::X * 4.);
            apply_push(&mut physics, ids[0], None);
            let speed = |id| motion(&physics, id).0.x;
            assert!(speed(ids[0]) > 0.);
            assert_eq!(speed(ids[1]), 0.);
        }
    }
}

#[test]
fn growth_checks_the_rounded_center_before_publishing_the_shape() {
    for &backend in crate::simulation::TEST_BACKENDS {
        let mut app = App::new();
        app.add_plugin(crate::Physics2dPlugin::with_backend(backend))
            .unwrap();
        let world = app.world_mut().unwrap();
        world.spawn((
            Collider2d::Box {
                half_extents: Vec2::ONE,
            },
            Transform::from_xyz(0., 3.03125, 0.),
        ));
        let shape = Collider2d::Box {
            half_extents: Vec2::splat(0.421875),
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
        let mut residual = [0.; 2];
        residual[1] = 0.046875;
        world
            .resource_mut::<PhysicsWorld2d>()
            .set_posture_residual(actor, residual);
        app.step_fixed(dt).unwrap();
        let world = app.world();
        assert!(
            world
                .get::<crate::CharacterPosture>(actor)
                .unwrap()
                .stand_blocked
        );
        assert_eq!(world.get::<Collider2d>(actor), Some(&shape));
        assert_eq!(
            world.get::<Transform>(actor).unwrap().translation.y,
            0.421875
        );
    }
}

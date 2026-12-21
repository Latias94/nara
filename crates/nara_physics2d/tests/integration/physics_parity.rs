use std::{f32::consts::FRAC_PI_2, time::Duration};

use nara_app::{App, FixedBytes, FixedTime};
use nara_core::Vec2;
use nara_ecs::Entity;
use nara_physics2d::prelude::*;
use nara_scene::spatial::Transform;

const STEP: Duration = Duration::from_millis(10);

fn physics_app() -> App {
    let mut app = App::new();
    app.add_plugin(Physics2dPlugin).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld2d>()
        .set_gravity(Vec2::ZERO)
        .unwrap();
    app
}

fn physics(app: &App) -> &PhysicsWorld2d {
    app.world().resource()
}

fn advance(app: &mut App, ticks: usize) {
    for _ in 0..ticks {
        app.step_fixed(STEP).unwrap();
    }
}

fn part(x: f32, rotation: f32, shape: Collider2d) -> CompoundPart2d {
    CompoundPart2d {
        pose: PhysicsPose2d::new(Vec2::X * x, rotation),
        shape,
    }
}

fn compound() -> CompoundCollider2d {
    CompoundCollider2d::from_parts([
        part(0.0, FRAC_PI_2, Collider2d::rect(Vec2::new(4.0, 1.0))),
        part(3.0, 0.0, Collider2d::circle(0.75)),
        part(6.0, FRAC_PI_2, Collider2d::capsule_x(1.0, 0.5)),
        part(
            9.0,
            0.0,
            Collider2d::convex_polygon([Vec2::NEG_X, Vec2::X, Vec2::Y]),
        ),
    ])
    .unwrap()
}

#[test]
fn compound_validation_and_box_views_preserve_authored_parts() {
    let local = CompoundBox2d {
        center: Vec2::X,
        half_extents: Vec2::ONE,
    };
    let boxes = CompoundCollider2d::new([local]).unwrap();
    assert_eq!(boxes.parts(), &[CompoundPart2d::from(local)]);
    assert_eq!(
        CompoundCollider2d::from_parts(boxes.parts()).unwrap(),
        boxes
    );
    assert_eq!(boxes.boxes(), &[local]);
    assert!(compound().boxes().is_empty());
    assert_eq!(
        CompoundCollider2d::from_parts([]),
        Err(PhysicsError2d::InvalidCollider)
    );
    for bad in [
        part(0.0, f32::NAN, Collider2d::circle(1.0)),
        part(f32::INFINITY, 0.0, Collider2d::circle(1.0)),
    ] {
        assert_eq!(
            CompoundCollider2d::from_parts([bad]),
            Err(PhysicsError2d::InvalidPose)
        );
    }
    for shape in [
        Collider2d::circle(f32::NAN),
        Collider2d::capsule_y(1.0, -1.0),
        Collider2d::segment(Vec2::ZERO, Vec2::ZERO),
        Collider2d::polyline([Vec2::X, Vec2::ZERO, Vec2::ZERO]),
        Collider2d::convex_polygon([Vec2::X, Vec2::ZERO, Vec2::NEG_X]),
    ] {
        assert_eq!(
            CompoundCollider2d::from_parts([local.into(), part(0.0, 0.0, shape)]),
            Err(PhysicsError2d::InvalidCollider)
        );
    }
}

#[test]
fn one_way_compound_sweeps_reach_the_local_front_below_the_highest_point() {
    use std::f32::consts::FRAC_PI_6;
    let config = PlatformerConfig::default();
    let platformer = PlatformerCharacter::new(Collider2d::circle(0.25), config).unwrap();
    let top_down = TopDownCharacter::new(Collider2d::circle(0.25), config.margin).unwrap();
    let gap = 0.25 + config.margin;
    for (platform, start, landing_y) in [
        (
            part(0.0, FRAC_PI_6, Collider2d::rect(Vec2::new(6.0, 0.2))),
            Vec2::Y,
            (gap + 0.1) / FRAC_PI_6.cos(),
        ),
        (
            part(
                0.0,
                0.0,
                Collider2d::segment(Vec2::new(-3.0, -1.5), Vec2::new(3.0, 1.5)),
            ),
            Vec2::Y,
            gap * 1.25_f32.sqrt(),
        ),
        (
            part(0.0, 0.0, Collider2d::circle(2.0)),
            Vec2::new(1.25, 2.1),
            ((2.0 + gap).powi(2) - 1.25_f32.powi(2)).sqrt(),
        ),
    ] {
        let mut app = physics_app();
        let compound = CompoundCollider2d::from_parts([platform.clone()]).unwrap();
        app.world_mut()
            .unwrap()
            .spawn((compound, OneWayCollider2d::default()));
        advance(&mut app, 1);
        let world = physics(&app);
        for (position, travel) in [
            (start, -Vec2::Y * 5.0),
            (start - Vec2::Y * 5.0, Vec2::Y * 5.0),
        ] {
            let pose = PhysicsPose2d::new(position, 0.0);
            let movement = world
                .move_platformer(&platformer, pose, travel, STEP, Default::default())
                .unwrap();
            let slide = world
                .move_top_down_character(&top_down, pose, travel, STEP, None)
                .unwrap();
            assert_eq!(
                movement.grounded,
                travel.y < 0.0,
                "{platform:?}: {movement:?}"
            );
            for (translation, count) in [
                (movement.translation, movement.collision_count),
                (slide.translation, slide.collision_count),
            ] {
                if travel.y < 0.0 {
                    assert!(
                        count > 0 && (position.y + translation.y - landing_y).abs() < 0.002,
                        "{platform:?}: {translation:?}, expected height {landing_y}"
                    );
                } else {
                    assert_eq!(translation, travel);
                    assert_eq!(count, 0);
                }
            }
        }
    }
}

#[test]
fn compound_edges_must_survive_insertion_replacement_and_pose_edits() {
    for edge in [
        Collider2d::segment(Vec2::ZERO, Vec2::X * 0.01),
        Collider2d::polyline([Vec2::ZERO, Vec2::X * 0.01, Vec2::Y]),
    ] {
        let mut app = physics_app();
        let far = Transform::from_xy(1_000_000.0, 0.0);
        let compound = CompoundCollider2d::from_parts([
            part(0.0, 0.0, Collider2d::circle(2.0)),
            part(4.0, 0.0, edge),
        ])
        .unwrap();
        let world = app.world_mut().unwrap();
        let inserted = world.spawn((compound.clone(), far)).id();
        let moved = world.spawn(compound.clone()).id();
        let replacement = world
            .spawn((
                far,
                CompoundCollider2d::from_parts([part(0.0, 0.0, Collider2d::circle(1.0))]).unwrap(),
            ))
            .id();
        advance(&mut app, 1);
        assert_eq!(
            physics(&app).body_error(inserted),
            Some(PhysicsError2d::InvalidCollider)
        );
        assert!(physics(&app).body_pose(moved).is_some());
        assert!(physics(&app).body_pose(replacement).is_some());
        let world = app.world_mut().unwrap();
        world.entity_mut(moved).insert(far);
        world.entity_mut(replacement).insert(compound);
        advance(&mut app, 1);
        for entity in [moved, replacement] {
            assert_eq!(
                physics(&app).body_error(entity),
                Some(PhysicsError2d::InvalidCollider)
            );
            assert!(physics(&app).body_pose(entity).is_none());
        }
    }
}

#[test]
fn line_compounds_support_flat_bounds_and_require_a_nondynamic_body() {
    let mut app = physics_app();
    let line = CompoundCollider2d::from_parts([
        part(
            0.0,
            0.0,
            Collider2d::polyline([Vec2::NEG_X, Vec2::ZERO, Vec2::X]),
        ),
        part(2.0, 0.0, Collider2d::segment(Vec2::ZERO, Vec2::X)),
    ])
    .unwrap();
    let world = app.world_mut().unwrap();
    let wall = world.spawn(line.clone()).id();
    let invalid = world.spawn((RigidBody2d::Dynamic, line)).id();
    advance(&mut app, 1);
    assert_eq!(
        physics(&app).body_error(invalid),
        Some(PhysicsError2d::MasslessDynamicCollider)
    );
    for x in [-0.5, 0.5, 2.5] {
        let hit = physics(&app)
            .cast_ray(Vec2::new(x, 1.0), Vec2::NEG_Y, 2.0, Default::default())
            .unwrap()
            .unwrap();
        assert_eq!(hit.entity, wall);
    }
}

#[test]
fn compound_mass_and_inertia_include_offsets_and_ignore_massless_edges() {
    let mut app = physics_app();
    // Two disks of mass one, each with I = 1/2 + 2² about the combined center.
    let shape = CompoundCollider2d::from_parts([
        part(-2.0, 0.0, Collider2d::circle(1.0)),
        part(2.0, 0.0, Collider2d::circle(1.0)),
        part(5.0, 0.0, Collider2d::segment(Vec2::ZERO, Vec2::X)),
    ])
    .unwrap();
    let body = app
        .world_mut()
        .unwrap()
        .spawn((
            RigidBody2d::Dynamic,
            shape,
            MassProperties2d::density(std::f32::consts::FRAC_1_PI),
            Velocity2d::default(),
            ExternalImpulse2d {
                impulse: Vec2::X * 2.0,
                torque_impulse: 9.0,
            },
        ))
        .id();
    advance(&mut app, 1);
    let velocity = app.world().get::<Velocity2d>(body).unwrap();
    assert!(velocity.linear.abs_diff_eq(Vec2::X, 1e-5));
    assert!((velocity.angular - 1.0).abs() < 1e-5);
}

#[test]
fn compound_solid_and_sensor_contacts_casts_and_character_sweeps() {
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let wall = world.spawn(compound()).id();
    let sensor = world.spawn((compound(), Sensor2d)).id();
    let actor = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(0.5),
            Transform::from_xy(0.9, 0.0),
        ))
        .id();
    advance(&mut app, 1);
    let physics = physics(&app);
    let geometry = physics
        .compound_colliders()
        .find(|g| g.entity == wall)
        .unwrap();
    assert_eq!(geometry.parts(), compound().parts());
    let contacts = physics.contacts_with(actor);
    for (other, is_sensor) in [(wall, false), (sensor, true)] {
        assert!(
            contacts
                .iter()
                .any(|c| (c.a == other || c.b == other) && c.is_sensor == is_sensor)
        );
    }
    let filter = PhysicsQueryFilter2d::default();
    for (x, height) in [(0.0, 2.0), (3.0, 0.75), (6.0, 1.5), (9.0, 1.0)] {
        let hit = physics
            .cast_ray(Vec2::new(x, 4.0), Vec2::NEG_Y, 5.0, filter)
            .unwrap()
            .unwrap();
        assert_eq!(hit.entity, wall);
        assert!((hit.point.y - height).abs() < 1e-4);
    }
    let pose = PhysicsPose2d::new(Vec2::new(-3.0, 1.5), 0.0);
    let travel = Vec2::X * 5.0;
    let ball = Collider2d::circle(0.25);
    let hit = physics
        .cast_shape(ball.clone(), pose, travel, filter)
        .unwrap()
        .unwrap();
    assert_eq!(hit.entity, wall);
    assert!((hit.fraction - 0.45).abs() < 0.001);
    let controller = TopDownCharacter::new(ball, 0.01).unwrap();
    let movement = physics
        .move_top_down_character(&controller, pose, travel, STEP, None)
        .unwrap();
    assert!(movement.collision_count > 0);
    assert!((movement.translation.x - 2.24).abs() < 0.02);
}

fn motor(target_pos: f32) -> JointMotor2d {
    JointMotor2d {
        target_pos,
        target_vel: 0.0,
        stiffness: 180.0,
        damping: 25.0,
        max_force: 100.0,
    }
}

fn drive(app: &mut App, kind: JointKind2d) -> (Entity, Entity, Entity) {
    let world = app.world_mut().unwrap();
    let anchor = world.spawn(RigidBody2d::Static).id();
    let body = world
        .spawn((
            RigidBody2d::Dynamic,
            Collider2d::circle(1.0),
            MassProperties2d::mass(2.0),
            Velocity2d::default(),
        ))
        .id();
    let owner = world.spawn(Joint2d::new(anchor, body, kind)).id();
    (anchor, body, owner)
}

#[test]
fn revolute_motor_wraps_full_turns_and_crosses_pi_but_slider_keeps_distance() {
    use std::f32::consts::{PI, TAU};
    for (target, direction) in [
        (0.0, 0.0),
        (TAU, 0.0),
        (-TAU, 0.0),
        (2.0 * TAU, 0.0),
        (-2.0 * TAU, 0.0),
        (PI + 0.125, -1.0),
        (-PI - 0.125, 1.0),
    ] {
        let mut app = physics_app();
        let (_, body, owner) = drive(&mut app, JointKind2d::Revolute { limits: None });
        app.world_mut()
            .unwrap()
            .entity_mut(owner)
            .insert(motor(target));
        advance(&mut app, 1);
        let angular = app.world().get::<Velocity2d>(body).unwrap().angular;
        if direction != 0.0 {
            assert!(angular * direction > 0.0, "{target}: {angular}");
        } else {
            assert_eq!(angular, 0.0, "{target}");
        }
    }
    let mut app = physics_app();
    let (_, body, owner) = drive(&mut app, JointKind2d::Prismatic { limits: None });
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .insert(motor(TAU));
    advance(&mut app, 180);
    assert!((physics(&app).body_pose(body).unwrap().translation.x - TAU).abs() < 0.002);
}

#[test]
fn live_motor_caps_torque_retargets_and_releases_the_hinge() {
    let mut app = physics_app();
    let (_, body, owner) = drive(&mut app, JointKind2d::Revolute { limits: None });
    advance(&mut app, 1);
    let velocity = |app: &App| app.world().get::<Velocity2d>(body).unwrap().angular;
    assert_eq!(velocity(&app), 0.0);
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .insert(JointMotor2d {
            target_vel: 2.0,
            stiffness: 0.0,
            max_force: 1.0,
            ..motor(0.0)
        });
    advance(&mut app, 1);
    // A unit-radius disk of mass two has unit inertia.
    assert!((velocity(&app) - 0.01).abs() < 1e-5, "{}", velocity(&app));
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .insert(motor(-0.75));
    advance(&mut app, 125);
    assert!((physics(&app).body_pose(body).unwrap().rotation + 0.75).abs() < 0.002);
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .insert(JointMotor2d {
            target_vel: 2.0,
            stiffness: 0.0,
            ..motor(0.0)
        });
    advance(&mut app, 3);
    let released = velocity(&app);
    assert!(released > 0.1 && released < 1.99);
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .remove::<JointMotor2d>();
    advance(&mut app, 10);
    assert!(physics(&app).contains_joint(owner));
    assert!((velocity(&app) - released).abs() < 1e-5);
}

#[test]
fn slider_motor_follows_the_local_axis_and_respects_limits() {
    let mut app = physics_app();
    let kind = JointKind2d::Prismatic {
        limits: Some([-1.0, 2.0]),
    };
    let (anchor, body, owner) = drive(&mut app, kind);
    let frame = PhysicsPose2d::new(Vec2::ZERO, FRAC_PI_2);
    let joint = Joint2d::new(anchor, body, kind).with_frames(frame, frame);
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .insert((joint, motor(1.5)));
    advance(&mut app, 150);
    assert!(
        physics(&app)
            .body_pose(body)
            .unwrap()
            .translation
            .abs_diff_eq(Vec2::Y * 1.5, 0.002)
    );
    app.world_mut()
        .unwrap()
        .entity_mut(owner)
        .insert(motor(-2.0));
    advance(&mut app, 150);
    assert!(
        physics(&app)
            .body_pose(body)
            .unwrap()
            .translation
            .abs_diff_eq(Vec2::NEG_Y, 0.01)
    );
}

#[test]
fn invalid_motors_retire_the_joint_and_recover_on_correction() {
    let mut app = physics_app();
    let (anchor, body, owner) = drive(&mut app, JointKind2d::Revolute { limits: None });
    let valid = motor(0.5);
    let hinge = Joint2d::revolute(anchor, body);
    app.world_mut().unwrap().entity_mut(owner).insert(valid);
    advance(&mut app, 1);
    assert!(physics(&app).contains_joint(owner));
    let spring = JointKind2d::Spring {
        rest_length: 1.0,
        stiffness: 1.0,
        damping: 0.0,
    };
    for (joint, bad) in [
        (Joint2d::fixed(anchor, body), valid),
        (Joint2d::new(anchor, body, spring), valid),
        (
            hinge,
            JointMotor2d {
                target_pos: f32::NAN,
                ..valid
            },
        ),
        (
            hinge,
            JointMotor2d {
                target_vel: f32::INFINITY,
                ..valid
            },
        ),
        (
            hinge,
            JointMotor2d {
                stiffness: -1.0,
                ..valid
            },
        ),
        (
            hinge,
            JointMotor2d {
                damping: f32::NAN,
                ..valid
            },
        ),
        (
            hinge,
            JointMotor2d {
                max_force: -1.0,
                ..valid
            },
        ),
    ] {
        app.world_mut()
            .unwrap()
            .entity_mut(owner)
            .insert((joint, bad));
        advance(&mut app, 1);
        assert!(!physics(&app).contains_joint(owner));
        assert_eq!(
            physics(&app).joint_error(owner),
            Some(PhysicsError2d::InvalidJoint)
        );
    }
    app.world_mut().unwrap().entity_mut(owner).insert(valid);
    advance(&mut app, 1);
    assert!(physics(&app).contains_joint(owner));
    assert_eq!(physics(&app).joint_error(owner), None);
}

fn replay(app: &mut App, entities: [Entity; 3]) -> Vec<Vec<u8>> {
    let [_, body, owner] = entities;
    let mut frames = Vec::new();
    for tick in 0..30 {
        if tick == 8 {
            app.world_mut()
                .unwrap()
                .entity_mut(owner)
                .insert(motor(-0.5));
        }
        if tick == 18 {
            app.world_mut()
                .unwrap()
                .entity_mut(owner)
                .remove::<JointMotor2d>();
        }
        advance(app, 1);
        let ordinal = |e| entities.iter().position(|&id| id == e).map(|i| i as u64);
        let mut bytes = FixedBytes::new(&ordinal);
        app.encode_fixed_checkpoints(&entities, &mut bytes);
        physics(app).encode_solver_state(&entities, &mut bytes);
        let pose = physics(app).body_pose(body).unwrap();
        let velocity = app.world().get::<Velocity2d>(body).unwrap();
        for value in [
            pose.translation.x,
            pose.translation.y,
            pose.rotation,
            velocity.linear.x,
            velocity.linear.y,
            velocity.angular,
        ] {
            bytes.u64(value.to_bits().into());
        }
        frames.push(bytes.try_finish().unwrap());
    }
    frames
}

#[test]
fn checkpoint_restores_compound_and_motor_edits_with_exact_solver_replay() {
    for kind in [
        JointKind2d::Revolute { limits: None },
        JointKind2d::Prismatic { limits: None },
    ] {
        let mut app = physics_app();
        let (anchor, body, owner) = drive(&mut app, kind);
        let world = app.world_mut().unwrap();
        world
            .entity_mut(body)
            .remove::<Collider2d>()
            .insert(compound());
        world.entity_mut(owner).insert(motor(1.0));
        advance(&mut app, 12);
        assert_eq!(physics(&app).body_error(body), None);
        let world = app.world();
        let inputs = (
            *world.get::<Transform>(body).unwrap(),
            *world.get::<Velocity2d>(body).unwrap(),
        );
        assert!(inputs.1.linear.length() + inputs.1.angular.abs() > 0.01);
        let timeline = app.capture_fixed_timeline().unwrap();
        let checkpoint = physics(&app).capture_checkpoint();
        let entities = [anchor, body, owner];
        let expected = replay(&mut app, entities);
        assert!(app.world().get::<JointMotor2d>(owner).is_none());
        app.world_mut().unwrap().entity_mut(body).insert(
            CompoundCollider2d::from_parts([part(1.0, 0.0, Collider2d::circle(1.0))]).unwrap(),
        );
        advance(&mut app, 1);
        app.restore_fixed_timeline(&timeline).unwrap();
        let world = app.world_mut().unwrap();
        assert_eq!(world.get::<CompoundCollider2d>(body), Some(&compound()));
        assert_eq!(world.get::<JointMotor2d>(owner), Some(&motor(1.0)));
        world.entity_mut(body).insert(inputs);
        world
            .resource_mut::<PhysicsWorld2d>()
            .restore_checkpoint(&checkpoint);
        for (tick, (actual, expected)) in
            replay(&mut app, entities).iter().zip(&expected).enumerate()
        {
            assert!(
                actual == expected,
                "{kind:?} diverged at replay tick {tick}"
            );
        }
    }
}

#[test]
fn compound_aabb_keeps_asymmetric_and_wide_span_endpoints() {
    for max in [1.9, 8192.0, 131072.0, 2_097_152.0] {
        let mut app = physics_app();
        let compound = CompoundCollider2d::from_parts([
            part(0.0, 0.0, Collider2d::circle(0.1)),
            part(max - 0.5, 0.0, Collider2d::circle(0.5)),
        ])
        .unwrap();
        let entity = app.world_mut().unwrap().spawn(compound).id();
        advance(&mut app, 1);
        for x in [-0.1, max] {
            let point = Vec2::X * x;
            assert_eq!(
                physics(&app)
                    .overlap_aabb(point, point, Default::default())
                    .unwrap(),
                [entity],
                "{max}"
            );
        }
        let outside = Vec2::X * (-0.1_f32).next_down();
        assert!(
            physics(&app)
                .overlap_aabb(outside, outside, Default::default())
                .unwrap()
                .is_empty()
        );
        app.world_mut()
            .unwrap()
            .entity_mut(entity)
            .insert(Transform {
                rotation: nara_core::Quat::from_rotation_z(FRAC_PI_2),
                ..Default::default()
            });
        advance(&mut app, 1);
        let point = Vec2::NEG_Y * 0.1;
        assert_eq!(
            physics(&app)
                .overlap_aabb(point, point, Default::default())
                .unwrap(),
            [entity],
            "rotated {max}"
        );
    }
}

#[test]
fn aabb_uses_closed_collider_bounds_and_orders_filtered_hits_by_identity() {
    use nara_scene::EntityIdentity;
    let mut app = physics_app();
    let world = app.world_mut().unwrap();
    let [high, low] = [
        "0193f990-1111-7000-8000-000000000002",
        "0193f990-1111-7000-8000-000000000001",
    ]
    .map(|id| EntityIdentity(id.parse().unwrap()));
    let ball = Collider2d::circle(1.0);
    let a = world
        .spawn((ball.clone(), high, CollisionGroups2d::new(1, 4)))
        .id();
    let b = world
        .spawn((ball.clone(), low, CollisionGroups2d::new(2, 8)))
        .id();
    let sensor = world.spawn((ball.clone(), Sensor2d)).id();
    world.spawn((
        ball,
        Transform::from_translation((Vec2::X * 6.0).extend(0.0)),
    ));
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld2d>();
    let filter = PhysicsQueryFilter2d::default();
    // The corner lies on both bounding boxes and outside both round shapes.
    let corner = Vec2::ONE;
    assert!(
        physics
            .colliders_at_point(corner, filter)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        physics.overlap_aabb(corner, corner, filter).unwrap(),
        [b, a]
    );
    let sensors = PhysicsQueryFilter2d {
        include_sensors: true,
        ..filter
    };
    let mut hits = vec![sensor];
    physics
        .overlap_aabb_into(-corner, corner, sensors, &mut hits)
        .unwrap();
    assert_eq!(hits, [b, a, sensor]);
    let excluded = PhysicsQueryFilter2d {
        exclude: Some(a),
        exclude_entities: [None, Some(b), None, None],
        ..sensors
    };
    assert_eq!(
        physics.overlap_aabb(-corner, corner, excluded).unwrap(),
        [sensor]
    );
    for (groups, expected) in [
        (CollisionGroups2d::new(4, 3), vec![a]),
        (CollisionGroups2d::new(12, 2), vec![b]),
        (CollisionGroups2d::new(4, 2), vec![]),
    ] {
        let grouped = PhysicsQueryFilter2d {
            groups: Some(groups),
            ..filter
        };
        assert_eq!(
            physics.overlap_aabb(-corner, corner, grouped).unwrap(),
            expected
        );
    }
    physics
        .overlap_aabb_into(Vec2::splat(1.0001), Vec2::splat(2.0), sensors, &mut hits)
        .unwrap();
    assert!(hits.is_empty());
    for (min, max) in [
        (Vec2::Y, Vec2::ZERO),
        (Vec2::splat(f32::NAN), corner),
        (-corner, Vec2::splat(f32::INFINITY)),
        (Vec2::splat(f32::NEG_INFINITY), corner),
    ] {
        assert_eq!(
            physics.overlap_aabb(min, max, filter),
            Err(PhysicsError2d::InvalidQueryBounds)
        );
    }
}

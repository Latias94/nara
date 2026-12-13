use std::time::Duration;

use nara_app::{App, FixedTime};
use nara_core::{Quat, Vec3};
use nara_physics3d::{
    CharacterConfig3d, CharacterController3d, CharacterJumpTimers3d, CharacterMotor3d,
    CharacterState3d, Collider3d, ColliderOffset3d, Physics3dPlugin, PhysicsPose3d,
    PhysicsQueryFilter3d, PhysicsWorld3d, RigidBody3d, Velocity3d,
};
use nara_scene::spatial::Transform3d;

const STEP: Duration = FixedTime::DEFAULT_TIMESTEP;
const BALL: Collider3d = Collider3d::Sphere { radius: 0.5 };

fn app() -> App {
    let mut app = App::new();
    app.add_plugin(Physics3dPlugin).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::ZERO)
        .unwrap();
    app
}

fn cuboid(x: f32, y: f32, z: f32) -> Collider3d {
    Collider3d::Cuboid {
        half_extents: Vec3::new(x, y, z),
    }
}

#[test]
fn movement_reports_support_wall_and_ceiling_geometry() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let ground = world
        .spawn((cuboid(5.0, 0.5, 5.0), Transform3d::from_xyz(0.0, -0.5, 0.0)))
        .id();
    let wall = world
        .spawn((cuboid(0.5, 2.0, 5.0), Transform3d::from_xyz(2.5, 2.0, 0.0)))
        .id();
    let ceiling = world
        .spawn((cuboid(5.0, 0.5, 5.0), Transform3d::from_xyz(0.0, 3.5, 0.0)))
        .id();
    app.step_fixed(STEP).unwrap();
    let physics = app.world().resource::<PhysicsWorld3d>();
    let controller = CharacterController3d::new(&BALL, CharacterConfig3d::default()).unwrap();
    let at = PhysicsPose3d::new(Vec3::Y * 0.52, Quat::IDENTITY);
    let grounded = physics
        .move_character(
            &controller,
            at,
            Vec3::new(3.0, -0.25, 0.0),
            STEP,
            PhysicsQueryFilter3d::default(),
        )
        .unwrap();
    assert!(grounded.grounded && !grounded.hit_ceiling, "{grounded:?}");
    assert_eq!(grounded.ground_entity, Some(ground));
    assert_eq!(grounded.wall_entity, Some(wall));
    assert!(grounded.ground_normal.unwrap().abs_diff_eq(Vec3::Y, 1.0e-4));
    assert!(
        grounded
            .wall_normal
            .unwrap()
            .abs_diff_eq(Vec3::NEG_X, 1.0e-4),
        "{grounded:?}"
    );
    assert!(grounded.slope_angle.unwrap().abs() < 1.0e-4);

    let jumped = physics
        .move_character(
            &controller,
            at,
            Vec3::Y * 4.0,
            STEP,
            PhysicsQueryFilter3d::default(),
        )
        .unwrap();
    assert!(jumped.hit_ceiling && !jumped.grounded, "{jumped:?}");
    assert_eq!(jumped.ceiling_entity, Some(ceiling));
    assert!(
        jumped
            .ceiling_normal
            .unwrap()
            .abs_diff_eq(Vec3::NEG_Y, 1.0e-4),
        "{jumped:?}"
    );
}

#[test]
fn an_idle_character_reports_angle_on_a_rotated_slope() {
    let mut app = app();
    let angle = 0.35;
    let rotation = Quat::from_rotation_z(angle);
    let normal = rotation * Vec3::Y;
    let ramp = app
        .world_mut()
        .unwrap()
        .spawn((cuboid(5.0, 0.5, 5.0), Transform3d::from_rotation(rotation)))
        .id();
    app.step_fixed(STEP).unwrap();
    let controller = CharacterController3d::new(&BALL, CharacterConfig3d::default()).unwrap();
    let movement = app
        .world()
        .resource::<PhysicsWorld3d>()
        .move_character(
            &controller,
            PhysicsPose3d::new(normal * 1.01, Quat::IDENTITY),
            Vec3::ZERO,
            STEP,
            PhysicsQueryFilter3d::default(),
        )
        .unwrap();
    assert_eq!(movement.ground_entity, Some(ramp));
    assert!(movement.ground_normal.unwrap().abs_diff_eq(normal, 1.0e-4));
    assert!((movement.slope_angle.unwrap() - angle).abs() < 1.0e-4);
}

#[test]
fn idle_characters_follow_kinematic_and_dynamic_platforms() {
    for kind in [RigidBody3d::KinematicPosition, RigidBody3d::Dynamic] {
        let mut app = app();
        let platform = app
            .world_mut()
            .unwrap()
            .spawn((
                kind,
                cuboid(4.0, 0.5, 4.0),
                Transform3d::from_xyz(0.0, -0.5, 0.0),
                Velocity3d {
                    linear: Vec3::new(1.0, -0.75, 0.0),
                    angular: Vec3::ZERO,
                },
            ))
            .id();
        app.step_fixed(STEP).unwrap();
        if kind == RigidBody3d::KinematicPosition {
            app.world_mut()
                .unwrap()
                .get_mut::<Transform3d>(platform)
                .unwrap()
                .translation += Vec3::new(1.0, -0.75, 0.0) * STEP.as_secs_f32();
        }
        app.step_fixed(STEP).unwrap();
        let physics = app.world().resource::<PhysicsWorld3d>();
        let start = physics.body_pose(platform).unwrap().translation + Vec3::Y * 1.01;
        let controller = CharacterController3d::new(&BALL, CharacterConfig3d::default()).unwrap();
        let movement = physics
            .move_character(
                &controller,
                PhysicsPose3d::new(start, Quat::IDENTITY),
                Vec3::ZERO,
                STEP,
                PhysicsQueryFilter3d::default(),
            )
            .unwrap();
        let expected = Vec3::new(1.0, -0.75, 0.0) * STEP.as_secs_f32();
        assert_eq!(movement.ground_entity, Some(platform), "{movement:?}");
        assert!(
            movement.ground_carry.abs_diff_eq(expected, 2.0e-4),
            "{movement:?}"
        );
        assert!(
            movement.translation.abs_diff_eq(expected, 2.0e-4),
            "{movement:?}"
        );
    }
}

#[test]
fn dynamic_boxes_only_receive_impulses_from_opted_in_mutating_sweeps() {
    for push in [false, true] {
        let mut app = app();
        let block = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody3d::Dynamic,
                cuboid(0.5, 0.5, 0.5),
                Transform3d::from_xyz(1.5, 0.0, 0.0),
                Velocity3d::default(),
            ))
            .id();
        app.step_fixed(STEP).unwrap();
        let controller = CharacterController3d::new(
            &BALL,
            CharacterConfig3d {
                push_dynamic_bodies: push,
                character_mass: Some(2.0),
                ..Default::default()
            },
        )
        .unwrap();
        let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
        let filter = PhysicsQueryFilter3d::default();
        let pure = physics
            .move_character(
                &controller,
                PhysicsPose3d::IDENTITY,
                Vec3::X * 2.0,
                STEP,
                filter,
            )
            .unwrap();
        let movement = physics
            .move_character_and_push(
                &controller,
                PhysicsPose3d::IDENTITY,
                Vec3::X * 2.0,
                STEP,
                filter,
            )
            .unwrap();
        assert_eq!(pure, movement);
        assert_eq!(movement.wall_entity, Some(block));
        app.step_fixed(STEP).unwrap();
        let velocity = app.world().get::<Velocity3d>(block).unwrap().linear.x;
        assert_eq!(velocity > 0.1, push, "{velocity}");
    }
}

#[test]
fn ecs_motor_moves_and_publishes_ground_support() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let floor = world
        .spawn((
            cuboid(10.0, 0.5, 10.0),
            Transform3d::from_xyz(0.0, -0.5, 0.0),
        ))
        .id();
    let actor = world
        .spawn((
            CharacterController3d::new(&BALL, CharacterConfig3d::default()).unwrap(),
            CharacterMotor3d::default(),
            BALL,
            Transform3d::from_xyz(0.0, 0.52, 0.0),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<CharacterMotor3d>(actor)
        .unwrap()
        .velocity = Vec3::X * 3.0;
    app.step_fixed(STEP).unwrap();
    let world = app.world();
    let movement = world
        .get::<CharacterState3d>(actor)
        .unwrap()
        .movement
        .unwrap()
        .unwrap();
    assert_eq!(movement.ground_entity, Some(floor));
    assert!(
        movement
            .translation
            .abs_diff_eq(Vec3::X * 3.0 * STEP.as_secs_f32(), 1.0e-4)
    );
    assert!(
        world
            .resource::<PhysicsWorld3d>()
            .body_pose(actor)
            .unwrap()
            .translation
            .x
            > 0.04
    );
}

#[test]
fn motor_derives_its_shape_and_lands_with_gravity_and_a_collider_offset() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::NEG_Y * 9.81)
        .unwrap();
    let floor = world
        .spawn((cuboid(4.0, 0.5, 4.0), Transform3d::from_xyz(0.0, -0.5, 0.0)))
        .id();
    let actor = world
        .spawn((
            BALL,
            ColliderOffset3d(PhysicsPose3d::new(Vec3::Y * 0.25, Quat::IDENTITY)),
            CharacterMotor3d::default().with_gravity_scale(1.0),
            Transform3d::from_xyz(0.0, 2.0, 0.0),
            CharacterJumpTimers3d::new(STEP, STEP),
        ))
        .id();
    assert!(world.get::<CharacterController3d>(actor).is_none());
    assert_eq!(
        world.get::<RigidBody3d>(actor),
        Some(&RigidBody3d::KinematicPosition)
    );
    for _ in 0..90 {
        app.step_fixed(STEP).unwrap();
    }
    let movement = app
        .world()
        .get::<CharacterState3d>(actor)
        .unwrap()
        .movement
        .unwrap()
        .unwrap();
    assert!(movement.grounded);
    assert_eq!(movement.ground_entity, Some(floor));
    let body = app
        .world()
        .resource::<PhysicsWorld3d>()
        .body_pose(actor)
        .unwrap();
    assert!(
        (body.translation.y - 0.25).abs() < 0.035,
        "offset sphere rests at {body:?}"
    );
}

#[test]
fn grounded_jump_impulse_composes_with_motor_gravity() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<PhysicsWorld3d>()
        .set_gravity(Vec3::NEG_Y * 9.81)
        .unwrap();
    let floor = world
        .spawn((cuboid(4.0, 0.5, 4.0), Transform3d::from_xyz(0.0, -0.5, 0.0)))
        .id();
    let actor = world
        .spawn((
            BALL,
            CharacterMotor3d::default().with_gravity_scale(1.0),
            Transform3d::from_xyz(0.0, 0.52, 0.0),
        ))
        .id();
    for _ in 0..10 {
        app.step_fixed(STEP).unwrap();
    }
    let height = |app: &App| {
        app.world()
            .resource::<PhysicsWorld3d>()
            .body_pose(actor)
            .unwrap()
            .translation
            .y
    };
    let resting_height = height(&app);
    let world = app.world_mut().unwrap();
    let mut state = world.get_mut::<CharacterState3d>(actor).unwrap();
    assert_eq!(state.movement.unwrap().unwrap().ground_entity, Some(floor));
    assert!(state.gravity_velocity().length() < 1e-4);
    state.set_gravity_velocity(Vec3::Y);
    state.add_gravity_impulse(Vec3::Y * 4.0);
    assert_eq!(state.gravity_velocity(), Vec3::Y * 5.0);
    app.step_fixed(STEP).unwrap();
    let state = app.world().get::<CharacterState3d>(actor).unwrap();
    assert!(!state.movement.unwrap().unwrap().grounded);
    assert!((state.gravity_velocity().y - (5.0 - 9.81 * STEP.as_secs_f32())).abs() < 1e-4);

    let mut apex = height(&app);
    for _ in 0..90 {
        app.step_fixed(STEP).unwrap();
        apex = apex.max(height(&app));
    }
    assert!((1.1..1.35).contains(&(apex - resting_height)));
    assert!((height(&app) - resting_height).abs() < 0.03);
    let state = app.world().get::<CharacterState3d>(actor).unwrap();
    assert_eq!(state.movement.unwrap().unwrap().ground_entity, Some(floor));
    assert!(state.gravity_velocity().length() < 1e-4);
}

#[test]
fn motor_keeps_tangential_gravity_along_floors_and_ceilings() {
    for direction in [-1.0, 1.0] {
        let mut app = app();
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<PhysicsWorld3d>()
            .set_gravity(Vec3::new(3.0, direction * 9.81, 0.0))
            .unwrap();
        let surface = world
            .spawn((
                cuboid(4.0, 0.5, 4.0),
                Transform3d::from_xyz(0.0, 0.5 * direction, 0.0),
            ))
            .id();
        let actor = world
            .spawn((
                BALL,
                CharacterMotor3d::default().with_gravity_scale(1.0),
                Transform3d::from_xyz(0.0, -0.6 * direction, 0.0),
            ))
            .id();
        for _ in 0..40 {
            app.step_fixed(STEP).unwrap();
        }
        let world = app.world();
        let movement = world
            .get::<CharacterState3d>(actor)
            .unwrap()
            .movement
            .unwrap()
            .unwrap();
        if direction < 0.0 {
            assert_eq!(movement.ground_entity, Some(surface));
        } else {
            assert!(movement.hit_ceiling);
        }
        let position = world.get::<Transform3d>(actor).unwrap().translation;
        assert!(
            position.x > 0.5,
            "tangential gravity stopped at {position:?}"
        );
    }
}

#[test]
fn jumps_use_coyote_and_buffer_windows_once() {
    let step = Duration::from_millis(10);
    let mut timers = CharacterJumpTimers3d::new(step * 3, step * 3);
    assert!(!timers.tick(step, true, false));
    assert!(timers.tick(step, false, true));
    assert!(!timers.tick(step, false, true));
    assert!(timers.tick(step, true, false));
    assert!(!timers.tick(step, true, false));
    assert!(!timers.tick(step * 3, false, true));
    assert!(!timers.tick(step * 3, true, false));
}

#[test]
fn grounded_capsule_walks_smoothly_across_flat_trimesh_with_gravity() {
    let mut app = app();
    let (x, y, z) = (3.6_f32, 0.2_f32, 6.5_f32);
    app.world_mut().unwrap().spawn((
        Collider3d::TriMesh {
            vertices: [
                Vec3::new(-x, y, -z),
                Vec3::new(x, y, -z),
                Vec3::new(x, y, z),
                Vec3::new(-x, y, z),
            ]
            .into(),
            indices: [[0, 2, 1], [0, 3, 2]].into(),
        },
        Transform3d::from_xyz(0.0, -y, 0.0),
    ));
    app.step_fixed(STEP).unwrap();
    let capsule = Collider3d::CapsuleY {
        half_height: 0.55,
        radius: 0.29,
    };
    let controller = CharacterController3d::new(
        &capsule,
        CharacterConfig3d {
            snap_to_ground: Some(0.06),
            ..Default::default()
        },
    )
    .unwrap();
    let physics = app.world().resource::<PhysicsWorld3d>();
    let dt = STEP.as_secs_f32();
    let mut position = Vec3::new(0.0, 0.86, 4.5);
    let mut vertical_speed = 0.0_f32;
    for tick in 0..60 {
        vertical_speed -= 18.0 * dt;
        let horizontal = if tick >= 17 {
            Vec3::NEG_Z * 4.5
        } else {
            Vec3::ZERO
        };
        let movement = physics
            .move_character(
                &controller,
                PhysicsPose3d::new(position, Quat::IDENTITY),
                (horizontal + Vec3::Y * vertical_speed) * dt,
                STEP,
                PhysicsQueryFilter3d::default(),
            )
            .unwrap();
        position += movement.translation;
        if movement.grounded {
            vertical_speed = 0.0;
        }
        if (8..17).contains(&tick) {
            assert_eq!(
                movement.translation,
                Vec3::ZERO,
                "idle capsule drifted on flat TriMesh on tick {tick}: {movement:?} at {position:?}"
            );
        }
        if tick >= 17 {
            assert!(
                movement.grounded,
                "lost ground on tick {tick}: {movement:?}"
            );
            assert!(
                -movement.translation.z >= 4.5 * dt * 0.95,
                "stalled on flat TriMesh on tick {tick}: {movement:?} at {position:?}"
            );
        }
    }
}

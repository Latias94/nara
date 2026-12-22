use nara_physics3d::{
    Collider3d, CollisionGroups3d, Physics3dPlugin, PhysicsError3d, PhysicsPose3d, PhysicsWorld3d,
    RigidBody3d, Sensor3d,
};

use super::super::{SpringArmCollision3d, SpringArmSweep3d};
use super::*;

#[test]
fn orbit_supplies_direction_and_zoom_to_a_sweeping_spring_arm() {
    let mut app = app();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let target = world.spawn(Transform::IDENTITY).id();
    let wall = world
        .spawn((
            Transform::from_xyz(5.0, 1.0, 0.0),
            Collider3d::Cuboid {
                half_extents: Vec3::new(0.25, 1.0, 1.0),
            },
        ))
        .id();
    let camera = world
        .spawn((
            Camera::pbr_3d(),
            OrbitCamera3d::default()
                .with_input_seat(None)
                .with_angles(std::f32::consts::FRAC_PI_2, 0.0)
                .with_distance(8.0),
            SpringArm3d::default()
                .with_pivot_offset(Vec3::Y)
                .with_extension_damping(2.0)
                .with_collision(SpringArmSweep3d::default()),
            CameraFollowTarget(target),
        ))
        .id();
    app.step_fixed(STEP).unwrap();
    let blocked = camera_at(&app, camera);
    assert_vec(blocked.translation, Vec3::new(4.45, 1.0, 0.0));
    assert_vec(blocked.forward(), Vec3::NEG_X);

    app.world_mut().unwrap().despawn(wall);
    app.step_fixed(STEP).unwrap();
    let extended = camera_at(&app, camera);
    let expected = 4.45 + (8.0 - 4.45) * -(-2.0 * STEP.as_secs_f32()).exp_m1();
    assert_vec(extended.translation, Vec3::new(expected, 1.0, 0.0));
    assert_vec(extended.forward(), Vec3::NEG_X);
}

#[test]
fn spring_cast_filters_and_shortens_immediately_as_contact_moves() {
    const ARM: f32 = 8.0;
    let mut app = app();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let player = world
        .spawn((Transform::default(), Collider3d::Sphere { radius: 0.75 }))
        .id();
    world.spawn((
        Transform::from_translation(Vec3::Z),
        Collider3d::Sphere { radius: 0.3 },
        Sensor3d,
    ));
    world.spawn((
        Transform::from_translation(Vec3::Z * 2.0),
        Collider3d::Sphere { radius: 0.3 },
        CollisionGroups3d::new(4, 1),
    ));
    let wall = world
        .spawn((
            Transform::from_translation(Vec3::Z * 5.0),
            Collider3d::Cuboid {
                half_extents: Vec3::new(3.0, 3.0, 0.25),
            },
            CollisionGroups3d::new(2, 1),
        ))
        .id();
    let mut arm = SpringArm3d::new(Vec3::Z * ARM);
    arm.extension_damping = 2.0;
    arm.collision = Some(SpringArmSweep3d {
        radius: 0.25,
        padding: 0.1,
    });
    let mut collision = SpringArmCollision3d::default();
    collision.filter.groups = Some(CollisionGroups3d::new(1, 2));
    let camera = world
        .spawn((Camera::pbr_3d(), arm, CameraFollowTarget(player), collision))
        .id();
    app.step_fixed(STEP).unwrap();
    assert_vec(camera_at(&app, camera).translation, Vec3::Z * 4.4);

    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(wall)
        .unwrap()
        .translation
        .z = 3.0;
    app.update_with_delta(STEP).unwrap();
    assert_vec(camera_at(&app, camera).translation, Vec3::Z * 2.4);

    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(wall)
        .unwrap()
        .translation
        .z = 0.1;
    app.step_fixed(STEP).unwrap();
    let pose = camera_at(&app, camera);
    assert_vec(pose.translation, Vec3::ZERO);
    assert_vec(pose.orientation() * Vec3::NEG_Z, Vec3::NEG_Z);

    app.world_mut().unwrap().despawn(wall);
    app.step_fixed(STEP).unwrap();
    let recovered = camera_at(&app, camera).translation.z;
    assert!((recovered - ARM * (1.0 - (-2.0 * STEP.as_secs_f32()).exp())).abs() < 1e-4);
}

#[test]
fn default_sweep_skips_target_and_descendants_but_hits_the_parent_platform() {
    let mut app = app();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let platform = world
        .spawn((
            RigidBody3d::KinematicPosition,
            Transform::from_translation(Vec3::Z * 4.0),
            Collider3d::Cuboid {
                half_extents: Vec3::new(1.0, 1.0, 0.25),
            },
        ))
        .id();
    let target = world
        .spawn((
            ChildOf(platform),
            Transform::from_translation(Vec3::NEG_Z * 4.0),
            Collider3d::Sphere { radius: 0.5 },
        ))
        .id();
    let joint = world.spawn(ChildOf(target)).id();
    world.spawn((
        ChildOf(joint),
        Transform::from_translation(Vec3::Z * 2.0),
        Collider3d::Sphere { radius: 0.25 },
    ));
    let mut arm = SpringArm3d::new(Vec3::Z * 8.0);
    arm.collision = Some(SpringArmSweep3d::default());
    let camera = world
        .spawn((Camera::pbr_3d(), arm, CameraFollowTarget(target)))
        .id();
    app.step_fixed(STEP).unwrap();
    assert_vec(camera_at(&app, camera).translation, Vec3::Z * 3.45);
}

#[test]
fn player_subtree_skips_capsule_and_sibling_weapon_but_hits_the_scene_wall() {
    let mut app = app();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let scene = world.spawn(Transform::IDENTITY).id();
    let player = world
        .spawn((
            ChildOf(scene),
            Collider3d::CapsuleY {
                half_height: 0.5,
                radius: 0.3,
            },
        ))
        .id();
    let pivot = world.spawn((ChildOf(player), Transform::IDENTITY)).id();
    world.spawn((
        ChildOf(player),
        Transform::from_translation(Vec3::Z * 2.0),
        Collider3d::Sphere { radius: 0.25 },
    ));
    world.spawn((
        ChildOf(scene),
        Transform::from_translation(Vec3::Z * 5.0),
        Collider3d::Cuboid {
            half_extents: Vec3::new(1.0, 1.0, 0.25),
        },
    ));
    let mut arm = SpringArm3d::new(Vec3::Z * 8.0);
    arm.collision = Some(SpringArmSweep3d::default());
    let collision = SpringArmCollision3d {
        exclude_root: Some(player),
        ..Default::default()
    };
    let camera = world
        .spawn((Camera::pbr_3d(), arm, CameraFollowTarget(pivot), collision))
        .id();
    app.step_fixed(STEP).unwrap();
    assert_vec(camera_at(&app, camera).translation, Vec3::Z * 4.45);

    // The single-body override makes the weapon solid again.
    let world = app.world_mut().unwrap();
    world
        .get_mut::<SpringArmCollision3d>(camera)
        .unwrap()
        .filter
        .exclude = Some(player);
    app.step_fixed(STEP).unwrap();
    assert_vec(camera_at(&app, camera).translation, Vec3::Z * 1.45);
}

#[test]
fn unrelated_cyclic_exclusion_root_leaves_target_collidable() {
    let mut app = app();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let root = world.spawn_empty().id();
    let child = world.spawn(ChildOf(root)).id();
    world.entity_mut(root).insert(ChildOf(child));
    let target = world
        .spawn((
            Transform::from_translation(Vec3::X * 3.0),
            Collider3d::Sphere { radius: 0.3 },
        ))
        .id();
    let mut arm = SpringArm3d::new(Vec3::Z * 8.0);
    arm.collision = Some(SpringArmSweep3d::default());
    let collision = SpringArmCollision3d {
        exclude_root: Some(root),
        ..Default::default()
    };
    let camera = world
        .spawn((Camera::pbr_3d(), arm, CameraFollowTarget(target), collision))
        .id();
    app.step_fixed(STEP).unwrap();
    assert_vec(camera_at(&app, camera).translation, Vec3::X * 3.0);
}

#[test]
fn spring_sweeps_from_the_damped_pivot_not_the_unsmoothed_target() {
    let mut app = app();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let player = world.spawn(Transform::default()).id();
    world.spawn((
        Transform::from_translation(Vec3::Z * 5.0),
        Collider3d::Cuboid {
            half_extents: Vec3::new(0.5, 3.0, 0.25),
        },
    ));
    let mut arm = SpringArm3d::new(Vec3::Z * 8.0);
    arm.follow_damping = 1.0;
    arm.collision = Some(SpringArmSweep3d::default());
    let camera = world
        .spawn((Camera::pbr_3d(), arm, CameraFollowTarget(player)))
        .id();
    app.step_fixed(STEP).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(player)
        .unwrap()
        .translation
        .x = 6.0;
    app.step_fixed(STEP).unwrap();
    let predicted_pivot = 6.0 * (1.0 - (-STEP.as_secs_f32()).exp());
    let camera = camera_at(&app, camera).translation;
    assert!(
        camera.abs_diff_eq(Vec3::new(predicted_pivot, 0.0, 4.45), 0.0005),
        "{camera:?}"
    );
}

#[test]
fn spring_sweeps_from_the_rebased_pivot_and_preserves_extension_damping() {
    let mut app = app();
    app.add_plugin(Physics3dPlugin).unwrap();
    let shift = Vec3::X * 4096.0;
    let world = app.world_mut().unwrap();
    let player = world.spawn(Transform::from_translation(shift)).id();
    let wall = world
        .spawn((
            Transform::from_translation(shift + Vec3::Z * 5.0),
            Collider3d::Cuboid {
                half_extents: Vec3::new(0.5, 3.0, 0.25),
            },
        ))
        .id();
    let mut arm = SpringArm3d::new(Vec3::Z * 8.0);
    arm.follow_damping = 1.0;
    arm.extension_damping = 2.0;
    arm.collision = Some(SpringArmSweep3d::default());
    let camera = world
        .spawn((Camera::pbr_3d(), arm, CameraFollowTarget(player)))
        .id();
    app.step_fixed(STEP).unwrap();
    assert_vec(camera_at(&app, camera).translation, shift + Vec3::Z * 4.45);

    let world = app.world_mut().unwrap();
    world.spawn((FloatingOrigin3d, Transform::from_translation(shift)));
    world.get_mut::<Transform>(player).unwrap().translation.x += 6.0;
    app.step_fixed(STEP).unwrap();
    let follow = -(-STEP.as_secs_f32()).exp_m1();
    let predicted_pivot = 6.0 * follow;
    assert_vec(
        camera_at(&app, camera).translation,
        Vec3::new(predicted_pivot, 0.0, 4.45),
    );

    app.world_mut().unwrap().despawn(wall);
    app.step_fixed(STEP).unwrap();
    let predicted_pivot = predicted_pivot + (6.0 - predicted_pivot) * follow;
    let predicted_distance = 4.45 + (8.0 - 4.45) * -(-2.0 * STEP.as_secs_f32()).exp_m1();
    assert_vec(
        camera_at(&app, camera).translation,
        Vec3::new(predicted_pivot, 0.0, predicted_distance),
    );
}

#[test]
fn invalid_sweep_keeps_the_last_length_and_recovers_when_repaired() {
    let mut app = app();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let target = world.spawn(Transform::IDENTITY).id();
    let wall = world
        .spawn((
            Transform::from_translation(Vec3::Z * 3.0),
            Collider3d::Cuboid {
                half_extents: Vec3::new(1.0, 1.0, 0.25),
            },
        ))
        .id();
    let mut arm = SpringArm3d::new(Vec3::Z * 5.0);
    arm.extension_damping = 0.0;
    arm.collision = Some(SpringArmSweep3d::default());
    let camera = world
        .spawn((Camera::pbr_3d(), arm, CameraFollowTarget(target)))
        .id();
    app.step_fixed(STEP).unwrap();
    let shortened = Vec3::Z * 2.45;
    assert_vec(camera_at(&app, camera).translation, shortened);

    app.world_mut().unwrap().despawn(wall);
    for radius in [0.0, -1.0, f32::NAN, f32::INFINITY] {
        let world = app.world_mut().unwrap();
        let mut arm = world.get_mut::<SpringArm3d>(camera).unwrap();
        arm.collision.as_mut().unwrap().radius = radius;
        app.step_fixed(STEP).unwrap();
        assert_vec(camera_at(&app, camera).translation, shortened);
    }
    app.world_mut()
        .unwrap()
        .get_mut::<SpringArm3d>(camera)
        .unwrap()
        .collision = Some(SpringArmSweep3d::default());
    app.step_fixed(STEP).unwrap();
    assert_vec(camera_at(&app, camera).translation, Vec3::Z * 5.0);
}

#[test]
fn unrepresentable_sphere_bounds_at_a_distant_pivot_do_not_fault_the_rig() {
    let mut app = app();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    // At 2^25, the sphere's radius rounds away on X, but the arm's displacement on Z is exact.
    let pivot = Vec3::X * 33_554_432.0;
    let offset = Vec3::Z * 5.0;
    let target = world.spawn(Transform::from_translation(pivot)).id();
    let mut arm = SpringArm3d::new(offset);
    let collision = SpringArmSweep3d::default();
    arm.collision = Some(collision);
    let camera = world
        .spawn((Camera::pbr_3d(), arm, CameraFollowTarget(target)))
        .id();
    app.step_fixed(STEP).unwrap();
    let sphere = Collider3d::Sphere {
        radius: collision.radius,
    };
    let physics = app.world().resource::<PhysicsWorld3d>();
    let start = PhysicsPose3d::new(pivot, Quat::IDENTITY);
    assert_eq!(
        physics.cast_shape(&sphere, start, offset, Default::default()),
        Err(PhysicsError3d::InvalidCollider)
    );
    assert_vec(camera_at(&app, camera).translation, pivot + offset);
}

#[test]
fn adopted_director_ray_damps_after_a_real_sweep_hit() {
    use crate::{CameraBrain, CameraPresentationPoses, VirtualCamera};
    let mut app = app();
    app.add_plugin(Physics3dPlugin).unwrap();
    let w = app.world_mut().unwrap();
    let pivot = w.spawn(Transform::IDENTITY).id();
    let wall = w
        .spawn((
            Transform::from_xyz(2.55, 0., 0.),
            Collider3d::Cuboid {
                half_extents: Vec3::new(0.25, 1., 1.),
            },
        ))
        .id();
    let eye = w
        .spawn((
            Camera::pbr_3d(),
            CameraBrain::default(),
            CameraFollowTarget(pivot),
            SpringArm3d::default().with_collision(SpringArmSweep3d::default()),
        ))
        .id();
    w.spawn((VirtualCamera::pbr_3d(), Transform::from_xyz(6., 0., 0.)));
    let position = |app: &App| {
        Vec3::from(
            app.world()
                .resource::<CameraPresentationPoses>()
                .get(eye)
                .unwrap()
                .translation,
        )
    };
    let step = Duration::from_secs_f64(1. / 60.);
    app.step_fixed(step).unwrap();
    assert_vec(position(&app), Vec3::X * 2.);
    assert_vec(camera_at(&app, eye).translation, Vec3::Z * 6.);
    app.world_mut().unwrap().despawn(wall);
    app.step_fixed(step).unwrap();
    assert_vec(
        position(&app),
        Vec3::X * (2. + 4. * -(-6_f32 / 60.).exp_m1()),
    );
}

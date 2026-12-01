use nara_physics3d::{Collider3d, CollisionGroups3d, Physics3dPlugin, Sensor3d};

use super::super::SpringArmCollision3d;
use super::*;

#[test]
fn spring_cast_filters_and_shortens_immediately_as_contact_moves() {
    const ARM: f32 = 8.0;
    let mut app = app();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let player = world
        .spawn((Transform3d::default(), Collider3d::Sphere { radius: 0.75 }))
        .id();
    world.spawn((
        Transform3d::from_translation(Vec3::Z),
        Collider3d::Sphere { radius: 0.3 },
        Sensor3d,
    ));
    world.spawn((
        Transform3d::from_translation(Vec3::Z * 2.0),
        Collider3d::Sphere { radius: 0.3 },
        CollisionGroups3d {
            memberships: 4,
            filters: 1,
        },
    ));
    let wall = world
        .spawn((
            Transform3d::from_translation(Vec3::Z * 5.0),
            Collider3d::Cuboid {
                half_extents: Vec3::new(3.0, 3.0, 0.25),
            },
            CollisionGroups3d {
                memberships: 2,
                filters: 1,
            },
        ))
        .id();
    let mut arm = SpringArmCamera3d::new(player, Vec3::Z * ARM);
    arm.extension_damping = 2.0;
    let mut collision = SpringArmCollision3d {
        radius: 0.25,
        padding: 0.1,
        ..Default::default()
    };
    collision.filter.groups = Some(CollisionGroups3d {
        memberships: 1,
        filters: 2,
    });
    arm.collision = Some(collision);
    let camera = world.spawn((Camera3d::default(), arm)).id();
    app.step_fixed(STEP).unwrap();
    assert_vec(camera_at(&app, camera).translation, Vec3::Z * 4.4);

    app.world_mut()
        .unwrap()
        .get_mut::<Transform3d>(wall)
        .unwrap()
        .translation
        .z = 3.0;
    app.update_with_delta(STEP).unwrap();
    assert_vec(camera_at(&app, camera).translation, Vec3::Z * 2.4);

    app.world_mut()
        .unwrap()
        .get_mut::<Transform3d>(wall)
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
fn spring_sweeps_from_the_damped_pivot_not_the_unsmoothed_target() {
    let mut app = app();
    app.add_plugin(Physics3dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let player = world.spawn(Transform3d::default()).id();
    world.spawn((
        Transform3d::from_translation(Vec3::Z * 5.0),
        Collider3d::Cuboid {
            half_extents: Vec3::new(0.5, 3.0, 0.25),
        },
    ));
    let mut arm = SpringArmCamera3d::new(player, Vec3::Z * 8.0);
    arm.follow_damping = 1.0;
    arm.collision = Some(SpringArmCollision3d::default());
    let camera = world.spawn((Camera3d::default(), arm)).id();
    app.step_fixed(STEP).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<Transform3d>(player)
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

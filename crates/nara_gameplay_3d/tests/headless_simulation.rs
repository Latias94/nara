#![cfg(all(feature = "physics", feature = "audio"))]

use std::sync::Arc;

use nara_app::{App, FixedTime, PluginCategory};
use nara_asset::model::{SkeletonAsset, SkeletonJoint};
use nara_audio::{AudioListener3d, AudioOcclusion3d, AudioPlugin, SpatialAudio3d};
use nara_core::{Affine3A, Quat, Vec3};
use nara_gameplay_3d::{
    AnimationRetarget3d, AnimationRetargetMap, AnimationRetargetPlugin, AudioOcclusion3dPlugin,
    BoneRetargetRule, FabrikIk3d, PhysicalBone3d, PhysicalBoneShape3d, PosePostProcessPlugin,
    Ragdoll3d, Ragdoll3dPlugin, RagdollBodies3d, RagdollMode, SpringBone3d,
};
use nara_physics3d::{Collider3d, Physics3dPlugin, PhysicsWorld3d};
use nara_render_data::MeshSkin3d;
use nara_scene::spatial::{ChildOf, GlobalTransform3d, Spatial3dPlugin, Transform3d};

#[test]
fn pose_ragdoll_retarget_and_occlusion_step_in_one_headless_app() {
    let mut app = App::new();
    app.add_plugins((
        Spatial3dPlugin,
        Physics3dPlugin,
        AudioPlugin::mock(),
        PosePostProcessPlugin,
        Ragdoll3dPlugin,
        AnimationRetargetPlugin,
        AudioOcclusion3dPlugin,
    ))
    .unwrap();
    assert!(
        app.installed_plugins()
            .all(|plugin| plugin.category != PluginCategory::Render)
    );

    let world = app.world_mut().unwrap();
    let ik_root = world.spawn(Transform3d::IDENTITY).id();
    let ik_middle = world
        .spawn((ChildOf(ik_root), Transform3d::from_translation(Vec3::X)))
        .id();
    let ik_tip = world
        .spawn((ChildOf(ik_middle), Transform3d::from_translation(Vec3::X)))
        .id();
    let ik_target = Vec3::new(1.0, 1.0, 0.0);
    world.spawn(FabrikIk3d::new([ik_root, ik_middle, ik_tip], ik_target));

    let spring_root = world.spawn(Transform3d::from_xyz(-10.0, 0.0, 0.0)).id();
    let spring_tip = world
        .spawn((ChildOf(spring_root), Transform3d::from_translation(Vec3::X)))
        .id();
    world.spawn(SpringBone3d::new([spring_root, spring_tip]));

    let rest = Arc::new(
        SkeletonAsset::new(vec![SkeletonJoint {
            name: "joint".into(),
            parent: None,
            local_transform: Affine3A::IDENTITY,
            inverse_bind: Affine3A::IDENTITY,
        }])
        .unwrap(),
    );
    let source_rotation = Quat::from_rotation_z(0.6);
    let source_joint = world
        .spawn(Transform3d::from_rotation(source_rotation))
        .id();
    let source = world
        .spawn(MeshSkin3d::new(rest.clone(), vec![source_joint]).unwrap())
        .id();
    let target_joint = world.spawn(Transform3d::IDENTITY).id();
    world.spawn((
        MeshSkin3d::new(rest, vec![target_joint]).unwrap(),
        AnimationRetarget3d::new(source),
        AnimationRetargetMap {
            rules: vec![BoneRetargetRule::named("joint", "joint")],
            ..Default::default()
        },
    ));

    let ragdoll = world
        .spawn((
            Ragdoll3d {
                mode: RagdollMode::Physical,
                ..Default::default()
            },
            Transform3d::from_xyz(20.0, 10.0, 0.0),
        ))
        .id();
    let physical_joint = world
        .spawn((
            ChildOf(ragdoll),
            PhysicalBone3d::new(ragdoll, PhysicalBoneShape3d::Sphere { radius: 0.2 }),
        ))
        .id();

    world.spawn((AudioListener3d, Transform3d::from_xyz(0.0, 4.0, 0.0)));
    let emitter = world
        .spawn((
            Transform3d::from_xyz(0.0, 4.0, -6.0),
            SpatialAudio3d::default(),
            AudioOcclusion3d {
                smoothing_speed: 0.0,
                ..Default::default()
            },
        ))
        .id();
    let wall = world
        .spawn((
            Transform3d::from_xyz(0.0, 4.0, -3.0),
            Collider3d::Cuboid {
                half_extents: Vec3::ONE,
            },
        ))
        .id();

    for _ in 0..12 {
        app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
    }
    let world = app.world();
    let position = |entity| {
        world
            .get::<GlobalTransform3d>(entity)
            .unwrap()
            .translation()
    };
    assert!(position(ik_tip).abs_diff_eq(ik_target, 1e-3));
    assert!(position(spring_tip).y < -0.02);
    assert!(
        world
            .get::<Transform3d>(target_joint)
            .unwrap()
            .rotation
            .dot(source_rotation)
            .abs()
            > 0.99999
    );

    let body = world
        .resource::<RagdollBodies3d>()
        .body(physical_joint)
        .unwrap();
    let pose = world.resource::<PhysicsWorld3d>().body_pose(body).unwrap();
    assert!(pose.translation.y < 9.9);
    assert!(position(physical_joint).abs_diff_eq(pose.translation, 1e-4));
    assert_eq!(
        world
            .get::<AudioOcclusion3d>(emitter)
            .unwrap()
            .occlusion_factor,
        1.0
    );

    assert!(app.world_mut().unwrap().despawn(wall));
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(
        app.world()
            .get::<AudioOcclusion3d>(emitter)
            .unwrap()
            .occlusion_factor,
        0.0
    );
}

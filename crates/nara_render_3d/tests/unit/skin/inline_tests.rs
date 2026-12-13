use nara_app::App;
use nara_asset::model::SkeletonAsset;
use nara_asset::model::SkeletonJoint;
use nara_core::Mat4;
use nara_core::{Affine3A, Vec3};
use nara_ecs::World;
use nara_scene::spatial::GlobalTransform3d;
use nara_scene::spatial::{ChildOf, Spatial3dPlugin, SpatialPlugin, Transform3d};
use std::sync::Arc;

use nara_animation::MeshSkin3d;

#[test]
fn skin_palettes_use_completed_mesh_space_and_withdraw_when_a_joint_despawns() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, Spatial3dPlugin)).unwrap();
    let world = app.world_mut().unwrap();
    let mesh = world
        .spawn(Transform3d::from_translation(Vec3::new(42.0, 0.0, 0.0)))
        .id();
    let root = world.spawn((Transform3d::default(), ChildOf(mesh))).id();
    let child = world
        .spawn((Transform3d::from_translation(3.0 * Vec3::Y), ChildOf(root)))
        .id();
    let skeleton = SkeletonAsset::new(vec![
        SkeletonJoint {
            name: "Tip".into(),
            parent: Some(1),
            local_transform: Affine3A::from_translation(Vec3::Y),
            inverse_bind: Affine3A::from_translation(-Vec3::Y),
        },
        SkeletonJoint {
            name: "Root".into(),
            parent: None,
            local_transform: Affine3A::IDENTITY,
            inverse_bind: Affine3A::IDENTITY,
        },
    ])
    .unwrap();
    let binding = MeshSkin3d::new(Arc::new(skeleton), vec![child, root]).unwrap();
    app.update().unwrap();
    let mut palette = Vec::new();
    let mesh_from_world = app
        .world()
        .get::<GlobalTransform3d>(mesh)
        .unwrap()
        .matrix()
        .inverse();
    binding.write_palette(app.world(), mesh_from_world, &mut palette);
    assert_eq!(
        palette,
        [Mat4::from_translation(2.0 * Vec3::Y), Mat4::IDENTITY]
    );

    app.world_mut().unwrap().entity_mut(root).despawn();
    binding.write_palette(app.world(), mesh_from_world, &mut palette);
    assert!(palette.is_empty());
}

#[test]
fn extraction_palette_and_socket_share_the_completed_ik_pose() {
    use nara_animation::{BoneSocket, BoneSocketTarget, PosePostProcessPlugin, TwoBoneIk3d};
    use nara_app::CoreStage;

    let mut app = App::new();
    app.add_plugins((SpatialPlugin, Spatial3dPlugin, PosePostProcessPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let mesh = world.spawn(Transform3d::from_xyz(10.0, 1.0, -2.0)).id();
    let root = world.spawn((Transform3d::IDENTITY, ChildOf(mesh))).id();
    let mid = world
        .spawn((Transform3d::from_translation(Vec3::X), ChildOf(root)))
        .id();
    let tip = world
        .spawn((Transform3d::from_translation(Vec3::X), ChildOf(mid)))
        .id();
    let target = Vec3::new(10.8, 2.0, -1.7);
    world.spawn(TwoBoneIk3d::new(root, mid, tip, target));
    let socket = world
        .spawn(BoneSocket::new(BoneSocketTarget::Entity(tip.into())))
        .id();
    let skeleton = SkeletonAsset::new(vec![
        SkeletonJoint {
            name: "Root".into(),
            parent: None,
            local_transform: Affine3A::IDENTITY,
            inverse_bind: Affine3A::IDENTITY,
        },
        SkeletonJoint {
            name: "Mid".into(),
            parent: Some(0),
            local_transform: Affine3A::from_translation(Vec3::X),
            inverse_bind: Affine3A::from_translation(-Vec3::X),
        },
        SkeletonJoint {
            name: "Tip".into(),
            parent: Some(1),
            local_transform: Affine3A::from_translation(Vec3::X),
            inverse_bind: Affine3A::from_translation(-2.0 * Vec3::X),
        },
    ])
    .unwrap();
    world
        .entity_mut(mesh)
        .insert(MeshSkin3d::new(Arc::new(skeleton), vec![root, mid, tip]).unwrap());
    app.add_systems(CoreStage::Extract, move |world: &mut World| {
        let mesh_from_world = world
            .get::<GlobalTransform3d>(mesh)
            .unwrap()
            .matrix()
            .inverse();
        let binding = world.get::<MeshSkin3d>(mesh).unwrap();
        let mut palette = Vec::new();
        binding.write_palette(world, mesh_from_world, &mut palette);
        assert_eq!(palette.len(), 3);
        let skinned_tip = palette[2].transform_point3(2.0 * Vec3::X);
        let socket = world
            .get::<GlobalTransform3d>(socket)
            .unwrap()
            .translation();
        assert!(skinned_tip.distance(mesh_from_world.transform_point3(socket)) < 1e-4);
        assert!(socket.distance(target) < 1e-4);
    })
    .unwrap();
    app.update().unwrap();
}

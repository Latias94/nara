use std::sync::Arc;

use nara_animation::MeshSkin3d;
use nara_asset::model::{SkeletonAsset, SkeletonJoint};
use nara_core::{Affine3A, Mat4, Quat, Vec3};
use nara_ecs::World;
use nara_scene_data::spatial::{GlobalTransform3d, Transform3d};

#[test]
fn palette_uses_host_space_and_withdraws_on_nonfinite_inverse() {
    let mut world = World::new();
    let host = Transform3d::from_xyz(12.0, -4.0, 6.0)
        .with_rotation(Quat::from_rotation_z(0.7))
        .with_scale(Vec3::new(2.0, 0.5, 1.0));
    let bind = Vec3::Y;
    let displacement = Vec3::new(0.5, -0.25, 2.0);
    let joint_pose = host.with_translation(host.affine().transform_point3(bind + displacement));
    let joint = world
        .spawn(GlobalTransform3d::from_transform(joint_pose))
        .id();
    let skeleton = SkeletonAsset::new(vec![SkeletonJoint {
        name: "Joint".into(),
        parent: None,
        local_transform: Affine3A::from_translation(bind),
        inverse_bind: Affine3A::from_translation(-bind),
    }])
    .unwrap();
    let skin = MeshSkin3d::new(Arc::new(skeleton), vec![joint]).unwrap();
    let mut palette = Vec::new();
    skin.write_palette(&world, Mat4::from(host.affine()).inverse(), &mut palette);
    assert_eq!(palette.len(), 1);
    assert!(palette[0].abs_diff_eq(Mat4::from_translation(displacement), 1e-5));

    skin.write_palette(&world, Mat4::NAN, &mut palette);
    assert!(palette.is_empty());
}

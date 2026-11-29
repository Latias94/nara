use nara_asset::image::{ImageColorSpace, ImageExtent, ImageFormat};
use nara_core::Vec3;

use super::*;

#[test]
fn local_light_shadows_are_opt_in() {
    assert!(!PointLight::default().shadows_enabled);
    assert!(!SpotLight::default().shadows_enabled);
}

#[test]
fn skinning_pose_validates_the_full_replacement_before_publishing() {
    let mut pose = SkinnedMesh::new(vec![Mat4::IDENTITY]).unwrap();
    let invalid = Mat4::from_cols_array(&[f32::NAN; 16]);
    assert_eq!(
        pose.set_joint_matrices(vec![Mat4::IDENTITY, invalid]),
        Err(SkinnedMeshError::NonFiniteMatrix { index: 1 })
    );
    assert_eq!(
        pose.set_joint_matrices(vec![Mat4::ZERO]),
        Err(SkinnedMeshError::NonAffineMatrix { index: 0 })
    );
    assert_eq!(pose.joint_matrices(), &[Mat4::IDENTITY]);
    assert_eq!(
        SkinnedMesh::new(Vec::new()),
        Err(SkinnedMeshError::InvalidJointCount(0))
    );

    let transform = Mat4::from_translation(Vec3::Y);
    pose.set_joint_matrices(vec![transform]).unwrap();
    assert_eq!(pose.joint_matrices(), &[transform]);
}

#[test]
fn texture_lookup_reads_the_resident_value_for_the_exact_product() {
    let mut product_bytes = [0; 32];
    product_bytes[15] = 1;
    product_bytes[31] = 2;
    let product = AssetProductRef::from_bytes(product_bytes).unwrap();
    let primary = AssetProductRef::primary(product.source_id());
    let mut world = World::new();
    assert!(resolve_image_product(&world, product).is_none());

    let mut server = AssetServer::default();
    let handle = server.reserve_product::<ImageAsset>(product).unwrap();
    world.insert_resource(server);
    world.init_resource::<Assets<ImageAsset>>();
    assert!(resolve_image_product(&world, product).is_none());

    let image = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![0, 128, 255, 255],
    )
    .unwrap();
    world
        .resource_mut::<Assets<ImageAsset>>()
        .insert(handle, image.clone());
    assert_eq!(resolve_image_product(&world, product), Some(&image));
    assert!(resolve_image_product(&world, primary).is_none());
}

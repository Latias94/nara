use nara_asset::{
    AssetProductRef, AssetServer, Assets,
    image::ImageAsset,
    model::{
        AlphaMode, Material3dAssetError, Material3dDescriptor, ShadingModel3d, TextureBinding3d,
    },
};
use nara_asset::{
    image::{ImageColorSpace, ImageExtent, ImageFormat},
    model::{TextureUvSet, UvTransform2d},
};
use nara_core::{Color, Mat4, Vec3};
use nara_ecs::World;
use nara_scene::spatial::MorphWeights3d;

use nara_render_3d::StandardMaterial;
use nara_render_3d::*;

#[test]
fn material_builders_validate_and_keep_the_original_asset() -> Result<(), Material3dAssetError> {
    let original = StandardMaterial::default();
    let color = Color::rgb(0.2, 0.5, 0.8);
    let texture = TextureBinding3d {
        texture: AssetProductRef::primary("00000000-0000-0000-0000-000000000001".parse().unwrap())
            .into(),
        sampler: Default::default(),
        uv_set: TextureUvSet::Uv1,
        uv_transform: UvTransform2d::IDENTITY,
    };
    let material = original
        .clone()
        .with_base_color(color)?
        .with_metallic(0.5)?
        .with_roughness(0.25)?
        .with_emissive(Vec3::splat(4.0))?
        .with_alpha_mode(AlphaMode::Blend(nara_asset::BlendMode::Premultiplied))?
        .with_base_color_texture(texture.clone())?
        .with_normal_map(texture.clone())?
        .with_double_sided(true)?
        .with_unlit(true)?;
    assert_eq!(
        material.0.inline_asset().unwrap().descriptor(),
        &Material3dDescriptor {
            base_color: color,
            metallic: 0.5,
            roughness: 0.25,
            emissive: nara_core::LinearRgb::splat(4.0),
            alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
            base_color_texture: Some(texture.clone()),
            normal_texture: Some(texture),
            double_sided: true,
            shading_model: ShadingModel3d::Unlit,
            ..Default::default()
        }
    );
    let changed = material.with_normal_map(None)?.with_unlit(false)?;
    assert_eq!(
        changed
            .0
            .inline_asset()
            .unwrap()
            .descriptor()
            .normal_texture,
        None
    );
    assert_eq!(
        changed.0.inline_asset().unwrap().descriptor().shading_model,
        ShadingModel3d::Pbr
    );
    assert!(matches!(
        original.clone().with_roughness(f32::NAN),
        Err(Material3dAssetError::InvalidFactor("roughness"))
    ));
    assert_eq!(
        original.0.inline_asset().unwrap().descriptor(),
        &Material3dDescriptor::default()
    );
    Ok(())
}

#[test]
fn named_morph_weights_use_target_indices_and_reject_invalid_updates() {
    let names = MorphTargetNames3d {
        names: Vec::from(["", "Smile", "Brow", "Brow", "Jaw"].map(str::to_owned)),
    };
    let mut weights = MorphWeights3d {
        weights: vec![0.25, 0.0, 0.0, 0.0],
    };
    assert_eq!(names.index("Smile"), Some(1));
    assert_eq!(names.index("smile"), None);
    assert_eq!(names.index(""), None);
    set_weight_by_name(&mut weights, &names, "Smile", -0.5).unwrap();
    assert!(matches!(
        set_weight_by_name(&mut weights, &names, "Brow", 1.0),
        Err(MorphWeightByNameError::UnknownOrAmbiguous { .. })
    ));
    assert_eq!(
        set_weight_by_name(&mut weights, &names, "Jaw", 1.0),
        Err(MorphWeightByNameError::MissingWeight { index: 4 })
    );
    assert_eq!(
        set_weight_by_name(&mut weights, &names, "Smile", f32::NAN),
        Err(MorphWeightByNameError::NonFiniteWeight)
    );
    assert_eq!(weights.weights, [0.25, -0.5, 0.0, 0.0]);
}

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

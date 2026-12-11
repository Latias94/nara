#![cfg(feature = "scene-3d")]

use std::sync::Arc;

use nara_asset::{
    AssetProductRef,
    image::{AddressMode, SamplerDescriptor},
    model::{
        Material3dAsset, Material3dAssetError, Material3dDescriptor, MaterialAlphaMode,
        MaterialTexture, ShadingModel3d, TextureUvSet, UvTransform2d,
    },
};
use nara_core::{Color, Vec2, Vec3};
use nara_render_core::prelude::StandardMaterial;

fn texture(slot: u8) -> MaterialTexture {
    let mut product = [0; 32];
    product[15] = 1;
    product[31] = slot;
    MaterialTexture {
        image: AssetProductRef::from_bytes(product).unwrap(),
        sampler: SamplerDescriptor {
            address_mode_u: AddressMode::Repeat,
            ..SamplerDescriptor::NEAREST_CLAMP
        },
        uv_set: TextureUvSet::Uv1,
        uv_transform: UvTransform2d {
            offset: Vec2::new(0.25, -0.125),
            scale: Vec2::new(-2.0, 0.0),
            rotation: -0.5,
        },
    }
}

#[test]
fn constructors_sanitize_color_and_set_preset_factors() {
    let color = Color::rgba(-0.5, f32::NAN, f32::INFINITY, 0.625);
    let colored = Material3dDescriptor {
        base_color: Color::rgba(0.0, 1.0, 1.0, 0.625),
        ..Material3dDescriptor::default()
    };
    assert_eq!(StandardMaterial::from_color(color).0.descriptor(), &colored);
    assert_eq!(
        StandardMaterial::matte(color, -2.0).0.descriptor(),
        &Material3dDescriptor {
            metallic: 0.0,
            roughness: 0.0,
            ..colored.clone()
        }
    );
    assert_eq!(
        StandardMaterial::metal(color, 0.375).0.descriptor(),
        &Material3dDescriptor {
            metallic: 1.0,
            roughness: 0.375,
            ..colored.clone()
        }
    );
    assert_eq!(
        StandardMaterial::unlit(color).0.descriptor(),
        &Material3dDescriptor {
            shading_model: ShadingModel3d::Unlit,
            ..colored
        }
    );
}

#[test]
fn unit_factors_clamp_and_use_defaults_for_nan() {
    let initial = StandardMaterial::from_color(Color::rgba(0.5, 0.5, 0.5, 0.5))
        .roughness(0.5)
        .metallic(0.5)
        .occlusion_strength(0.5);
    for (input, expected, expected_metallic) in [
        (-0.25, 0.0, 0.0),
        (0.0, 0.0, 0.0),
        (0.375, 0.375, 0.375),
        (1.0, 1.0, 1.0),
        (1.25, 1.0, 1.0),
        (f32::NEG_INFINITY, 0.0, 0.0),
        (f32::INFINITY, 1.0, 1.0),
        (f32::NAN, 1.0, 0.0),
    ] {
        let material = initial
            .clone()
            .base_color(Color::rgba(input, input, input, input))
            .roughness(input)
            .metallic(input)
            .occlusion_strength(input);
        let descriptor = material.0.descriptor();
        assert_eq!(
            descriptor.base_color,
            Color::rgba(expected, expected, expected, expected)
        );
        assert_eq!(descriptor.roughness, expected);
        assert_eq!(descriptor.metallic, expected_metallic);
        assert_eq!(descriptor.occlusion_strength, expected);
    }
}

#[test]
fn emission_normal_scale_and_cutoff_follow_their_distinct_domains() {
    let initial = StandardMaterial::default().normal_scale(-1.5);
    for (input, expected_nonnegative, expected_normal_scale) in [
        (-0.5, 0.0, -0.5),
        (0.0, 0.0, 0.0),
        (0.25, 0.25, 0.25),
        (f32::MAX, f32::MAX, f32::MAX),
        (f32::NEG_INFINITY, 0.0, 1.0),
        (f32::INFINITY, 0.0, 1.0),
        (f32::NAN, 0.0, 1.0),
    ] {
        let material = initial
            .clone()
            .emissive(Vec3::new(input, 8.0, input))
            .normal_scale(input)
            .alpha_mode(MaterialAlphaMode::Mask { cutoff: input });
        let descriptor = material.0.descriptor();
        assert_eq!(
            descriptor.emissive,
            Vec3::new(expected_nonnegative, 8.0, expected_nonnegative)
        );
        assert_eq!(descriptor.normal_scale, expected_normal_scale);
        assert_eq!(
            descriptor.alpha_mode,
            MaterialAlphaMode::Mask {
                cutoff: expected_nonnegative
            }
        );
    }
}

#[test]
fn texture_edits_sanitize_uv_components_and_clear_each_slot() {
    let first = MaterialTexture {
        uv_transform: UvTransform2d {
            offset: Vec2::new(f32::NAN, -2.0),
            scale: Vec2::new(-3.0, f32::INFINITY),
            rotation: f32::NEG_INFINITY,
        },
        ..texture(1)
    };
    let second = MaterialTexture {
        uv_transform: UvTransform2d {
            offset: Vec2::new(0.25, f32::NEG_INFINITY),
            scale: Vec2::new(f32::NAN, 0.0),
            rotation: -0.125,
        },
        ..texture(2)
    };
    let first_sanitized = Some(MaterialTexture {
        uv_transform: UvTransform2d {
            offset: Vec2::new(0.0, -2.0),
            scale: Vec2::new(-3.0, 1.0),
            rotation: 0.0,
        },
        ..first
    });
    let second_sanitized = Some(MaterialTexture {
        uv_transform: UvTransform2d {
            offset: Vec2::new(0.25, 0.0),
            scale: Vec2::new(1.0, 0.0),
            rotation: -0.125,
        },
        ..second
    });
    let material = StandardMaterial::default()
        .base_color_texture(first)
        .metallic_roughness_texture(Some(second))
        .normal_map(first)
        .occlusion_texture(second)
        .emissive_texture(first);
    assert_eq!(
        material.0.descriptor(),
        &Material3dDescriptor {
            base_color_texture: first_sanitized,
            metallic_roughness_texture: second_sanitized,
            normal_texture: first_sanitized,
            occlusion_texture: second_sanitized,
            emissive_texture: first_sanitized,
            ..Material3dDescriptor::default()
        }
    );

    let cleared = material
        .base_color_texture(None)
        .metallic_roughness_texture(None)
        .normal_map(None)
        .occlusion_texture(None)
        .emissive_texture(None);
    assert_eq!(cleared.0, StandardMaterial::default().0);

    assert!(matches!(
        StandardMaterial::default().with_normal_map(first),
        Err(Material3dAssetError::InvalidUvTransform { slot: "normal" })
    ));
}

#[test]
fn fluent_edits_match_validated_edits_on_valid_inputs() {
    let asset = Material3dAsset::new(Material3dDescriptor {
        clearcoat_factor: 0.625,
        clearcoat_normal_scale: -0.5,
        clearcoat_normal_texture: Some(texture(6)),
        sheen_color: Vec3::new(0.125, 0.25, 0.375),
        ..Material3dDescriptor::default()
    })
    .unwrap();
    let material = StandardMaterial(Arc::new(asset));
    let color = Color::rgba(0.125, 0.25, 0.75, 0.875);
    let emission = Vec3::new(0.5, 2.0, 8.0);
    let alpha = MaterialAlphaMode::Mask { cutoff: 1.5 };
    let fluent = material
        .clone()
        .base_color(color)
        .roughness(0.25)
        .metallic(0.75)
        .emissive(emission)
        .alpha_mode(alpha)
        .double_sided(true)
        .shading_model(ShadingModel3d::Unlit)
        .normal_scale(-0.625)
        .occlusion_strength(0.375)
        .base_color_texture(texture(1))
        .metallic_roughness_texture(texture(2))
        .normal_map(texture(3))
        .occlusion_texture(texture(4))
        .emissive_texture(texture(5));
    let validated = material
        .with_base_color(color)
        .unwrap()
        .with_roughness(0.25)
        .unwrap()
        .with_metallic(0.75)
        .unwrap()
        .with_emissive(emission)
        .unwrap()
        .with_alpha_mode(alpha)
        .unwrap()
        .with_double_sided(true)
        .unwrap()
        .with_unlit(true)
        .unwrap()
        .with_normal_scale(-0.625)
        .unwrap()
        .with_occlusion_strength(0.375)
        .unwrap()
        .with_base_color_texture(texture(1))
        .unwrap()
        .with_metallic_roughness_texture(texture(2))
        .unwrap()
        .with_normal_map(texture(3))
        .unwrap()
        .with_occlusion_texture(texture(4))
        .unwrap()
        .with_emissive_texture(texture(5))
        .unwrap();
    assert_eq!(fluent.0, validated.0);

    assert_eq!(
        fluent
            .alpha_mode(MaterialAlphaMode::Blend)
            .shading_model(ShadingModel3d::Pbr)
            .double_sided(false)
            .0,
        validated
            .with_alpha_mode(MaterialAlphaMode::Blend)
            .unwrap()
            .with_unlit(false)
            .unwrap()
            .with_double_sided(false)
            .unwrap()
            .0
    );
}

#[test]
fn validated_edits_still_return_factor_errors() {
    assert!(matches!(
        StandardMaterial::default().with_roughness(f32::NAN),
        Err(Material3dAssetError::InvalidFactor("roughness"))
    ));
    assert!(matches!(
        StandardMaterial::default().with_alpha_mode(MaterialAlphaMode::Mask { cutoff: -0.5 }),
        Err(Material3dAssetError::InvalidFactor("alpha cutoff"))
    ));
    assert!(matches!(
        StandardMaterial::default().with_normal_scale(f32::INFINITY),
        Err(Material3dAssetError::InvalidFactor("normal scale"))
    ));
}

#[test]
fn fluent_edits_copy_shared_assets_and_reuse_unique_allocations() {
    let original = StandardMaterial::matte(Color::WHITE, 0.75).normal_map(texture(3));
    let edited = original.clone().roughness(0.25);
    assert!(!Arc::ptr_eq(&original.0, &edited.0));
    assert_eq!(original.0.descriptor().roughness, 0.75);
    assert_eq!(edited.0.descriptor().roughness, 0.25);
    assert_eq!(edited.0.descriptor().normal_texture, Some(texture(3)));

    let allocation = Arc::as_ptr(&edited.0);
    let edited = edited.normal_map(None);
    assert_eq!(Arc::as_ptr(&edited.0), allocation);
    assert_eq!(edited.0.descriptor().normal_texture, None);
    assert_eq!(original.0.descriptor().normal_texture, Some(texture(3)));
}

#[test]
fn tier_two_builders_and_descriptor_edit_share_one_validated_asset() {
    let material = StandardMaterial::default()
        .clearcoat(1.5)
        .clearcoat_roughness(0.25)
        .sheen(Color::rgb(0.5, 0.25, -1.0), 0.75)
        .transmission(0.625)
        .ior(1.33)
        .thickness(0.5)
        .attenuation(Vec3::new(0.5, 1.5, f32::NAN), 4.0)
        .subsurface(0.375)
        .anisotropy(0.5, -0.25)
        .use_vertex_colors(true)
        .with_descriptor(|descriptor| descriptor.subsurface_radius = 2.0);
    assert_eq!(
        *material.0.descriptor(),
        Material3dDescriptor {
            clearcoat_factor: 1.0,
            clearcoat_roughness: 0.25,
            sheen_color: Vec3::new(0.5, 0.25, 0.0),
            sheen_roughness: 0.75,
            transmission_factor: 0.625,
            ior: 1.33,
            thickness_factor: 0.5,
            attenuation_distance: 4.0,
            attenuation_color: Vec3::new(0.5, 1.0, 1.0),
            subsurface_factor: 0.375,
            subsurface_radius: 2.0,
            anisotropy_strength: 0.5,
            anisotropy_rotation: -0.25,
            use_vertex_colors: true,
            ..Default::default()
        }
    );
    let updated = material.clone().with_descriptor(|descriptor| {
        descriptor.thickness_factor = 0.25;
        descriptor.attenuation_distance = 0.0;
    });
    assert!(Arc::ptr_eq(&material.0, &updated.0));
}

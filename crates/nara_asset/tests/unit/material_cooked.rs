use crate::{AssetProductRef, NpakEntryKind, model::Material3dAssetError};

use super::*;

const EXTENDED_FACTORS: usize = 10 + 11 * size_of::<f32>();
const TIER2_FACTORS: usize = EXTENDED_FACTORS + 7 * size_of::<f32>();
const VERTEX_COLOR_FLAG: usize = TIER2_FACTORS + 15 * size_of::<f32>();
const ALPHA_TAG: usize = VERTEX_COLOR_FLAG + 1;
const OPAQUE_SHADING_TAG: usize = ALPHA_TAG + 2;
const OPAQUE_TEXTURES: usize = OPAQUE_SHADING_TAG + 1;
const TEXTURE_PREFIX: usize = 1 + 32 + 7;

fn texture(slot: u8) -> MaterialTexture {
    let mut product = [0; 32];
    product[15] = 1;
    product[31] = slot;
    let value = f32::from(slot);
    MaterialTexture {
        image: AssetProductRef::from_bytes(product).unwrap(),
        sampler: SamplerDescriptor {
            min_filter: FilterMode::Nearest,
            mag_filter: FilterMode::Linear,
            mipmap_filter: MipmapFilterMode::BaseOnly,
            address_mode_u: AddressMode::Repeat,
            address_mode_v: AddressMode::MirrorRepeat,
            anisotropy_clamp: AnisotropyClamp::MAX,
        },
        uv_set: if slot.is_multiple_of(2) {
            TextureUvSet::Uv0
        } else {
            TextureUvSet::Uv1
        },
        uv_transform: UvTransform2d {
            offset: Vec2::new(-value * 0.125, value * 0.25),
            scale: Vec2::new(-value, value * 0.5),
            rotation: -value * 0.0625,
        },
    }
}

#[test]
fn nmat_preserves_tier2_factors_and_all_fifteen_texture_slots() {
    let descriptor = Material3dDescriptor {
        shading_model: ShadingModel3d::Pbr,
        base_color: Color::rgba(0.25, 0.5, 0.75, 0.875),
        metallic: 0.375,
        roughness: 0.625,
        emissive: Vec3::new(2.0, 0.125, 0.5),
        normal_scale: 1.25,
        occlusion_strength: 0.5,
        alpha_mode: MaterialAlphaMode::Mask { cutoff: 0.25 },
        double_sided: true,
        clearcoat_factor: 0.75,
        clearcoat_roughness: 0.25,
        clearcoat_normal_scale: -0.5,
        sheen_color: Vec3::new(0.125, 0.375, 0.875),
        sheen_roughness: 0.625,
        transmission_factor: 0.375,
        ior: 1.75,
        thickness_factor: 0.625,
        attenuation_distance: 12.0,
        attenuation_color: Vec3::new(0.2, 0.4, 0.8),
        subsurface_factor: 0.25,
        subsurface_color: Vec3::new(0.3, 0.5, 0.7),
        subsurface_radius: 0.75,
        anisotropy_strength: 0.5,
        anisotropy_rotation: -0.75,
        height_scale: 0.125,
        use_vertex_colors: true,
        base_color_texture: Some(texture(1)),
        metallic_roughness_texture: Some(texture(2)),
        normal_texture: Some(texture(3)),
        occlusion_texture: Some(texture(4)),
        emissive_texture: Some(texture(5)),
        clearcoat_texture: Some(texture(6)),
        clearcoat_roughness_texture: Some(texture(7)),
        clearcoat_normal_texture: Some(texture(8)),
        sheen_color_texture: Some(texture(9)),
        sheen_roughness_texture: Some(texture(10)),
        transmission_texture: Some(texture(11)),
        thickness_texture: Some(texture(12)),
        subsurface_texture: Some(texture(13)),
        anisotropy_texture: Some(texture(14)),
        height_texture: Some(texture(15)),
    };
    let asset = Material3dAsset::new(descriptor.clone()).unwrap();
    let bytes = asset.encode_cooked().unwrap();
    assert_eq!(&bytes[..10], b"NMAT\x01\x00T2\xc0\x7f");
    let extended = [0.75, 0.25, -0.5, 0.125, 0.375, 0.875, 0.625];
    assert!(
        bytes[EXTENDED_FACTORS..TIER2_FACTORS]
            .iter()
            .copied()
            .eq(extended.into_iter().flat_map(f32::to_le_bytes))
    );
    let mask_textures = OPAQUE_TEXTURES + size_of::<f32>();
    let texture_bytes = TEXTURE_PREFIX + 5 * size_of::<f32>();
    assert_eq!(bytes.len(), mask_textures + 15 * texture_bytes);
    let last_transform = mask_textures + 14 * texture_bytes + TEXTURE_PREFIX;
    let transform = [-1.875, 3.75, -15.0, 7.5, -0.9375];
    assert!(
        bytes[last_transform..]
            .iter()
            .copied()
            .eq(transform.into_iter().flat_map(f32::to_le_bytes))
    );

    let decoded = Material3dAsset::from_cooked(&bytes).unwrap();
    assert_eq!(decoded.descriptor(), &descriptor);
    assert_eq!(decoded.encode_cooked().unwrap(), bytes);
    assert!(
        decoded
            .dependencies()
            .eq((1..=15).map(|slot| (texture(slot).image, NpakEntryKind::Image)))
    );
}

#[test]
fn nmat_preserves_unlit_with_identity_uvs_and_neutral_layer_defaults() {
    let defaults = Material3dDescriptor::default();
    assert_eq!(defaults.shading_model, ShadingModel3d::Pbr);
    assert_eq!(
        (defaults.clearcoat_factor, defaults.clearcoat_roughness),
        (0.0, 0.0)
    );
    assert_eq!(defaults.clearcoat_normal_scale, 1.0);
    assert_eq!(
        (defaults.sheen_color, defaults.sheen_roughness),
        (Vec3::ZERO, 0.0)
    );
    assert_eq!(defaults.ior, 1.5);
    assert_eq!(defaults.attenuation_distance, f32::INFINITY);
    assert_eq!(defaults.attenuation_color, Vec3::ONE);
    assert!(!defaults.use_vertex_colors);
    let uv_transform = UvTransform2d::default();
    assert_eq!(uv_transform.offset, Vec2::ZERO);
    assert_eq!(uv_transform.scale, Vec2::ONE);
    assert_eq!(uv_transform.rotation, 0.0);

    let asset = Material3dAsset::new(Material3dDescriptor {
        shading_model: ShadingModel3d::Unlit,
        base_color_texture: Some(MaterialTexture {
            uv_transform,
            ..texture(1)
        }),
        ..defaults
    })
    .unwrap();
    let bytes = asset.encode_cooked().unwrap();
    assert_eq!(bytes[OPAQUE_SHADING_TAG], 1);
    assert_eq!(Material3dAsset::from_cooked(&bytes).unwrap(), asset);
    assert!(
        asset
            .dependencies()
            .eq([(texture(1).image, NpakEntryKind::Image)])
    );
}

#[test]
fn nmat_rejects_unsupported_versions_bad_magic_truncation_and_trailing_data() {
    let bytes = Material3dAsset::default().encode_cooked().unwrap();
    for len in 0..bytes.len() {
        assert!(
            matches!(
                Material3dAsset::from_cooked(&bytes[..len]),
                Err(InvalidCooked("truncated field"))
            ),
            "invalid result for {len}-byte prefix"
        );
    }
    let mut invalid = bytes.clone();
    for version in [0_u16, 2, 3, 4, u16::MAX] {
        invalid[4..6].copy_from_slice(&version.to_le_bytes());
        assert!(matches!(
            Material3dAsset::from_cooked(&invalid),
            Err(CookedModelAssetError::UnsupportedVersion(found)) if found == version
        ));
    }
    invalid.clone_from(&bytes);
    invalid[0] = b'!';
    assert!(matches!(
        Material3dAsset::from_cooked(&invalid),
        Err(InvalidCooked("incorrect magic"))
    ));
    invalid = bytes;
    invalid.push(0);
    assert!(matches!(
        Material3dAsset::from_cooked(&invalid),
        Err(InvalidCooked("unexpected trailing bytes"))
    ));
}

#[test]
fn nmat_v1_requests_a_recook_for_pre_tier2_materials() {
    // Pre-Tier-2 default material: 18 factors, three tags, and ten absent texture slots.
    let mut fixture = b"NMAT\x01\x00".to_vec();
    fixture.extend(
        [
            1.0_f32, 1.0, 1.0, 1.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0,
            0.0, 0.0,
        ]
        .into_iter()
        .flat_map(f32::to_le_bytes),
    );
    fixture.extend([0; 13]);
    assert_eq!(fixture.len(), 91);
    let error = Material3dAsset::from_cooked(&fixture).unwrap_err();
    assert!(matches!(
        error,
        CookedModelAssetError::IncompatibleMaterialLayout
    ));
    assert!(error.to_string().contains("recook"), "{error}");
}

#[test]
fn nmat_rejects_malformed_extension_data() {
    let bytes = Material3dAsset::new(Material3dDescriptor {
        sheen_roughness_texture: Some(texture(10)),
        ..Default::default()
    })
    .unwrap()
    .encode_cooked()
    .unwrap();
    let sheen_roughness_presence = OPAQUE_TEXTURES + 9;
    for (offset, reason) in [
        (OPAQUE_SHADING_TAG, "unknown shading model"),
        (VERTEX_COLOR_FLAG, "invalid boolean or presence tag"),
        (sheen_roughness_presence, "invalid boolean or presence tag"),
    ] {
        let mut invalid = bytes.clone();
        invalid[offset] = 2;
        assert!(matches!(
            Material3dAsset::from_cooked(&invalid),
            Err(InvalidCooked(found)) if found == reason
        ));
    }

    for (index, value, factor) in [
        (0, -0.125, "clearcoat factor"),
        (1, 1.125, "clearcoat roughness"),
        (2, f32::INFINITY, "clearcoat normal scale"),
        (3, 1.125, "sheen color"),
        (4, -0.125, "sheen color"),
        (5, f32::NAN, "sheen color"),
        (6, f32::NEG_INFINITY, "sheen roughness"),
    ] {
        let mut invalid = bytes.clone();
        let offset = EXTENDED_FACTORS + index * size_of::<f32>();
        invalid[offset..][..4].copy_from_slice(&value.to_le_bytes());
        assert!(matches!(
            Material3dAsset::from_cooked(&invalid),
            Err(CookedModelAssetError::Material(Material3dAssetError::InvalidFactor(found)))
                if found == factor
        ));
    }

    let transform_start = sheen_roughness_presence + TEXTURE_PREFIX;
    for index in 0..5 {
        let mut invalid = bytes.clone();
        let offset = transform_start + index * size_of::<f32>();
        invalid[offset..][..4].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(matches!(
            Material3dAsset::from_cooked(&invalid),
            Err(CookedModelAssetError::Material(
                Material3dAssetError::InvalidUvTransform {
                    slot: "sheen roughness"
                }
            ))
        ));
    }
}

#[test]
fn nmat_rejects_each_invalid_tier2_factor() {
    let bytes = Material3dAsset::default().encode_cooked().unwrap();
    for (index, value, field) in [
        (0, -0.01_f32, "transmission factor"),
        (0, 1.01, "transmission factor"),
        (0, f32::NAN, "transmission factor"),
        (1, 0.99, "index of refraction"),
        (1, -0.01, "index of refraction"),
        (1, f32::INFINITY, "index of refraction"),
        (2, -0.01, "thickness factor"),
        (2, f32::INFINITY, "thickness factor"),
        (3, 0.0, "attenuation distance"),
        (3, f32::NEG_INFINITY, "attenuation distance"),
        (3, f32::NAN, "attenuation distance"),
        (4, -0.01, "attenuation color"),
        (5, 1.01, "attenuation color"),
        (6, f32::NAN, "attenuation color"),
        (7, 1.01, "subsurface factor"),
        (8, -0.01, "subsurface color"),
        (9, 1.01, "subsurface color"),
        (10, f32::INFINITY, "subsurface color"),
        (11, -0.01, "subsurface radius"),
        (11, f32::INFINITY, "subsurface radius"),
        (12, 1.01, "anisotropy strength"),
        (13, f32::INFINITY, "anisotropy rotation"),
        (13, f32::NAN, "anisotropy rotation"),
        (14, -0.01, "height scale"),
        (14, f32::INFINITY, "height scale"),
    ] {
        let mut invalid = bytes.clone();
        let start = TIER2_FACTORS + index * size_of::<f32>();
        invalid[start..][..4].copy_from_slice(&value.to_le_bytes());
        assert!(
            matches!(Material3dAsset::from_cooked(&invalid),
            Err(CookedModelAssetError::Material(Material3dAssetError::InvalidFactor(found)))
                if found == field),
            "expected {field} to reject {value}"
        );
    }
}

#[test]
fn tier2_descriptor_checks_each_added_texture_and_allows_boundary_values() {
    let mut bad = texture(15);
    bad.uv_transform.rotation = f32::NAN;
    for (slot, descriptor) in [
        (
            "transmission",
            Material3dDescriptor {
                transmission_texture: Some(bad),
                ..Default::default()
            },
        ),
        (
            "thickness",
            Material3dDescriptor {
                thickness_texture: Some(bad),
                ..Default::default()
            },
        ),
        (
            "subsurface",
            Material3dDescriptor {
                subsurface_texture: Some(bad),
                ..Default::default()
            },
        ),
        (
            "anisotropy",
            Material3dDescriptor {
                anisotropy_texture: Some(bad),
                ..Default::default()
            },
        ),
        (
            "height",
            Material3dDescriptor {
                height_texture: Some(bad),
                ..Default::default()
            },
        ),
    ] {
        assert!(matches!(Material3dAsset::new(descriptor),
            Err(Material3dAssetError::InvalidUvTransform { slot: found }) if found == slot));
    }
    let defaults = Material3dDescriptor::default();
    assert_eq!(defaults.subsurface_color, Vec3::ONE);
    assert_eq!(
        [
            defaults.transmission_factor,
            defaults.thickness_factor,
            defaults.subsurface_factor,
            defaults.subsurface_radius,
            defaults.anisotropy_strength,
            defaults.anisotropy_rotation,
            defaults.height_scale
        ],
        [0.0; 7]
    );
    assert!(
        defaults.texture_slots()[10..]
            .iter()
            .all(|(_, slot)| slot.is_none())
    );
    for ior in [0.0, 1.0, 3.25] {
        let material = Material3dAsset::new(Material3dDescriptor {
            transmission_factor: 1.0,
            ior,
            thickness_factor: 0.0,
            attenuation_distance: f32::MIN_POSITIVE,
            attenuation_color: Vec3::new(1.0, 0.0, 0.5),
            subsurface_factor: 1.0,
            subsurface_color: Vec3::new(0.0, 1.0, 0.5),
            subsurface_radius: 0.0,
            anisotropy_strength: 1.0,
            anisotropy_rotation: -10.0,
            height_scale: 0.0,
            use_vertex_colors: true,
            ..Default::default()
        })
        .unwrap();
        let decoded = Material3dAsset::from_cooked(&material.encode_cooked().unwrap()).unwrap();
        assert_eq!(decoded.descriptor().ior, ior);
    }
}

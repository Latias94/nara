use crate::{AssetProductRef, NpakEntryKind, model::Material3dAssetError};

use super::*;

const HEADER_BYTES: usize = 6;
const CLEARCOAT_FACTORS: usize = HEADER_BYTES + 11 * size_of::<f32>();
const TRANSMISSION_FACTORS: usize = CLEARCOAT_FACTORS + 7 * size_of::<f32>();
const VERTEX_COLOR_FLAG: usize = TRANSMISSION_FACTORS + 15 * size_of::<f32>();
const ALPHA_TAG: usize = VERTEX_COLOR_FLAG + 1;
const OPAQUE_SHADING_TAG: usize = ALPHA_TAG + 2;
const OPAQUE_TEXTURES: usize = OPAQUE_SHADING_TAG + 1;
const TEXTURE_SAMPLER: usize = 1 + 32 + 1;
const TEXTURE_PREFIX: usize = TEXTURE_SAMPLER + 6;

fn texture(slot: u8) -> TextureBinding3d {
    let mut product = [0; 32];
    product[15] = 1;
    product[31] = slot;
    let value = f32::from(slot);
    TextureBinding3d {
        texture: AssetProductRef::from_bytes(product).unwrap().into(),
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
fn nmat_v1_preserves_factors_and_all_fifteen_texture_slots() {
    let descriptor = Material3dDescriptor {
        shading_model: ShadingModel3d::Pbr,
        base_color: Color::rgba(0.25, 0.5, 0.75, 0.875),
        metallic: 0.375,
        roughness: 0.625,
        emissive: nara_core::LinearRgb::new(2.0, 0.125, 0.5),
        normal_scale: 1.25,
        occlusion_strength: 0.5,
        alpha_mode: AlphaMode::Mask { cutoff: 0.25 },
        double_sided: true,
        clearcoat_factor: 0.75,
        clearcoat_roughness: 0.25,
        clearcoat_normal_scale: -0.5,
        sheen_color: nara_core::LinearRgb::new(0.125, 0.375, 0.875),
        sheen_roughness: 0.625,
        transmission_factor: 0.375,
        ior: 1.75,
        thickness_factor: 0.625,
        attenuation_distance: 12.0,
        attenuation_color: nara_core::LinearRgb::new(0.2, 0.4, 0.8),
        subsurface_factor: 0.25,
        subsurface_color: nara_core::LinearRgb::new(0.3, 0.5, 0.7),
        subsurface_radius: 0.75,
        anisotropy_strength: 0.5,
        anisotropy_rotation: -0.75,
        height_scale: 0.125,
        use_vertex_colors: true,
        vertex_alpha_as_ao: false,
        instance_custom_x_as_ao: false,
        sharp_bilinear: true,
        bloom_contribution: 1.0,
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
        custom_shader: None,
        mtoon: None,
    };
    let asset = Material3dAsset::new(descriptor.clone()).unwrap();
    let bytes = asset.encode_cooked().unwrap();
    assert_eq!(&bytes[..HEADER_BYTES], b"NMAT\x01\x00");
    let base = [
        0.25, 0.5, 0.75, 0.875, 0.375, 0.625, 2.0, 0.125, 0.5, 1.25, 0.5,
    ];
    let clearcoat_and_sheen = [0.75, 0.25, -0.5, 0.125, 0.375, 0.875, 0.625];
    assert!(
        bytes[HEADER_BYTES..TRANSMISSION_FACTORS]
            .iter()
            .copied()
            .eq(base
                .into_iter()
                .chain(clearcoat_and_sheen)
                .flat_map(f32::to_le_bytes))
    );
    assert_eq!(bytes[ALPHA_TAG], 1);
    assert_eq!(
        &bytes[ALPHA_TAG + 1..][..size_of::<f32>()],
        &0.25_f32.to_le_bytes()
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
    assert!(decoded.dependencies().eq((1..=15).map(|slot| (
        texture(slot).texture.product_ref().unwrap(),
        NpakEntryKind::Image
    ))));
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
        (LinearRgb::BLACK, 0.0)
    );
    assert_eq!(defaults.ior, 1.5);
    assert_eq!(defaults.attenuation_distance, f32::INFINITY);
    assert_eq!(defaults.attenuation_color, LinearRgb::WHITE);
    assert!(!defaults.use_vertex_colors);
    let uv_transform = UvTransform2d::default();
    assert_eq!(uv_transform.offset, Vec2::ZERO);
    assert_eq!(uv_transform.scale, Vec2::ONE);
    assert_eq!(uv_transform.rotation, 0.0);

    let asset = Material3dAsset::new(Material3dDescriptor {
        shading_model: ShadingModel3d::Unlit,
        base_color_texture: Some(TextureBinding3d {
            uv_transform,
            ..texture(1)
        }),
        ..defaults
    })
    .unwrap();
    let bytes = asset.encode_cooked().unwrap();
    assert_eq!(bytes[OPAQUE_SHADING_TAG], 1);
    assert_eq!(Material3dAsset::from_cooked(&bytes).unwrap(), asset);
    assert!(asset.dependencies().eq([(
        texture(1).texture.product_ref().unwrap(),
        NpakEntryKind::Image
    )]));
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
        invalid[4..HEADER_BYTES].copy_from_slice(&version.to_le_bytes());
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
fn nmat_rejects_invalid_alpha_sampler_tags_and_nonfinite_base_values() {
    let bytes = Material3dAsset::new(Material3dDescriptor {
        alpha_mode: AlphaMode::Mask { cutoff: 0.5 },
        base_color_texture: Some(texture(1)),
        ..Default::default()
    })
    .unwrap()
    .encode_cooked()
    .unwrap();
    let sampler = OPAQUE_TEXTURES + size_of::<f32>() + TEXTURE_SAMPLER;
    for (offset, tag, reason) in [
        (ALPHA_TAG, 5, "unknown alpha mode"),
        (sampler, 2, "unknown sampler filter"),
        (sampler + 1, 2, "unknown sampler filter"),
        (sampler + 2, 3, "unknown mipmap filter"),
        (sampler + 3, 3, "unknown sampler address mode"),
        (sampler + 4, 3, "unknown sampler address mode"),
        (sampler + 5, 0, "invalid sampler anisotropy clamp"),
        (sampler + 5, 17, "invalid sampler anisotropy clamp"),
    ] {
        let mut invalid = bytes.clone();
        invalid[offset] = tag;
        assert!(
            matches!(Material3dAsset::from_cooked(&invalid), Err(InvalidCooked(found)) if found == reason),
            "expected {reason} at byte {offset}"
        );
    }
    for (offset, factor) in [
        (HEADER_BYTES, "base color"),
        (ALPHA_TAG + 1, "alpha cutoff"),
    ] {
        for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut invalid = bytes.clone();
            invalid[offset..][..size_of::<f32>()].copy_from_slice(&value.to_le_bytes());
            assert!(
                matches!(Material3dAsset::from_cooked(&invalid),
                Err(CookedModelAssetError::Material(Material3dAssetError::InvalidFactor(found)))
                    if found == factor),
                "expected {factor} to reject {value}"
            );
        }
    }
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
    for (offset, bad_byte, reason) in [
        (OPAQUE_SHADING_TAG, 3, "unknown shading model"),
        (
            sheen_roughness_presence,
            2,
            "invalid boolean or presence tag",
        ),
    ] {
        let mut invalid = bytes.clone();
        invalid[offset] = bad_byte;
        assert!(matches!(
            Material3dAsset::from_cooked(&invalid),
            Err(InvalidCooked(found)) if found == reason
        ));
    }
    for bit in [0x40, 0x80] {
        let mut invalid_flags = bytes.clone();
        invalid_flags[VERTEX_COLOR_FLAG] |= bit;
        assert!(matches!(
            Material3dAsset::from_cooked(&invalid_flags),
            Err(InvalidCooked("unknown material flags"))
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
        let offset = CLEARCOAT_FACTORS + index * size_of::<f32>();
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
fn nmat_rejects_invalid_transmission_volume_subsurface_anisotropy_and_height() {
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
        let start = TRANSMISSION_FACTORS + index * size_of::<f32>();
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
fn layered_material_validates_texture_transforms_and_accepts_factor_boundaries() {
    let mut bad = texture(15);
    bad.uv_transform.rotation = f32::NAN;
    for (slot, descriptor) in [
        (
            "transmission",
            Material3dDescriptor {
                transmission_texture: Some(bad.clone()),
                ..Default::default()
            },
        ),
        (
            "thickness",
            Material3dDescriptor {
                thickness_texture: Some(bad.clone()),
                ..Default::default()
            },
        ),
        (
            "subsurface",
            Material3dDescriptor {
                subsurface_texture: Some(bad.clone()),
                ..Default::default()
            },
        ),
        (
            "anisotropy",
            Material3dDescriptor {
                anisotropy_texture: Some(bad.clone()),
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
    assert_eq!(defaults.subsurface_color, LinearRgb::WHITE);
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
            attenuation_color: nara_core::LinearRgb::new(1.0, 0.0, 0.5),
            subsurface_factor: 1.0,
            subsurface_color: nara_core::LinearRgb::new(0.0, 1.0, 0.5),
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

#[test]
fn nmat_v1_pbr_and_unlit_bytes_remain_bit_identical() {
    // Regression lock: default PBR and Unlit NMAT v1 wire layouts must not shift by a single byte.
    let pbr = Material3dAsset::default().encode_cooked().unwrap();
    let expected_len = OPAQUE_TEXTURES + 15;
    assert_eq!(pbr.len(), expected_len);
    assert_eq!(&pbr[..HEADER_BYTES], b"NMAT\x01\x00");
    assert_eq!(pbr[OPAQUE_SHADING_TAG], 0);
    assert_eq!(&pbr[OPAQUE_TEXTURES..], &[0_u8; 15]);

    let unlit = Material3dAsset::new(Material3dDescriptor {
        shading_model: ShadingModel3d::Unlit,
        ..Default::default()
    })
    .unwrap()
    .encode_cooked()
    .unwrap();
    assert_eq!(unlit.len(), expected_len);
    assert_eq!(unlit[OPAQUE_SHADING_TAG], 1);
    let mut expected_unlit = pbr.clone();
    expected_unlit[OPAQUE_SHADING_TAG] = 1;
    assert_eq!(unlit, expected_unlit);
}

#[test]
fn nmat_v1_mtoon_round_trips_all_factors_and_textures_and_rejects_malformed() {
    let mtoon = MToonDescriptor {
        shade_color: LinearRgb::new(0.6, 0.4, 0.5),
        shading_shift: -0.15,
        shading_shift_scale: 0.35,
        shading_toony: 0.85,
        gi_equalization: 0.5,
        matcap_color: LinearRgb::new(0.9, 0.8, 0.7),
        parametric_rim_color: LinearRgb::new(0.2, 0.4, 0.8),
        parametric_rim_fresnel_power: 4.0,
        parametric_rim_lift: 0.1,
        rim_lighting_mix: 0.6,
        outline_width_mode: MToonOutlineWidthMode::ScreenCoordinates,
        outline_width_factor: 0.005,
        outline_color: LinearRgb::new(0.1, 0.15, 0.2),
        outline_lighting_mix: 0.4,
        uv_animation_scroll_x_speed: 0.25,
        uv_animation_scroll_y_speed: -0.5,
        uv_animation_rotation_speed: 1.25,
        transparent_with_z_write: true,
        render_queue_offset: -7,
        shade_color_texture: Some(texture(16)),
        shading_shift_texture: Some(texture(17)),
        matcap_texture: Some(texture(18)),
        rim_texture: Some(texture(19)),
        outline_width_texture: Some(texture(20)),
        uv_animation_mask_texture: Some(texture(21)),
    };
    assert_eq!(mtoon.clamped_render_queue_offset(), -7);
    let descriptor = Material3dDescriptor {
        shading_model: ShadingModel3d::MToon,
        base_color: Color::rgba(0.9, 0.85, 0.8, 0.95),
        alpha_mode: AlphaMode::Blend(BlendMode::Straight),
        base_color_texture: Some(texture(1)),
        normal_texture: Some(texture(3)),
        emissive_texture: Some(texture(5)),
        mtoon: Some(Box::new(mtoon.clone())),
        ..Default::default()
    };
    let asset = Material3dAsset::new(descriptor.clone()).unwrap();
    let bytes = asset.encode_cooked().unwrap();
    assert_eq!(bytes[OPAQUE_SHADING_TAG], 2);

    let decoded = Material3dAsset::from_cooked(&bytes).unwrap();
    assert_eq!(decoded.descriptor(), &descriptor);
    assert_eq!(decoded.encode_cooked().unwrap(), bytes);
    assert!(
        decoded
            .dependencies()
            .eq([1_u8, 3, 5, 16, 17, 18, 19, 20, 21].map(|slot| (
                texture(slot).texture.product_ref().unwrap(),
                NpakEntryKind::Image
            )))
    );

    // MToon with absent descriptor also round-trips cleanly.
    let minimal = Material3dAsset::new(Material3dDescriptor {
        shading_model: ShadingModel3d::MToon,
        mtoon: None,
        ..Default::default()
    })
    .unwrap();
    let minimal_bytes = minimal.encode_cooked().unwrap();
    assert_eq!(minimal_bytes.len(), OPAQUE_TEXTURES + 15 + 1);
    assert_eq!(
        Material3dAsset::from_cooked(&minimal_bytes).unwrap(),
        minimal
    );

    // Every truncated prefix of a full MToon NMAT payload is rejected.
    for len in 0..bytes.len() {
        assert!(
            Material3dAsset::from_cooked(&bytes[..len]).is_err(),
            "prefix len {len} should fail"
        );
    }

    // Trailing byte rejected.
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert!(matches!(
        Material3dAsset::from_cooked(&trailing),
        Err(InvalidCooked("unexpected trailing bytes"))
    ));

    // Reject MToon descriptor attached to PBR or Unlit.
    assert!(matches!(
        Material3dAsset::new(Material3dDescriptor {
            shading_model: ShadingModel3d::Pbr,
            mtoon: Some(Box::new(MToonDescriptor::default())),
            ..Default::default()
        }),
        Err(Material3dAssetError::InvalidFactor("mtoon descriptor"))
    ));

    // Reject invalid outline mode, invalid render queue offset, invalid factors, and nonfinite UV.
    let plain_mtoon = Material3dAsset::new(Material3dDescriptor {
        shading_model: ShadingModel3d::MToon,
        mtoon: Some(Box::new(MToonDescriptor::default())),
        ..Default::default()
    })
    .unwrap()
    .encode_cooked()
    .unwrap();
    let mtoon_start = OPAQUE_TEXTURES + 15;
    let mtoon_body = mtoon_start + 1;
    let outline_mode_offset = mtoon_body + 16 * size_of::<f32>();
    let transparent_z_offset = outline_mode_offset + 1 + 8 * size_of::<f32>();
    let render_queue_offset_pos = transparent_z_offset + 1;

    let mut bad_presence = plain_mtoon.clone();
    bad_presence[mtoon_start] = 2;
    assert!(matches!(
        Material3dAsset::from_cooked(&bad_presence),
        Err(InvalidCooked("invalid boolean or presence tag"))
    ));

    let mut bad_outline_mode = plain_mtoon.clone();
    bad_outline_mode[outline_mode_offset] = 3;
    assert!(matches!(
        Material3dAsset::from_cooked(&bad_outline_mode),
        Err(InvalidCooked("unknown MToon outline width mode"))
    ));

    let mut bad_zwrite = plain_mtoon.clone();
    bad_zwrite[transparent_z_offset] = 2;
    assert!(matches!(
        Material3dAsset::from_cooked(&bad_zwrite),
        Err(InvalidCooked("invalid boolean or presence tag"))
    ));

    for bad_offset in [-10_i8, 10, i8::MIN, i8::MAX] {
        let mut bad_queue = plain_mtoon.clone();
        bad_queue[render_queue_offset_pos] = bad_offset.to_le_bytes()[0];
        assert!(matches!(
            Material3dAsset::from_cooked(&bad_queue),
            Err(CookedModelAssetError::Material(
                Material3dAssetError::InvalidFactor("mtoon render queue offset")
            ))
        ));
    }

    for bad_toony in [-0.1_f32, 1.1, f32::NAN] {
        let mut invalid = plain_mtoon.clone();
        let offset = mtoon_body + 5 * size_of::<f32>();
        invalid[offset..][..4].copy_from_slice(&bad_toony.to_le_bytes());
        assert!(matches!(
            Material3dAsset::from_cooked(&invalid),
            Err(CookedModelAssetError::Material(
                Material3dAssetError::InvalidFactor("mtoon shading toony")
            ))
        ));
    }

    let mut bad_uv = texture(16);
    bad_uv.uv_transform.offset.x = f32::INFINITY;
    assert!(matches!(
        Material3dAsset::new(Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            mtoon: Some(Box::new(MToonDescriptor {
                shade_color_texture: Some(bad_uv),
                ..Default::default()
            })),
            ..Default::default()
        }),
        Err(Material3dAssetError::InvalidUvTransform {
            slot: "shade color"
        })
    ));
}

#[test]
fn mesh_uv_texture_bindings_include_mtoon_uv_slots_and_exclude_matcap() {
    let mut shade_uv1 = texture(16);
    shade_uv1.uv_set = TextureUvSet::Uv1;
    let mut matcap_uv1 = texture(18);
    matcap_uv1.uv_set = TextureUvSet::Uv1;

    // MatCap alone uses view-space sphere mapping, so it must NOT require mesh UV1.
    let matcap_only = Material3dDescriptor {
        shading_model: ShadingModel3d::MToon,
        mtoon: Some(Box::new(MToonDescriptor {
            matcap_texture: Some(matcap_uv1.clone()),
            ..Default::default()
        })),
        ..Default::default()
    };
    assert_eq!(matcap_only.required_uv_sets(), (false, false));
    assert_eq!(matcap_only.mesh_uv_texture_bindings().count(), 0);

    // Shade color texture on UV1 MUST be reported by mesh_uv_texture_bindings and required_uv_sets.
    let shade_only = Material3dDescriptor {
        shading_model: ShadingModel3d::MToon,
        mtoon: Some(Box::new(MToonDescriptor {
            shade_color_texture: Some(shade_uv1.clone()),
            matcap_texture: Some(matcap_uv1),
            ..Default::default()
        })),
        ..Default::default()
    };
    assert_eq!(shade_only.required_uv_sets(), (false, true));
    let slots: Vec<_> = shade_only
        .mesh_uv_texture_bindings()
        .map(|(slot, binding)| (slot, binding.uv_set))
        .collect();
    assert_eq!(slots, vec![("shade color", TextureUvSet::Uv1)]);

    // All 5 MToon mesh-UV slots are included (matcap excluded) alongside base slots.
    let mut uv0_tex = texture(2);
    uv0_tex.uv_set = TextureUvSet::Uv0;
    let combined = Material3dDescriptor {
        shading_model: ShadingModel3d::MToon,
        base_color_texture: Some(uv0_tex.clone()),
        mtoon: Some(Box::new(MToonDescriptor {
            shade_color_texture: Some(shade_uv1),
            shading_shift_texture: Some(uv0_tex.clone()),
            matcap_texture: Some(texture(18)),
            rim_texture: Some(uv0_tex.clone()),
            outline_width_texture: Some(uv0_tex.clone()),
            uv_animation_mask_texture: Some(uv0_tex),
            ..Default::default()
        })),
        ..Default::default()
    };
    assert_eq!(combined.required_uv_sets(), (true, true));
    let names: Vec<_> = combined
        .mesh_uv_texture_bindings()
        .map(|(slot, _)| slot)
        .collect();
    assert_eq!(
        names,
        vec![
            "base color",
            "shade color",
            "shading shift",
            "rim",
            "outline width",
            "uv animation mask",
        ]
    );
}

#[test]
fn custom_section_is_strictly_opt_in_and_typed() {
    let shader = texture(2).texture.product_ref().unwrap();
    let image = texture(1).texture.product_ref().unwrap();
    let mut binding = CustomShaderBinding3d {
        shader,
        interface_digest: Some([7; 32]),
        parameters: [
            ("scale".into(), CustomShaderParamValue3d::F32(2.)),
            ("offset".into(), CustomShaderParamValue3d::Vec2([1., -0.])),
            (
                "direction".into(),
                CustomShaderParamValue3d::Vec3([0., 0., 1.]),
            ),
            ("tint".into(), CustomShaderParamValue3d::Vec4([0.5; 4])),
            ("layers".into(), CustomShaderParamValue3d::U32(3)),
            ("mode".into(), CustomShaderParamValue3d::I32(-1)),
        ]
        .into(),
        textures: vec![CustomShaderTexture3d {
            slot: 3,
            texture: image.into(),
            sampler: SamplerDescriptor::default(),
        }],
    };
    for shading_model in [
        ShadingModel3d::Pbr,
        ShadingModel3d::Unlit,
        ShadingModel3d::MToon,
    ] {
        let mut d = Material3dDescriptor {
            shading_model,
            ..Default::default()
        };
        let mut base = Material3dAsset::new(d.clone())
            .unwrap()
            .encode_cooked()
            .unwrap();
        assert_eq!(
            base.len(),
            OPAQUE_TEXTURES + 15 + usize::from(shading_model == ShadingModel3d::MToon)
        );
        d.custom_shader = Some(Box::new(binding.clone()));
        let asset = Material3dAsset::new(d).unwrap();
        let bytes = asset.encode_cooked().unwrap();
        base[VERTEX_COLOR_FLAG] |= FLAG_HAS_CUSTOM_SHADER;
        assert!(bytes.starts_with(&base));
        let mut bad_sampler = bytes.clone();
        *bad_sampler.last_mut().unwrap() = 0;
        assert!(Material3dAsset::from_cooked(&bad_sampler).is_err());
        let mut bad_count = bytes.clone();
        let count_offset = base.len() + 32 + 1 + 32;
        bad_count[count_offset..count_offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(Material3dAsset::from_cooked(&bad_count).is_err());
        assert_eq!(Material3dAsset::from_cooked(&bytes).unwrap(), asset);
        assert!(Material3dAsset::from_cooked(&bytes[..bytes.len() - 1]).is_err());
        assert_eq!(asset.image_dependencies().collect::<Vec<_>>(), [image]);
        assert_eq!(
            asset.dependencies().collect::<Vec<_>>(),
            [
                (image, NpakEntryKind::Image),
                (shader, NpakEntryKind::Shader3d)
            ]
        );
    }
    let invalid = |b: CustomShaderBinding3d| {
        Material3dAsset::new(Material3dDescriptor {
            custom_shader: Some(Box::new(b)),
            ..Default::default()
        })
        .is_err()
    };
    binding.textures.push(binding.textures[0].clone());
    assert!(invalid(binding.clone()));
    binding.textures.pop();
    binding
        .parameters
        .insert("scale".into(), CustomShaderParamValue3d::F32(f32::INFINITY));
    assert!(invalid(binding));
}

#[test]
fn nmat_v1_ao_only_changes_the_two_reserved_bits() {
    // Frozen pre-AO v1 layout with vertex tint and sharp filtering enabled.
    let mut expected = b"NMAT\x01\x00".to_vec();
    let base = [1., 1., 1., 1., 0., 1., 0., 0., 0., 1., 1.];
    let clearcoat_and_sheen = [0., 0., 1., 0., 0., 0., 0.];
    let volume = [0., 1.5, 0., f32::INFINITY, 1., 1., 1.];
    let subsurface_and_height = [0., 1., 1., 1., 0., 0., 0., 0.];
    expected.extend(
        base.into_iter()
            .chain(clearcoat_and_sheen)
            .chain(volume)
            .chain(subsurface_and_height)
            .flat_map(f32::to_le_bytes),
    );
    assert_eq!(expected.len(), VERTEX_COLOR_FLAG);
    expected.resize(OPAQUE_TEXTURES + 15, 0);
    let defaults = Material3dDescriptor::default();
    assert!(!defaults.vertex_alpha_as_ao && !defaults.instance_custom_x_as_ao);
    for (vertex, instance, flags) in [
        (false, false, 3),
        (true, false, 11),
        (false, true, 19),
        (true, true, 27),
    ] {
        let asset = Material3dAsset::new(Material3dDescriptor {
            use_vertex_colors: true,
            sharp_bilinear: true,
            vertex_alpha_as_ao: vertex,
            instance_custom_x_as_ao: instance,
            ..Default::default()
        })
        .unwrap();
        expected[VERTEX_COLOR_FLAG] = flags;
        assert_eq!(asset.encode_cooked().unwrap(), expected);
        assert_eq!(Material3dAsset::from_cooked(&expected).unwrap(), asset);
    }
}

#[test]
fn nmat_v1_bloom_contribution_is_opt_in_and_round_trips_across_models() {
    let default_bytes = Material3dAsset::default().encode_cooked().unwrap();
    assert_eq!(
        default_bytes[VERTEX_COLOR_FLAG] & FLAG_HAS_BLOOM_CONTRIBUTION,
        0
    );

    for shading_model in [
        ShadingModel3d::Pbr,
        ShadingModel3d::Unlit,
        ShadingModel3d::MToon,
    ] {
        for bloom_contribution in [0.0_f32, 0.25, 0.5, 0.99] {
            let desc = Material3dDescriptor {
                shading_model,
                bloom_contribution,
                mtoon: (shading_model == ShadingModel3d::MToon)
                    .then(|| Box::new(MToonDescriptor::default())),
                ..Default::default()
            };
            let asset = Material3dAsset::new(desc.clone()).unwrap();
            let bytes = asset.encode_cooked().unwrap();
            assert_ne!(bytes[VERTEX_COLOR_FLAG] & FLAG_HAS_BLOOM_CONTRIBUTION, 0);
            assert_eq!(
                &bytes[bytes.len() - size_of::<f32>()..],
                &bloom_contribution.to_le_bytes()
            );
            let decoded = Material3dAsset::from_cooked(&bytes).unwrap();
            assert_eq!(decoded.descriptor(), &desc);
            assert_eq!(decoded.encode_cooked().unwrap(), bytes);

            // Truncating the trailing bloom contribution float fails cleanly.
            assert!(matches!(
                Material3dAsset::from_cooked(&bytes[..bytes.len() - 1]),
                Err(InvalidCooked("truncated field"))
            ));
        }
    }

    // Reject out-of-range or nonfinite bloom contribution values both in-memory and on the wire.
    let mut bad_wire = Material3dAsset::new(Material3dDescriptor {
        bloom_contribution: 0.5,
        ..Default::default()
    })
    .unwrap()
    .encode_cooked()
    .unwrap();
    let tail = bad_wire.len() - size_of::<f32>();
    for invalid in [-0.01_f32, 1.01, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert!(matches!(
            Material3dAsset::new(Material3dDescriptor {
                bloom_contribution: invalid,
                ..Default::default()
            }),
            Err(Material3dAssetError::InvalidFactor("bloom contribution"))
        ));
        bad_wire[tail..].copy_from_slice(&invalid.to_le_bytes());
        assert!(matches!(
            Material3dAsset::from_cooked(&bad_wire),
            Err(CookedModelAssetError::Material(
                Material3dAssetError::InvalidFactor("bloom contribution")
            ))
        ));
    }
}

use crate::{AssetProductRef, NpakEntryKind, model::Material3dAssetError};

use super::*;

const EXTENDED_FACTORS: usize = 7 + 11 * size_of::<f32>();
const ALPHA_TAG: usize = EXTENDED_FACTORS + 7 * size_of::<f32>();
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
fn nmat3_preserves_advanced_factors_and_all_ten_texture_slots() {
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
    };
    let asset = Material3dAsset::new(descriptor.clone()).unwrap();
    let bytes = asset.encode_cooked().unwrap();
    assert_eq!(&bytes[..7], b"NMAT3\x01\x00");
    let extended = [0.75, 0.25, -0.5, 0.125, 0.375, 0.875, 0.625];
    assert!(
        bytes[EXTENDED_FACTORS..ALPHA_TAG]
            .iter()
            .copied()
            .eq(extended.into_iter().flat_map(f32::to_le_bytes))
    );
    let mask_textures = OPAQUE_TEXTURES + size_of::<f32>();
    let texture_bytes = TEXTURE_PREFIX + 5 * size_of::<f32>();
    assert_eq!(bytes.len(), mask_textures + 10 * texture_bytes);
    let last_transform = mask_textures + 9 * texture_bytes + TEXTURE_PREFIX;
    let transform = [-1.25, 2.5, -10.0, 5.0, -0.625];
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
            .eq((1..=10).map(|slot| (texture(slot).image, NpakEntryKind::Image)))
    );
}

#[test]
fn nmat3_preserves_unlit_with_identity_uvs_and_neutral_layer_defaults() {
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
fn nmat3_rejects_unsupported_versions_bad_magic_truncation_and_trailing_data() {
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
        invalid[5..7].copy_from_slice(&version.to_le_bytes());
        assert!(matches!(
            Material3dAsset::from_cooked(&invalid),
            Err(CookedModelAssetError::UnsupportedVersion(found)) if found == version
        ));
    }
    invalid.clone_from(&bytes);
    invalid[4] = b'2';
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
fn nmat3_rejects_malformed_extension_data() {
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

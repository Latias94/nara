use super::*;

use crate::image::AnisotropyClamp;
use CookedModelAssetError::InvalidCooked;

fn check_envelope<T>(
    bytes: &[u8],
    magic: &[u8],
    version: u16,
    decode: fn(&[u8]) -> Result<T, CookedModelAssetError>,
) {
    assert_eq!(&bytes[..magic.len()], magic);
    assert_eq!(&bytes[magic.len()..][..2], &version.to_le_bytes());
    for len in 0..bytes.len() {
        assert!(
            decode(&bytes[..len]).is_err(),
            "accepted a {len}-byte prefix"
        );
    }
    let mut corrupt = bytes.to_vec();
    corrupt.push(0);
    assert!(matches!(decode(&corrupt), Err(InvalidCooked(_))));
    corrupt.pop();
    let unsupported = version + 1;
    corrupt[magic.len()..][..2].copy_from_slice(&unsupported.to_le_bytes());
    assert!(matches!(
        decode(&corrupt),
        Err(CookedModelAssetError::UnsupportedVersion(found)) if found == unsupported
    ));
    corrupt[0] = b'!';
    assert!(matches!(
        decode(&corrupt),
        Err(InvalidCooked("incorrect magic"))
    ));
}

#[test]
fn nmsh_round_trips_static_and_skinned_meshes() {
    let static_mesh = MeshAsset::from_streams(
        positions(),
        Indices::U16(vec![0, 1, 1, 2]),
        MeshAttributes {
            tex_coords_1: Some(vec![Vec2::ONE; 3]),
            ..MeshAttributes::default()
        },
        MeshTopology::LineList,
        vec![SubMeshRange {
            first_index: 2,
            index_count: 2,
        }],
    )
    .unwrap();
    for asset in [mesh(), static_mesh] {
        let bytes = asset.encode_cooked().unwrap();
        let decoded = MeshAsset::from_cooked(&bytes).unwrap();
        assert_eq!(decoded, asset);
        assert_eq!(decoded.encode_cooked().unwrap(), bytes);
        check_envelope(&bytes, b"NMSH", 1, MeshAsset::from_cooked);
    }
}

#[test]
fn nmsh_rejects_unknown_streams_impossible_counts_and_invalid_values() {
    let bytes = mesh().encode_cooked().unwrap();
    let mut invalid = bytes.clone();
    invalid[7] |= 0x80;
    assert!(matches!(
        MeshAsset::from_cooked(&invalid),
        Err(InvalidCooked("unknown mesh stream flags"))
    ));

    invalid.clone_from(&bytes);
    invalid[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        MeshAsset::from_cooked(&invalid),
        Err(InvalidCooked(_)) | Err(CookedModelAssetError::TooLarge)
    ));

    invalid.clone_from(&bytes);
    invalid[22..26].copy_from_slice(&f32::NAN.to_le_bytes());
    assert!(matches!(
        MeshAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Mesh(
            MeshAssetError::InvalidAttribute {
                attribute: "position",
                vertex: 0
            }
        ))
    ));

    invalid.clone_from(&bytes);
    let first_index = 22 + 3 * 12;
    invalid[first_index..][..4].copy_from_slice(&3u32.to_le_bytes());
    assert!(matches!(
        MeshAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Mesh(
            MeshAssetError::IndexOutOfBounds {
                index: 0,
                vertex: 3
            }
        ))
    ));

    let mut invalid = bytes;
    let last_weight = invalid.len() - 4;
    invalid[last_weight..].copy_from_slice(&1.0f32.to_le_bytes());
    assert!(matches!(
        MeshAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Mesh(
            MeshAssetError::InvalidAttribute {
                attribute: "skin weights",
                vertex: 2
            }
        ))
    ));
}

#[test]
fn nskl_round_trips_in_palette_order_and_rejects_bad_joint_rows() {
    const FIRST_PARENT: usize = 10;
    const FIRST_NAME: usize = FIRST_PARENT + 4 + 48 + 2;
    const SECOND_PARENT: usize = FIRST_NAME + "hand".len() + 48;
    let asset = skeleton();
    let bytes = asset.encode_cooked().unwrap();
    assert_eq!(SkeletonAsset::from_cooked(&bytes).unwrap(), asset);
    check_envelope(&bytes, b"NSKL", 1, SkeletonAsset::from_cooked);

    let mut invalid = bytes.clone();
    invalid[SECOND_PARENT..][..4].copy_from_slice(&0u32.to_le_bytes());
    assert!(matches!(
        SkeletonAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Skeleton(
            SkeletonAssetError::Hierarchy(HierarchyError::Cycle { .. })
        ))
    ));

    invalid.clone_from(&bytes);
    invalid[FIRST_PARENT..][..4].copy_from_slice(&2u32.to_le_bytes());
    assert!(matches!(
        SkeletonAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Skeleton(
            SkeletonAssetError::Hierarchy(HierarchyError::ParentOutOfBounds {
                index: 0,
                parent: 2
            })
        ))
    ));

    invalid.clone_from(&bytes);
    invalid[FIRST_NAME] = 0xff;
    assert!(matches!(
        SkeletonAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Utf8(_))
    ));

    let mut invalid = bytes;
    invalid[FIRST_NAME + "hand".len()..][..48].fill(0);
    assert!(matches!(
        SkeletonAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Skeleton(
            SkeletonAssetError::InvalidInverseBind { index: 0 }
        ))
    ));
}

#[test]
fn nmat3_round_trips_material_slots_and_alpha_modes() {
    let opaque = Material3dAsset::default();
    let blend = Material3dAsset::new(Material3dDescriptor {
        alpha_mode: MaterialAlphaMode::Blend,
        ..Material3dDescriptor::default()
    })
    .unwrap();
    let mut textured = material().descriptor().clone();
    let base_color = textured.base_color_texture.as_mut().unwrap();
    base_color.sampler.anisotropy_clamp = AnisotropyClamp::MAX;
    let textured = Material3dAsset::new(textured).unwrap();
    for asset in [opaque, textured, blend] {
        let bytes = asset.encode_cooked().unwrap();
        let decoded = Material3dAsset::from_cooked(&bytes).unwrap();
        assert_eq!(decoded, asset);
        assert_eq!(decoded.encode_cooked().unwrap(), bytes);
        check_envelope(&bytes, b"NMAT3", 2, Material3dAsset::from_cooked);
    }
}

#[test]
fn nmat3_rejects_invalid_texture_tags_references_and_factors() {
    const FACTORS: usize = 7;
    const MASK: usize = FACTORS + 11 * 4;
    const FIRST_IMAGE: usize = MASK + 1 + 4 + 1 + 1;
    const FIRST_SAMPLER: usize = FIRST_IMAGE + 32 + 1;
    let bytes = material().encode_cooked().unwrap();
    for (offset, tag) in [
        (MASK, 3),
        (FIRST_IMAGE - 1, 2),
        (FIRST_SAMPLER - 1, 2),
        (FIRST_SAMPLER, 2),
        (FIRST_SAMPLER + 3, 3),
        (FIRST_SAMPLER + 5, 0),
        (FIRST_SAMPLER + 5, 17),
    ] {
        let mut invalid = bytes.clone();
        invalid[offset] = tag;
        assert!(matches!(
            Material3dAsset::from_cooked(&invalid),
            Err(InvalidCooked(_))
        ));
    }

    let mut invalid = bytes.clone();
    invalid[5..7].copy_from_slice(&1u16.to_le_bytes());
    assert!(matches!(
        Material3dAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::UnsupportedVersion(1))
    ));

    invalid.clone_from(&bytes);
    invalid[FIRST_IMAGE..][..16].fill(0);
    assert!(matches!(
        Material3dAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Product(_))
    ));

    invalid.clone_from(&bytes);
    invalid[FACTORS + 5 * 4..][..4].copy_from_slice(&1.5f32.to_le_bytes());
    assert!(matches!(
        Material3dAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Material(
            Material3dAssetError::InvalidFactor("roughness")
        ))
    ));
}

#[test]
fn nmdl_round_trips_the_model_hierarchy_and_checks_nested_records() {
    const FIRST_NODE_UUID: usize = 10;
    const FIRST_PARENT: usize = FIRST_NODE_UUID + 16;
    const FIRST_SKELETON: usize = FIRST_PARENT + 4 + 48 + 2 + "body".len();
    const FIRST_JOINT: usize = FIRST_SKELETON + 1 + 32 + 4;
    const FIRST_PRIMITIVE_COUNT: usize = FIRST_JOINT + 2 * 4;
    const FIRST_MESH: usize = FIRST_PRIMITIVE_COUNT + 4;
    let asset = model();
    let bytes = asset.encode_cooked().unwrap();
    let decoded = ModelAsset::from_cooked(&bytes).unwrap();
    assert_eq!(decoded, asset);
    assert_eq!(decoded.animation_clips(), &[product(10, 6), product(10, 5)]);
    assert_eq!(decoded.encode_cooked().unwrap(), bytes);
    check_envelope(&bytes, b"NMDL", 2, ModelAsset::from_cooked);

    let mut invalid = bytes.clone();
    invalid[FIRST_NODE_UUID..][..16].fill(0);
    assert!(matches!(
        ModelAsset::from_cooked(&invalid),
        Err(InvalidCooked("nil model node UUID"))
    ));

    invalid.clone_from(&bytes);
    invalid[FIRST_JOINT..][..4].copy_from_slice(&2u32.to_le_bytes());
    assert!(matches!(
        ModelAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Model(
            ModelAssetError::InvalidJointNodes { index: 0 }
        ))
    ));

    invalid.clone_from(&bytes);
    invalid[FIRST_PARENT..][..4].copy_from_slice(&0u32.to_le_bytes());
    assert!(matches!(
        ModelAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Model(ModelAssetError::Hierarchy(
            HierarchyError::Cycle { index: 0 }
        )))
    ));

    invalid.clone_from(&bytes);
    invalid[FIRST_PRIMITIVE_COUNT..][..4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        ModelAsset::from_cooked(&invalid),
        Err(InvalidCooked("record count exceeds remaining bytes"))
    ));

    invalid.clone_from(&bytes);
    invalid[FIRST_MESH..][..16].fill(0);
    assert!(matches!(
        ModelAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Product(_))
    ));

    invalid.clone_from(&bytes);
    let last_clip = invalid.len() - 32;
    invalid[last_clip..].copy_from_slice(&product(10, 6).to_bytes());
    assert!(
        matches!(ModelAsset::from_cooked(&invalid), Err(CookedModelAssetError::Model(ModelAssetError::DuplicateAnimationClip(reference))) if reference == product(10, 6))
    );

    let mut invalid = bytes;
    invalid[FIRST_PARENT + 4..][..4].copy_from_slice(&f32::INFINITY.to_le_bytes());
    assert!(matches!(
        ModelAsset::from_cooked(&invalid),
        Err(CookedModelAssetError::Model(
            ModelAssetError::NonFiniteTransform { index: 0 }
        ))
    ));
}

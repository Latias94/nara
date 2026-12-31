use std::collections::BTreeMap;

use nara_core::{EntityUuid, wire::WireError};
use uuid::Uuid;

use super::*;

fn bone_id(seed: u16) -> EntityUuid {
    let mut bytes = [0_u8; 16];
    bytes[6] = 0x70;
    bytes[8] = 0x80;
    bytes[14..16].copy_from_slice(&(seed + 1).to_be_bytes());
    EntityUuid::try_from_uuid(Uuid::from_bytes(bytes)).unwrap()
}

fn full_sample_rig() -> CharacterRigAsset {
    let skeleton = vec![
        CharacterSkeletonBone {
            bone_index: 0,
            node_index: 10,
            entity_id: bone_id(0),
            name: "Hips".into(),
            parent_bone: None,
        },
        CharacterSkeletonBone {
            bone_index: 1,
            node_index: 11,
            entity_id: bone_id(1),
            name: "Spine".into(),
            parent_bone: Some(0),
        },
        CharacterSkeletonBone {
            bone_index: 2,
            node_index: 12,
            entity_id: bone_id(2),
            name: "Head".into(),
            parent_bone: Some(1),
        },
        CharacterSkeletonBone {
            bone_index: 3,
            node_index: 13,
            entity_id: bone_id(3),
            name: "HairRoot".into(),
            parent_bone: Some(2),
        },
        CharacterSkeletonBone {
            bone_index: 4,
            node_index: 14,
            entity_id: bone_id(4),
            name: "HairTip".into(),
            parent_bone: Some(3),
        },
    ];
    let mut humanoid_bones = BTreeMap::new();
    humanoid_bones.insert("hips".into(), 0);
    humanoid_bones.insert("spine".into(), 1);
    humanoid_bones.insert("head".into(), 2);

    let spring_bone = SpringBoneRig {
        spec_version: "1.0".into(),
        colliders: vec![
            SpringCollider {
                bone: 2,
                shape: SpringColliderShape::SphereInside {
                    offset: [0.0, 0.02, 0.0],
                    radius: 0.15,
                },
                extended_fallback: Some(SpringColliderShape::Sphere {
                    offset: [0.0, 0.0, 0.0],
                    radius: 0.12,
                }),
            },
            SpringCollider {
                bone: 1,
                shape: SpringColliderShape::CapsuleInside {
                    offset: [0.0, 0.0, 0.0],
                    tail: [0.0, 0.25, 0.0],
                    radius: 0.11,
                },
                extended_fallback: Some(SpringColliderShape::Capsule {
                    offset: [0.0, 0.0, 0.0],
                    tail: [0.0, 0.2, 0.0],
                    radius: 0.1,
                }),
            },
            SpringCollider {
                bone: 0,
                shape: SpringColliderShape::Plane {
                    offset: [0.0, -0.5, 0.0],
                    normal: [0.0, 1.0, 0.0],
                },
                extended_fallback: None,
            },
        ],
        collider_groups: vec![SpringColliderGroup {
            name: Some("BodyBounds".into()),
            colliders: vec![0, 1, 2],
        }],
        springs: vec![SpringChain {
            name: Some("Hair".into()),
            center_bone: Some(0),
            collider_groups: vec![0],
            joints: vec![
                SpringJoint {
                    bone: 3,
                    hit_radius: 0.02,
                    stiffness: 1.2,
                    gravity_power: 0.3,
                    gravity_dir: [0.0, -1.0, 0.0],
                    drag_force: 0.4,
                },
                SpringJoint {
                    bone: 4,
                    hit_radius: 0.0,
                    stiffness: 1.0,
                    gravity_power: 0.0,
                    gravity_dir: [0.0, -1.0, 0.0],
                    drag_force: 0.5,
                },
            ],
        }],
    };

    let node_constraints = vec![
        NodeConstraint {
            bone: 3,
            source_bone: 2,
            weight: 0.5,
            kind: NodeConstraintKind::Roll(NodeConstraintRollAxis::Y),
        },
        NodeConstraint {
            bone: 4,
            source_bone: 3,
            weight: 0.75,
            kind: NodeConstraintKind::Aim(NodeConstraintAimAxis::NegativeZ),
        },
        NodeConstraint {
            bone: 1,
            source_bone: 0,
            weight: 0.25,
            kind: NodeConstraintKind::Rotation,
        },
    ];

    let look_at = LookAtRig {
        offset_from_head_bone: Some([0.0, 0.06, -0.05]),
        first_person_bone: Some(2),
        kind: Some(LookAtKind::Bone),
        range_map_horizontal_inner: Some(LookAtRangeMap {
            input_max_value: Some(90.0),
            output_scale: Some(10.0),
        }),
        range_map_horizontal_outer: Some(LookAtRangeMap {
            input_max_value: Some(90.0),
            output_scale: Some(12.0),
        }),
        range_map_vertical_down: Some(LookAtRangeMap {
            input_max_value: Some(90.0),
            output_scale: Some(8.0),
        }),
        range_map_vertical_up: Some(LookAtRangeMap {
            input_max_value: Some(90.0),
            output_scale: Some(11.0),
        }),
    };

    let mut preset = BTreeMap::new();
    preset.insert(
        "happy".into(),
        CharacterExpression {
            morph_target_binds: vec![ExpressionMorphTargetBind {
                bone: 2,
                morph_index: 0,
                weight: 0.9,
            }],
            material_color_binds: vec![ExpressionMaterialColorBind {
                material_ordinal: 0,
                kind: ExpressionMaterialColorKind::ShadeColor,
                target_value: [0.5, 0.25, 0.25, 1.0],
            }],
            texture_transform_binds: vec![ExpressionTextureTransformBind {
                material_ordinal: 0,
                scale: [1.0, 0.5],
                offset: [0.25, 0.1],
            }],
            is_binary: true,
            override_blink: ExpressionOverride::Block,
            override_look_at: ExpressionOverride::Blend,
            override_mouth: ExpressionOverride::None,
        },
    );
    let mut custom = BTreeMap::new();
    custom.insert(
        "wink".into(),
        CharacterExpression {
            morph_target_binds: vec![ExpressionMorphTargetBind {
                bone: 2,
                morph_index: 1,
                weight: 0.5,
            }],
            ..Default::default()
        },
    );

    CharacterRigAsset {
        spec_version: CharacterRigSpecVersion::Vrm1,
        skeleton,
        humanoid_bones,
        spring_bone: Some(spring_bone),
        node_constraints,
        look_at: Some(look_at),
        expressions: Some(CharacterExpressions { preset, custom }),
    }
}

#[test]
fn nchr_v1_round_trips_full_character_rig_deterministically() {
    assert_eq!(STANDARD_HUMANOID_BONES.len(), 55);
    assert_eq!(REQUIRED_HUMANOID_BONES.len(), 15);
    let rig = full_sample_rig();
    let bytes = encode_character_rig(&rig).unwrap();
    assert_eq!(&bytes[..4], CHARACTER_RIG_MAGIC);
    assert_eq!(
        u16::from_le_bytes([bytes[4], bytes[5]]),
        CHARACTER_RIG_VERSION
    );

    let decoded = decode_character_rig(&bytes).unwrap();
    assert_eq!(decoded, rig);
    assert_eq!(decoded.encode_cooked().unwrap(), bytes);
    assert_eq!(CharacterRigAsset::from_cooked(&bytes).unwrap(), rig);

    // Every truncated prefix must fail cleanly without panicking.
    for len in 0..bytes.len() {
        assert!(
            decode_character_rig(&bytes[..len]).is_err(),
            "truncated NCHR prefix {len} should fail"
        );
    }

    // Trailing byte must fail.
    let mut trailing = bytes;
    trailing.push(0);
    assert!(matches!(
        decode_character_rig(&trailing),
        Err(CharacterRigCodecError::Wire(WireError::TrailingBytes(1)))
    ));
}

#[test]
fn nchr_v1_rejects_bad_magic_version_flags_order_and_bounds() {
    let rig = full_sample_rig();
    let bytes = encode_character_rig(&rig).unwrap();

    let mut bad_magic = bytes.clone();
    bad_magic[0] = b'X';
    assert!(matches!(
        decode_character_rig(&bad_magic),
        Err(CharacterRigCodecError::Invalid("incorrect NCHR magic"))
    ));

    let mut bad_version = bytes.clone();
    bad_version[4..6].copy_from_slice(&2_u16.to_le_bytes());
    assert!(matches!(
        decode_character_rig(&bad_version),
        Err(CharacterRigCodecError::UnsupportedVersion(2))
    ));

    let mut bad_spec = bytes.clone();
    bad_spec[6] = 9;
    assert!(matches!(
        decode_character_rig(&bad_spec),
        Err(CharacterRigCodecError::Invalid(
            "unknown character rig spec version"
        ))
    ));

    let mut bad_sections = bytes.clone();
    bad_sections[7] = 1 << 7;
    assert!(matches!(
        decode_character_rig(&bad_sections),
        Err(CharacterRigCodecError::Invalid(
            "unknown character rig section flags"
        ))
    ));

    // OOM amplification guard: huge bone count in header rejected before allocation.
    let mut huge_count = bytes.clone();
    huge_count[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        decode_character_rig(&huge_count),
        Err(CharacterRigCodecError::Wire(
            WireError::LimitExceeded { .. }
        ))
    ));

    // Reject parent >= child violation.
    let mut cyclic = rig.clone();
    cyclic.skeleton[1].parent_bone = Some(2);
    assert!(matches!(
        encode_character_rig(&cyclic),
        Err(CharacterRigCodecError::Rig(
            CharacterRigError::InvalidBoneOrder { index: 1, .. }
        ))
    ));

    // Reject zero-length plane normal.
    let mut bad_plane = rig.clone();
    bad_plane.spring_bone.as_mut().unwrap().colliders[2].shape = SpringColliderShape::Plane {
        offset: [0.0; 3],
        normal: [0.0; 3],
    };
    assert!(matches!(
        encode_character_rig(&bad_plane),
        Err(CharacterRigCodecError::Rig(
            CharacterRigError::InvalidParameter {
                context: "spring collider shape"
            }
        ))
    ));

    // Reject out-of-range collider index in group.
    let mut bad_group = rig.clone();
    bad_group.spring_bone.as_mut().unwrap().collider_groups[0]
        .colliders
        .push(99);
    assert!(matches!(
        encode_character_rig(&bad_group),
        Err(CharacterRigCodecError::Rig(
            CharacterRigError::ColliderOutOfRange {
                group: 0,
                collider: 99
            }
        ))
    ));

    // Reject out-of-range humanoid bone.
    let mut bad_humanoid = rig;
    bad_humanoid.humanoid_bones.insert("head".into(), 99);
    assert!(matches!(
        encode_character_rig(&bad_humanoid),
        Err(CharacterRigCodecError::Rig(
            CharacterRigError::BoneOutOfRange {
                context: "humanoid bone",
                bone: 99,
                ..
            }
        ))
    ));
}

#[cfg(feature = "cooked-portable")]
#[test]
fn nmdl_v1_character_rig_and_typed_clips_flags_preserve_legacy_bytes() {
    use crate::{
        AssetProductRef, NpakEntryKind,
        model::{
            CookedModelAssetError, HAS_CHARACTER_RIG, HAS_TYPED_CLIPS, ModelAsset, ModelClipKind,
            ModelNode, ModelPrimitive, ModelTypedClip,
        },
    };
    use nara_core::Affine3A;

    let product = |slot: u8| {
        let mut raw = [0_u8; 32];
        raw[15] = 1;
        raw[31] = slot;
        AssetProductRef::from_bytes(raw).unwrap()
    };

    let node = ModelNode {
        id: bone_id(1),
        name: "Avatar".into(),
        parent: None,
        local_transform: Affine3A::IDENTITY,
        primitives: vec![ModelPrimitive {
            mesh: product(1),
            material: Some(product(2)),
        }],
        skin: None,
        morph_weights: None,
        camera: None,
        light: None,
    };

    // Baseline NMDL v1 with flags == 0: no trailing character rig or typed clips bytes.
    let plain = ModelAsset::with_animations(vec![node], vec![product(3)]).unwrap();
    let plain_bytes = plain.encode_cooked().unwrap();
    let plain_tagged = u32::from_le_bytes(plain_bytes[6..10].try_into().unwrap());
    assert_eq!(plain_tagged & (HAS_CHARACTER_RIG | HAS_TYPED_CLIPS), 0);
    assert_eq!(ModelAsset::from_cooked(&plain_bytes).unwrap(), plain);

    // Extended NMDL v1 with HAS_CHARACTER_RIG + HAS_TYPED_CLIPS.
    let rig_ref = product(4);
    let typed = vec![
        ModelTypedClip {
            product: product(5),
            kind: ModelClipKind::SkeletalClip,
        },
        ModelTypedClip {
            product: product(6),
            kind: ModelClipKind::PoseDatabase,
        },
        ModelTypedClip {
            product: product(7),
            kind: ModelClipKind::PropertyAnimation,
        },
    ];
    let extended = plain
        .clone()
        .with_character_rig(rig_ref)
        .unwrap()
        .with_typed_clips(typed.clone())
        .unwrap();
    let extended_bytes = extended.encode_cooked().unwrap();
    let extended_tagged = u32::from_le_bytes(extended_bytes[6..10].try_into().unwrap());
    assert_eq!(
        extended_tagged & (HAS_CHARACTER_RIG | HAS_TYPED_CLIPS),
        HAS_CHARACTER_RIG | HAS_TYPED_CLIPS
    );
    // Prefix bytes after the tagged count field match plain NMDL v1 identically!
    assert_eq!(&extended_bytes[..6], &plain_bytes[..6]);
    assert_eq!(&extended_bytes[10..plain_bytes.len()], &plain_bytes[10..]);
    assert_eq!(
        extended_bytes.len(),
        plain_bytes.len() + 32 + 4 + typed.len() * 33
    );

    let decoded = ModelAsset::from_cooked(&extended_bytes).unwrap();
    assert_eq!(decoded, extended);
    assert_eq!(decoded.character_rig(), Some(rig_ref));
    assert_eq!(decoded.typed_clips(), typed.as_slice());

    let deps: Vec<_> = decoded.dependencies().collect();
    assert!(deps.contains(&(rig_ref, NpakEntryKind::CharacterRig)));
    assert!(deps.contains(&(product(5), NpakEntryKind::SkeletalClip)));
    assert!(deps.contains(&(product(6), NpakEntryKind::PoseDatabase)));
    assert!(deps.contains(&(product(7), NpakEntryKind::PropertyAnimation)));

    // Truncating any extended byte fails decode cleanly.
    for len in plain_bytes.len()..extended_bytes.len() {
        assert!(
            ModelAsset::from_cooked(&extended_bytes[..len]).is_err(),
            "truncated extended NMDL prefix {len} should fail"
        );
    }

    // Invalid clip kind tag rejected.
    let mut bad_clip_kind = extended_bytes.clone();
    let first_kind_offset = plain_bytes.len() + 32 + 4;
    bad_clip_kind[first_kind_offset] = 9;
    assert!(matches!(
        ModelAsset::from_cooked(&bad_clip_kind),
        Err(CookedModelAssetError::InvalidCooked(
            "unknown model clip kind"
        ))
    ));

    // Empty typed clips table when HAS_TYPED_CLIPS is set is rejected.
    let mut empty_typed = plain_bytes.clone();
    let only_typed_tag = plain_tagged | HAS_TYPED_CLIPS;
    empty_typed[6..10].copy_from_slice(&only_typed_tag.to_le_bytes());
    empty_typed.extend_from_slice(&0_u32.to_le_bytes());
    assert!(matches!(
        ModelAsset::from_cooked(&empty_typed),
        Err(CookedModelAssetError::InvalidCooked(
            "empty typed clips table"
        ))
    ));

    // Duplicate clip across legacy animation_clips and typed_clips rejected.
    assert!(
        plain
            .with_typed_clips(vec![ModelTypedClip {
                product: product(3),
                kind: ModelClipKind::PropertyAnimation,
            }])
            .is_err()
    );
}

#[test]
fn character_rig_validate_against_model_checks_bounds_ids_and_parents() {
    use crate::model::{ModelAsset, ModelNode};
    use nara_core::Affine3A;

    let make_model = |nodes: Vec<(u16, Option<u32>)>| {
        ModelAsset::new(
            nodes
                .into_iter()
                .map(|(seed, parent)| ModelNode {
                    id: bone_id(seed),
                    name: format!("Node{seed}"),
                    parent,
                    local_transform: Affine3A::IDENTITY,
                    primitives: Vec::new(),
                    skin: None,
                    morph_weights: None,
                    camera: None,
                    light: None,
                })
                .collect(),
        )
        .unwrap()
    };

    let rig = CharacterRigAsset {
        spec_version: CharacterRigSpecVersion::Vrm1,
        skeleton: vec![
            CharacterSkeletonBone {
                bone_index: 0,
                node_index: 0,
                entity_id: bone_id(0),
                name: "Root".into(),
                parent_bone: None,
            },
            CharacterSkeletonBone {
                bone_index: 1,
                node_index: 1,
                entity_id: bone_id(1),
                name: "Child".into(),
                parent_bone: Some(0),
            },
        ],
        humanoid_bones: BTreeMap::from([("hips".into(), 0)]),
        spring_bone: None,
        node_constraints: Vec::new(),
        look_at: None,
        expressions: None,
    };

    // Exact match passes.
    let valid_model = make_model(vec![(0, None), (1, Some(0))]);
    rig.validate_against_model(&valid_model).unwrap();

    // Model with fewer nodes fails ModelNodeOutOfRange.
    let short_model = make_model(vec![(0, None)]);
    assert!(matches!(
        rig.validate_against_model(&short_model),
        Err(CharacterRigError::ModelNodeOutOfRange {
            bone: 1,
            node_index: 1,
            model_nodes: 1,
        })
    ));

    // Mismatched entity UUID fails ModelNodeEntityMismatch.
    let wrong_id_model = make_model(vec![(0, None), (99, Some(0))]);
    assert!(matches!(
        rig.validate_against_model(&wrong_id_model),
        Err(CharacterRigError::ModelNodeEntityMismatch {
            bone: 1,
            node_index: 1,
            ..
        })
    ));

    // Mismatched parent hierarchy fails ModelParentMismatch.
    let wrong_parent_model = make_model(vec![(0, None), (1, None)]);
    assert!(matches!(
        rig.validate_against_model(&wrong_parent_model),
        Err(CharacterRigError::ModelParentMismatch {
            bone: 1,
            node_index: 1,
            rig_parent: Some(0),
            model_parent: None,
        })
    ));
}

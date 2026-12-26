#![forbid(unsafe_code)]
//! Unified character rig wire format (`NCHR` v1) for humanoid skeletons, SpringBone chains and
//! extended colliders, node constraints, LookAt, and expressions.

use std::collections::{BTreeMap, HashSet};

use nara_core::{
    EntityUuid,
    wire::{BoundedByteWriter, ByteReader, WireError},
};
use uuid::Uuid;

use super::MAX_SKELETON_JOINTS;

/// Four-byte magic identifying cooked character rig records.
pub const CHARACTER_RIG_MAGIC: &[u8; 4] = b"NCHR";
/// Current cooked character rig binary format version.
pub const CHARACTER_RIG_VERSION: u16 = 1;
/// Hard byte cap for encoded and decoded `NCHR` payloads.
pub const MAX_CHARACTER_RIG_BYTES: usize = 64 * 1024 * 1024;

#[cfg(feature = "cooked-portable")]
const _: () = assert!(MAX_CHARACTER_RIG_BYTES <= crate::cooked::MAX_NPAK_ENTRY_BYTES);

const MAX_NAME_BYTES: usize = 4096;
const MAX_HUMANOID_BONES: usize = 4096;
const MAX_COLLIDERS: usize = 65_536;
const MAX_COLLIDER_GROUPS: usize = 65_536;
const MAX_GROUP_COLLIDERS: usize = 65_536;
const MAX_SPRINGS: usize = 65_536;
const MAX_SPRING_JOINTS: usize = 65_536;
const MAX_NODE_CONSTRAINTS: usize = 65_536;
const MAX_EXPRESSIONS: usize = 65_536;
const MAX_EXPRESSION_BINDS: usize = 65_536;

const NO_PARENT_BONE: u16 = u16::MAX;
const SECTION_SPRING_BONE: u8 = 1 << 0;
const SECTION_LOOK_AT: u8 = 1 << 1;
const SECTION_EXPRESSIONS: u8 = 1 << 2;
const ALLOWED_SECTIONS: u8 = SECTION_SPRING_BONE | SECTION_LOOK_AT | SECTION_EXPRESSIONS;

const LOOK_AT_OFFSET: u8 = 1 << 0;
const LOOK_AT_FIRST_PERSON_BONE: u8 = 1 << 1;
const LOOK_AT_KIND: u8 = 1 << 2;
const LOOK_AT_H_INNER: u8 = 1 << 3;
const LOOK_AT_H_OUTER: u8 = 1 << 4;
const LOOK_AT_V_DOWN: u8 = 1 << 5;
const LOOK_AT_V_UP: u8 = 1 << 6;
const ALLOWED_LOOK_AT_FLAGS: u8 = LOOK_AT_OFFSET
    | LOOK_AT_FIRST_PERSON_BONE
    | LOOK_AT_KIND
    | LOOK_AT_H_INNER
    | LOOK_AT_H_OUTER
    | LOOK_AT_V_DOWN
    | LOOK_AT_V_UP;

const RANGE_INPUT_MAX: u8 = 1 << 0;
const RANGE_OUTPUT_SCALE: u8 = 1 << 1;
const ALLOWED_RANGE_FLAGS: u8 = RANGE_INPUT_MAX | RANGE_OUTPUT_SCALE;

/// All 55 standard humanoid bone names defined by the VRM 1.0 schema.
pub const STANDARD_HUMANOID_BONES: [&str; 55] = [
    "hips",
    "spine",
    "chest",
    "upperChest",
    "neck",
    "head",
    "leftEye",
    "rightEye",
    "jaw",
    "leftUpperLeg",
    "leftLowerLeg",
    "leftFoot",
    "leftToes",
    "rightUpperLeg",
    "rightLowerLeg",
    "rightFoot",
    "rightToes",
    "leftShoulder",
    "leftUpperArm",
    "leftLowerArm",
    "leftHand",
    "rightShoulder",
    "rightUpperArm",
    "rightLowerArm",
    "rightHand",
    "leftThumbMetacarpal",
    "leftThumbProximal",
    "leftThumbDistal",
    "leftIndexProximal",
    "leftIndexIntermediate",
    "leftIndexDistal",
    "leftMiddleProximal",
    "leftMiddleIntermediate",
    "leftMiddleDistal",
    "leftRingProximal",
    "leftRingIntermediate",
    "leftRingDistal",
    "leftLittleProximal",
    "leftLittleIntermediate",
    "leftLittleDistal",
    "rightThumbMetacarpal",
    "rightThumbProximal",
    "rightThumbDistal",
    "rightIndexProximal",
    "rightIndexIntermediate",
    "rightIndexDistal",
    "rightMiddleProximal",
    "rightMiddleIntermediate",
    "rightMiddleDistal",
    "rightRingProximal",
    "rightRingIntermediate",
    "rightRingDistal",
    "rightLittleProximal",
    "rightLittleIntermediate",
    "rightLittleDistal",
];

/// The 15 required humanoid bones in the VRM 1.0 schema.
pub const REQUIRED_HUMANOID_BONES: [&str; 15] = [
    "hips",
    "spine",
    "head",
    "leftUpperLeg",
    "leftLowerLeg",
    "leftFoot",
    "rightUpperLeg",
    "rightLowerLeg",
    "rightFoot",
    "leftUpperArm",
    "leftLowerArm",
    "leftHand",
    "rightUpperArm",
    "rightLowerArm",
    "rightHand",
];

/// Authored specification family of a character rig.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum CharacterRigSpecVersion {
    Vrm0,
    Vrm1,
    Generic,
}

/// One bone in the unified `parent < child` character skeleton.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CharacterSkeletonBone {
    pub bone_index: u16,
    pub node_index: u32,
    pub entity_id: EntityUuid,
    pub name: String,
    pub parent_bone: Option<u16>,
}

/// SpringBone collider shape in collider-bone local coordinates (`SceneSpace::WGPU`).
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum SpringColliderShape {
    Sphere {
        offset: [f32; 3],
        radius: f32,
    },
    Capsule {
        offset: [f32; 3],
        tail: [f32; 3],
        radius: f32,
    },
    SphereInside {
        offset: [f32; 3],
        radius: f32,
    },
    CapsuleInside {
        offset: [f32; 3],
        tail: [f32; 3],
        radius: f32,
    },
    Plane {
        offset: [f32; 3],
        normal: [f32; 3],
    },
}

/// One SpringBone collider attached to a bone in the unified character skeleton.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SpringCollider {
    pub bone: u16,
    pub shape: SpringColliderShape,
    pub extended_fallback: Option<SpringColliderShape>,
}

/// Named group of collider indices referenced by SpringBone chains.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SpringColliderGroup {
    pub name: Option<String>,
    pub colliders: Vec<u32>,
}

/// Simulation settings for one joint along a SpringBone chain.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SpringJoint {
    pub bone: u16,
    pub hit_radius: f32,
    pub stiffness: f32,
    pub gravity_power: f32,
    pub gravity_dir: [f32; 3],
    pub drag_force: f32,
}

/// One normalized SpringBone chain (`N` joints -> `N - 1` segments).
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SpringChain {
    pub name: Option<String>,
    pub center_bone: Option<u16>,
    pub collider_groups: Vec<u32>,
    pub joints: Vec<SpringJoint>,
}

/// SpringBone chains, colliders (including extended colliders), and collider groups.
#[derive(Debug, Clone, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct SpringBoneRig {
    pub spec_version: String,
    pub colliders: Vec<SpringCollider>,
    pub collider_groups: Vec<SpringColliderGroup>,
    pub springs: Vec<SpringChain>,
}

/// Local roll axis for a roll node constraint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum NodeConstraintRollAxis {
    X,
    Y,
    Z,
}

/// Signed local aim axis for an aim node constraint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum NodeConstraintAimAxis {
    PositiveX,
    NegativeX,
    PositiveY,
    NegativeY,
    PositiveZ,
    NegativeZ,
}

/// Rotation constraint kind in `SceneSpace::WGPU` local axes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum NodeConstraintKind {
    Roll(NodeConstraintRollAxis),
    Aim(NodeConstraintAimAxis),
    Rotation,
}

/// One `VRMC_node_constraint` binding aligned to the unified skeleton.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct NodeConstraint {
    pub bone: u16,
    pub source_bone: u16,
    pub weight: f32,
    pub kind: NodeConstraintKind,
}

/// Destination controlled by a character LookAt mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum LookAtKind {
    Bone,
    Expression,
}

/// Range mapping for LookAt yaw/pitch saturation.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LookAtRangeMap {
    pub input_max_value: Option<f32>,
    pub output_scale: Option<f32>,
}

/// Normalized LookAt settings in `SceneSpace::WGPU`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct LookAtRig {
    pub offset_from_head_bone: Option<[f32; 3]>,
    pub first_person_bone: Option<u16>,
    pub kind: Option<LookAtKind>,
    pub range_map_horizontal_inner: Option<LookAtRangeMap>,
    pub range_map_horizontal_outer: Option<LookAtRangeMap>,
    pub range_map_vertical_down: Option<LookAtRangeMap>,
    pub range_map_vertical_up: Option<LookAtRangeMap>,
}

/// How an expression overrides procedural blink, gaze, or mouth channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ExpressionOverride {
    #[default]
    None,
    Block,
    Blend,
}

/// Material color channel controlled by a character expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ExpressionMaterialColorKind {
    Color,
    EmissionColor,
    ShadeColor,
    MatcapColor,
    RimColor,
    OutlineColor,
}

/// Morph target weight binding driven by an expression.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ExpressionMorphTargetBind {
    pub bone: u16,
    pub morph_index: u32,
    pub weight: f32,
}

/// Material color binding driven by an expression.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ExpressionMaterialColorBind {
    pub material_ordinal: u32,
    pub kind: ExpressionMaterialColorKind,
    pub target_value: [f32; 4],
}

/// UV transform binding driven by an expression in `SceneSpace::WGPU`.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ExpressionTextureTransformBind {
    pub material_ordinal: u32,
    pub scale: [f32; 2],
    pub offset: [f32; 2],
}

/// One preset or custom character expression definition.
#[derive(Debug, Clone, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CharacterExpression {
    pub morph_target_binds: Vec<ExpressionMorphTargetBind>,
    pub material_color_binds: Vec<ExpressionMaterialColorBind>,
    pub texture_transform_binds: Vec<ExpressionTextureTransformBind>,
    pub is_binary: bool,
    pub override_blink: ExpressionOverride,
    pub override_look_at: ExpressionOverride,
    pub override_mouth: ExpressionOverride,
}

/// Preset and custom character expression maps.
#[derive(Debug, Clone, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CharacterExpressions {
    pub preset: BTreeMap<String, CharacterExpression>,
    pub custom: BTreeMap<String, CharacterExpression>,
}

/// Unified GPU-free character rig aligned to a single `parent < child` skeleton.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CharacterRigAsset {
    pub spec_version: CharacterRigSpecVersion,
    pub skeleton: Vec<CharacterSkeletonBone>,
    /// VRM 1.0 standard humanoid bone names (plus authored entries) mapped to indices in
    /// [`Self::skeleton`].
    pub humanoid_bones: BTreeMap<String, u16>,
    pub spring_bone: Option<SpringBoneRig>,
    pub node_constraints: Vec<NodeConstraint>,
    pub look_at: Option<LookAtRig>,
    pub expressions: Option<CharacterExpressions>,
}

/// Validation failure for a [`CharacterRigAsset`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CharacterRigError {
    #[error("character rig skeleton bone count {0} must be between 1 and {MAX_SKELETON_JOINTS}")]
    InvalidSkeletonCount(usize),
    #[error(
        "character skeleton bone at slot {index} has mismatched bone_index {bone_index} or non-topological parent"
    )]
    InvalidBoneOrder { index: usize, bone_index: u16 },
    #[error("character skeleton contains duplicate entity UUID {0}")]
    DuplicateBoneEntity(EntityUuid),
    #[error("character rig {context} bone index {bone} is out of range ({skeleton_len} bones)")]
    BoneOutOfRange {
        context: &'static str,
        bone: u16,
        skeleton_len: usize,
    },
    #[error("character rig {context} name is empty or exceeds {MAX_NAME_BYTES} bytes")]
    InvalidName { context: &'static str },
    #[error("character rig {context} exceeds its maximum record count ({limit})")]
    TooManyRecords { context: &'static str, limit: usize },
    #[error("character rig {context} has an invalid numeric parameter")]
    InvalidParameter { context: &'static str },
    #[error("spring collider group {group} references out-of-range collider {collider}")]
    ColliderOutOfRange { group: usize, collider: u32 },
    #[error("spring chain {chain} references out-of-range collider group {group}")]
    ColliderGroupOutOfRange { chain: usize, group: u32 },
    #[error("spring chain {chain} must contain at least one joint")]
    EmptySpringChain { chain: usize },
    #[error(
        "character rig bone {bone} references out-of-range model node {node_index} ({model_nodes} nodes)"
    )]
    ModelNodeOutOfRange {
        bone: u16,
        node_index: u32,
        model_nodes: usize,
    },
    #[error(
        "character rig bone {bone} entity {rig_entity} does not match model node {node_index} entity {model_entity}"
    )]
    ModelNodeEntityMismatch {
        bone: u16,
        node_index: u32,
        rig_entity: EntityUuid,
        model_entity: EntityUuid,
    },
    #[error(
        "character rig bone {bone} parent {rig_parent:?} does not match model node {node_index} parent {model_parent:?}"
    )]
    ModelParentMismatch {
        bone: u16,
        node_index: u32,
        rig_parent: Option<u32>,
        model_parent: Option<u32>,
    },
}

/// Binary encode/decode failure for `NCHR` v1 payloads.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CharacterRigCodecError {
    #[error("invalid NCHR payload: {0}")]
    Invalid(&'static str),
    #[error("unsupported NCHR version {0}")]
    UnsupportedVersion(u16),
    #[error("NCHR wire error: {0}")]
    Wire(#[from] WireError),
    #[error(transparent)]
    Rig(#[from] CharacterRigError),
}

impl CharacterRigAsset {
    /// Validates the rig and returns `self` when all topological, index, and numeric invariants hold.
    pub fn validated(self) -> Result<Self, CharacterRigError> {
        self.validate()?;
        Ok(self)
    }

    /// Validates skeleton topological order (`parent < child`), unique entity IDs, bone/collider
    /// index bounds, and finite numeric ranges across all subsystems.
    pub fn validate(&self) -> Result<(), CharacterRigError> {
        let bone_count = self.skeleton.len();
        if !(1..=MAX_SKELETON_JOINTS).contains(&bone_count) {
            return Err(CharacterRigError::InvalidSkeletonCount(bone_count));
        }
        let mut seen_ids = HashSet::with_capacity(bone_count);
        for (index, bone) in self.skeleton.iter().enumerate() {
            if usize::from(bone.bone_index) != index
                || bone
                    .parent_bone
                    .is_some_and(|parent| parent >= bone.bone_index)
            {
                return Err(CharacterRigError::InvalidBoneOrder {
                    index,
                    bone_index: bone.bone_index,
                });
            }
            if bone.name.len() > MAX_NAME_BYTES {
                return Err(CharacterRigError::InvalidName {
                    context: "skeleton bone",
                });
            }
            if !seen_ids.insert(bone.entity_id) {
                return Err(CharacterRigError::DuplicateBoneEntity(bone.entity_id));
            }
        }

        let check_bone = |bone: u16, context: &'static str| -> Result<(), CharacterRigError> {
            if usize::from(bone) >= bone_count {
                return Err(CharacterRigError::BoneOutOfRange {
                    context,
                    bone,
                    skeleton_len: bone_count,
                });
            }
            Ok(())
        };

        if self.humanoid_bones.len() > MAX_HUMANOID_BONES {
            return Err(CharacterRigError::TooManyRecords {
                context: "humanoid bones",
                limit: MAX_HUMANOID_BONES,
            });
        }
        for (name, &bone) in &self.humanoid_bones {
            if name.is_empty() || name.len() > MAX_NAME_BYTES {
                return Err(CharacterRigError::InvalidName {
                    context: "humanoid bone",
                });
            }
            check_bone(bone, "humanoid bone")?;
        }

        if self.node_constraints.len() > MAX_NODE_CONSTRAINTS {
            return Err(CharacterRigError::TooManyRecords {
                context: "node constraints",
                limit: MAX_NODE_CONSTRAINTS,
            });
        }
        for constraint in &self.node_constraints {
            check_bone(constraint.bone, "node constraint target")?;
            check_bone(constraint.source_bone, "node constraint source")?;
            if !(0.0..=1.0).contains(&constraint.weight) {
                return Err(CharacterRigError::InvalidParameter {
                    context: "node constraint weight",
                });
            }
        }

        if let Some(spring_bone) = &self.spring_bone {
            validate_spring_bone(spring_bone, &check_bone)?;
        }

        if let Some(look_at) = &self.look_at {
            validate_look_at(look_at, &check_bone)?;
        }

        if let Some(expressions) = &self.expressions {
            validate_expressions(expressions, &check_bone)?;
        }

        Ok(())
    }

    /// Validates that every bone in this character rig binds to an in-bounds node of `model` with
    /// matching [`EntityUuid`] and parent hierarchy.
    pub fn validate_against_model(
        &self,
        model: &super::ModelAsset,
    ) -> Result<(), CharacterRigError> {
        self.validate()?;
        let nodes = model.nodes();
        for bone in &self.skeleton {
            let Some(model_node) = nodes.get(bone.node_index as usize) else {
                return Err(CharacterRigError::ModelNodeOutOfRange {
                    bone: bone.bone_index,
                    node_index: bone.node_index,
                    model_nodes: nodes.len(),
                });
            };
            if model_node.id != bone.entity_id {
                return Err(CharacterRigError::ModelNodeEntityMismatch {
                    bone: bone.bone_index,
                    node_index: bone.node_index,
                    rig_entity: bone.entity_id,
                    model_entity: model_node.id,
                });
            }
            let expected_parent = bone
                .parent_bone
                .map(|parent_bone| self.skeleton[usize::from(parent_bone)].node_index);
            if model_node.parent != expected_parent {
                return Err(CharacterRigError::ModelParentMismatch {
                    bone: bone.bone_index,
                    node_index: bone.node_index,
                    rig_parent: expected_parent,
                    model_parent: model_node.parent,
                });
            }
        }
        Ok(())
    }

    /// Encodes this character rig into a deterministic `NCHR` v1 binary payload.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, CharacterRigCodecError> {
        encode_character_rig(self)
    }

    /// Decodes and validates a single `NCHR` v1 binary payload.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, CharacterRigCodecError> {
        decode_character_rig(bytes)
    }
}

/// Deterministically encodes a validated [`CharacterRigAsset`] as `NCHR` v1.
pub fn encode_character_rig(rig: &CharacterRigAsset) -> Result<Vec<u8>, CharacterRigCodecError> {
    rig.validate()?;
    let mut writer = BoundedByteWriter::new(MAX_CHARACTER_RIG_BYTES);
    writer.put_bytes(CHARACTER_RIG_MAGIC)?;
    writer.put_u16(CHARACTER_RIG_VERSION)?;
    writer.put_u8(match rig.spec_version {
        CharacterRigSpecVersion::Vrm0 => 0,
        CharacterRigSpecVersion::Vrm1 => 1,
        CharacterRigSpecVersion::Generic => 2,
    })?;
    let sections = (u8::from(rig.spring_bone.is_some()) * SECTION_SPRING_BONE)
        | (u8::from(rig.look_at.is_some()) * SECTION_LOOK_AT)
        | (u8::from(rig.expressions.is_some()) * SECTION_EXPRESSIONS);
    writer.put_u8(sections)?;

    writer.put_len_u32(rig.skeleton.len())?;
    for bone in &rig.skeleton {
        writer.put_u32(bone.node_index)?;
        writer.put_bytes(bone.entity_id.as_uuid().as_bytes())?;
        writer.put_u16(bone.parent_bone.unwrap_or(NO_PARENT_BONE))?;
        writer.put_str_u16(&bone.name, MAX_NAME_BYTES)?;
    }

    writer.put_len_u32(rig.humanoid_bones.len())?;
    for (name, &bone) in &rig.humanoid_bones {
        writer.put_str_u16(name, MAX_NAME_BYTES)?;
        writer.put_u16(bone)?;
    }

    writer.put_len_u32(rig.node_constraints.len())?;
    for constraint in &rig.node_constraints {
        writer.put_u16(constraint.bone)?;
        writer.put_u16(constraint.source_bone)?;
        writer.put_f32_finite(constraint.weight)?;
        match constraint.kind {
            NodeConstraintKind::Roll(axis) => {
                writer.put_u8(0)?;
                writer.put_u8(match axis {
                    NodeConstraintRollAxis::X => 0,
                    NodeConstraintRollAxis::Y => 1,
                    NodeConstraintRollAxis::Z => 2,
                })?;
            }
            NodeConstraintKind::Aim(axis) => {
                writer.put_u8(1)?;
                writer.put_u8(match axis {
                    NodeConstraintAimAxis::PositiveX => 0,
                    NodeConstraintAimAxis::NegativeX => 1,
                    NodeConstraintAimAxis::PositiveY => 2,
                    NodeConstraintAimAxis::NegativeY => 3,
                    NodeConstraintAimAxis::PositiveZ => 4,
                    NodeConstraintAimAxis::NegativeZ => 5,
                })?;
            }
            NodeConstraintKind::Rotation => {
                writer.put_u8(2)?;
            }
        }
    }

    if let Some(spring_bone) = &rig.spring_bone {
        write_spring_bone(&mut writer, spring_bone)?;
    }
    if let Some(look_at) = &rig.look_at {
        write_look_at(&mut writer, look_at)?;
    }
    if let Some(expressions) = &rig.expressions {
        write_expressions(&mut writer, expressions)?;
    }

    Ok(writer.into_bytes())
}

/// Decodes and validates a single `NCHR` v1 binary payload.
pub fn decode_character_rig(bytes: &[u8]) -> Result<CharacterRigAsset, CharacterRigCodecError> {
    let mut reader = ByteReader::bounded(bytes, MAX_CHARACTER_RIG_BYTES)?;
    reader
        .expect_header(CHARACTER_RIG_MAGIC, CHARACTER_RIG_VERSION)
        .map_err(|error| match error {
            WireError::UnsupportedVersion(version) => {
                CharacterRigCodecError::UnsupportedVersion(version)
            }
            WireError::InvalidMagic => CharacterRigCodecError::Invalid("incorrect NCHR magic"),
            other => CharacterRigCodecError::Wire(other),
        })?;
    let spec_version = match reader.u8()? {
        0 => CharacterRigSpecVersion::Vrm0,
        1 => CharacterRigSpecVersion::Vrm1,
        2 => CharacterRigSpecVersion::Generic,
        _ => {
            return Err(CharacterRigCodecError::Invalid(
                "unknown character rig spec version",
            ));
        }
    };
    let sections = reader.u8()?;
    if sections & !ALLOWED_SECTIONS != 0 {
        return Err(CharacterRigCodecError::Invalid(
            "unknown character rig section flags",
        ));
    }

    // Skeleton: node_index (4) + uuid (16) + parent (2) + name_len (2) = 24 bytes minimum per bone.
    let bone_count = reader.checked_count(MAX_SKELETON_JOINTS, 24)?;
    let mut skeleton =
        reader.reserve_vec::<CharacterSkeletonBone>(bone_count, MAX_SKELETON_JOINTS, 24)?;
    for idx in 0..bone_count {
        let bone_index = u16::try_from(idx)
            .map_err(|_| CharacterRigCodecError::Invalid("skeleton exceeds u16 bone index"))?;
        let node_index = reader.u32()?;
        let entity_id = EntityUuid::try_from_uuid(Uuid::from_bytes(reader.array()?))
            .map_err(|_| CharacterRigCodecError::Invalid("nil character skeleton bone UUID"))?;
        let raw_parent = reader.u16()?;
        let parent_bone = (raw_parent != NO_PARENT_BONE).then_some(raw_parent);
        let name = reader.str_u16(MAX_NAME_BYTES)?.to_owned();
        skeleton.push(CharacterSkeletonBone {
            bone_index,
            node_index,
            entity_id,
            name,
            parent_bone,
        });
    }

    // Humanoid map: name_len (2) + >=1 byte name + bone (2) = 5 bytes minimum per entry.
    let humanoid_count = reader.checked_count(MAX_HUMANOID_BONES, 5)?;
    let mut humanoid_bones = BTreeMap::new();
    for _ in 0..humanoid_count {
        let name = reader.str_u16(MAX_NAME_BYTES)?.to_owned();
        let bone = reader.u16()?;
        if humanoid_bones.insert(name, bone).is_some() {
            return Err(CharacterRigCodecError::Invalid(
                "duplicate humanoid bone entry",
            ));
        }
    }

    // Node constraints: bone (2) + source_bone (2) + weight (4) + kind (1) = 9 bytes min.
    let constraint_count = reader.checked_count(MAX_NODE_CONSTRAINTS, 9)?;
    let mut node_constraints =
        reader.reserve_vec::<NodeConstraint>(constraint_count, MAX_NODE_CONSTRAINTS, 9)?;
    for _ in 0..constraint_count {
        let bone = reader.u16()?;
        let source_bone = reader.u16()?;
        let weight = reader.f32_finite()?;
        let kind = match reader.u8()? {
            0 => {
                let axis = match reader.u8()? {
                    0 => NodeConstraintRollAxis::X,
                    1 => NodeConstraintRollAxis::Y,
                    2 => NodeConstraintRollAxis::Z,
                    _ => {
                        return Err(CharacterRigCodecError::Invalid(
                            "unknown node constraint roll axis",
                        ));
                    }
                };
                NodeConstraintKind::Roll(axis)
            }
            1 => {
                let axis = match reader.u8()? {
                    0 => NodeConstraintAimAxis::PositiveX,
                    1 => NodeConstraintAimAxis::NegativeX,
                    2 => NodeConstraintAimAxis::PositiveY,
                    3 => NodeConstraintAimAxis::NegativeY,
                    4 => NodeConstraintAimAxis::PositiveZ,
                    5 => NodeConstraintAimAxis::NegativeZ,
                    _ => {
                        return Err(CharacterRigCodecError::Invalid(
                            "unknown node constraint aim axis",
                        ));
                    }
                };
                NodeConstraintKind::Aim(axis)
            }
            2 => NodeConstraintKind::Rotation,
            _ => {
                return Err(CharacterRigCodecError::Invalid(
                    "unknown node constraint kind",
                ));
            }
        };
        node_constraints.push(NodeConstraint {
            bone,
            source_bone,
            weight,
            kind,
        });
    }

    let spring_bone = if sections & SECTION_SPRING_BONE != 0 {
        Some(read_spring_bone(&mut reader)?)
    } else {
        None
    };
    let look_at = if sections & SECTION_LOOK_AT != 0 {
        Some(read_look_at(&mut reader)?)
    } else {
        None
    };
    let expressions = if sections & SECTION_EXPRESSIONS != 0 {
        Some(read_expressions(&mut reader)?)
    } else {
        None
    };

    reader.finish()?;
    CharacterRigAsset {
        spec_version,
        skeleton,
        humanoid_bones,
        spring_bone,
        node_constraints,
        look_at,
        expressions,
    }
    .validated()
    .map_err(CharacterRigCodecError::from)
}

fn validate_spring_bone(
    spring_bone: &SpringBoneRig,
    check_bone: &impl Fn(u16, &'static str) -> Result<(), CharacterRigError>,
) -> Result<(), CharacterRigError> {
    if spring_bone.spec_version.len() > MAX_NAME_BYTES {
        return Err(CharacterRigError::InvalidName {
            context: "spring bone spec version",
        });
    }
    if spring_bone.colliders.len() > MAX_COLLIDERS {
        return Err(CharacterRigError::TooManyRecords {
            context: "spring colliders",
            limit: MAX_COLLIDERS,
        });
    }
    for collider in &spring_bone.colliders {
        check_bone(collider.bone, "spring collider")?;
        validate_collider_shape(collider.shape)?;
        if let Some(fallback) = collider.extended_fallback {
            validate_collider_shape(fallback)?;
        }
    }
    if spring_bone.collider_groups.len() > MAX_COLLIDER_GROUPS {
        return Err(CharacterRigError::TooManyRecords {
            context: "spring collider groups",
            limit: MAX_COLLIDER_GROUPS,
        });
    }
    for (group_index, group) in spring_bone.collider_groups.iter().enumerate() {
        if group
            .name
            .as_ref()
            .is_some_and(|n| n.len() > MAX_NAME_BYTES)
        {
            return Err(CharacterRigError::InvalidName {
                context: "spring collider group",
            });
        }
        if group.colliders.len() > MAX_GROUP_COLLIDERS {
            return Err(CharacterRigError::TooManyRecords {
                context: "spring collider group entries",
                limit: MAX_GROUP_COLLIDERS,
            });
        }
        for &collider in &group.colliders {
            if collider as usize >= spring_bone.colliders.len() {
                return Err(CharacterRigError::ColliderOutOfRange {
                    group: group_index,
                    collider,
                });
            }
        }
    }
    if spring_bone.springs.len() > MAX_SPRINGS {
        return Err(CharacterRigError::TooManyRecords {
            context: "spring chains",
            limit: MAX_SPRINGS,
        });
    }
    for (chain_index, chain) in spring_bone.springs.iter().enumerate() {
        if chain
            .name
            .as_ref()
            .is_some_and(|n| n.len() > MAX_NAME_BYTES)
        {
            return Err(CharacterRigError::InvalidName {
                context: "spring chain",
            });
        }
        if let Some(center) = chain.center_bone {
            check_bone(center, "spring chain center")?;
        }
        if chain.collider_groups.len() > MAX_COLLIDER_GROUPS {
            return Err(CharacterRigError::TooManyRecords {
                context: "spring chain collider groups",
                limit: MAX_COLLIDER_GROUPS,
            });
        }
        for &group in &chain.collider_groups {
            if group as usize >= spring_bone.collider_groups.len() {
                return Err(CharacterRigError::ColliderGroupOutOfRange {
                    chain: chain_index,
                    group,
                });
            }
        }
        if chain.joints.is_empty() {
            return Err(CharacterRigError::EmptySpringChain { chain: chain_index });
        }
        if chain.joints.len() > MAX_SPRING_JOINTS {
            return Err(CharacterRigError::TooManyRecords {
                context: "spring chain joints",
                limit: MAX_SPRING_JOINTS,
            });
        }
        for joint in &chain.joints {
            check_bone(joint.bone, "spring joint")?;
            if !nonnegative_finite(joint.hit_radius)
                || !nonnegative_finite(joint.stiffness)
                || !nonnegative_finite(joint.gravity_power)
                || !all_finite(joint.gravity_dir)
                || !(0.0..=1.0).contains(&joint.drag_force)
            {
                return Err(CharacterRigError::InvalidParameter {
                    context: "spring joint",
                });
            }
        }
    }
    Ok(())
}

fn validate_collider_shape(shape: SpringColliderShape) -> Result<(), CharacterRigError> {
    let valid = match shape {
        SpringColliderShape::Sphere { offset, radius }
        | SpringColliderShape::SphereInside { offset, radius } => {
            all_finite(offset) && nonnegative_finite(radius)
        }
        SpringColliderShape::Capsule {
            offset,
            tail,
            radius,
        }
        | SpringColliderShape::CapsuleInside {
            offset,
            tail,
            radius,
        } => all_finite(offset) && all_finite(tail) && nonnegative_finite(radius),
        SpringColliderShape::Plane { offset, normal } => {
            let len_sq = normal[0] * normal[0] + normal[1] * normal[1] + normal[2] * normal[2];
            all_finite(offset) && all_finite(normal) && len_sq.is_finite() && len_sq > 0.0
        }
    };
    if !valid {
        return Err(CharacterRigError::InvalidParameter {
            context: "spring collider shape",
        });
    }
    Ok(())
}

fn validate_look_at(
    look_at: &LookAtRig,
    check_bone: &impl Fn(u16, &'static str) -> Result<(), CharacterRigError>,
) -> Result<(), CharacterRigError> {
    if let Some(offset) = look_at.offset_from_head_bone
        && !all_finite(offset)
    {
        return Err(CharacterRigError::InvalidParameter {
            context: "look-at offset",
        });
    }
    if let Some(bone) = look_at.first_person_bone {
        check_bone(bone, "look-at first-person bone")?;
    }
    for range in [
        look_at.range_map_horizontal_inner,
        look_at.range_map_horizontal_outer,
        look_at.range_map_vertical_down,
        look_at.range_map_vertical_up,
    ]
    .into_iter()
    .flatten()
    {
        if range
            .input_max_value
            .is_some_and(|v| !nonnegative_finite(v))
            || range.output_scale.is_some_and(|v| !v.is_finite())
        {
            return Err(CharacterRigError::InvalidParameter {
                context: "look-at range map",
            });
        }
    }
    Ok(())
}

fn validate_expressions(
    expressions: &CharacterExpressions,
    check_bone: &impl Fn(u16, &'static str) -> Result<(), CharacterRigError>,
) -> Result<(), CharacterRigError> {
    for (map, context) in [
        (&expressions.preset, "preset expression"),
        (&expressions.custom, "custom expression"),
    ] {
        if map.len() > MAX_EXPRESSIONS {
            return Err(CharacterRigError::TooManyRecords {
                context,
                limit: MAX_EXPRESSIONS,
            });
        }
        for (name, expression) in map {
            if name.is_empty() || name.len() > MAX_NAME_BYTES {
                return Err(CharacterRigError::InvalidName { context });
            }
            if expression.morph_target_binds.len() > MAX_EXPRESSION_BINDS
                || expression.material_color_binds.len() > MAX_EXPRESSION_BINDS
                || expression.texture_transform_binds.len() > MAX_EXPRESSION_BINDS
            {
                return Err(CharacterRigError::TooManyRecords {
                    context: "expression binds",
                    limit: MAX_EXPRESSION_BINDS,
                });
            }
            for bind in &expression.morph_target_binds {
                check_bone(bind.bone, "expression morph bind")?;
                if !bind.weight.is_finite() {
                    return Err(CharacterRigError::InvalidParameter {
                        context: "expression morph weight",
                    });
                }
            }
            for bind in &expression.material_color_binds {
                if !all_finite(bind.target_value) {
                    return Err(CharacterRigError::InvalidParameter {
                        context: "expression material color",
                    });
                }
            }
            for bind in &expression.texture_transform_binds {
                if !all_finite(bind.scale) || !all_finite(bind.offset) {
                    return Err(CharacterRigError::InvalidParameter {
                        context: "expression texture transform",
                    });
                }
            }
        }
    }
    Ok(())
}

fn write_spring_bone(
    writer: &mut BoundedByteWriter,
    spring_bone: &SpringBoneRig,
) -> Result<(), CharacterRigCodecError> {
    writer.put_str_u16(&spring_bone.spec_version, MAX_NAME_BYTES)?;
    writer.put_len_u32(spring_bone.colliders.len())?;
    for collider in &spring_bone.colliders {
        writer.put_u16(collider.bone)?;
        write_collider_shape(writer, collider.shape)?;
        writer.put_bool(collider.extended_fallback.is_some())?;
        if let Some(fallback) = collider.extended_fallback {
            write_collider_shape(writer, fallback)?;
        }
    }
    writer.put_len_u32(spring_bone.collider_groups.len())?;
    for group in &spring_bone.collider_groups {
        write_optional_str(writer, group.name.as_deref())?;
        writer.put_len_u32(group.colliders.len())?;
        for &collider in &group.colliders {
            writer.put_u32(collider)?;
        }
    }
    writer.put_len_u32(spring_bone.springs.len())?;
    for chain in &spring_bone.springs {
        write_optional_str(writer, chain.name.as_deref())?;
        writer.put_bool(chain.center_bone.is_some())?;
        if let Some(center) = chain.center_bone {
            writer.put_u16(center)?;
        }
        writer.put_len_u32(chain.collider_groups.len())?;
        for &group in &chain.collider_groups {
            writer.put_u32(group)?;
        }
        writer.put_len_u32(chain.joints.len())?;
        for joint in &chain.joints {
            writer.put_u16(joint.bone)?;
            writer.put_f32_finite(joint.hit_radius)?;
            writer.put_f32_finite(joint.stiffness)?;
            writer.put_f32_finite(joint.gravity_power)?;
            writer.put_floats(joint.gravity_dir)?;
            writer.put_f32_finite(joint.drag_force)?;
        }
    }
    Ok(())
}

fn read_spring_bone(reader: &mut ByteReader<'_>) -> Result<SpringBoneRig, CharacterRigCodecError> {
    let spec_version = reader.str_u16(MAX_NAME_BYTES)?.to_owned();
    // Collider minimum size: bone (2) + sphere tag (1) + offset (12) + radius (4) + fallback flag (1) = 20.
    let collider_count = reader.checked_count(MAX_COLLIDERS, 20)?;
    let mut colliders = reader.reserve_vec::<SpringCollider>(collider_count, MAX_COLLIDERS, 20)?;
    for _ in 0..collider_count {
        let bone = reader.u16()?;
        let shape = read_collider_shape(reader)?;
        let extended_fallback = if reader.bool()? {
            Some(read_collider_shape(reader)?)
        } else {
            None
        };
        colliders.push(SpringCollider {
            bone,
            shape,
            extended_fallback,
        });
    }
    // Group minimum size: has_name (1) + collider_count (4) = 5.
    let group_count = reader.checked_count(MAX_COLLIDER_GROUPS, 5)?;
    let mut collider_groups =
        reader.reserve_vec::<SpringColliderGroup>(group_count, MAX_COLLIDER_GROUPS, 5)?;
    for _ in 0..group_count {
        let name = read_optional_str(reader)?;
        let count = reader.checked_count(MAX_GROUP_COLLIDERS, 4)?;
        let mut indices = reader.reserve_vec::<u32>(count, MAX_GROUP_COLLIDERS, 4)?;
        for _ in 0..count {
            indices.push(reader.u32()?);
        }
        collider_groups.push(SpringColliderGroup {
            name,
            colliders: indices,
        });
    }
    // Chain minimum size: has_name (1) + has_center (1) + groups_len (4) + joints_len (4) + 1 joint (30) = 40.
    let spring_count = reader.checked_count(MAX_SPRINGS, 40)?;
    let mut springs = reader.reserve_vec::<SpringChain>(spring_count, MAX_SPRINGS, 40)?;
    for _ in 0..spring_count {
        let name = read_optional_str(reader)?;
        let center_bone = if reader.bool()? {
            Some(reader.u16()?)
        } else {
            None
        };
        let groups_count = reader.checked_count(MAX_COLLIDER_GROUPS, 4)?;
        let mut groups = reader.reserve_vec::<u32>(groups_count, MAX_COLLIDER_GROUPS, 4)?;
        for _ in 0..groups_count {
            groups.push(reader.u32()?);
        }
        // Joint size: bone (2) + 7 floats (28) = 30.
        let joints_count = reader.checked_count(MAX_SPRING_JOINTS, 30)?;
        let mut joints = reader.reserve_vec::<SpringJoint>(joints_count, MAX_SPRING_JOINTS, 30)?;
        for _ in 0..joints_count {
            joints.push(SpringJoint {
                bone: reader.u16()?,
                hit_radius: reader.f32_finite()?,
                stiffness: reader.f32_finite()?,
                gravity_power: reader.f32_finite()?,
                gravity_dir: reader.floats_finite()?,
                drag_force: reader.f32_finite()?,
            });
        }
        springs.push(SpringChain {
            name,
            center_bone,
            collider_groups: groups,
            joints,
        });
    }
    Ok(SpringBoneRig {
        spec_version,
        colliders,
        collider_groups,
        springs,
    })
}

fn write_collider_shape(
    writer: &mut BoundedByteWriter,
    shape: SpringColliderShape,
) -> Result<(), CharacterRigCodecError> {
    match shape {
        SpringColliderShape::Sphere { offset, radius } => {
            writer.put_u8(0)?;
            writer.put_floats(offset)?;
            writer.put_f32_finite(radius)?;
        }
        SpringColliderShape::Capsule {
            offset,
            tail,
            radius,
        } => {
            writer.put_u8(1)?;
            writer.put_floats(offset)?;
            writer.put_floats(tail)?;
            writer.put_f32_finite(radius)?;
        }
        SpringColliderShape::SphereInside { offset, radius } => {
            writer.put_u8(2)?;
            writer.put_floats(offset)?;
            writer.put_f32_finite(radius)?;
        }
        SpringColliderShape::CapsuleInside {
            offset,
            tail,
            radius,
        } => {
            writer.put_u8(3)?;
            writer.put_floats(offset)?;
            writer.put_floats(tail)?;
            writer.put_f32_finite(radius)?;
        }
        SpringColliderShape::Plane { offset, normal } => {
            writer.put_u8(4)?;
            writer.put_floats(offset)?;
            writer.put_floats(normal)?;
        }
    }
    Ok(())
}

fn read_collider_shape(
    reader: &mut ByteReader<'_>,
) -> Result<SpringColliderShape, CharacterRigCodecError> {
    match reader.u8()? {
        0 => Ok(SpringColliderShape::Sphere {
            offset: reader.floats_finite()?,
            radius: reader.f32_finite()?,
        }),
        1 => Ok(SpringColliderShape::Capsule {
            offset: reader.floats_finite()?,
            tail: reader.floats_finite()?,
            radius: reader.f32_finite()?,
        }),
        2 => Ok(SpringColliderShape::SphereInside {
            offset: reader.floats_finite()?,
            radius: reader.f32_finite()?,
        }),
        3 => Ok(SpringColliderShape::CapsuleInside {
            offset: reader.floats_finite()?,
            tail: reader.floats_finite()?,
            radius: reader.f32_finite()?,
        }),
        4 => Ok(SpringColliderShape::Plane {
            offset: reader.floats_finite()?,
            normal: reader.floats_finite()?,
        }),
        _ => Err(CharacterRigCodecError::Invalid(
            "unknown spring collider shape tag",
        )),
    }
}

fn write_look_at(
    writer: &mut BoundedByteWriter,
    look_at: &LookAtRig,
) -> Result<(), CharacterRigCodecError> {
    let flags = (u8::from(look_at.offset_from_head_bone.is_some()) * LOOK_AT_OFFSET)
        | (u8::from(look_at.first_person_bone.is_some()) * LOOK_AT_FIRST_PERSON_BONE)
        | (u8::from(look_at.kind.is_some()) * LOOK_AT_KIND)
        | (u8::from(look_at.range_map_horizontal_inner.is_some()) * LOOK_AT_H_INNER)
        | (u8::from(look_at.range_map_horizontal_outer.is_some()) * LOOK_AT_H_OUTER)
        | (u8::from(look_at.range_map_vertical_down.is_some()) * LOOK_AT_V_DOWN)
        | (u8::from(look_at.range_map_vertical_up.is_some()) * LOOK_AT_V_UP);
    writer.put_u8(flags)?;
    if let Some(offset) = look_at.offset_from_head_bone {
        writer.put_floats(offset)?;
    }
    if let Some(bone) = look_at.first_person_bone {
        writer.put_u16(bone)?;
    }
    if let Some(kind) = look_at.kind {
        writer.put_u8(match kind {
            LookAtKind::Bone => 0,
            LookAtKind::Expression => 1,
        })?;
    }
    for range in [
        look_at.range_map_horizontal_inner,
        look_at.range_map_horizontal_outer,
        look_at.range_map_vertical_down,
        look_at.range_map_vertical_up,
    ]
    .into_iter()
    .flatten()
    {
        write_range_map(writer, range)?;
    }
    Ok(())
}

fn read_look_at(reader: &mut ByteReader<'_>) -> Result<LookAtRig, CharacterRigCodecError> {
    let flags = reader.u8()?;
    if flags & !ALLOWED_LOOK_AT_FLAGS != 0 {
        return Err(CharacterRigCodecError::Invalid("unknown look-at flags"));
    }
    let offset_from_head_bone = if flags & LOOK_AT_OFFSET != 0 {
        Some(reader.floats_finite()?)
    } else {
        None
    };
    let first_person_bone = if flags & LOOK_AT_FIRST_PERSON_BONE != 0 {
        Some(reader.u16()?)
    } else {
        None
    };
    let kind = if flags & LOOK_AT_KIND != 0 {
        Some(match reader.u8()? {
            0 => LookAtKind::Bone,
            1 => LookAtKind::Expression,
            _ => return Err(CharacterRigCodecError::Invalid("unknown look-at kind")),
        })
    } else {
        None
    };
    let range_map_horizontal_inner = if flags & LOOK_AT_H_INNER != 0 {
        Some(read_range_map(reader)?)
    } else {
        None
    };
    let range_map_horizontal_outer = if flags & LOOK_AT_H_OUTER != 0 {
        Some(read_range_map(reader)?)
    } else {
        None
    };
    let range_map_vertical_down = if flags & LOOK_AT_V_DOWN != 0 {
        Some(read_range_map(reader)?)
    } else {
        None
    };
    let range_map_vertical_up = if flags & LOOK_AT_V_UP != 0 {
        Some(read_range_map(reader)?)
    } else {
        None
    };
    Ok(LookAtRig {
        offset_from_head_bone,
        first_person_bone,
        kind,
        range_map_horizontal_inner,
        range_map_horizontal_outer,
        range_map_vertical_down,
        range_map_vertical_up,
    })
}

fn write_range_map(
    writer: &mut BoundedByteWriter,
    range: LookAtRangeMap,
) -> Result<(), CharacterRigCodecError> {
    let flags = (u8::from(range.input_max_value.is_some()) * RANGE_INPUT_MAX)
        | (u8::from(range.output_scale.is_some()) * RANGE_OUTPUT_SCALE);
    writer.put_u8(flags)?;
    if let Some(value) = range.input_max_value {
        writer.put_f32_finite(value)?;
    }
    if let Some(value) = range.output_scale {
        writer.put_f32_finite(value)?;
    }
    Ok(())
}

fn read_range_map(reader: &mut ByteReader<'_>) -> Result<LookAtRangeMap, CharacterRigCodecError> {
    let flags = reader.u8()?;
    if flags & !ALLOWED_RANGE_FLAGS != 0 {
        return Err(CharacterRigCodecError::Invalid(
            "unknown look-at range flags",
        ));
    }
    let input_max_value = if flags & RANGE_INPUT_MAX != 0 {
        Some(reader.f32_finite()?)
    } else {
        None
    };
    let output_scale = if flags & RANGE_OUTPUT_SCALE != 0 {
        Some(reader.f32_finite()?)
    } else {
        None
    };
    Ok(LookAtRangeMap {
        input_max_value,
        output_scale,
    })
}

fn write_expressions(
    writer: &mut BoundedByteWriter,
    expressions: &CharacterExpressions,
) -> Result<(), CharacterRigCodecError> {
    write_expression_map(writer, &expressions.preset)?;
    write_expression_map(writer, &expressions.custom)?;
    Ok(())
}

fn write_expression_map(
    writer: &mut BoundedByteWriter,
    map: &BTreeMap<String, CharacterExpression>,
) -> Result<(), CharacterRigCodecError> {
    writer.put_len_u32(map.len())?;
    for (name, expression) in map {
        writer.put_str_u16(name, MAX_NAME_BYTES)?;
        writer.put_bool(expression.is_binary)?;
        writer.put_u8(override_tag(expression.override_blink))?;
        writer.put_u8(override_tag(expression.override_look_at))?;
        writer.put_u8(override_tag(expression.override_mouth))?;
        writer.put_len_u32(expression.morph_target_binds.len())?;
        for bind in &expression.morph_target_binds {
            writer.put_u16(bind.bone)?;
            writer.put_u32(bind.morph_index)?;
            writer.put_f32_finite(bind.weight)?;
        }
        writer.put_len_u32(expression.material_color_binds.len())?;
        for bind in &expression.material_color_binds {
            writer.put_u32(bind.material_ordinal)?;
            writer.put_u8(match bind.kind {
                ExpressionMaterialColorKind::Color => 0,
                ExpressionMaterialColorKind::EmissionColor => 1,
                ExpressionMaterialColorKind::ShadeColor => 2,
                ExpressionMaterialColorKind::MatcapColor => 3,
                ExpressionMaterialColorKind::RimColor => 4,
                ExpressionMaterialColorKind::OutlineColor => 5,
            })?;
            writer.put_floats(bind.target_value)?;
        }
        writer.put_len_u32(expression.texture_transform_binds.len())?;
        for bind in &expression.texture_transform_binds {
            writer.put_u32(bind.material_ordinal)?;
            writer.put_floats(bind.scale)?;
            writer.put_floats(bind.offset)?;
        }
    }
    Ok(())
}

fn read_expressions(
    reader: &mut ByteReader<'_>,
) -> Result<CharacterExpressions, CharacterRigCodecError> {
    Ok(CharacterExpressions {
        preset: read_expression_map(reader)?,
        custom: read_expression_map(reader)?,
    })
}

fn read_expression_map(
    reader: &mut ByteReader<'_>,
) -> Result<BTreeMap<String, CharacterExpression>, CharacterRigCodecError> {
    // Min size: name_len (2) + 1 byte + 4 flags + 3 * u32 counts (12) = 19 bytes.
    let count = reader.checked_count(MAX_EXPRESSIONS, 19)?;
    let mut map = BTreeMap::new();
    for _ in 0..count {
        let name = reader.str_u16(MAX_NAME_BYTES)?.to_owned();
        let is_binary = reader.bool()?;
        let override_blink = read_override(reader.u8()?)?;
        let override_look_at = read_override(reader.u8()?)?;
        let override_mouth = read_override(reader.u8()?)?;
        let morph_count = reader.checked_count(MAX_EXPRESSION_BINDS, 10)?;
        let mut morph_target_binds = reader.reserve_vec::<ExpressionMorphTargetBind>(
            morph_count,
            MAX_EXPRESSION_BINDS,
            10,
        )?;
        for _ in 0..morph_count {
            morph_target_binds.push(ExpressionMorphTargetBind {
                bone: reader.u16()?,
                morph_index: reader.u32()?,
                weight: reader.f32_finite()?,
            });
        }
        let color_count = reader.checked_count(MAX_EXPRESSION_BINDS, 21)?;
        let mut material_color_binds = reader.reserve_vec::<ExpressionMaterialColorBind>(
            color_count,
            MAX_EXPRESSION_BINDS,
            21,
        )?;
        for _ in 0..color_count {
            let material_ordinal = reader.u32()?;
            let kind = match reader.u8()? {
                0 => ExpressionMaterialColorKind::Color,
                1 => ExpressionMaterialColorKind::EmissionColor,
                2 => ExpressionMaterialColorKind::ShadeColor,
                3 => ExpressionMaterialColorKind::MatcapColor,
                4 => ExpressionMaterialColorKind::RimColor,
                5 => ExpressionMaterialColorKind::OutlineColor,
                _ => {
                    return Err(CharacterRigCodecError::Invalid(
                        "unknown expression material color kind",
                    ));
                }
            };
            let target_value = reader.floats_finite()?;
            material_color_binds.push(ExpressionMaterialColorBind {
                material_ordinal,
                kind,
                target_value,
            });
        }
        let uv_count = reader.checked_count(MAX_EXPRESSION_BINDS, 20)?;
        let mut texture_transform_binds = reader.reserve_vec::<ExpressionTextureTransformBind>(
            uv_count,
            MAX_EXPRESSION_BINDS,
            20,
        )?;
        for _ in 0..uv_count {
            texture_transform_binds.push(ExpressionTextureTransformBind {
                material_ordinal: reader.u32()?,
                scale: reader.floats_finite()?,
                offset: reader.floats_finite()?,
            });
        }
        let expression = CharacterExpression {
            morph_target_binds,
            material_color_binds,
            texture_transform_binds,
            is_binary,
            override_blink,
            override_look_at,
            override_mouth,
        };
        if map.insert(name, expression).is_some() {
            return Err(CharacterRigCodecError::Invalid(
                "duplicate character expression name",
            ));
        }
    }
    Ok(map)
}

fn override_tag(value: ExpressionOverride) -> u8 {
    match value {
        ExpressionOverride::None => 0,
        ExpressionOverride::Block => 1,
        ExpressionOverride::Blend => 2,
    }
}

fn read_override(tag: u8) -> Result<ExpressionOverride, CharacterRigCodecError> {
    match tag {
        0 => Ok(ExpressionOverride::None),
        1 => Ok(ExpressionOverride::Block),
        2 => Ok(ExpressionOverride::Blend),
        _ => Err(CharacterRigCodecError::Invalid(
            "unknown expression override mode",
        )),
    }
}

fn write_optional_str(
    writer: &mut BoundedByteWriter,
    value: Option<&str>,
) -> Result<(), CharacterRigCodecError> {
    writer.put_bool(value.is_some())?;
    if let Some(text) = value {
        writer.put_str_u16(text, MAX_NAME_BYTES)?;
    }
    Ok(())
}

fn read_optional_str(
    reader: &mut ByteReader<'_>,
) -> Result<Option<String>, CharacterRigCodecError> {
    if reader.bool()? {
        Ok(Some(reader.str_u16(MAX_NAME_BYTES)?.to_owned()))
    } else {
        Ok(None)
    }
}

fn nonnegative_finite(value: f32) -> bool {
    value.is_finite() && value >= 0.0
}

fn all_finite<const N: usize>(values: [f32; N]) -> bool {
    values.into_iter().all(f32::is_finite)
}

#[cfg(test)]
#[path = "../../tests/unit/character_rig.rs"]
mod tests;

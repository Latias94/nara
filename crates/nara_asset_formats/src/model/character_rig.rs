#![forbid(unsafe_code)]
//! Unified character rig wire format (`NCHR` v1) for humanoid skeletons, SpringBone chains and
//! extended colliders, node constraints, LookAt, and expressions.

use super::MAX_SKELETON_JOINTS;
use nara_core::EntityUuid;
use std::collections::BTreeMap;

mod cooked;
mod validation;
pub use cooked::{CharacterRigCodecError, decode_character_rig, encode_character_rig};
pub use validation::CharacterRigError;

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

#[cfg(test)]
#[path = "../../tests/unit/character_rig.rs"]
mod tests;

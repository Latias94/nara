//! Rest-pose retargeting between skeletons in palette order, backed by `afterpose::retarget`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use afterpose::{
    BoneId, CoordSystem, Pose as AfterPose, Skeleton as AfterSkeleton, SkeletonBuilder,
    SkeletonRemap, Transform as AfterTransform,
    math::{extract_rotation_or_identity, swing_twist_decompose},
    retarget::{
        BonePairConfig, HumanoidBone as AfterHumanoidBone, HumanoidProfile, RetargetConfig,
        RetargetMap, RetargetScratch, TranslationRetargetMode, retarget_pose as afterpose_retarget,
    },
};
use nara_asset::model::{SkeletonAsset, SkeletonJoint};
use nara_core::{Affine3A, Mat3, Quat, Vec3};
use nara_ecs::Component;
use nara_reflect::{Schema, SchemaValue};
use nara_scene_data::spatial::Transform;

use crate::skeletal_clip::{afterpose_to_nara_transform, nara_to_afterpose_transform};

/// A semantic humanoid joint. Each rig supplies its own names for these slots.
///
/// Nara's 56-variant VRM 1.0 humanoid table maps losslessly onto `afterpose::retarget::HumanoidBone`
/// (55 variants: `Root => None`, and VRM 1.0 `ThumbMetacarpal/Proximal/Distal` ->
/// `ThumbProximal/Intermediate/Distal`) via [`Self::to_afterpose`] and [`Self::from_afterpose`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, SchemaValue)]
pub enum HumanoidBone {
    #[schema(discriminant = 0)]
    Root,
    #[schema(discriminant = 1)]
    Hips,
    #[schema(discriminant = 2)]
    Spine,
    #[schema(discriminant = 3)]
    Chest,
    #[schema(discriminant = 4)]
    UpperChest,
    #[schema(discriminant = 5)]
    Neck,
    #[schema(discriminant = 6)]
    Head,
    #[schema(discriminant = 7)]
    LeftShoulder,
    #[schema(discriminant = 8)]
    LeftUpperArm,
    #[schema(discriminant = 9)]
    LeftLowerArm,
    #[schema(discriminant = 10)]
    LeftHand,
    #[schema(discriminant = 11)]
    RightShoulder,
    #[schema(discriminant = 12)]
    RightUpperArm,
    #[schema(discriminant = 13)]
    RightLowerArm,
    #[schema(discriminant = 14)]
    RightHand,
    #[schema(discriminant = 15)]
    LeftUpperLeg,
    #[schema(discriminant = 16)]
    LeftLowerLeg,
    #[schema(discriminant = 17)]
    LeftFoot,
    #[schema(discriminant = 18)]
    LeftToes,
    #[schema(discriminant = 19)]
    RightUpperLeg,
    #[schema(discriminant = 20)]
    RightLowerLeg,
    #[schema(discriminant = 21)]
    RightFoot,
    #[schema(discriminant = 22)]
    RightToes,
    #[schema(discriminant = 23)]
    LeftEye,
    #[schema(discriminant = 24)]
    RightEye,
    #[schema(discriminant = 25)]
    Jaw,
    #[schema(discriminant = 26)]
    LeftThumbMetacarpal,
    #[schema(discriminant = 27)]
    LeftThumbProximal,
    #[schema(discriminant = 28)]
    LeftThumbDistal,
    #[schema(discriminant = 29)]
    LeftIndexProximal,
    #[schema(discriminant = 30)]
    LeftIndexIntermediate,
    #[schema(discriminant = 31)]
    LeftIndexDistal,
    #[schema(discriminant = 32)]
    LeftMiddleProximal,
    #[schema(discriminant = 33)]
    LeftMiddleIntermediate,
    #[schema(discriminant = 34)]
    LeftMiddleDistal,
    #[schema(discriminant = 35)]
    LeftRingProximal,
    #[schema(discriminant = 36)]
    LeftRingIntermediate,
    #[schema(discriminant = 37)]
    LeftRingDistal,
    #[schema(discriminant = 38)]
    LeftLittleProximal,
    #[schema(discriminant = 39)]
    LeftLittleIntermediate,
    #[schema(discriminant = 40)]
    LeftLittleDistal,
    #[schema(discriminant = 41)]
    RightThumbMetacarpal,
    #[schema(discriminant = 42)]
    RightThumbProximal,
    #[schema(discriminant = 43)]
    RightThumbDistal,
    #[schema(discriminant = 44)]
    RightIndexProximal,
    #[schema(discriminant = 45)]
    RightIndexIntermediate,
    #[schema(discriminant = 46)]
    RightIndexDistal,
    #[schema(discriminant = 47)]
    RightMiddleProximal,
    #[schema(discriminant = 48)]
    RightMiddleIntermediate,
    #[schema(discriminant = 49)]
    RightMiddleDistal,
    #[schema(discriminant = 50)]
    RightRingProximal,
    #[schema(discriminant = 51)]
    RightRingIntermediate,
    #[schema(discriminant = 52)]
    RightRingDistal,
    #[schema(discriminant = 53)]
    RightLittleProximal,
    #[schema(discriminant = 54)]
    RightLittleIntermediate,
    #[schema(discriminant = 55)]
    RightLittleDistal,
}

impl HumanoidBone {
    /// All 56 Nara humanoid slots in discriminant order.
    pub const ALL: [Self; 56] = [
        Self::Root,
        Self::Hips,
        Self::Spine,
        Self::Chest,
        Self::UpperChest,
        Self::Neck,
        Self::Head,
        Self::LeftShoulder,
        Self::LeftUpperArm,
        Self::LeftLowerArm,
        Self::LeftHand,
        Self::RightShoulder,
        Self::RightUpperArm,
        Self::RightLowerArm,
        Self::RightHand,
        Self::LeftUpperLeg,
        Self::LeftLowerLeg,
        Self::LeftFoot,
        Self::LeftToes,
        Self::RightUpperLeg,
        Self::RightLowerLeg,
        Self::RightFoot,
        Self::RightToes,
        Self::LeftEye,
        Self::RightEye,
        Self::Jaw,
        Self::LeftThumbMetacarpal,
        Self::LeftThumbProximal,
        Self::LeftThumbDistal,
        Self::LeftIndexProximal,
        Self::LeftIndexIntermediate,
        Self::LeftIndexDistal,
        Self::LeftMiddleProximal,
        Self::LeftMiddleIntermediate,
        Self::LeftMiddleDistal,
        Self::LeftRingProximal,
        Self::LeftRingIntermediate,
        Self::LeftRingDistal,
        Self::LeftLittleProximal,
        Self::LeftLittleIntermediate,
        Self::LeftLittleDistal,
        Self::RightThumbMetacarpal,
        Self::RightThumbProximal,
        Self::RightThumbDistal,
        Self::RightIndexProximal,
        Self::RightIndexIntermediate,
        Self::RightIndexDistal,
        Self::RightMiddleProximal,
        Self::RightMiddleIntermediate,
        Self::RightMiddleDistal,
        Self::RightRingProximal,
        Self::RightRingIntermediate,
        Self::RightRingDistal,
        Self::RightLittleProximal,
        Self::RightLittleIntermediate,
        Self::RightLittleDistal,
    ];

    /// Lossless mapping from Nara's 56-variant `HumanoidBone` (`Root` + VRM 1.0 thumb naming)
    /// to `afterpose::retarget::HumanoidBone`'s 55 variants (`ThumbProximal/Intermediate/Distal`).
    #[must_use]
    pub const fn to_afterpose(self) -> Option<AfterHumanoidBone> {
        match self {
            Self::Root => None,
            Self::Hips => Some(AfterHumanoidBone::Hips),
            Self::Spine => Some(AfterHumanoidBone::Spine),
            Self::Chest => Some(AfterHumanoidBone::Chest),
            Self::UpperChest => Some(AfterHumanoidBone::UpperChest),
            Self::Neck => Some(AfterHumanoidBone::Neck),
            Self::Head => Some(AfterHumanoidBone::Head),
            Self::LeftShoulder => Some(AfterHumanoidBone::LeftShoulder),
            Self::LeftUpperArm => Some(AfterHumanoidBone::LeftUpperArm),
            Self::LeftLowerArm => Some(AfterHumanoidBone::LeftLowerArm),
            Self::LeftHand => Some(AfterHumanoidBone::LeftHand),
            Self::RightShoulder => Some(AfterHumanoidBone::RightShoulder),
            Self::RightUpperArm => Some(AfterHumanoidBone::RightUpperArm),
            Self::RightLowerArm => Some(AfterHumanoidBone::RightLowerArm),
            Self::RightHand => Some(AfterHumanoidBone::RightHand),
            Self::LeftUpperLeg => Some(AfterHumanoidBone::LeftUpperLeg),
            Self::LeftLowerLeg => Some(AfterHumanoidBone::LeftLowerLeg),
            Self::LeftFoot => Some(AfterHumanoidBone::LeftFoot),
            Self::LeftToes => Some(AfterHumanoidBone::LeftToes),
            Self::RightUpperLeg => Some(AfterHumanoidBone::RightUpperLeg),
            Self::RightLowerLeg => Some(AfterHumanoidBone::RightLowerLeg),
            Self::RightFoot => Some(AfterHumanoidBone::RightFoot),
            Self::RightToes => Some(AfterHumanoidBone::RightToes),
            Self::LeftEye => Some(AfterHumanoidBone::LeftEye),
            Self::RightEye => Some(AfterHumanoidBone::RightEye),
            Self::Jaw => Some(AfterHumanoidBone::Jaw),
            Self::LeftThumbMetacarpal => Some(AfterHumanoidBone::LeftThumbProximal),
            Self::LeftThumbProximal => Some(AfterHumanoidBone::LeftThumbIntermediate),
            Self::LeftThumbDistal => Some(AfterHumanoidBone::LeftThumbDistal),
            Self::LeftIndexProximal => Some(AfterHumanoidBone::LeftIndexProximal),
            Self::LeftIndexIntermediate => Some(AfterHumanoidBone::LeftIndexIntermediate),
            Self::LeftIndexDistal => Some(AfterHumanoidBone::LeftIndexDistal),
            Self::LeftMiddleProximal => Some(AfterHumanoidBone::LeftMiddleProximal),
            Self::LeftMiddleIntermediate => Some(AfterHumanoidBone::LeftMiddleIntermediate),
            Self::LeftMiddleDistal => Some(AfterHumanoidBone::LeftMiddleDistal),
            Self::LeftRingProximal => Some(AfterHumanoidBone::LeftRingProximal),
            Self::LeftRingIntermediate => Some(AfterHumanoidBone::LeftRingIntermediate),
            Self::LeftRingDistal => Some(AfterHumanoidBone::LeftRingDistal),
            Self::LeftLittleProximal => Some(AfterHumanoidBone::LeftLittleProximal),
            Self::LeftLittleIntermediate => Some(AfterHumanoidBone::LeftLittleIntermediate),
            Self::LeftLittleDistal => Some(AfterHumanoidBone::LeftLittleDistal),
            Self::RightThumbMetacarpal => Some(AfterHumanoidBone::RightThumbProximal),
            Self::RightThumbProximal => Some(AfterHumanoidBone::RightThumbIntermediate),
            Self::RightThumbDistal => Some(AfterHumanoidBone::RightThumbDistal),
            Self::RightIndexProximal => Some(AfterHumanoidBone::RightIndexProximal),
            Self::RightIndexIntermediate => Some(AfterHumanoidBone::RightIndexIntermediate),
            Self::RightIndexDistal => Some(AfterHumanoidBone::RightIndexDistal),
            Self::RightMiddleProximal => Some(AfterHumanoidBone::RightMiddleProximal),
            Self::RightMiddleIntermediate => Some(AfterHumanoidBone::RightMiddleIntermediate),
            Self::RightMiddleDistal => Some(AfterHumanoidBone::RightMiddleDistal),
            Self::RightRingProximal => Some(AfterHumanoidBone::RightRingProximal),
            Self::RightRingIntermediate => Some(AfterHumanoidBone::RightRingIntermediate),
            Self::RightRingDistal => Some(AfterHumanoidBone::RightRingDistal),
            Self::RightLittleProximal => Some(AfterHumanoidBone::RightLittleProximal),
            Self::RightLittleIntermediate => Some(AfterHumanoidBone::RightLittleIntermediate),
            Self::RightLittleDistal => Some(AfterHumanoidBone::RightLittleDistal),
        }
    }

    /// Exact inverse of [`Self::to_afterpose`] for all 55 `afterpose::retarget::HumanoidBone` variants.
    #[must_use]
    pub const fn from_afterpose(bone: AfterHumanoidBone) -> Self {
        match bone {
            AfterHumanoidBone::Hips => Self::Hips,
            AfterHumanoidBone::Spine => Self::Spine,
            AfterHumanoidBone::Chest => Self::Chest,
            AfterHumanoidBone::UpperChest => Self::UpperChest,
            AfterHumanoidBone::Neck => Self::Neck,
            AfterHumanoidBone::Head => Self::Head,
            AfterHumanoidBone::LeftShoulder => Self::LeftShoulder,
            AfterHumanoidBone::LeftUpperArm => Self::LeftUpperArm,
            AfterHumanoidBone::LeftLowerArm => Self::LeftLowerArm,
            AfterHumanoidBone::LeftHand => Self::LeftHand,
            AfterHumanoidBone::RightShoulder => Self::RightShoulder,
            AfterHumanoidBone::RightUpperArm => Self::RightUpperArm,
            AfterHumanoidBone::RightLowerArm => Self::RightLowerArm,
            AfterHumanoidBone::RightHand => Self::RightHand,
            AfterHumanoidBone::LeftUpperLeg => Self::LeftUpperLeg,
            AfterHumanoidBone::LeftLowerLeg => Self::LeftLowerLeg,
            AfterHumanoidBone::LeftFoot => Self::LeftFoot,
            AfterHumanoidBone::LeftToes => Self::LeftToes,
            AfterHumanoidBone::RightUpperLeg => Self::RightUpperLeg,
            AfterHumanoidBone::RightLowerLeg => Self::RightLowerLeg,
            AfterHumanoidBone::RightFoot => Self::RightFoot,
            AfterHumanoidBone::RightToes => Self::RightToes,
            AfterHumanoidBone::LeftEye => Self::LeftEye,
            AfterHumanoidBone::RightEye => Self::RightEye,
            AfterHumanoidBone::Jaw => Self::Jaw,
            AfterHumanoidBone::LeftThumbProximal => Self::LeftThumbMetacarpal,
            AfterHumanoidBone::LeftThumbIntermediate => Self::LeftThumbProximal,
            AfterHumanoidBone::LeftThumbDistal => Self::LeftThumbDistal,
            AfterHumanoidBone::LeftIndexProximal => Self::LeftIndexProximal,
            AfterHumanoidBone::LeftIndexIntermediate => Self::LeftIndexIntermediate,
            AfterHumanoidBone::LeftIndexDistal => Self::LeftIndexDistal,
            AfterHumanoidBone::LeftMiddleProximal => Self::LeftMiddleProximal,
            AfterHumanoidBone::LeftMiddleIntermediate => Self::LeftMiddleIntermediate,
            AfterHumanoidBone::LeftMiddleDistal => Self::LeftMiddleDistal,
            AfterHumanoidBone::LeftRingProximal => Self::LeftRingProximal,
            AfterHumanoidBone::LeftRingIntermediate => Self::LeftRingIntermediate,
            AfterHumanoidBone::LeftRingDistal => Self::LeftRingDistal,
            AfterHumanoidBone::LeftLittleProximal => Self::LeftLittleProximal,
            AfterHumanoidBone::LeftLittleIntermediate => Self::LeftLittleIntermediate,
            AfterHumanoidBone::LeftLittleDistal => Self::LeftLittleDistal,
            AfterHumanoidBone::RightThumbProximal => Self::RightThumbMetacarpal,
            AfterHumanoidBone::RightThumbIntermediate => Self::RightThumbProximal,
            AfterHumanoidBone::RightThumbDistal => Self::RightThumbDistal,
            AfterHumanoidBone::RightIndexProximal => Self::RightIndexProximal,
            AfterHumanoidBone::RightIndexIntermediate => Self::RightIndexIntermediate,
            AfterHumanoidBone::RightIndexDistal => Self::RightIndexDistal,
            AfterHumanoidBone::RightMiddleProximal => Self::RightMiddleProximal,
            AfterHumanoidBone::RightMiddleIntermediate => Self::RightMiddleIntermediate,
            AfterHumanoidBone::RightMiddleDistal => Self::RightMiddleDistal,
            AfterHumanoidBone::RightRingProximal => Self::RightRingProximal,
            AfterHumanoidBone::RightRingIntermediate => Self::RightRingIntermediate,
            AfterHumanoidBone::RightRingDistal => Self::RightRingDistal,
            AfterHumanoidBone::RightLittleProximal => Self::RightLittleProximal,
            AfterHumanoidBone::RightLittleIntermediate => Self::RightLittleIntermediate,
            AfterHumanoidBone::RightLittleDistal => Self::RightLittleDistal,
        }
    }
}

/// Scales the twist part of a converted delta while preserving its swing.
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct RetargetTwist {
    /// Nonzero twist axis in the target joint's local bind frame.
    pub axis: Vec3,
    /// Fraction of the source twist to retain, from `0.0` to `1.0`.
    pub weight: f32,
}

/// Maps an exact source joint name to an exact target joint name.
#[derive(Clone, Debug, PartialEq, SchemaValue)]
pub struct BoneRetargetRule {
    pub source: String,
    pub target: String,
    pub humanoid: Option<HumanoidBone>,
    pub twist: Option<RetargetTwist>,
}

impl BoneRetargetRule {
    #[must_use]
    pub fn named(source: impl Into<String>, target: impl Into<String>) -> Self {
        Self {
            source: source.into(),
            target: target.into(),
            humanoid: None,
            twist: None,
        }
    }

    #[must_use]
    pub fn humanoid(
        bone: HumanoidBone,
        source: impl Into<String>,
        target: impl Into<String>,
    ) -> Self {
        Self {
            humanoid: Some(bone),
            ..Self::named(source, target)
        }
    }

    #[must_use]
    pub fn with_twist(mut self, twist: RetargetTwist) -> Self {
        self.twist = Some(twist);
        self
    }
}

/// Selects the joint whose translation receives scaled root motion.
#[derive(Clone, Debug, Default, PartialEq, SchemaValue)]
pub enum RetargetRootMotion {
    /// Transfer translation on the rule labeled [`HumanoidBone::Hips`], when present.
    #[default]
    #[schema(discriminant = 0)]
    HumanoidHips,
    #[schema(discriminant = 1)]
    Disabled,
    #[schema(discriminant = 2)]
    Joint {
        /// Target name of the rule that transfers translation.
        target: String,
        /// Positive height override in source skeleton units.
        source_hip_height: Option<f32>,
        /// Positive height override in target skeleton units.
        target_hip_height: Option<f32>,
    },
}

/// Reusable retargeting rules. Insert inline on a driver or share through `Assets<Self>`.
/// Root motion uses the target/source ratio of +Y rest heights measured in skeleton space.
/// For a named root, the humanoid hips supply those heights when mapped, otherwise the selected
/// joint supplies them. A missing positive measurement uses unit scaling.
#[derive(Clone, Debug, Default, PartialEq, Component, Schema)]
#[schema(
    id = "nara.AnimationRetargetMap",
    version = 1,
    group = "Gameplay",
    default,
    authoring_initial
)]
pub struct AnimationRetargetMap {
    pub rules: Vec<BoneRetargetRule>,
    /// Optional allowlist of mapped target joint names. An empty list disables all writes.
    pub mask: Option<Vec<String>>,
    pub root_motion: RetargetRootMotion,
}

impl AnimationRetargetMap {
    /// Pairs the humanoid slots supplied by both rigs. Additional named rules can be appended.
    #[must_use]
    pub fn from_humanoid(
        source: &BTreeMap<HumanoidBone, String>,
        target: &BTreeMap<HumanoidBone, String>,
    ) -> Self {
        let rules = source
            .iter()
            .filter_map(|(&bone, source)| {
                let target = target.get(&bone)?;
                Some(BoneRetargetRule::humanoid(
                    bone,
                    source.as_str(),
                    target.as_str(),
                ))
            })
            .collect();
        Self {
            rules,
            ..Self::default()
        }
    }

    /// Resolves names and precomputes `afterpose::retarget` skeletons, profiles, and bind frames
    /// for repeated sampling of these rigs. Mapped names must resolve uniquely. Required bind
    /// locals and their ancestors must be finite nonsingular TRS.
    pub fn bind(
        &self,
        source: &SkeletonAsset,
        target: &SkeletonAsset,
    ) -> Result<BoundAnimationRetargetMap, AnimationRetargetError> {
        let src_joints = source.joints();
        let tgt_joints = target.joints();
        let src_names = build_name_index(src_joints);
        let tgt_names = build_name_index(tgt_joints);

        let mask = self
            .mask
            .as_ref()
            .map(|names| names.iter().map(String::as_str).collect::<BTreeSet<_>>());
        let mut mapped = Vec::with_capacity(self.rules.len());
        let mut target_joints = BTreeSet::new();
        let mut humanoid_joints = BTreeMap::new();
        for rule in &self.rules {
            let source_joint = lookup_joint(&src_names, "source", &rule.source)?;
            let target_joint = lookup_joint(&tgt_names, "target", &rule.target)?;
            if !target_joints.insert(target_joint) {
                return Err(AnimationRetargetError::DuplicateTarget(rule.target.clone()));
            }
            if let Some(bone) = rule.humanoid
                && humanoid_joints
                    .insert(bone, (source_joint, target_joint))
                    .is_some()
            {
                return Err(AnimationRetargetError::DuplicateHumanoid(bone));
            }
            mapped.push((rule, source_joint, target_joint));
        }

        let hips = humanoid_joints.get(&HumanoidBone::Hips).copied();
        let (translation_pair, source_override, target_override) = match &self.root_motion {
            RetargetRootMotion::HumanoidHips => (hips, None, None),
            RetargetRootMotion::Disabled => (None, None, None),
            RetargetRootMotion::Joint {
                target,
                source_hip_height,
                target_hip_height,
            } => {
                let &(_, source_joint, target_joint) = mapped
                    .iter()
                    .find(|(rule, _, _)| rule.target == *target)
                    .ok_or_else(|| AnimationRetargetError::UnmappedRoot(target.clone()))?;
                (
                    Some((source_joint, target_joint)),
                    *source_hip_height,
                    *target_hip_height,
                )
            }
        };
        mapped.retain(|(rule, _, _)| {
            mask.as_ref()
                .is_none_or(|mask| mask.contains(rule.target.as_str()))
        });

        let active_translation = translation_pair
            .filter(|&(_, root)| mapped.iter().any(|&(_, _, target)| target == root));

        // Collect strictly required active joint paths (mapped joints + their ancestors, plus
        // hip measurement paths ONLY when no explicit height override was provided).
        let mut src_required = vec![false; src_joints.len()];
        let mut tgt_required = vec![false; tgt_joints.len()];
        for &(_, s, t) in &mapped {
            mark_ancestors(src_joints, s, &mut src_required);
            mark_ancestors(tgt_joints, t, &mut tgt_required);
        }
        if let Some((src_root, tgt_root)) = active_translation {
            let (src_hips, tgt_hips) = hips.unwrap_or((src_root, tgt_root));
            if source_override.is_none() {
                mark_ancestors(src_joints, src_hips, &mut src_required);
            }
            if target_override.is_none() {
                mark_ancestors(tgt_joints, tgt_hips, &mut tgt_required);
            }
        }

        // Build validated `afterpose::Skeleton`s (substituting IDENTITY for unreferenced inactive
        // joints so unmasked invalid/sheared joints never fail binding).
        let (src_skeleton, src_remap) =
            build_afterpose_skeleton(src_joints, &src_required, "source")?;
        let (tgt_skeleton, tgt_remap) =
            build_afterpose_skeleton(tgt_joints, &tgt_required, "target")?;

        // Compute root-motion height ratio & parent-basis transform using the validated skeletons.
        let root_motion = active_translation
            .map(|(source_joint, target_joint)| {
                let (source_hips, target_hips) = hips.unwrap_or((source_joint, target_joint));
                let source_height = measure_hip_height(
                    &src_skeleton,
                    src_remap.old_to_new[source_hips],
                    source_override,
                    "source",
                )?;
                let target_height = measure_hip_height(
                    &tgt_skeleton,
                    tgt_remap.old_to_new[target_hips],
                    target_override,
                    "target",
                )?;
                let ratio = source_height
                    .zip(target_height)
                    .map_or(1.0_f64, |(s, t)| t / s);
                if !ratio.is_finite() || ratio <= 0.0 {
                    return Err(AnimationRetargetError::InvalidRootBasis);
                }
                let src_bone = src_remap.old_to_new[source_joint];
                let tgt_bone = tgt_remap.old_to_new[target_joint];
                let src_parent = src_skeleton
                    .parent(src_bone)
                    .map_or(Affine3A::IDENTITY, |p| src_skeleton.rest_model(p));
                let tgt_parent = tgt_skeleton
                    .parent(tgt_bone)
                    .map_or(Affine3A::IDENTITY, |p| tgt_skeleton.rest_model(p));
                let src_m = Mat3::from(src_parent.matrix3).as_dmat3();
                let tgt_m = Mat3::from(tgt_parent.matrix3).as_dmat3();
                if !src_m.is_finite() || !tgt_m.is_finite() || tgt_m.determinant() == 0.0 {
                    return Err(AnimationRetargetError::InvalidRootBasis);
                }
                let basis = ((tgt_m.inverse() * src_m) * ratio).as_mat3();
                if !basis.is_finite() {
                    return Err(AnimationRetargetError::InvalidRootBasis);
                }
                Ok((
                    target_joint,
                    ratio as f32,
                    RootTranslation {
                        source_rest: src_joints[source_joint].local_transform.translation.into(),
                        target_rest: tgt_joints[target_joint].local_transform.translation.into(),
                        basis,
                        ratio,
                    },
                ))
            })
            .transpose()?;

        // Assemble `afterpose::retarget::RetargetConfig` (HumanoidProfile for 55-slot humanoid
        // pairs + extra_pairs for Root / custom / duplicate-source pairs).
        let mut src_profile = HumanoidProfile::default();
        let mut tgt_profile = HumanoidProfile::default();
        let mut extra_pairs = Vec::new();
        let mut hips_translation = TranslationRetargetMode::None;
        let mut used_src_profile = BTreeSet::new();

        let mut rules = Vec::with_capacity(mapped.len());
        for (rule, source_joint, target_joint) in mapped {
            let twist = rule
                .twist
                .map(|twist| {
                    let axis = twist
                        .axis
                        .as_dvec3()
                        .try_normalize()
                        .map(|axis| axis.as_vec3());
                    axis.filter(|_| (0.0..=1.0).contains(&twist.weight))
                        .map(|axis| RetargetTwist { axis, ..twist })
                        .ok_or_else(|| AnimationRetargetError::InvalidTwist(rule.target.clone()))
                })
                .transpose()?;
            let src_bone = src_remap.old_to_new[source_joint];
            let tgt_bone = tgt_remap.old_to_new[target_joint];
            let is_root_trans = root_motion
                .as_ref()
                .is_some_and(|(t, _, _)| *t == target_joint);
            let trans_mode = if is_root_trans {
                let ratio = root_motion.as_ref().unwrap().1;
                TranslationRetargetMode::ScaledDelta { scale: Some(ratio) }
            } else {
                TranslationRetargetMode::None
            };

            if let Some(ap_bone) = rule.humanoid.and_then(HumanoidBone::to_afterpose)
                && used_src_profile.insert(src_bone)
                && (!is_root_trans || ap_bone == AfterHumanoidBone::Hips)
                && (ap_bone != AfterHumanoidBone::Hips
                    || !is_root_trans
                    || hips == Some((source_joint, target_joint)))
            {
                src_profile.set(ap_bone, src_bone);
                tgt_profile.set(ap_bone, tgt_bone);
                if ap_bone == AfterHumanoidBone::Hips {
                    hips_translation = trans_mode;
                }
            } else {
                extra_pairs.push(BonePairConfig {
                    src: src_bone,
                    tgt: tgt_bone,
                    translation: trans_mode,
                });
            }

            let src_bind_local = src_skeleton.rest_local(src_bone);
            let tgt_bind_local = tgt_skeleton.rest_local(tgt_bone);
            let src_bind_model = src_skeleton.rest_model(src_bone);
            let tgt_bind_model = tgt_skeleton.rest_model(tgt_bone);
            let src_parent_model = src_skeleton
                .parent(src_bone)
                .map_or(Affine3A::IDENTITY, |p| src_skeleton.rest_model(p));
            let tgt_parent_model = tgt_skeleton
                .parent(tgt_bone)
                .map_or(Affine3A::IDENTITY, |p| tgt_skeleton.rest_model(p));

            rules.push(BoundBone {
                source: source_joint,
                target: target_joint,
                src_bone,
                tgt_bone,
                src_bind_scale: src_bind_local.scale,
                tgt_bind_rot: tgt_bind_local.rotation,
                tgt_bind_scale: tgt_bind_local.scale,
                src_rest_model_rot: extract_rotation_or_identity(src_bind_model.matrix3),
                tgt_rest_model_rot: extract_rotation_or_identity(tgt_bind_model.matrix3),
                src_parent_rest_mat: Mat3::from(src_parent_model.matrix3),
                tgt_parent_rest_mat: Mat3::from(tgt_parent_model.matrix3),
                twist,
                root: root_motion
                    .filter(|(index, _, _)| *index == target_joint)
                    .map(|(_, _, root)| root),
            });
        }

        let config = RetargetConfig {
            src_profile,
            tgt_profile,
            extra_pairs,
            src_reference_pose: None,
            tgt_reference_pose: None,
            hips_translation,
            preserve_unmapped_target_bones: true,
            ik_limbs: Vec::new(),
        };

        // Validate the compiled `afterpose::retarget::RetargetMap` up front at bind time.
        let map = RetargetMap::build(&src_skeleton, &tgt_skeleton, &config)
            .map_err(|_| AnimationRetargetError::InvalidRootBasis)?;

        Ok(BoundAnimationRetargetMap {
            scratch: Arc::new(std::sync::Mutex::new(RetargetScratch::new(&map))),
            source_len: src_joints.len(),
            target_len: tgt_joints.len(),
            src_skeleton: Arc::new(src_skeleton),
            tgt_skeleton: Arc::new(tgt_skeleton),
            src_remap,
            tgt_remap,
            src_required,
            tgt_required,
            config,
            rules,
        })
    }
}

/// A map bound to the joint palette layouts of two specific skeleton assets, backed by
/// `afterpose::retarget`.
#[derive(Clone, Debug)]
pub struct BoundAnimationRetargetMap {
    scratch: Arc<std::sync::Mutex<RetargetScratch>>,
    source_len: usize,
    target_len: usize,
    src_skeleton: Arc<AfterSkeleton>,
    tgt_skeleton: Arc<AfterSkeleton>,
    src_remap: SkeletonRemap,
    tgt_remap: SkeletonRemap,
    src_required: Vec<bool>,
    tgt_required: Vec<bool>,
    config: RetargetConfig,
    rules: Vec<BoundBone>,
}

/// Reuses the compiled map and FK staging buffers across a batch. Each worker
/// can hold its own session while borrowing the same skeletons.
pub struct RetargetSession<'a> {
    bound: &'a BoundAnimationRetargetMap,
    map: RetargetMap<'a>,
    scratch: RetargetScratch,
}
impl RetargetSession<'_> {
    pub fn retarget_afterpose(
        &mut self,
        source: &AfterPose,
        target: &mut AfterPose,
    ) -> Result<(), AnimationRetargetError> {
        self.bound
            .retarget_afterpose_with_map(&self.map, source, target, &mut self.scratch)
    }
}
impl BoundAnimationRetargetMap {
    pub fn session(&self) -> Result<RetargetSession<'_>, AnimationRetargetError> {
        let map = RetargetMap::build(&self.src_skeleton, &self.tgt_skeleton, &self.config)
            .map_err(|_| AnimationRetargetError::InvalidRootBasis)?;
        Ok(RetargetSession {
            bound: self,
            scratch: RetargetScratch::new(&map),
            map,
        })
    }
    /// Returns the mapped bones in rule order after applying the target mask.
    #[must_use]
    pub fn bones(&self) -> &[BoundBone] {
        &self.rules
    }

    /// Returns the compiled source `afterpose::Skeleton` (DFS pre-order).
    #[must_use]
    pub fn source_skeleton(&self) -> &AfterSkeleton {
        &self.src_skeleton
    }

    /// Returns the compiled target `afterpose::Skeleton` (DFS pre-order).
    #[must_use]
    pub fn target_skeleton(&self) -> &AfterSkeleton {
        &self.tgt_skeleton
    }

    /// Returns the palette-to-DFS remap for the source skeleton.
    #[must_use]
    pub fn source_remap(&self) -> &SkeletonRemap {
        &self.src_remap
    }

    /// Returns the palette-to-DFS remap for the target skeleton.
    #[must_use]
    pub fn target_remap(&self) -> &SkeletonRemap {
        &self.tgt_remap
    }

    /// Returns the underlying `afterpose::retarget::RetargetConfig`.
    #[must_use]
    pub fn afterpose_config(&self) -> &RetargetConfig {
        &self.config
    }

    /// Source palette indices required to compute model-space orientations for all active rules.
    #[cfg(feature = "runtime")]
    #[must_use]
    pub(crate) fn source_required(&self) -> &[bool] {
        &self.src_required
    }

    /// Target palette indices required to compute model-space parent orientations for all active rules.
    #[cfg(feature = "runtime")]
    #[must_use]
    pub(crate) fn target_required(&self) -> &[bool] {
        &self.tgt_required
    }

    /// Retargets directly between two `afterpose::Pose` buffers using `afterpose::retarget::retarget_pose`,
    /// followed by any configured [`RetargetTwist`] compensation.
    pub fn retarget_afterpose(
        &self,
        source: &AfterPose,
        target: &mut AfterPose,
    ) -> Result<(), AnimationRetargetError> {
        let map = RetargetMap::build(&self.src_skeleton, &self.tgt_skeleton, &self.config)
            .map_err(|_| AnimationRetargetError::InvalidRootBasis)?;
        let mut scratch = self
            .scratch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.retarget_afterpose_with_map(&map, source, target, &mut scratch)
    }

    fn retarget_afterpose_with_map(
        &self,
        map: &RetargetMap<'_>,
        source: &AfterPose,
        target: &mut AfterPose,
        scratch: &mut RetargetScratch,
    ) -> Result<(), AnimationRetargetError> {
        afterpose_retarget(map, source, target, scratch).map_err(|err| match err {
            afterpose::retarget::RetargetError::BoneCountMismatch { expected, actual } => {
                AnimationRetargetError::PoseLength {
                    skeleton: if source.len() != self.src_skeleton.len() {
                        "source"
                    } else {
                        "target"
                    },
                    expected,
                    actual,
                }
            }
            afterpose::retarget::RetargetError::InvalidTransform(id) => {
                AnimationRetargetError::InvalidPose(id.index())
            }
            _ => AnimationRetargetError::InvalidRootBasis,
        })?;
        for rule in &self.rules {
            if let Some(twist) = rule.twist.filter(|t| t.weight < 1.0) {
                let rot = target.local(rule.tgt_bone).rotation;
                let adjusted = apply_bind_twist(rule.tgt_bind_rot, rot, twist);
                target.set_local_rotation(&self.tgt_skeleton, rule.tgt_bone, adjusted);
            }
        }
        target.refresh_all(&self.tgt_skeleton);
        Ok(())
    }

    /// Retargets local poses in palette order through `afterpose::retarget::retarget_pose`.
    /// A pose error leaves the entire output intact. The target's scale and non-root translations
    /// retain their input values.
    pub fn retarget_pose(
        &self,
        source: &[Transform],
        target: &mut [Transform],
    ) -> Result<(), AnimationRetargetError> {
        for (skeleton, expected, actual) in [
            ("source", self.source_len, source.len()),
            ("target", self.target_len, target.len()),
        ] {
            if expected != actual {
                return Err(AnimationRetargetError::PoseLength {
                    skeleton,
                    expected,
                    actual,
                });
            }
        }
        // Validate every mapped source transform before touching output.
        for rule in &self.rules {
            let s = source[rule.source];
            if !s.rotation.is_finite()
                || !s.scale.is_finite()
                || (rule.root.is_some() && !s.translation.is_finite())
            {
                return Err(AnimationRetargetError::InvalidPose(rule.source));
            }
        }

        let mut src_pose = AfterPose::from_rest(&self.src_skeleton);
        for (idx, &local) in source.iter().enumerate() {
            if self.src_required[idx] {
                if !local.rotation.is_finite()
                    || !local.translation.is_finite()
                    || !local.scale.is_finite()
                {
                    return Err(AnimationRetargetError::InvalidPose(idx));
                }
                let bone = self.src_remap.old_to_new[idx];
                src_pose.set_local(&self.src_skeleton, bone, nara_to_afterpose_transform(local));
            }
        }
        let mut tgt_pose = AfterPose::from_rest(&self.tgt_skeleton);
        for (idx, &local) in target.iter().enumerate() {
            if self.tgt_required[idx] && local.affine().is_finite() {
                let bone = self.tgt_remap.old_to_new[idx];
                // Keep bind scale/translation in tgt_pose for afterpose's local_rotation math,
                // while preserving any caller-supplied unmapped parent rotations.
                let mut bind = self.tgt_skeleton.rest_local(bone);
                bind.rotation = local.orientation();
                tgt_pose.set_local(&self.tgt_skeleton, bone, bind);
            }
        }

        self.retarget_afterpose(&src_pose, &mut tgt_pose)?;

        // Stage outputs before committing so non-finite results never partially overwrite `target`.
        let mut staged = Vec::with_capacity(self.rules.len());
        for rule in &self.rules {
            let out_local = afterpose_to_nara_transform(tgt_pose.local(rule.tgt_bone));
            if !out_local.rotation.is_finite()
                || (rule.root.is_some() && !out_local.translation.is_finite())
            {
                return Err(AnimationRetargetError::InvalidPose(rule.source));
            }
            let rot = adjust_scale_sign_rotation(
                out_local.rotation,
                rule.tgt_bind_scale,
                target[rule.target].scale,
            );
            staged.push((rule.target, rot, rule.root.map(|_| out_local.translation)));
        }
        for (idx, rot, trans) in staged {
            target[idx].rotation = rot;
            if let Some(t) = trans {
                target[idx].translation = t;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AnimationRetargetError {
    #[error("{skeleton} skeleton has no joint named '{name}'")]
    MissingJoint {
        skeleton: &'static str,
        name: String,
    },
    #[error("{skeleton} skeleton has multiple joints named '{name}'")]
    AmbiguousJoint {
        skeleton: &'static str,
        name: String,
    },
    #[error("retarget map has multiple rules for target '{0}'")]
    DuplicateTarget(String),
    #[error("retarget map has multiple rules for humanoid bone {0:?}")]
    DuplicateHumanoid(HumanoidBone),
    #[error("{skeleton} joint {joint} requires a finite nonsingular TRS bind pose")]
    InvalidBind {
        skeleton: &'static str,
        joint: usize,
    },
    #[error("twist compensation on '{0}' requires a nonzero finite axis and a weight in 0..=1")]
    InvalidTwist(String),
    #[error("root-motion target '{0}' has no retarget rule")]
    UnmappedRoot(String),
    #[error("{0} hip-height override must be positive and finite")]
    InvalidHipHeight(&'static str),
    #[error("root motion requires a finite conversion between the two parent bind frames")]
    InvalidRootBasis,
    #[error("{skeleton} pose has {actual} transforms but the binding requires {expected}")]
    PoseLength {
        skeleton: &'static str,
        expected: usize,
        actual: usize,
    },
    #[error("animated source joint {0} produces a nonfinite retarget pose")]
    InvalidPose(usize),
    #[error("clip binding references unknown joint index {0}")]
    ClipJointOutOfBounds(usize),
    #[error("clip binding maps more than one target to source joint {0}")]
    DuplicateClipJoint(usize),
    #[error("clip transform track {0} has a value incompatible with its field")]
    InvalidClipTrack(usize),
    #[error("PCLIP skeletal clip error: {0}")]
    PreposeClip(String),
}

/// A transform between a joint's immediate parent and its parent in the skeleton palette.
#[derive(Clone, Copy)]
pub struct RetargetFrame {
    pub(crate) affine: Affine3A,
}

impl RetargetFrame {
    /// The frame for a joint with no intervening transforms.
    pub const IDENTITY: Self = Self {
        affine: Affine3A::IDENTITY,
    };

    /// Prepends the next parent transform while climbing the hierarchy toward the palette joint.
    pub fn with_parent(self, local: Transform) -> Option<Self> {
        let affine = local.affine() * self.affine;
        (affine.is_finite() && local.rotation.is_finite()).then_some(Self { affine })
    }
}

/// Reads the skeleton's finite, nonsingular local bind transforms in palette order.
/// `name` identifies the skeleton in a bind error.
pub fn skeleton_bind_pose(
    skeleton: &SkeletonAsset,
    name: &'static str,
) -> Result<Vec<Transform>, AnimationRetargetError> {
    skeleton
        .joints()
        .iter()
        .enumerate()
        .map(|(index, joint)| bind_local(joint, name, index))
        .collect()
}

fn bind_local(
    joint: &SkeletonJoint,
    skeleton: &'static str,
    index: usize,
) -> Result<Transform, AnimationRetargetError> {
    Transform::try_from_affine(joint.local_transform)
        .filter(|local| !local.scale.to_array().contains(&0.0))
        .ok_or(AnimationRetargetError::InvalidBind {
            skeleton,
            joint: index,
        })
}

fn build_name_index(joints: &[SkeletonJoint]) -> BTreeMap<&str, Option<usize>> {
    let mut names = BTreeMap::new();
    for (index, joint) in joints.iter().enumerate() {
        names
            .entry(joint.name.as_str())
            .and_modify(|slot| *slot = None)
            .or_insert(Some(index));
    }
    names
}

fn lookup_joint(
    names: &BTreeMap<&str, Option<usize>>,
    skeleton: &'static str,
    name: &str,
) -> Result<usize, AnimationRetargetError> {
    match names.get(name) {
        Some(Some(index)) => Ok(*index),
        Some(None) => Err(AnimationRetargetError::AmbiguousJoint {
            skeleton,
            name: name.into(),
        }),
        None => Err(AnimationRetargetError::MissingJoint {
            skeleton,
            name: name.into(),
        }),
    }
}

fn mark_ancestors(joints: &[SkeletonJoint], start: usize, required: &mut [bool]) {
    let mut cursor = Some(start);
    while let Some(index) = cursor {
        if required[index] {
            break;
        }
        required[index] = true;
        cursor = joints[index].parent.map(|p| p as usize);
    }
}

fn build_afterpose_skeleton(
    joints: &[SkeletonJoint],
    required: &[bool],
    name: &'static str,
) -> Result<(AfterSkeleton, SkeletonRemap), AnimationRetargetError> {
    let mut builder = SkeletonBuilder::new(CoordSystem::RH_Y_UP);
    for (index, joint) in joints.iter().enumerate() {
        let local = if required[index] {
            nara_to_afterpose_transform(bind_local(joint, name, index)?)
        } else {
            AfterTransform::IDENTITY
        };
        let parent = joint.parent.map(|p| p as u16);
        builder.add_bone(parent, local);
    }
    builder
        .build()
        .map_err(|_| AnimationRetargetError::InvalidBind {
            skeleton: name,
            joint: 0,
        })
}

fn measure_hip_height(
    skeleton: &AfterSkeleton,
    bone: BoneId,
    override_value: Option<f32>,
    name: &'static str,
) -> Result<Option<f64>, AnimationRetargetError> {
    let height = match override_value {
        Some(h) => h,
        None => skeleton.rest_model(bone).translation.y,
    };
    if height.is_finite() && height > 0.0 {
        Ok(Some(f64::from(height)))
    } else if override_value.is_some() {
        Err(AnimationRetargetError::InvalidHipHeight(name))
    } else {
        Ok(None)
    }
}

fn apply_bind_twist(bind_rot: Quat, solved_rot: Quat, twist: RetargetTwist) -> Quat {
    let delta = (bind_rot.conjugate() * solved_rot).normalize();
    let (swing, twist_q) = swing_twist_decompose(delta, twist.axis);
    let weighted_twist = Quat::IDENTITY.slerp(twist_q, twist.weight);
    (bind_rot * swing * weighted_twist).normalize()
}

fn adjust_scale_sign_rotation(rot: Quat, bind_scale: Vec3, runtime_scale: Vec3) -> Quat {
    let bind_signs = (bind_scale.x < 0.0, bind_scale.y < 0.0, bind_scale.z < 0.0);
    let rt_signs = (
        runtime_scale.x < 0.0,
        runtime_scale.y < 0.0,
        runtime_scale.z < 0.0,
    );
    if bind_signs == rt_signs {
        return rot;
    }
    let sign_q = |s: Vec3| match (s.y < 0.0, s.z < 0.0) {
        (false, false) => Quat::IDENTITY,
        (true, true) => Quat::from_xyzw(1.0, 0.0, 0.0, 0.0),
        (false, true) => Quat::from_xyzw(0.0, 1.0, 0.0, 0.0),
        (true, false) => Quat::from_xyzw(0.0, 0.0, 1.0, 0.0),
    };
    (rot * sign_q(bind_scale) * sign_q(runtime_scale).conjugate()).normalize()
}

#[derive(Clone, Copy, Debug)]
struct RootTranslation {
    source_rest: Vec3,
    target_rest: Vec3,
    basis: Mat3,
    ratio: f64,
}

/// A retarget rule resolved to source and target joints in two skeleton palettes.
#[derive(Clone, Copy, Debug)]
pub struct BoundBone {
    source: usize,
    target: usize,
    src_bone: BoneId,
    tgt_bone: BoneId,
    src_bind_scale: Vec3,
    tgt_bind_rot: Quat,
    tgt_bind_scale: Vec3,
    src_rest_model_rot: Quat,
    tgt_rest_model_rot: Quat,
    src_parent_rest_mat: Mat3,
    tgt_parent_rest_mat: Mat3,
    twist: Option<RetargetTwist>,
    root: Option<RootTranslation>,
}

impl BoundBone {
    #[must_use]
    pub const fn source_joint(&self) -> usize {
        self.source
    }

    #[must_use]
    pub const fn target_joint(&self) -> usize {
        self.target
    }

    /// Returns the DFS `afterpose::BoneId` in the bound source skeleton.
    #[must_use]
    pub const fn source_bone_id(&self) -> BoneId {
        self.src_bone
    }

    /// Returns the DFS `afterpose::BoneId` in the bound target skeleton.
    #[must_use]
    pub const fn target_bone_id(&self) -> BoneId {
        self.tgt_bone
    }

    /// Retargets a joint whose ECS parents can include nodes outside the skeleton palette.
    /// Delegates orthonormal extraction and swing-twist decomposition to `afterpose::math`.
    /// Returns `None` if the pose cannot be converted to a finite local transform.
    pub fn retarget_local(
        &self,
        source: Transform,
        source_frame: RetargetFrame,
        target: Transform,
        target_frame: RetargetFrame,
    ) -> Option<Transform> {
        self.retarget_local_with_parents(
            source,
            self.src_parent_rest_mat,
            source_frame,
            target,
            self.tgt_parent_rest_mat,
            target_frame,
        )
    }

    /// Model-space unified variant accepting current animated parent linear matrices so live
    /// ECS retargeting matches batch `retarget_pose` / `retarget_afterpose` when unmapped
    /// source or target ancestors rotate.
    pub(crate) fn retarget_local_with_parents(
        &self,
        source: Transform,
        src_parent_mat: Mat3,
        source_frame: RetargetFrame,
        target: Transform,
        tgt_parent_mat: Mat3,
        target_frame: RetargetFrame,
    ) -> Option<Transform> {
        if !source.rotation.is_finite() || !source.scale.is_finite() {
            return None;
        }
        // Compute current source model orientation using parent matrix + static relay + animated local.
        let src_scale = if source.scale.abs().min_element() == 0.0 {
            self.src_bind_scale
        } else {
            source.scale
        };
        let src_local_mat = Mat3::from_quat(source.orientation()) * Mat3::from_diagonal(src_scale);
        let src_model_mat =
            src_parent_mat * Mat3::from(source_frame.affine.matrix3) * src_local_mat;
        if !src_model_mat.is_finite() {
            return None;
        }
        let src_curr_rot = extract_rotation_or_identity(src_model_mat.into());
        let model_delta = (src_curr_rot * self.src_rest_model_rot.conjugate()).normalize();
        let desired_model_rot = (model_delta * self.tgt_rest_model_rot).normalize();

        // Pull back desired model orientation through target parent matrix + target static relay,
        // matching afterpose::retarget::local_rotation's signed-scale basis pullback.
        let tgt_parent_mat = tgt_parent_mat * Mat3::from(target_frame.affine.matrix3);
        let tgt_parent_d = tgt_parent_mat.as_dmat3();
        if !tgt_parent_d.is_finite() || tgt_parent_d.determinant() == 0.0 {
            return None;
        }
        let inv_parent = tgt_parent_d.inverse().as_mat3();
        let mut basis = inv_parent * Mat3::from_quat(desired_model_rot);
        let rt_scale = if target.scale.abs().min_element() == 0.0 {
            self.tgt_bind_scale
        } else {
            target.scale
        };
        basis.x_axis *= rt_scale.x.signum();
        basis.y_axis *= rt_scale.y.signum();
        basis.z_axis *= rt_scale.z.signum();
        let mut rotation = extract_rotation_or_identity(basis.into());
        if let Some(twist) = self.twist.filter(|t| t.weight < 1.0) {
            rotation = apply_bind_twist(self.tgt_bind_rot, rotation, twist);
        }

        let mut local = target.with_rotation(rotation);
        if let Some(root) = self.root {
            if !source.translation.is_finite() {
                return None;
            }
            let src_pos = source_frame
                .affine
                .as_daffine3()
                .transform_point3(source.translation.as_dvec3());
            let world_trans = if src_parent_mat == self.src_parent_rest_mat
                && tgt_parent_mat == self.tgt_parent_rest_mat
            {
                let displacement = src_pos - root.source_rest.as_dvec3();
                root.target_rest.as_dvec3() + root.basis.as_dmat3() * displacement
            } else {
                let src_model_disp = src_parent_mat.as_dmat3() * src_pos
                    - self.src_parent_rest_mat.as_dmat3() * root.source_rest.as_dvec3();
                let tgt_model_pos = self.tgt_parent_rest_mat.as_dmat3()
                    * root.target_rest.as_dvec3()
                    + src_model_disp * root.ratio;
                let tgt_p_d = tgt_parent_mat.as_dmat3();
                if !tgt_p_d.is_finite() || tgt_p_d.determinant() == 0.0 {
                    return None;
                }
                tgt_p_d.inverse() * tgt_model_pos
            };
            let frame = target_frame.affine.as_daffine3();
            if frame.matrix3.determinant() == 0.0 || !world_trans.is_finite() {
                return None;
            }
            local.translation = frame.inverse().transform_point3(world_trans).as_vec3();
        }
        local.affine().is_finite().then_some(local)
    }
}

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

use crate::skeletal_clip::nara_to_afterpose_transform;

// Keep schema IDs, enumeration order and both VRM conversions in one table.
macro_rules! humanoid_bones {
    ($($id:tt $name:ident => $external:ident),+ $(,)?) => {
        /// A semantic VRM 1.0 joint. Each rig supplies its own names for these slots.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, SchemaValue)]
        pub enum HumanoidBone {
            #[schema(discriminant = 0)]
            Root,
            $(#[schema(discriminant = $id)] $name,)+
        }
        impl HumanoidBone {
            /// All 56 Nara humanoid slots in discriminant order.
            pub const ALL: [Self; 56] = [Self::Root, $(Self::$name,)+];
            /// Maps VRM thumb names to afterpose. Only the extra root has no counterpart.
            #[must_use]
            pub const fn to_afterpose(self) -> Option<AfterHumanoidBone> {
                match self {
                    Self::Root => None,
                    $(Self::$name => Some(AfterHumanoidBone::$external),)+
                }
            }
            /// Inverse mapping for all 55 afterpose bones.
            #[must_use]
            pub const fn from_afterpose(bone: AfterHumanoidBone) -> Self {
                match bone { $(AfterHumanoidBone::$external => Self::$name,)+ }
            }
        }
    };
}

humanoid_bones! {
    1 Hips => Hips,
    2 Spine => Spine,
    3 Chest => Chest,
    4 UpperChest => UpperChest,
    5 Neck => Neck,
    6 Head => Head,
    7 LeftShoulder => LeftShoulder,
    8 LeftUpperArm => LeftUpperArm,
    9 LeftLowerArm => LeftLowerArm,
    10 LeftHand => LeftHand,
    11 RightShoulder => RightShoulder,
    12 RightUpperArm => RightUpperArm,
    13 RightLowerArm => RightLowerArm,
    14 RightHand => RightHand,
    15 LeftUpperLeg => LeftUpperLeg,
    16 LeftLowerLeg => LeftLowerLeg,
    17 LeftFoot => LeftFoot,
    18 LeftToes => LeftToes,
    19 RightUpperLeg => RightUpperLeg,
    20 RightLowerLeg => RightLowerLeg,
    21 RightFoot => RightFoot,
    22 RightToes => RightToes,
    23 LeftEye => LeftEye,
    24 RightEye => RightEye,
    25 Jaw => Jaw,
    26 LeftThumbMetacarpal => LeftThumbProximal,
    27 LeftThumbProximal => LeftThumbIntermediate,
    28 LeftThumbDistal => LeftThumbDistal,
    29 LeftIndexProximal => LeftIndexProximal,
    30 LeftIndexIntermediate => LeftIndexIntermediate,
    31 LeftIndexDistal => LeftIndexDistal,
    32 LeftMiddleProximal => LeftMiddleProximal,
    33 LeftMiddleIntermediate => LeftMiddleIntermediate,
    34 LeftMiddleDistal => LeftMiddleDistal,
    35 LeftRingProximal => LeftRingProximal,
    36 LeftRingIntermediate => LeftRingIntermediate,
    37 LeftRingDistal => LeftRingDistal,
    38 LeftLittleProximal => LeftLittleProximal,
    39 LeftLittleIntermediate => LeftLittleIntermediate,
    40 LeftLittleDistal => LeftLittleDistal,
    41 RightThumbMetacarpal => RightThumbProximal,
    42 RightThumbProximal => RightThumbIntermediate,
    43 RightThumbDistal => RightThumbDistal,
    44 RightIndexProximal => RightIndexProximal,
    45 RightIndexIntermediate => RightIndexIntermediate,
    46 RightIndexDistal => RightIndexDistal,
    47 RightMiddleProximal => RightMiddleProximal,
    48 RightMiddleIntermediate => RightMiddleIntermediate,
    49 RightMiddleDistal => RightMiddleDistal,
    50 RightRingProximal => RightRingProximal,
    51 RightRingIntermediate => RightRingIntermediate,
    52 RightRingDistal => RightRingDistal,
    53 RightLittleProximal => RightLittleProximal,
    54 RightLittleIntermediate => RightLittleIntermediate,
    55 RightLittleDistal => RightLittleDistal,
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

        // Collect strictly required runtime joint paths (active mapped joints + their ancestors).
        let mut src_required = vec![false; src_joints.len()];
        let mut tgt_required = vec![false; tgt_joints.len()];
        for &(_, s, t) in &mapped {
            mark_ancestors(src_joints, s, &mut src_required);
            mark_ancestors(tgt_joints, t, &mut tgt_required);
        }

        // Bind-only hip-height measurement paths validate rest skeletons when no explicit height
        // override is provided, without leaking masked-out hips into runtime `src_required` /
        // `tgt_required`.
        let mut src_bind_required = src_required.clone();
        let mut tgt_bind_required = tgt_required.clone();
        if let Some((src_root, tgt_root)) = active_translation {
            let (src_hips, tgt_hips) = hips.unwrap_or((src_root, tgt_root));
            if source_override.is_none() {
                mark_ancestors(src_joints, src_hips, &mut src_bind_required);
            }
            if target_override.is_none() {
                mark_ancestors(tgt_joints, tgt_hips, &mut tgt_bind_required);
            }
        }

        // Build validated `afterpose::Skeleton`s (substituting IDENTITY for unreferenced inactive
        // joints so unmasked invalid/sheared joints never fail binding).
        let (src_skeleton, src_remap) =
            build_afterpose_skeleton(src_joints, &src_bind_required, "source")?;
        let (tgt_skeleton, tgt_remap) =
            build_afterpose_skeleton(tgt_joints, &tgt_bind_required, "target")?;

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
            let root = root_motion.as_ref().filter(|(t, _, _)| *t == target_joint);
            let is_root_trans = root.is_some();
            let trans_mode = if let Some(&(_, ratio, _)) = root {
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
                src_parent_rest_affine: src_parent_model,
                tgt_parent_rest_affine: tgt_parent_model,
                twist,
                root: root_motion
                    .filter(|(index, _, _)| *index == target_joint)
                    .map(|(_, _, root)| root),
            });
        }

        let mut tgt_mapped_rule = vec![None; tgt_skeleton.len()].into_boxed_slice();
        for (rule_idx, rule) in rules.iter().enumerate() {
            tgt_mapped_rule[rule.tgt_bone.index()] = Some(rule_idx);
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
        RetargetMap::build(&src_skeleton, &tgt_skeleton, &config)
            .map_err(|_| AnimationRetargetError::InvalidRootBasis)?;

        Ok(BoundAnimationRetargetMap {
            source_len: src_joints.len(),
            target_len: tgt_joints.len(),
            src_skeleton: Arc::new(src_skeleton),
            tgt_skeleton: Arc::new(tgt_skeleton),
            src_remap,
            tgt_remap,
            src_required,
            tgt_required,
            tgt_mapped_rule,
            config,
            rules,
        })
    }
}

/// A map bound to the joint palette layouts of two specific skeleton assets, backed by
/// `afterpose::retarget`.
#[derive(Clone, Debug)]
pub struct BoundAnimationRetargetMap {
    source_len: usize,
    target_len: usize,
    src_skeleton: Arc<AfterSkeleton>,
    tgt_skeleton: Arc<AfterSkeleton>,
    src_remap: SkeletonRemap,
    tgt_remap: SkeletonRemap,
    src_required: Vec<bool>,
    tgt_required: Vec<bool>,
    tgt_mapped_rule: Box<[Option<usize>]>,
    config: RetargetConfig,
    rules: Vec<BoundBone>,
}

#[derive(Clone, Debug, Default)]
struct RetargetPoseScratch {
    src_models: Vec<Affine3A>,
    tgt_models: Vec<Affine3A>,
    staged: Vec<(usize, Transform)>,
}

/// Reuses the compiled map and FK staging buffers across a batch. Each worker
/// can hold its own session while borrowing the same skeletons.
pub struct RetargetSession<'a> {
    bound: &'a BoundAnimationRetargetMap,
    map: RetargetMap<'a>,
    scratch: RetargetScratch,
    pose_scratch: RetargetPoseScratch,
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

    /// Retargets local poses in palette order reusing this session's FK staging buffers.
    pub fn retarget_pose(
        &mut self,
        source: &[Transform],
        target: &mut [Transform],
    ) -> Result<(), AnimationRetargetError> {
        self.bound
            .retarget_pose_with_scratch(source, target, &mut self.pose_scratch)
    }
}
#[inline]
pub(crate) fn transform_is_finite(t: Transform) -> bool {
    t.rotation.is_finite() && t.translation.is_finite() && t.scale.is_finite()
}

#[inline]
pub(crate) fn compute_local_affine(local: Transform, rest_scale: Vec3) -> Affine3A {
    let eff_scale = if local.scale.abs().min_element() == 0.0 {
        rest_scale
    } else {
        local.scale
    };
    Affine3A::from_scale_rotation_translation(eff_scale, local.orientation(), local.translation)
}

impl BoundAnimationRetargetMap {
    pub fn session(&self) -> Result<RetargetSession<'_>, AnimationRetargetError> {
        let map = RetargetMap::build(&self.src_skeleton, &self.tgt_skeleton, &self.config)
            .map_err(|_| AnimationRetargetError::InvalidRootBasis)?;
        Ok(RetargetSession {
            bound: self,
            scratch: RetargetScratch::new(&map),
            map,
            pose_scratch: RetargetPoseScratch::default(),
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

    /// Maps each target DFS bone index to its bound rule index, if mapped.
    #[cfg(feature = "runtime")]
    #[must_use]
    pub(crate) fn target_mapped_rules(&self) -> &[Option<usize>] {
        &self.tgt_mapped_rule
    }

    /// Retargets directly between two `afterpose::Pose` buffers using `afterpose::retarget::retarget_pose`,
    /// followed by any configured [`RetargetTwist`] compensation.
    pub fn retarget_afterpose(
        &self,
        source: &AfterPose,
        target: &mut AfterPose,
    ) -> Result<(), AnimationRetargetError> {
        self.session()?.retarget_afterpose(source, target)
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

    /// Retargets local poses in palette order using the same DFS model-space solver as live ECS
    /// retargeting. A pose error leaves the entire output intact. The target's scale and non-root
    /// translations retain their input values, and live runtime target parent scales propagate to
    /// mapped children identically across batch and live ECS paths.
    pub fn retarget_pose(
        &self,
        source: &[Transform],
        target: &mut [Transform],
    ) -> Result<(), AnimationRetargetError> {
        let mut scratch = RetargetPoseScratch::default();
        self.retarget_pose_with_scratch(source, target, &mut scratch)
    }

    fn retarget_pose_with_scratch(
        &self,
        source: &[Transform],
        target: &mut [Transform],
        scratch: &mut RetargetPoseScratch,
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
        let src_len = self.src_skeleton.len();
        let tgt_len = self.tgt_skeleton.len();
        scratch.src_models.clear();
        scratch.src_models.resize(src_len, Affine3A::IDENTITY);
        scratch.tgt_models.clear();
        scratch.tgt_models.resize(tgt_len, Affine3A::IDENTITY);
        scratch.staged.clear();

        // 1) Propagate required source joints in DFS parent-before-child order.
        for dfs in 0..src_len {
            let palette_idx = self.src_remap.new_to_old[dfs] as usize;
            if !self.src_required[palette_idx] {
                continue;
            }
            let local = source[palette_idx];
            if !transform_is_finite(local) {
                return Err(AnimationRetargetError::InvalidPose(palette_idx));
            }
            let bone = BoneId(dfs as u16);
            let parent_affine = self
                .src_skeleton
                .parent(bone)
                .map_or(Affine3A::IDENTITY, |p| scratch.src_models[p.index()]);
            let rest_scale = self.src_skeleton.rest_local(bone).scale;
            let model = parent_affine * compute_local_affine(local, rest_scale);
            if !model.is_finite() {
                return Err(AnimationRetargetError::InvalidPose(palette_idx));
            }
            scratch.src_models[dfs] = model;
        }

        // 2) Walk required target joints in DFS parent-before-child order, staging all writes
        //    so any error leaves `target` completely untouched.
        for dfs in 0..tgt_len {
            let palette_idx = self.tgt_remap.new_to_old[dfs] as usize;
            if !self.tgt_required[palette_idx] {
                continue;
            }
            let base = target[palette_idx];
            if !transform_is_finite(base) {
                return Err(AnimationRetargetError::InvalidPose(palette_idx));
            }
            let bone = BoneId(dfs as u16);
            let tgt_parent_affine = self
                .tgt_skeleton
                .parent(bone)
                .map_or(Affine3A::IDENTITY, |p| scratch.tgt_models[p.index()]);
            let final_local = if let Some(rule_idx) = self.tgt_mapped_rule[dfs] {
                let rule = &self.rules[rule_idx];
                let src_parent_affine = self
                    .src_skeleton
                    .parent(rule.src_bone)
                    .map_or(Affine3A::IDENTITY, |p| scratch.src_models[p.index()]);
                let solved = rule
                    .retarget_local_with_parents(
                        source[rule.source],
                        src_parent_affine,
                        RetargetFrame::IDENTITY,
                        base,
                        tgt_parent_affine,
                        RetargetFrame::IDENTITY,
                    )
                    .ok_or(AnimationRetargetError::InvalidPose(rule.source))?;
                scratch.staged.push((palette_idx, solved));
                solved
            } else {
                base
            };
            let rest_scale = self.tgt_skeleton.rest_local(bone).scale;
            let model = tgt_parent_affine * compute_local_affine(final_local, rest_scale);
            if !model.is_finite() {
                return Err(AnimationRetargetError::InvalidPose(palette_idx));
            }
            scratch.tgt_models[dfs] = model;
        }

        for &(idx, solved) in &scratch.staged {
            target[idx] = solved;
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

mod binding;
use binding::*;
pub use binding::{RetargetFrame, skeleton_bind_pose};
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
    src_parent_rest_affine: Affine3A,
    tgt_parent_rest_affine: Affine3A,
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
            self.src_parent_rest_affine,
            source_frame,
            target,
            self.tgt_parent_rest_affine,
            target_frame,
        )
    }

    /// Single-source-of-truth model-space solver accepting current animated parent affines so
    /// batch `retarget_pose` and live ECS retargeting match bit-for-bit across mirrored/scaled
    /// parents, negative joint scales, and twist attenuation.
    pub(crate) fn retarget_local_with_parents(
        &self,
        source: Transform,
        src_parent_affine: Affine3A,
        source_frame: RetargetFrame,
        target: Transform,
        tgt_parent_affine: Affine3A,
        target_frame: RetargetFrame,
    ) -> Option<Transform> {
        if !transform_is_finite(source) || !transform_is_finite(target) {
            return None;
        }
        // Compute current source model orientation using parent affine + static relay + animated local.
        let src_local = compute_local_affine(source, self.src_bind_scale);
        let src_model = src_parent_affine * source_frame.affine * src_local;
        if !src_model.is_finite() {
            return None;
        }
        let src_curr_rot = extract_rotation_or_identity(src_model.matrix3);
        let model_delta = (src_curr_rot * self.src_rest_model_rot.conjugate()).normalize();
        let desired_model_rot = (model_delta * self.tgt_rest_model_rot).normalize();

        // Pull back desired model orientation through target parent affine + static relay in
        // bind-scale sign space first so twist attenuation compares against `tgt_bind_rot` without
        // a 180-degree sign-flip offset, then apply runtime scale-sign adjustment.
        let tgt_parent_d = Mat3::from(tgt_parent_affine.matrix3).as_dmat3()
            * Mat3::from(target_frame.affine.matrix3).as_dmat3();
        if !tgt_parent_d.is_finite() || tgt_parent_d.determinant() == 0.0 {
            return None;
        }
        let inv_parent_d = tgt_parent_d.inverse();
        if !inv_parent_d.is_finite() || !inv_parent_d.as_mat3().is_finite() {
            return None;
        }
        let basis_d = inv_parent_d * Mat3::from_quat(desired_model_rot).as_dmat3();
        if !basis_d.is_finite() {
            return None;
        }
        let eps_sq = f64::from(afterpose::math::EPS_SQ);
        let [mut c0, mut c1, mut c2] = [basis_d.x_axis, basis_d.y_axis, basis_d.z_axis];
        for c in [&mut c0, &mut c1, &mut c2] {
            let len_sq = c.length_squared();
            if !len_sq.is_finite() || len_sq <= eps_sq {
                return None;
            }
            *c /= len_sq.sqrt();
        }
        // Reject coplanar / collapsed columns so `extract_rotation_or_identity` cannot silently
        // fall back to `Quat::IDENTITY`.
        let c1_orth = c1 - c0 * c1.dot(c0);
        if !c1_orth.is_finite() || c1_orth.length_squared() <= eps_sq {
            return None;
        }
        c0 *= f64::from(self.tgt_bind_scale.x.signum());
        c1 *= f64::from(self.tgt_bind_scale.y.signum());
        c2 *= f64::from(self.tgt_bind_scale.z.signum());
        let basis = Mat3::from_cols(c0.as_vec3(), c1.as_vec3(), c2.as_vec3());
        if !basis.is_finite() {
            return None;
        }
        let mut rotation = extract_rotation_or_identity(basis.into());
        if let Some(twist) = self.twist.filter(|t| t.weight < 1.0) {
            rotation = apply_bind_twist(self.tgt_bind_rot, rotation, twist);
        }
        let rt_scale = if target.scale.abs().min_element() == 0.0 {
            self.tgt_bind_scale
        } else {
            target.scale
        };
        rotation = adjust_scale_sign_rotation(rotation, self.tgt_bind_scale, rt_scale);

        let mut local = target.with_rotation(rotation);
        if let Some(root) = self.root {
            if !source.translation.is_finite() {
                return None;
            }
            let src_pos = source_frame
                .affine
                .as_daffine3()
                .transform_point3(source.translation.as_dvec3());
            let world_trans = if src_parent_affine == self.src_parent_rest_affine
                && tgt_parent_affine == self.tgt_parent_rest_affine
            {
                let displacement = src_pos - root.source_rest.as_dvec3();
                root.target_rest.as_dvec3() + root.basis.as_dmat3() * displacement
            } else {
                let src_parent_d = src_parent_affine.as_daffine3();
                let src_parent_rest_d = self.src_parent_rest_affine.as_daffine3();
                let tgt_parent_rest_d = self.tgt_parent_rest_affine.as_daffine3();
                let tgt_parent_d = tgt_parent_affine.as_daffine3();
                if !src_parent_d.is_finite()
                    || !tgt_parent_d.is_finite()
                    || tgt_parent_d.matrix3.determinant() == 0.0
                {
                    return None;
                }
                let src_model_disp = src_parent_d.transform_point3(src_pos)
                    - src_parent_rest_d.transform_point3(root.source_rest.as_dvec3());
                let tgt_model_pos = tgt_parent_rest_d.transform_point3(root.target_rest.as_dvec3())
                    + src_model_disp * root.ratio;
                tgt_parent_d.inverse().transform_point3(tgt_model_pos)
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

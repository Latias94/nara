//! Rest-pose retargeting between skeletons in palette order.

use std::collections::{BTreeMap, BTreeSet};

use nara_asset::model::{SkeletonAsset, SkeletonJoint};
use nara_core::{Affine3A, Mat3, Quat, Vec3};
use nara_ecs::Component;
use nara_reflect::{Schema, SchemaValue};
use nara_scene_data::spatial::Transform3d;

/// A semantic humanoid joint. Each rig supplies its own names for these slots.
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

    /// Resolves names and precomputes the bind frames for repeated sampling of these rigs.
    /// Mapped names must resolve uniquely. Required bind locals and their ancestors must be
    /// finite nonsingular TRS.
    pub fn bind(
        &self,
        source: &SkeletonAsset,
        target: &SkeletonAsset,
    ) -> Result<BoundAnimationRetargetMap, AnimationRetargetError> {
        let mut source = BindSkeleton::new(source, "source");
        let mut target = BindSkeleton::new(target, "target");
        let mask = self
            .mask
            .as_ref()
            .map(|names| names.iter().map(String::as_str).collect::<BTreeSet<_>>());
        let mut mapped = Vec::with_capacity(self.rules.len());
        let mut target_joints = BTreeSet::new();
        let mut humanoid_joints = BTreeMap::new();
        for rule in &self.rules {
            let source_joint = source.joint_index(&rule.source)?;
            let target_joint = target.joint_index(&rule.target)?;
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
        let root_motion = translation_pair
            .filter(|&(_, root)| mapped.iter().any(|&(_, _, target)| target == root))
            .map(|(source_joint, target_joint)| {
                let (source_hips, target_hips) = hips.unwrap_or((source_joint, target_joint));
                let source_height = source.hip_height(source_hips, source_override)?;
                let target_height = target.hip_height(target_hips, target_override)?;
                let ratio = source_height
                    .zip(target_height)
                    .map_or(1.0, |(source, target)| target / source);
                let source_parent =
                    Mat3::from(source.parent_frame(source_joint)?.affine.matrix3).as_dmat3();
                let target_parent =
                    Mat3::from(target.parent_frame(target_joint)?.affine.matrix3).as_dmat3();
                if !source_parent.is_finite()
                    || !target_parent.is_finite()
                    || target_parent.determinant() == 0.0
                {
                    return Err(AnimationRetargetError::InvalidRootBasis);
                }
                let basis = ((target_parent.inverse() * source_parent) * ratio).as_mat3();
                if !basis.is_finite() {
                    return Err(AnimationRetargetError::InvalidRootBasis);
                }
                Ok((
                    target_joint,
                    RootTranslation {
                        source_rest: source.joints[source_joint]
                            .local_transform
                            .translation
                            .into(),
                        target_rest: target.joints[target_joint]
                            .local_transform
                            .translation
                            .into(),
                        basis,
                    },
                ))
            })
            .transpose()?;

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
            let source_bind = source.joint_bind(source_joint)?;
            let target_bind = target.joint_bind(target_joint)?;
            // Express the source's bind axes in the target joint's bind frame.
            let basis = target_bind
                .frame
                .axes
                .inverse()
                .compose(source_bind.frame.axes);
            rules.push(BoundBone {
                source: source_joint,
                target: target_joint,
                source_bind: source_bind.local_axes,
                target_bind: target_bind.local_axes,
                basis,
                twist,
                root: root_motion
                    .filter(|(index, _)| *index == target_joint)
                    .map(|(_, root)| root),
            });
        }

        Ok(BoundAnimationRetargetMap {
            source_len: source.joints.len(),
            target_len: target.joints.len(),
            rules,
        })
    }
}

/// A map bound to the joint palette layouts of two specific skeleton assets.
#[derive(Clone, Debug)]
pub struct BoundAnimationRetargetMap {
    source_len: usize,
    target_len: usize,
    rules: Vec<BoundBone>,
}

impl BoundAnimationRetargetMap {
    /// Returns the mapped bones in rule order after applying the target mask.
    #[must_use]
    pub fn bones(&self) -> &[BoundBone] {
        &self.rules
    }

    /// Retargets local poses in palette order. A pose error leaves the entire output intact.
    /// The target's scale and non-root translations retain their input values.
    pub fn retarget_pose(
        &self,
        source: &[Transform3d],
        target: &mut [Transform3d],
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
        let outputs = self
            .rules
            .iter()
            .map(|rule| rule.sample(source[rule.source], RetargetFrame::IDENTITY))
            .collect::<Result<Vec<_>, _>>()?;
        for (rule, output) in self.rules.iter().zip(outputs) {
            let target = &mut target[rule.target];
            target.rotation = output.axes.rotation_for_scale(target.scale);
            if let Some(translation) = output.translation {
                target.translation = translation;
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
}

struct BindSkeleton<'a> {
    name: &'static str,
    joints: &'a [SkeletonJoint],
    names: BTreeMap<&'a str, Option<usize>>,
    binds: Vec<Option<JointBind>>,
    path: Vec<usize>,
}

#[derive(Clone, Copy)]
struct JointBind {
    local_axes: JointAxes,
    frame: RetargetFrame,
}

/// A transform between a joint's immediate parent and its parent in the skeleton palette.
#[derive(Clone, Copy)]
pub struct RetargetFrame {
    affine: Affine3A,
    axes: JointAxes,
}

impl RetargetFrame {
    /// The frame for a joint with no intervening transforms.
    pub const IDENTITY: Self = Self {
        affine: Affine3A::IDENTITY,
        axes: JointAxes::IDENTITY,
    };

    /// Prepends the next parent transform while climbing the hierarchy toward the palette joint.
    pub fn with_parent(self, local: Transform3d) -> Option<Self> {
        let frame = Self {
            affine: local.affine(),
            axes: JointAxes::from_local(local),
        }
        .compose(self);
        (frame.affine.is_finite() && local.rotation.is_finite()).then_some(frame)
    }

    fn compose(self, child: Self) -> Self {
        Self {
            affine: self.affine * child.affine,
            axes: self.axes.compose(child.axes),
        }
    }
}

/// Orthonormal axes represented as a proper rotation followed by an optional X reflection.
/// Scale magnitudes affect positions, while these axes carry the handedness of the pose.
#[derive(Clone, Copy, Debug)]
struct JointAxes {
    rotation: Quat,
    reflected: bool,
}

impl JointAxes {
    const IDENTITY: Self = Self {
        rotation: Quat::IDENTITY,
        reflected: false,
    };

    fn from_local(local: Transform3d) -> Self {
        let scale = local.scale;
        Self {
            rotation: local.orientation() * scale_sign_rotation(scale),
            reflected: (scale.x < 0.0) ^ (scale.y < 0.0) ^ (scale.z < 0.0),
        }
    }

    fn rotation_for_scale(self, scale: Vec3) -> Quat {
        (self.rotation * scale_sign_rotation(scale).conjugate()).normalize()
    }

    fn compose(self, child: Self) -> Self {
        Self {
            rotation: (self.rotation * self.reflect_rotation(child.rotation)).normalize(),
            reflected: self.reflected ^ child.reflected,
        }
    }

    fn inverse(self) -> Self {
        Self {
            rotation: self.reflect_rotation(self.rotation.conjugate()),
            reflected: self.reflected,
        }
    }

    fn reflect_rotation(self, rotation: Quat) -> Quat {
        if self.reflected {
            Quat::from_xyzw(rotation.x, -rotation.y, -rotation.z, rotation.w)
        } else {
            rotation
        }
    }

    fn convert_delta(self, rotation: Quat) -> Quat {
        self.rotation * self.reflect_rotation(rotation) * self.rotation.conjugate()
    }
}

fn scale_sign_rotation(scale: Vec3) -> Quat {
    // Match affine decomposition by moving any odd sign to X and folding paired signs into rotation.
    match (scale.y < 0.0, scale.z < 0.0) {
        (false, false) => Quat::IDENTITY,
        (true, true) => Quat::from_xyzw(1.0, 0.0, 0.0, 0.0),
        (false, true) => Quat::from_xyzw(0.0, 1.0, 0.0, 0.0),
        (true, false) => Quat::from_xyzw(0.0, 0.0, 1.0, 0.0),
    }
}

impl<'a> BindSkeleton<'a> {
    fn new(skeleton: &'a SkeletonAsset, name: &'static str) -> Self {
        let joints = skeleton.joints();
        let mut names = BTreeMap::new();
        for (index, joint) in joints.iter().enumerate() {
            names
                .entry(joint.name.as_str())
                .and_modify(|slot| *slot = None)
                .or_insert(Some(index));
        }
        Self {
            name,
            joints,
            names,
            binds: vec![None; joints.len()],
            path: Vec::new(),
        }
    }

    fn joint_index(&self, name: &str) -> Result<usize, AnimationRetargetError> {
        match self.names.get(name) {
            Some(Some(index)) => Ok(*index),
            Some(None) => Err(AnimationRetargetError::AmbiguousJoint {
                skeleton: self.name,
                name: name.into(),
            }),
            None => Err(AnimationRetargetError::MissingJoint {
                skeleton: self.name,
                name: name.into(),
            }),
        }
    }

    fn joint_bind(&mut self, joint: usize) -> Result<JointBind, AnimationRetargetError> {
        let mut cursor = Some(joint);
        let mut bind = loop {
            let Some(index) = cursor else {
                break JointBind {
                    local_axes: JointAxes::IDENTITY,
                    frame: RetargetFrame::IDENTITY,
                };
            };
            if let Some(bind) = self.binds[index] {
                break bind;
            }
            self.path.push(index);
            cursor = self.joints[index].parent.map(|parent| parent as usize);
        };
        // SkeletonAsset validates acyclicity while preserving arbitrary palette order.
        while let Some(index) = self.path.pop() {
            let joint = &self.joints[index];
            let local_axes = JointAxes::from_local(bind_local(joint, self.name, index)?);
            bind = JointBind {
                local_axes,
                frame: bind.frame.compose(RetargetFrame {
                    affine: joint.local_transform,
                    axes: local_axes,
                }),
            };
            self.binds[index] = Some(bind);
        }
        Ok(bind)
    }

    fn parent_frame(&mut self, joint: usize) -> Result<RetargetFrame, AnimationRetargetError> {
        self.joints[joint]
            .parent
            .map_or(Ok(RetargetFrame::IDENTITY), |parent| {
                Ok(self.joint_bind(parent as usize)?.frame)
            })
    }

    fn hip_height(
        &mut self,
        joint: usize,
        override_value: Option<f32>,
    ) -> Result<Option<f64>, AnimationRetargetError> {
        let height = match override_value {
            Some(height) => height,
            None => self.joint_bind(joint)?.frame.affine.translation.y,
        };
        if height.is_finite() && height > 0.0 {
            Ok(Some(f64::from(height)))
        } else if override_value.is_some() {
            Err(AnimationRetargetError::InvalidHipHeight(self.name))
        } else {
            Ok(None)
        }
    }
}

/// Reads the skeleton's finite, nonsingular local bind transforms in palette order.
/// `name` identifies the skeleton in a bind error.
pub fn skeleton_bind_pose(
    skeleton: &SkeletonAsset,
    name: &'static str,
) -> Result<Vec<Transform3d>, AnimationRetargetError> {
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
) -> Result<Transform3d, AnimationRetargetError> {
    Transform3d::try_from_affine(joint.local_transform)
        .filter(|local| !local.scale.to_array().contains(&0.0))
        .ok_or(AnimationRetargetError::InvalidBind {
            skeleton,
            joint: index,
        })
}

#[derive(Clone, Copy, Debug)]
struct RootTranslation {
    source_rest: Vec3,
    target_rest: Vec3,
    basis: Mat3,
}

/// A retarget rule resolved to source and target joints in two skeleton palettes.
#[derive(Clone, Copy, Debug)]
pub struct BoundBone {
    source: usize,
    target: usize,
    source_bind: JointAxes,
    target_bind: JointAxes,
    basis: JointAxes,
    twist: Option<RetargetTwist>,
    root: Option<RootTranslation>,
}

struct BoneSample {
    axes: JointAxes,
    translation: Option<Vec3>,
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

    /// Retargets a joint whose ECS parents can include nodes outside the skeleton palette.
    /// Returns `None` if the pose cannot be converted to a finite local transform.
    pub fn retarget_local(
        &self,
        source: Transform3d,
        source_frame: RetargetFrame,
        target: Transform3d,
        target_frame: RetargetFrame,
    ) -> Option<Transform3d> {
        let sample = self.sample(source, source_frame).ok()?;
        let rotation = target_frame
            .axes
            .inverse()
            .compose(sample.axes)
            .rotation_for_scale(target.scale);
        let mut local = target.with_rotation(rotation);
        if let Some(translation) = sample.translation {
            let frame = target_frame.affine.as_daffine3();
            if frame.matrix3.determinant() == 0.0 {
                return None;
            }
            local.translation = frame
                .inverse()
                .transform_point3(translation.as_dvec3())
                .as_vec3();
        }
        local.affine().is_finite().then_some(local)
    }

    fn sample(
        self,
        source: Transform3d,
        relay: RetargetFrame,
    ) -> Result<BoneSample, AnimationRetargetError> {
        if !source.rotation.is_finite() || !source.scale.is_finite() {
            return Err(AnimationRetargetError::InvalidPose(self.source));
        }
        let animated = relay.axes.compose(JointAxes::from_local(source));
        let source_delta = self.source_bind.inverse().compose(animated).rotation;
        let mut target_delta = self.basis.convert_delta(source_delta).normalize();
        if let Some(twist) = self.twist.filter(|twist| twist.weight < 1.0) {
            target_delta = compensate_twist(target_delta, twist);
        }
        let translation = self.root.map(|root| {
            let source = relay
                .affine
                .as_daffine3()
                .transform_point3(source.translation.as_dvec3());
            let displacement = source - root.source_rest.as_dvec3();
            (root.target_rest.as_dvec3() + root.basis.as_dmat3() * displacement).as_vec3()
        });
        if translation.is_some_and(|translation| !translation.is_finite()) {
            return Err(AnimationRetargetError::InvalidPose(self.source));
        }
        Ok(BoneSample {
            axes: self.target_bind.compose(JointAxes {
                rotation: target_delta,
                reflected: false,
            }),
            translation,
        })
    }
}

fn compensate_twist(rotation: Quat, settings: RetargetTwist) -> Quat {
    let projection = settings.axis * rotation.xyz().dot(settings.axis);
    let twist = Quat::from_xyzw(projection.x, projection.y, projection.z, rotation.w);
    if twist.length_squared() <= 1e-12 {
        return rotation;
    }
    let mut twist = twist.normalize();
    // Select the same shortest twist from either quaternion representation at a half-turn.
    if twist.w < 0.0 || (twist.w == 0.0 && twist.xyz().dot(settings.axis) < 0.0) {
        twist = -twist;
    }
    let swing = rotation * twist.conjugate();
    (swing * Quat::IDENTITY.slerp(twist, settings.weight)).normalize()
}

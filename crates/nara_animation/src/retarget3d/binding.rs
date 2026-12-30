use super::*;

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

pub(super) fn bind_local(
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

pub(super) fn build_name_index(joints: &[SkeletonJoint]) -> BTreeMap<&str, Option<usize>> {
    let mut names = BTreeMap::new();
    for (index, joint) in joints.iter().enumerate() {
        names
            .entry(joint.name.as_str())
            .and_modify(|slot| *slot = None)
            .or_insert(Some(index));
    }
    names
}

pub(super) fn lookup_joint(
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

pub(super) fn mark_ancestors(joints: &[SkeletonJoint], start: usize, required: &mut [bool]) {
    let mut cursor = Some(start);
    while let Some(index) = cursor {
        if required[index] {
            break;
        }
        required[index] = true;
        cursor = joints[index].parent.map(|p| p as usize);
    }
}

pub(super) fn build_afterpose_skeleton(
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

pub(super) fn measure_hip_height(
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

pub(super) fn apply_bind_twist(bind_rot: Quat, solved_rot: Quat, twist: RetargetTwist) -> Quat {
    let delta = (bind_rot.conjugate() * solved_rot).normalize();
    let (swing, twist_q) = swing_twist_decompose(delta, twist.axis);
    let weighted_twist = Quat::IDENTITY.slerp(twist_q, twist.weight);
    (bind_rot * swing * weighted_twist).normalize()
}

pub(super) fn adjust_scale_sign_rotation(rot: Quat, bind_scale: Vec3, runtime_scale: Vec3) -> Quat {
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

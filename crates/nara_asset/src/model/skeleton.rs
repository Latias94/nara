use nara_core::{Affine3A, Mat3};

use super::{HierarchyError, validate_hierarchy};

/// Every joint can be addressed by a `u16` vertex influence.
pub const MAX_SKELETON_JOINTS: usize = u16::MAX as usize + 1;

#[derive(Debug, Clone, PartialEq)]
pub struct SkeletonJoint {
    /// A display name. Empty and repeated names are allowed.
    pub name: String,
    /// Index in [`SkeletonAsset::joints`]. `None` denotes a root joint.
    pub parent: Option<u32>,
    /// The rest pose relative to the parent, or to skeleton space on a root joint.
    pub local_transform: Affine3A,
    /// Transforms a mesh-space bind-pose vertex to this joint's local bind space.
    pub inverse_bind: Affine3A,
}

/// A joint hierarchy stored in the palette order used by mesh vertex influences.
#[derive(Debug, Clone, PartialEq)]
pub struct SkeletonAsset {
    joints: Vec<SkeletonJoint>,
}

impl SkeletonAsset {
    /// Validates the hierarchy while preserving joint indices and palette order.
    pub fn new(joints: Vec<SkeletonJoint>) -> Result<Self, SkeletonAssetError> {
        if !(1..=MAX_SKELETON_JOINTS).contains(&joints.len()) {
            return Err(SkeletonAssetError::InvalidJointCount(joints.len()));
        }
        for (index, joint) in joints.iter().enumerate() {
            if !joint.local_transform.is_finite() {
                return Err(SkeletonAssetError::NonFiniteTransform { index });
            }
            if !joint.inverse_bind.is_finite()
                || Mat3::from(joint.inverse_bind.matrix3)
                    .as_dmat3()
                    .determinant()
                    == 0.0
            {
                return Err(SkeletonAssetError::InvalidInverseBind { index });
            }
        }
        validate_hierarchy(&joints, |joint| joint.parent)?;
        Ok(Self { joints })
    }

    #[must_use]
    pub fn joints(&self) -> &[SkeletonJoint] {
        &self.joints
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SkeletonAssetError {
    #[error("skeleton joint count {0} must be between 1 and {MAX_SKELETON_JOINTS}")]
    InvalidJointCount(usize),
    #[error("skeleton joint {index} has a nonfinite rest transform")]
    NonFiniteTransform { index: usize },
    #[error("skeleton joint {index} has a nonfinite or singular inverse bind transform")]
    InvalidInverseBind { index: usize },
    #[error("invalid skeleton hierarchy: {0}")]
    Hierarchy(#[from] HierarchyError),
}

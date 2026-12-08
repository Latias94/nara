use std::sync::Arc;

use nara_asset::model::SkeletonAsset;
use nara_core::Mat4;
use nara_ecs::{Component, Entity, World};
use nara_scene::spatial::GlobalTransform3d;

/// Connects a mesh to the joint entities corresponding to its skeleton's palette order.
/// The renderer captures the joint globals with the mesh's completed transform. A missing
/// joint leaves the entire mesh in its bind pose until the binding can be replaced.
#[derive(Debug, Clone, Component)]
pub struct MeshSkin3d {
    skeleton: Arc<SkeletonAsset>,
    joints: Arc<[Entity]>,
}

impl MeshSkin3d {
    pub fn new(
        skeleton: Arc<SkeletonAsset>,
        joints: impl Into<Arc<[Entity]>>,
    ) -> Result<Self, MeshSkinError> {
        let joints = joints.into();
        let expected = skeleton.joints().len();
        if joints.len() != expected {
            return Err(MeshSkinError::JointCount {
                expected,
                actual: joints.len(),
            });
        }
        Ok(Self::from_validated(skeleton, joints))
    }

    pub(crate) fn from_validated(skeleton: Arc<SkeletonAsset>, joints: Arc<[Entity]>) -> Self {
        Self { skeleton, joints }
    }

    #[must_use]
    pub fn joints(&self) -> &[Entity] {
        &self.joints
    }

    /// The authored skeleton whose palette order is shared by [`Self::joints`].
    #[must_use]
    pub fn skeleton(&self) -> &SkeletonAsset {
        &self.skeleton
    }

    pub fn joints_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = Entity> + 'a {
        self.skeleton
            .joints()
            .iter()
            .zip(self.joints.iter().copied())
            .filter_map(move |(joint, entity)| (joint.name == name).then_some(entity))
    }

    /// Writes the completed joint palette in mesh space, or clears it if a joint is missing.
    pub(crate) fn write_palette(
        &self,
        world: &World,
        mesh_from_world: Mat4,
        matrices: &mut Vec<Mat4>,
    ) {
        matrices.clear();
        matrices.reserve(self.joints.len());
        for (&entity, joint) in self.joints.iter().zip(self.skeleton.joints()) {
            let Some(pose) = world.get::<GlobalTransform3d>(entity) else {
                matrices.clear();
                return;
            };
            let skin = mesh_from_world * pose.matrix() * Mat4::from(joint.inverse_bind);
            if !skin.is_finite() {
                matrices.clear();
                return;
            }
            matrices.push(skin);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MeshSkinError {
    #[error("the skeleton requires {expected} joint entities, received {actual}")]
    JointCount { expected: usize, actual: usize },
}

#[cfg(test)]
#[path = "../tests/unit/skin/inline_tests.rs"]
mod tests;

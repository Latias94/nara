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
mod tests {
    use nara_app::App;
    use nara_asset::model::SkeletonJoint;
    use nara_core::{Affine3A, Vec3};
    use nara_scene::spatial::{ChildOf, Spatial3dPlugin, SpatialPlugin, Transform3d};

    use super::*;

    #[test]
    fn skin_palettes_use_completed_mesh_space_and_withdraw_when_a_joint_despawns() {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, Spatial3dPlugin)).unwrap();
        let world = app.world_mut().unwrap();
        let mesh = world
            .spawn(Transform3d::from_translation(Vec3::new(42.0, 0.0, 0.0)))
            .id();
        let root = world.spawn((Transform3d::default(), ChildOf(mesh))).id();
        let child = world
            .spawn((Transform3d::from_translation(3.0 * Vec3::Y), ChildOf(root)))
            .id();
        let skeleton = SkeletonAsset::new(vec![
            SkeletonJoint {
                name: "Tip".into(),
                parent: Some(1),
                local_transform: Affine3A::from_translation(Vec3::Y),
                inverse_bind: Affine3A::from_translation(-Vec3::Y),
            },
            SkeletonJoint {
                name: "Root".into(),
                parent: None,
                local_transform: Affine3A::IDENTITY,
                inverse_bind: Affine3A::IDENTITY,
            },
        ])
        .unwrap();
        let binding = MeshSkin3d::new(Arc::new(skeleton), vec![child, root]).unwrap();
        app.update().unwrap();
        let mut palette = Vec::new();
        let mesh_from_world = app
            .world()
            .get::<GlobalTransform3d>(mesh)
            .unwrap()
            .matrix()
            .inverse();
        binding.write_palette(app.world(), mesh_from_world, &mut palette);
        assert_eq!(
            palette,
            [Mat4::from_translation(2.0 * Vec3::Y), Mat4::IDENTITY]
        );

        app.world_mut().unwrap().entity_mut(root).despawn();
        binding.write_palette(app.world(), mesh_from_world, &mut palette);
        assert!(palette.is_empty());
    }
}

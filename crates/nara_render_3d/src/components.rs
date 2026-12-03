//! ECS instances of validated assets, lights, and mesh-local skinning poses.

use std::sync::Arc;

use nara_asset::{
    AssetProductRef, AssetServer, Assets, Handle,
    image::ImageAsset,
    model::{MAX_SKELETON_JOINTS, Material3dAsset, MeshAsset},
};
use nara_core::{Color, Mat4, Vec4};
use nara_ecs::{Component, World};
use nara_render_core::RenderImage2d;
pub use nara_scene::components::{AmbientLight, DirectionalLight, PointLight, SpotLight};
use nara_scene::spatial::Transform3d;

/// An instance of a shared mesh asset.
#[derive(Debug, Clone, Component)]
#[require(Transform3d)]
pub struct Mesh3d(pub Arc<MeshAsset>);

/// Includes a mesh in the 3D selection mask. Tagging a model root or a
/// [`crate::ModelNode3d`] also includes its descendant meshes. More specific markers take precedence.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Component)]
pub struct Outline3d {
    /// Includes surfaces hidden behind other geometry in the view.
    pub occluded: bool,
}

impl Outline3d {
    /// Shared `R8Unorm` mask label for `SelectionOutline::from_view_mask`.
    pub const MASK_LABEL: &'static str = "3d.outline_mask";
    pub const VISIBLE: Self = Self { occluded: false };
    pub const OCCLUDED: Self = Self { occluded: true };
}

/// A shared metallic-roughness material for a mesh instance.
#[derive(Debug, Default, Clone, Component)]
pub struct StandardMaterial(pub Arc<Material3dAsset>);

impl StandardMaterial {
    /// Bundles this material with a live base-color image override for a mesh entity.
    pub fn with_base_color_render_image(
        self,
        image: Handle<RenderImage2d>,
    ) -> (Self, BaseColorRenderImage) {
        (self, BaseColorRenderImage(image))
    }
}

/// Runtime base-color texture override on a mesh's [`StandardMaterial`].
///
/// Register the producer as an image target in the same render frame. Visible draws declare
/// the image read automatically, and the target scheduler rejects feedback cycles. The image
/// uses the base-color slot's sampler and UV mapping, or their defaults for an untextured asset.
/// The handle belongs to the mesh instance. Scene and cooked material formats store asset textures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Component)]
#[require(StandardMaterial)]
pub struct BaseColorRenderImage(pub Handle<RenderImage2d>);

/// Looks up a resident image by its complete product reference.
///
/// Available image values can be cloned cheaply for render snapshots. The lookup does not start
/// a load or change the asset server's type claims.
#[must_use]
pub fn resolve_image_product(world: &World, reference: AssetProductRef) -> Option<&ImageAsset> {
    let handle = world
        .get_resource::<AssetServer>()?
        .get_product_handle::<ImageAsset>(reference)?;
    world.get_resource::<Assets<ImageAsset>>()?.get(handle)
}

/// Background for the camera on the same entity.
/// Uses the resident image first, then the procedural gradient, then the solid color.
#[derive(Debug, Clone, Copy, PartialEq, Component)]
pub struct Skybox {
    /// Solid background when no resident image or procedural gradient is available.
    pub color: Color,
    /// An optional equirectangular image product.
    pub image: Option<AssetProductRef>,
    /// Gradient background used when the image is absent or unavailable.
    pub procedural: Option<ProceduralSky>,
}

impl Default for Skybox {
    fn default() -> Self {
        Self {
            color: Color::BLACK,
            image: None,
            procedural: None,
        }
    }
}

/// Linear sky and ground colors for [`Skybox`], with world `+Y` up.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProceduralSky {
    /// Linear color straight above the camera.
    pub zenith: Color,
    /// Linear color along the horizon.
    pub horizon: Color,
    /// Linear color straight below the camera.
    pub ground: Color,
}

/// Final skinning matrices in mesh-local space, indexed by vertex joint influences.
///
/// Each finite affine entry maps a mesh-space bind-pose vertex to its deformed mesh-space
/// position for one joint. Apply the entity's world transform after skinning.
#[derive(Debug, Clone, PartialEq, Component)]
pub struct SkinnedMesh {
    joint_matrices: Vec<Mat4>,
}

impl SkinnedMesh {
    pub fn new(joint_matrices: Vec<Mat4>) -> Result<Self, SkinnedMeshError> {
        validate_joint_matrices(&joint_matrices)?;
        Ok(Self { joint_matrices })
    }

    #[must_use]
    pub fn joint_matrices(&self) -> &[Mat4] {
        &self.joint_matrices
    }

    /// Replaces the entire pose after validating every matrix.
    pub fn set_joint_matrices(
        &mut self,
        joint_matrices: Vec<Mat4>,
    ) -> Result<(), SkinnedMeshError> {
        validate_joint_matrices(&joint_matrices)?;
        self.joint_matrices = joint_matrices;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SkinnedMeshError {
    #[error("joint matrix count {0} must be between 1 and {MAX_SKELETON_JOINTS}")]
    InvalidJointCount(usize),
    #[error("joint matrix {index} must be finite")]
    NonFiniteMatrix { index: usize },
    #[error("joint matrix {index} must be affine")]
    NonAffineMatrix { index: usize },
}

fn validate_joint_matrices(matrices: &[Mat4]) -> Result<(), SkinnedMeshError> {
    if !(1..=MAX_SKELETON_JOINTS).contains(&matrices.len()) {
        return Err(SkinnedMeshError::InvalidJointCount(matrices.len()));
    }
    for (index, matrix) in matrices.iter().enumerate() {
        if !matrix.is_finite() {
            return Err(SkinnedMeshError::NonFiniteMatrix { index });
        }
        if matrix.row(3) != Vec4::W {
            return Err(SkinnedMeshError::NonAffineMatrix { index });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;

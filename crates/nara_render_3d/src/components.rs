//! ECS instances of validated assets, lights, and mesh-local skinning poses.

use std::{f32::consts::FRAC_PI_4, sync::Arc};

use nara_asset::{
    AssetProductRef, AssetServer, Assets,
    image::ImageAsset,
    model::{MAX_SKELETON_JOINTS, Material3dAsset, MeshAsset},
};
use nara_core::{Color, Mat4, Vec4};
use nara_ecs::{Component, World};
use nara_scene::spatial::{InheritedVisibility, Transform3d};

/// An instance of a shared mesh asset.
#[derive(Debug, Clone, Component)]
#[require(Transform3d)]
pub struct Mesh3d(pub Arc<MeshAsset>);

/// A shared metallic-roughness material for a mesh instance.
#[derive(Debug, Default, Clone, Component)]
pub struct StandardMaterial(pub Arc<Material3dAsset>);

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

/// A light whose rays travel along the entity's world-transformed local `-Z` axis.
#[derive(Debug, Clone, Copy, PartialEq, Component)]
#[require(Transform3d)]
pub struct DirectionalLight {
    pub color: Color,
    /// Nonnegative linear intensity.
    pub intensity: f32,
    /// Enables cascaded shadow maps. Each view uses the first eligible light with shadows enabled.
    /// Defaults to `false`.
    pub shadows_enabled: bool,
}

impl Default for DirectionalLight {
    fn default() -> Self {
        Self {
            color: Color::WHITE,
            intensity: 1.0,
            shadows_enabled: false,
        }
    }
}

/// An omnidirectional light at the entity's world position.
#[derive(Debug, Clone, Copy, PartialEq, Component)]
#[require(Transform3d)]
pub struct PointLight {
    pub color: Color,
    /// Nonnegative linear intensity.
    pub intensity: f32,
    /// Positive cutoff distance in world units.
    pub range: f32,
    /// Enables six shadow faces in the shared local-light atlas. Defaults to `false`.
    pub shadows_enabled: bool,
}

impl Default for PointLight {
    fn default() -> Self {
        Self {
            color: Color::WHITE,
            intensity: 1.0,
            range: 10.0,
            shadows_enabled: false,
        }
    }
}

/// A cone of light emitted along the entity's world-transformed local `-Z` axis.
#[derive(Debug, Clone, Copy, PartialEq, Component)]
#[require(Transform3d)]
pub struct SpotLight {
    pub color: Color,
    /// Nonnegative linear intensity.
    pub intensity: f32,
    /// Positive cutoff distance in world units.
    pub range: f32,
    /// Cone half-angle in radians at which the falloff starts.
    pub inner_angle: f32,
    /// Cone half-angle in radians at which the falloff reaches zero.
    pub outer_angle: f32,
    /// Enables a tile in the shared local-light shadow atlas. Defaults to `false`.
    /// The outer half-angle must be strictly between zero and `π/2` for a shadow projection.
    pub shadows_enabled: bool,
}

impl Default for SpotLight {
    fn default() -> Self {
        Self {
            color: Color::WHITE,
            intensity: 1.0,
            range: 10.0,
            inner_angle: FRAC_PI_4 * 0.75,
            outer_angle: FRAC_PI_4,
            shadows_enabled: false,
        }
    }
}

/// A uniform scene light independent of position and direction.
#[derive(Debug, Clone, Copy, PartialEq, Component)]
#[require(InheritedVisibility)]
pub struct AmbientLight {
    pub color: Color,
    /// Nonnegative linear intensity.
    pub intensity: f32,
}

impl Default for AmbientLight {
    fn default() -> Self {
        Self {
            color: Color::WHITE,
            intensity: 0.1,
        }
    }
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

//! ECS instances of validated assets, lights, and mesh-local skinning poses.

use std::sync::Arc;

use nara_asset::{
    AssetProductRef, AssetServer, Assets, Handle,
    image::ImageAsset,
    model::{
        MAX_SKELETON_JOINTS, Material3dAsset, Material3dAssetError, Material3dDescriptor,
        MaterialAlphaMode, MaterialTexture, MeshAsset, ShadingModel3d,
    },
};
use nara_core::{Color, Mat4, Vec3, Vec4};
use nara_ecs::{Component, World};
use nara_render_core::RenderImage2d;
pub use nara_scene::components::{AmbientLight, DirectionalLight, PointLight, SpotLight};
use nara_scene::spatial::{MorphWeights3d, Transform3d};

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
/// The `with_*` material edits validate the updated descriptor. Existing instances using
/// the original asset keep their values.
#[derive(Debug, Default, Clone, Component)]
pub struct StandardMaterial(pub Arc<Material3dAsset>);

impl StandardMaterial {
    pub fn with_base_color(self, color: Color) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.base_color = color)
    }

    pub fn with_metallic(self, metallic: f32) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.metallic = metallic)
    }

    pub fn with_roughness(self, roughness: f32) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.roughness = roughness)
    }

    /// Sets the linear RGB emission, including values above one for HDR.
    pub fn with_emissive(self, emissive: Vec3) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.emissive = emissive)
    }

    pub fn with_alpha_mode(
        self,
        alpha_mode: MaterialAlphaMode,
    ) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.alpha_mode = alpha_mode)
    }

    pub fn with_double_sided(self, double_sided: bool) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.double_sided = double_sided)
    }

    pub fn with_unlit(self, unlit: bool) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| {
            descriptor.shading_model = if unlit {
                ShadingModel3d::Unlit
            } else {
                ShadingModel3d::Pbr
            };
        })
    }

    /// Sets the base-color image and its sampling parameters. `None` clears the slot.
    pub fn with_base_color_texture(
        self,
        texture: impl Into<Option<MaterialTexture>>,
    ) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.base_color_texture = texture.into())
    }

    pub fn with_metallic_roughness_texture(
        self,
        texture: impl Into<Option<MaterialTexture>>,
    ) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.metallic_roughness_texture = texture.into())
    }

    /// Sets the normal map and its sampling parameters. `None` clears the slot.
    pub fn with_normal_map(
        self,
        texture: impl Into<Option<MaterialTexture>>,
    ) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.normal_texture = texture.into())
    }

    pub fn with_normal_scale(self, scale: f32) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.normal_scale = scale)
    }

    pub fn with_occlusion_texture(
        self,
        texture: impl Into<Option<MaterialTexture>>,
    ) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.occlusion_texture = texture.into())
    }

    pub fn with_occlusion_strength(self, strength: f32) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.occlusion_strength = strength)
    }

    pub fn with_emissive_texture(
        self,
        texture: impl Into<Option<MaterialTexture>>,
    ) -> Result<Self, Material3dAssetError> {
        self.with_descriptor(|descriptor| descriptor.emissive_texture = texture.into())
    }

    /// Bundles this material with a live base-color image override for a mesh entity.
    pub fn with_base_color_render_image(
        self,
        image: Handle<RenderImage2d>,
    ) -> (Self, BaseColorRenderImage) {
        (self, BaseColorRenderImage(image))
    }

    fn with_descriptor(
        mut self,
        edit: impl FnOnce(&mut Material3dDescriptor),
    ) -> Result<Self, Material3dAssetError> {
        let mut descriptor = self.0.descriptor().clone();
        edit(&mut descriptor);
        let material = Material3dAsset::new(descriptor)?;
        if let Some(current) = Arc::get_mut(&mut self.0) {
            *current = material;
        } else {
            self.0 = Arc::new(material);
        }
        Ok(self)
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

/// Optional names for morph targets on a mesh entity or its model node, in weight index order.
#[derive(Debug, Default, Clone, PartialEq, Eq, Component)]
pub struct MorphTargetNames3d {
    /// Use an empty string for each unnamed target to preserve its index.
    pub names: Vec<String>,
}

impl MorphTargetNames3d {
    /// Returns the index of a unique nonempty name. Matching is case-sensitive.
    #[must_use]
    pub fn index(&self, name: &str) -> Option<usize> {
        if name.is_empty() {
            return None;
        }
        let mut matches = self
            .names
            .iter()
            .enumerate()
            .filter(|(_, target)| target.as_str() == name);
        let (index, _) = matches.next()?;
        matches.next().is_none().then_some(index)
    }
}

/// Updates the initialized weight slot for a unique name. Finite weights may extrapolate
/// beyond the `0.0..=1.0` range.
pub fn set_weight_by_name(
    weights: &mut MorphWeights3d,
    names: &MorphTargetNames3d,
    name: &str,
    weight: f32,
) -> Result<(), MorphWeightByNameError> {
    let index = names
        .index(name)
        .ok_or_else(|| MorphWeightByNameError::UnknownOrAmbiguous {
            name: name.to_owned(),
        })?;
    let slot = weights
        .weights
        .get_mut(index)
        .ok_or(MorphWeightByNameError::MissingWeight { index })?;
    if !weight.is_finite() {
        return Err(MorphWeightByNameError::NonFiniteWeight);
    }
    *slot = weight;
    Ok(())
}

/// Failure to resolve a named morph to an initialized weight slot or to set a finite value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MorphWeightByNameError {
    #[error("morph target name '{name}' is missing or ambiguous")]
    UnknownOrAmbiguous { name: String },
    #[error("morph target weight at index {index} is not initialized")]
    MissingWeight { index: usize },
    #[error("morph target weight must be finite")]
    NonFiniteWeight,
}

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

//! ECS instances of validated assets, lights, and mesh-local skinning poses.

use std::sync::Arc;

use nara_asset::{
    AssetProductRef, Handle,
    image::ImageAsset,
    model::{MAX_SKELETON_JOINTS, MeshAsset},
};
use nara_core::{Color, Mat4, Vec4};
use nara_ecs::Component;
use nara_scene::spatial::{MorphWeights3d, Transform3d};
#[cfg(feature = "runtime")]
use {
    nara_asset::{AssetServer, AssetStates, Assets},
    nara_ecs::World,
};

/// An instance of a shared mesh asset.
#[derive(Debug, Clone, Component)]
#[require(Transform3d)]
pub struct Mesh3d(pub Arc<MeshAsset>);

impl Mesh3d {
    /// Accepts owned geometry or an existing shared mesh without copying its buffers.
    #[must_use]
    pub fn from_mesh(mesh: impl Into<Arc<MeshAsset>>) -> Self {
        Self(mesh.into())
    }
}

impl From<MeshAsset> for Mesh3d {
    fn from(mesh: MeshAsset) -> Self {
        Self::from_mesh(mesh)
    }
}

impl From<Arc<MeshAsset>> for Mesh3d {
    fn from(mesh: Arc<MeshAsset>) -> Self {
        Self(mesh)
    }
}

use crate::ProceduralSky;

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
#[cfg(feature = "runtime")]
pub fn resolve_image_product(world: &World, reference: AssetProductRef) -> Option<&ImageAsset> {
    let handle = world
        .get_resource::<AssetServer>()?
        .get_product_handle::<ImageAsset>(reference)?;
    if let Some(state) = world
        .get_resource::<AssetStates>()
        .and_then(|states| states.state(handle.id()))
    {
        state.usable_version()?;
    }
    world.get_resource::<Assets<ImageAsset>>()?.get(handle)
}

/// A texture bound by code or by a cooked product reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageRef3d {
    Handle(Handle<ImageAsset>),
    Product(AssetProductRef),
}

impl From<Handle<ImageAsset>> for ImageRef3d {
    fn from(handle: Handle<ImageAsset>) -> Self {
        Self::Handle(handle)
    }
}

impl From<AssetProductRef> for ImageRef3d {
    fn from(product: AssetProductRef) -> Self {
        Self::Product(product)
    }
}

#[cfg(feature = "runtime")]
impl ImageRef3d {
    /// Looks up a resident image without starting a load.
    #[must_use]
    pub fn resolve(self, world: &World) -> Option<&ImageAsset> {
        match self {
            Self::Handle(handle) => {
                if let Some(state) = world
                    .get_resource::<AssetStates>()
                    .and_then(|states| states.state(handle.id()))
                {
                    state.usable_version()?;
                }
                world.get_resource::<Assets<ImageAsset>>()?.get(handle)
            }
            Self::Product(product) => resolve_image_product(world, product),
        }
    }
}

/// Background for the camera on the same entity.
/// Uses the resident image first, then the procedural gradient, then the solid color.
#[derive(Debug, Clone, Copy, PartialEq, Component)]
pub struct Skybox {
    /// Solid background when no resident image or procedural gradient is available.
    pub color: Color,
    /// An optional equirectangular image.
    pub image: Option<ImageRef3d>,
    /// Gradient background used when the image is absent or unavailable.
    pub procedural: Option<ProceduralSky>,
}

impl Skybox {
    #[must_use]
    pub fn from_image(image: impl Into<ImageRef3d>) -> Self {
        Self {
            image: Some(image.into()),
            ..Self::default()
        }
    }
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

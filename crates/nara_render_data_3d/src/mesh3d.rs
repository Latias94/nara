//! ECS instances of validated assets, lights, and mesh-local skinning poses.

use nara_asset::{TextureRef, model::MAX_SKELETON_JOINTS};
use nara_core::{Color, Mat4, Vec4};
use nara_ecs::Component;
use nara_scene::spatial::MorphWeights3d;
#[cfg(feature = "runtime")]
use {
    nara_asset::{AssetProductRef, AssetServer, AssetStates, Assets, image::ImageAsset},
    nara_ecs::World,
};

use nara_render_data::RenderLayers;

use crate::{Mesh3d, NotShadowCaster, NotShadowReceiver, ProceduralSky};

/// Spawn options for a scene mesh. Shadow exclusions are separate marker components.
#[derive(Clone, Debug)]
#[must_use]
pub struct Mesh3dSpawn {
    mesh: Mesh3d,
    layers: Option<RenderLayers>,
    cast_shadows: bool,
    receive_shadows: bool,
}

impl From<Mesh3d> for Mesh3dSpawn {
    fn from(mesh: Mesh3d) -> Self {
        Self {
            mesh,
            layers: None,
            cast_shadows: true,
            receive_shadows: true,
        }
    }
}

/// Configures mesh visibility before calling [`Mesh3dSpawn::spawn`].
pub trait Mesh3dExt: Sized + Into<Mesh3dSpawn> {
    fn with_cast_shadows(self, enabled: bool) -> Mesh3dSpawn {
        Mesh3dSpawn {
            cast_shadows: enabled,
            ..self.into()
        }
    }

    fn with_receive_shadows(self, enabled: bool) -> Mesh3dSpawn {
        Mesh3dSpawn {
            receive_shadows: enabled,
            ..self.into()
        }
    }

    /// Returns a chainable spawn builder. Call [`Mesh3dSpawn::spawn`] to insert the mesh,
    /// a separate `RenderLayers` component and any shadow exclusion markers on one entity.
    fn with_layers(self, layers: impl Into<RenderLayers>) -> Mesh3dSpawn {
        Mesh3dSpawn {
            layers: Some(layers.into()),
            ..self.into()
        }
    }
}

impl Mesh3dExt for Mesh3d {}
impl Mesh3dExt for Mesh3dSpawn {}

impl Mesh3dSpawn {
    /// Returns the entity for further material or transform insertion.
    pub fn spawn(self, world: &mut nara_ecs::World) -> nara_ecs::EntityWorldMut<'_> {
        let mut entity = world.spawn(self.mesh);
        if let Some(layers) = self.layers {
            entity.insert(layers);
        }
        if !self.cast_shadows {
            entity.insert(NotShadowCaster);
        }
        if !self.receive_shadows {
            entity.insert(NotShadowReceiver);
        }
        entity
    }
}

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
    let assets = world.get_resource::<Assets<ImageAsset>>()?;
    if let Some(state) = world
        .get_resource::<AssetStates>()
        .and_then(|states| states.state(handle.id()))
    {
        state.published_value_for::<ImageAsset>(Some(assets.slot_revision(handle)))?;
    }
    assets.get(handle)
}

/// Background for the camera on the same entity.
/// Uses the resident image first, then the procedural gradient, then the solid color.
#[derive(Debug, Clone, PartialEq, Component)]
pub struct Skybox {
    /// Solid background when no resident image or procedural gradient is available.
    pub color: Color,
    /// An optional equirectangular image.
    pub image: Option<TextureRef>,
    /// Gradient background used when the image is absent or unavailable.
    pub procedural: Option<ProceduralSky>,
}

impl Skybox {
    #[must_use]
    pub fn from_image(image: impl Into<TextureRef>) -> Self {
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

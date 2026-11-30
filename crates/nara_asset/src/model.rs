//! Format-independent CPU data for 3D geometry, rigs, materials, and model hierarchies.

use std::collections::{HashMap, HashSet, TryReserveError};

use nara_core::{Affine3A, EntityUuid};

use crate::{AssetProductRef, NpakEntryKind};

mod attachments;
#[cfg(feature = "cooked")]
mod cooked;
mod material;
mod mesh;
#[cfg(all(feature = "runtime", feature = "cooked"))]
mod runtime_loader;
mod skeleton;
#[cfg(test)]
mod tests;

pub use attachments::{
    ModelCamera, ModelCameraProjection, ModelLight, ModelLightKind, ModelLocalAxes,
};
#[cfg(feature = "cooked")]
pub use cooked::CookedModelAssetError;
pub use material::{
    Material3dAsset, Material3dAssetError, Material3dDescriptor, MaterialAlphaMode,
    MaterialTexture, ShadingModel3d, TextureUvSet, UvTransform2d,
};
pub use mesh::{
    Indices, MeshAsset, MeshAssetError, MeshAttributes, MeshMorphTarget, MeshTopology,
    MorphDelta3d, SubMeshRange, VertexSkin,
};
#[cfg(all(feature = "runtime", feature = "cooked"))]
pub use runtime_loader::{
    Material3dAssetLoader, MeshAssetLoader, ModelAssetLoader, ModelAssetLoaderError,
    SkeletonAssetLoader, register_model_asset_loaders,
};
pub use skeleton::{MAX_SKELETON_JOINTS, SkeletonAsset, SkeletonAssetError, SkeletonJoint};

/// Derives the product identity for a unique, nonempty authored animation name.
#[must_use]
pub fn named_animation_product(source: nara_core::AssetId, name: &str) -> Option<AssetProductRef> {
    if name.is_empty() {
        return None;
    }
    AssetProductRef::named(source, &format!("animation:name:{name}"))
}

/// One independently drawable mesh and its optional material.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelPrimitive {
    pub mesh: AssetProductRef,
    pub material: Option<AssetProductRef>,
}

/// Binds a skeleton's palette slots to nodes of this model in palette order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSkin {
    pub skeleton: AssetProductRef,
    pub joints: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelNode {
    /// Stable within the source model. Property animation uses this UUID as its target.
    pub id: EntityUuid,
    /// A display name. Empty and repeated names are allowed.
    pub name: String,
    /// Index in [`ModelAsset::nodes`]. `None` denotes a root.
    pub parent: Option<u32>,
    pub local_transform: Affine3A,
    pub primitives: Vec<ModelPrimitive>,
    /// The joint palette used by this node's skinned mesh primitives.
    pub skin: Option<ModelSkin>,
    /// Overrides mesh defaults in target order. An override must be nonempty and match the
    /// target count of the linked meshes.
    pub morph_weights: Option<Vec<f32>>,
    pub camera: Option<ModelCamera>,
    pub light: Option<ModelLight>,
}

/// An ordered forest of model nodes and the logical products they instantiate.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelAsset {
    nodes: Vec<ModelNode>,
    animation_clips: Vec<AssetProductRef>,
}

impl ModelAsset {
    /// Creates a model hierarchy with no animation clips.
    pub fn new(nodes: Vec<ModelNode>) -> Result<Self, ModelAssetError> {
        Self::with_animations(nodes, Vec::new())
    }

    /// Validates node data, the hierarchy, and product links. The caller checks morph override
    /// lengths against the linked mesh products. Node, primitive, and clip order are preserved.
    pub fn with_animations(
        nodes: Vec<ModelNode>,
        animation_clips: Vec<AssetProductRef>,
    ) -> Result<Self, ModelAssetError> {
        if u32::try_from(nodes.len()).is_err() {
            return Err(ModelAssetError::TooManyNodes(nodes.len()));
        }
        if u32::try_from(animation_clips.len()).is_err() {
            return Err(ModelAssetError::TooManyAnimationClips(
                animation_clips.len(),
            ));
        }
        let mut ids = HashSet::new();
        ids.try_reserve(nodes.len())?;
        for (index, node) in nodes.iter().enumerate() {
            if !ids.insert(node.id) {
                return Err(ModelAssetError::DuplicateNode(node.id));
            }
            if !node.local_transform.is_finite() {
                return Err(ModelAssetError::NonFiniteTransform { index });
            }
            if let Some(weights) = &node.morph_weights {
                if node.primitives.is_empty() {
                    return Err(ModelAssetError::MorphWeightsWithoutMesh { index });
                }
                if weights.is_empty()
                    || u32::try_from(weights.len()).is_err()
                    || weights.iter().any(|w| !w.is_finite())
                {
                    return Err(ModelAssetError::InvalidMorphWeights { index });
                }
            }
            if let Some(camera) = &node.camera {
                camera.validate(index)?;
            }
            if let Some(light) = &node.light {
                light.validate(index)?;
            }
            if let Some(skin) = &node.skin {
                if node.primitives.is_empty() {
                    return Err(ModelAssetError::SkeletonWithoutMesh { index });
                }
                if !(1..=MAX_SKELETON_JOINTS).contains(&skin.joints.len()) {
                    return Err(ModelAssetError::InvalidJointNodes { index });
                }
                let mut joints = HashSet::new();
                joints.try_reserve(skin.joints.len())?;
                if !skin
                    .joints
                    .iter()
                    .all(|&joint| (joint as usize) < nodes.len() && joints.insert(joint))
                {
                    return Err(ModelAssetError::InvalidJointNodes { index });
                }
            }
        }
        validate_hierarchy(&nodes, |node| node.parent)?;

        let asset = Self {
            nodes,
            animation_clips,
        };
        let mut kinds = HashMap::new();
        for (reference, kind) in asset.dependencies() {
            match kinds.get(&reference).copied() {
                Some(first) if first != kind => {
                    return Err(ModelAssetError::ConflictingProductKinds {
                        reference,
                        first,
                        second: kind,
                    });
                }
                Some(NpakEntryKind::PropertyAnimation) => {
                    return Err(ModelAssetError::DuplicateAnimationClip(reference));
                }
                Some(_) => (),
                None => {
                    kinds.try_reserve(1)?;
                    kinds.insert(reference, kind);
                }
            }
        }
        Ok(asset)
    }

    #[must_use]
    pub fn nodes(&self) -> &[ModelNode] {
        &self.nodes
    }

    #[must_use]
    pub fn animation_clips(&self) -> &[AssetProductRef] {
        &self.animation_clips
    }

    /// Visits each link with its expected kind in node and primitive order, then clip order.
    /// A product referenced by multiple primitives or nodes is visited for each occurrence.
    pub fn dependencies(&self) -> impl Iterator<Item = (AssetProductRef, NpakEntryKind)> + '_ {
        let node_links = self.nodes.iter().flat_map(|node| {
            node.skin
                .as_ref()
                .map(|skin| (skin.skeleton, NpakEntryKind::Skeleton))
                .into_iter()
                .chain(node.primitives.iter().flat_map(|primitive| {
                    std::iter::once((primitive.mesh, NpakEntryKind::Mesh)).chain(
                        primitive
                            .material
                            .map(|reference| (reference, NpakEntryKind::Material3d)),
                    )
                }))
        });
        node_links.chain(
            self.animation_clips
                .iter()
                .copied()
                .map(|reference| (reference, NpakEntryKind::PropertyAnimation)),
        )
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ModelAssetError {
    #[error("too many model nodes to index: {0}")]
    TooManyNodes(usize),
    #[error("too many model animation clips to index: {0}")]
    TooManyAnimationClips(usize),
    #[error("model node {index} has a nonfinite local transform")]
    NonFiniteTransform { index: usize },
    #[error("model node UUID {0} occurs more than once")]
    DuplicateNode(EntityUuid),
    #[error("model node {index} assigns a skeleton without a mesh")]
    SkeletonWithoutMesh { index: usize },
    #[error("model node {index} must bind a nonempty palette to distinct nodes of this model")]
    InvalidJointNodes { index: usize },
    #[error("model node {index} assigns morph weights without a mesh")]
    MorphWeightsWithoutMesh { index: usize },
    #[error("model node {index} must override a nonzero u32 count of finite morph weights")]
    InvalidMorphWeights { index: usize },
    #[error("model node {index} has invalid camera axes")]
    InvalidCameraAxes { index: usize },
    #[error("model node {index} has an invalid camera projection")]
    InvalidCameraProjection { index: usize },
    #[error("model node {index} has invalid light axes")]
    InvalidLightAxes { index: usize },
    #[error("model node {index} has an invalid light color or intensity")]
    InvalidLightEmission { index: usize },
    #[error("model node {index} has an invalid light range or cone")]
    InvalidLightKind { index: usize },
    #[error("model product '{reference}' is used as both {first:?} and {second:?}")]
    ConflictingProductKinds {
        reference: AssetProductRef,
        first: NpakEntryKind,
        second: NpakEntryKind,
    },
    #[error("model lists animation clip '{0}' more than once")]
    DuplicateAnimationClip(AssetProductRef),
    #[error("could not allocate model product validation state: {0}")]
    Capacity(#[from] TryReserveError),
    #[error("invalid model hierarchy: {0}")]
    Hierarchy(#[from] HierarchyError),
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum HierarchyError {
    #[error("row {index} has out-of-range parent index {parent}")]
    ParentOutOfBounds { index: usize, parent: u32 },
    #[error("parent chain contains a cycle at row {index}")]
    Cycle { index: usize },
    #[error("could not allocate hierarchy validation state: {0}")]
    Capacity(#[from] TryReserveError),
}

fn validate_hierarchy<T>(
    rows: &[T],
    parent_of: impl Fn(&T) -> Option<u32>,
) -> Result<(), HierarchyError> {
    let mut visits = Vec::new();
    visits.try_reserve_exact(rows.len())?;
    visits.resize(rows.len(), 0);
    for start in 0..rows.len() {
        let chain = start + 1;
        let mut next = Some(start);
        while let Some(index) = next {
            let visit = &mut visits[index];
            if *visit == chain {
                return Err(HierarchyError::Cycle { index });
            }
            if *visit != 0 {
                break;
            }
            // Marks from earlier walks already lead to roots, so each row is followed once.
            *visit = chain;
            next = match parent_of(&rows[index]) {
                Some(parent) if (parent as usize) < rows.len() => Some(parent as usize),
                Some(parent) => return Err(HierarchyError::ParentOutOfBounds { index, parent }),
                None => None,
            };
        }
    }
    Ok(())
}

fn in_unit_interval(value: f32) -> bool {
    (0.0..=1.0).contains(&value)
}

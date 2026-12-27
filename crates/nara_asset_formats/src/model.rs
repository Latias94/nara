//! Format-independent CPU data for 3D geometry, rigs, materials, and model hierarchies.

use std::collections::{BTreeMap, HashMap, HashSet, TryReserveError};

use nara_core::{Affine3A, EntityUuid, try_decompose_affine_trs};
use uuid::Uuid;

use crate::{AssetProductRef, NpakEntryKind};

mod attachments;
mod character_rig;
#[cfg(feature = "cooked-portable")]
mod cooked;
pub mod glb_export;
mod material;
mod mesh;
#[cfg(feature = "serde")]
mod primitive_serde;
#[cfg(feature = "serde")]
pub use primitive_serde::ModelPrimitiveManifest;
mod skeleton;

pub use crate::AlphaMode;
pub use attachments::{
    ModelCamera, ModelCameraProjection, ModelLight, ModelLightKind, ModelLocalAxes,
};
pub use character_rig::{
    CHARACTER_RIG_MAGIC, CHARACTER_RIG_VERSION, CharacterExpression, CharacterExpressions,
    CharacterRigAsset, CharacterRigCodecError, CharacterRigError, CharacterRigSpecVersion,
    CharacterSkeletonBone, ExpressionMaterialColorBind, ExpressionMaterialColorKind,
    ExpressionMorphTargetBind, ExpressionOverride, ExpressionTextureTransformBind, LookAtKind,
    LookAtRangeMap, LookAtRig, MAX_CHARACTER_RIG_BYTES, NodeConstraint, NodeConstraintAimAxis,
    NodeConstraintKind, NodeConstraintRollAxis, REQUIRED_HUMANOID_BONES, STANDARD_HUMANOID_BONES,
    SpringBoneRig, SpringChain, SpringCollider, SpringColliderGroup, SpringColliderShape,
    SpringJoint, decode_character_rig, encode_character_rig,
};
#[cfg(feature = "cooked-portable")]
pub use cooked::{CookedModelAssetError, HAS_CHARACTER_RIG, HAS_TYPED_CLIPS};
#[cfg(not(target_family = "wasm"))]
pub use glb_export::write_glb_file;
pub use glb_export::{
    GlbExportError, GlbExportMaterial, GlbExportMesh, GlbExportSampler, GlbExportTexture,
    export_mesh_to_glb, export_scene_to_glb,
};
pub use material::{
    CustomShaderBinding3d, CustomShaderParamValue3d, CustomShaderTexture3d,
    MTOON_RENDER_QUEUE_OFFSET_MAX, MTOON_RENDER_QUEUE_OFFSET_MIN, MToonDescriptor,
    MToonOutlineWidthMode, Material3dAsset, Material3dAssetError, Material3dDescriptor,
    ShadingModel3d, TextureBinding3d, TextureUvSet, UvTransform2d,
};
pub use mesh::{
    AuxVertexStream3d, Indices, MeshAsset, MeshAssetError, MeshAttributes, MeshAuxVertex,
    MeshMorphTarget, MeshTopology, MorphDelta3d, SubMeshRange, VertexSkin,
};
pub use skeleton::{MAX_SKELETON_JOINTS, SkeletonAsset, SkeletonAssetError, SkeletonJoint};

pub use crate::MODEL_EXTENSIONS;

/// Tests a filename extension, without a leading dot, case-insensitively.
#[must_use]
pub fn is_model_extension(extension: &str) -> bool {
    MODEL_EXTENSIONS
        .iter()
        .any(|candidate| extension.eq_ignore_ascii_case(candidate))
}

/// Derives the product identity for a unique, nonempty authored animation name.
#[must_use]
pub fn named_animation_product(source: nara_core::AssetId, name: &str) -> Option<AssetProductRef> {
    if name.is_empty() {
        return None;
    }
    AssetProductRef::named(source, &format!("animation:name:{name}"))
}

/// Derives the product identity for a unique, nonempty authored material name.
#[must_use]
pub fn named_material_product(source: nara_core::AssetId, name: &str) -> Option<AssetProductRef> {
    if name.is_empty() {
        return None;
    }
    AssetProductRef::named(source, &format!("material:name:{name}"))
}

/// Derives a rigid primitive's product identity from a unique, nonempty authored mesh name.
#[must_use]
pub fn named_mesh_product(
    source: nara_core::AssetId,
    name: &str,
    primitive: usize,
) -> Option<AssetProductRef> {
    if name.is_empty() {
        return None;
    }
    AssetProductRef::named(source, &format!("mesh:name:{name}:{primitive}"))
}

/// Derives a skinned primitive's product identity from a unique, nonempty authored mesh name.
#[must_use]
pub fn named_skinned_mesh_product(
    source: nara_core::AssetId,
    name: &str,
    primitive: usize,
) -> Option<AssetProductRef> {
    if name.is_empty() {
        return None;
    }
    AssetProductRef::named(source, &format!("mesh:name:{name}:{primitive}:skinned"))
}

/// Derives the product identity for a unique, nonempty authored skin name.
#[must_use]
pub fn named_skeleton_product(source: nara_core::AssetId, name: &str) -> Option<AssetProductRef> {
    if name.is_empty() {
        return None;
    }
    AssetProductRef::named(source, &format!("skeleton:name:{name}"))
}

/// Derives a node UUID from a unique root-to-node path of nonempty authored names.
#[must_use]
pub fn named_node_id(source: nara_core::AssetId, path: &[&str]) -> Option<EntityUuid> {
    let (&root, rest) = path.split_first()?;
    if root.is_empty() {
        return None;
    }
    let namespace = Uuid::new_v5(&source.as_uuid(), b"node:path");
    let mut id = EntityUuid::try_from_uuid(Uuid::new_v5(&namespace, root.as_bytes())).ok()?;
    for &segment in rest {
        id = named_node_child_id(id, segment)?;
    }
    Some(id)
}

/// Extends a named node UUID by one nonempty authored child name.
#[must_use]
pub fn named_node_child_id(parent: EntityUuid, name: &str) -> Option<EntityUuid> {
    if name.is_empty() {
        return None;
    }
    EntityUuid::try_from_uuid(Uuid::new_v5(&parent.as_uuid(), name.as_bytes())).ok()
}

/// One independently drawable mesh and its optional material.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelPrimitive {
    pub mesh: AssetProductRef,
    pub material: Option<AssetProductRef>,
}

/// A rigid mesh band including the base mesh at index zero.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ModelPrimitiveLod {
    pub mesh: AssetProductRef,
    pub triangle_count: u32,
    /// Square root of the maximum accepted collapse quadric cost in local mesh units.
    pub geometric_error: f32,
    pub max_distance: Option<f32>,
    /// Conservative local bounds including the base geometry.
    #[cfg_attr(feature = "serde", serde(default, with = "primitive_serde"))]
    pub bounds: Option<nara_core::Aabb3d>,
}

impl ModelPrimitive {
    /// Instances of a mesh share a manifest. Older models have no bands.
    #[must_use]
    pub fn lods(self, model: &ModelAsset) -> &[ModelPrimitiveLod] {
        model.lods.get(&self.mesh).map_or(&[], Vec::as_slice)
    }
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
    /// A finite local TRS. Mirrored and zero scales are supported.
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

impl ModelNode {
    /// Product for this node's logical mesh when it was imported with convex decomposition.
    #[must_use]
    pub fn convex_hull_product(&self) -> Option<AssetProductRef> {
        self.primitives
            .first()
            .map(|first| crate::convex_hull::convex_collision_product(first.mesh))
    }
}

/// Animation product type attached to a [`ModelAsset`] via `HAS_TYPED_CLIPS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ModelClipKind {
    PropertyAnimation,
    SkeletalClip,
    PoseDatabase,
}

impl ModelClipKind {
    #[must_use]
    pub const fn to_entry_kind(self) -> NpakEntryKind {
        match self {
            Self::PropertyAnimation => NpakEntryKind::PropertyAnimation,
            Self::SkeletalClip => NpakEntryKind::SkeletalClip,
            Self::PoseDatabase => NpakEntryKind::PoseDatabase,
        }
    }
}

/// A typed animation or pose-database product link referenced by a [`ModelAsset`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ModelTypedClip {
    pub product: AssetProductRef,
    pub kind: ModelClipKind,
}

/// An ordered forest of model nodes and the logical products they instantiate.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelAsset {
    nodes: Vec<ModelNode>,
    lods: BTreeMap<AssetProductRef, Vec<ModelPrimitiveLod>>,
    animation_clips: Vec<AssetProductRef>,
    character_rig: Option<AssetProductRef>,
    typed_clips: Vec<ModelTypedClip>,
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
            if try_decompose_affine_trs(node.local_transform).is_none() {
                return Err(if node.local_transform.is_finite() {
                    ModelAssetError::InvalidLocalTransform { index }
                } else {
                    ModelAssetError::NonFiniteTransform { index }
                });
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
            lods: BTreeMap::new(),
            nodes,
            animation_clips,
            character_rig: None,
            typed_clips: Vec::new(),
        };
        asset.validate_dependencies()?;
        Ok(asset)
    }

    fn validate_dependencies(&self) -> Result<(), ModelAssetError> {
        let mut kinds = HashMap::new();
        for (reference, kind) in self.dependencies() {
            match kinds.get(&reference).copied() {
                Some(first) if first != kind => {
                    return Err(ModelAssetError::ConflictingProductKinds {
                        reference,
                        first,
                        second: kind,
                    });
                }
                Some(
                    NpakEntryKind::PropertyAnimation
                    | NpakEntryKind::SkeletalClip
                    | NpakEntryKind::PoseDatabase,
                ) => {
                    return Err(ModelAssetError::DuplicateAnimationClip(reference));
                }
                Some(_) => (),
                None => {
                    kinds.try_reserve(1)?;
                    kinds.insert(reference, kind);
                }
            }
        }
        Ok(())
    }

    /// Attaches an optional cooked `NCHR` character rig product to this model.
    pub fn with_character_rig(mut self, rig: AssetProductRef) -> Result<Self, ModelAssetError> {
        self.character_rig = Some(rig);
        self.validate_dependencies()?;
        Ok(self)
    }

    /// Attaches typed skeletal/property/pose-database animation products to this model.
    pub fn with_typed_clips(mut self, clips: Vec<ModelTypedClip>) -> Result<Self, ModelAssetError> {
        if u32::try_from(clips.len()).is_err() {
            return Err(ModelAssetError::TooManyAnimationClips(clips.len()));
        }
        self.typed_clips = clips;
        self.validate_dependencies()?;
        Ok(self)
    }

    /// Adds optional meshes without making them blocking scene dependencies.
    pub fn with_primitive_lods(
        mut self,
        manifests: Vec<Vec<ModelPrimitiveLod>>,
    ) -> Result<Self, ModelAssetError> {
        if manifests.is_empty() {
            return Ok(self);
        }
        let meshes: HashSet<_> = self
            .nodes
            .iter()
            .filter(|n| n.skin.is_none() && n.morph_weights.is_none())
            .flat_map(|node| node.primitives.iter().map(|p| p.mesh))
            .collect();
        for levels in manifests {
            let Some(first) = levels.first() else {
                return Err(ModelAssetError::InvalidLods);
            };
            let mut distance = 0.0;
            let mut previous = None;
            let mut seen = HashSet::new();
            if levels.len() < 2 || !meshes.contains(&first.mesh) || first.geometric_error != 0.0 {
                return Err(ModelAssetError::InvalidLods);
            }
            for (index, level) in levels.iter().enumerate() {
                if !seen.insert(level.mesh)
                    || level.triangle_count == 0
                    || previous.is_some_and(|count| count <= level.triangle_count)
                    || !level.geometric_error.is_finite()
                    || level.geometric_error < 0.0
                {
                    return Err(ModelAssetError::InvalidLods);
                }
                match level.max_distance {
                    Some(limit)
                        if index + 1 < levels.len() && limit.is_finite() && limit > distance =>
                    {
                        distance = limit
                    }
                    None if index + 1 == levels.len() => (),
                    _ => return Err(ModelAssetError::InvalidLods),
                }
                previous = Some(level.triangle_count);
            }
            if self.lods.insert(first.mesh, levels).is_some() {
                return Err(ModelAssetError::InvalidLods);
            }
        }
        Ok(self)
    }

    #[must_use]
    pub fn nodes(&self) -> &[ModelNode] {
        &self.nodes
    }

    #[must_use]
    pub fn animation_clips(&self) -> &[AssetProductRef] {
        &self.animation_clips
    }

    #[must_use]
    pub const fn character_rig(&self) -> Option<AssetProductRef> {
        self.character_rig
    }

    #[must_use]
    pub fn typed_clips(&self) -> &[ModelTypedClip] {
        &self.typed_clips
    }

    /// Visits each link with its expected kind in node and primitive order, then clip order,
    /// followed by any optional character rig and typed clips.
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
        node_links
            .chain(
                self.animation_clips
                    .iter()
                    .copied()
                    .map(|reference| (reference, NpakEntryKind::PropertyAnimation)),
            )
            .chain(
                self.character_rig
                    .map(|reference| (reference, NpakEntryKind::CharacterRig)),
            )
            .chain(
                self.typed_clips
                    .iter()
                    .copied()
                    .map(|clip| (clip.product, clip.kind.to_entry_kind())),
            )
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ModelAssetError {
    #[error("invalid model primitive LOD manifest")]
    InvalidLods,
    #[error("too many model nodes to index: {0}")]
    TooManyNodes(usize),
    #[error("too many model animation clips to index: {0}")]
    TooManyAnimationClips(usize),
    #[error("model node {index} has a nonfinite local transform")]
    NonFiniteTransform { index: usize },
    #[error("model node {index} local transform must be a shear-free TRS with finite f32 scales")]
    InvalidLocalTransform { index: usize },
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

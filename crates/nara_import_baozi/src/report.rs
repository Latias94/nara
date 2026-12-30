use std::collections::BTreeMap;

use nara_asset::{AssetProductRef, ImportedBundle};
use nara_core::{Aabb3d, EntityUuid};

/// The cooked output and non-fatal diagnostics from one model import.
#[derive(Debug)]
pub struct ModelImportReport {
    pub bundle: ImportedBundle,
    /// Includes approved appearance downgrades, with source locations.
    pub preflight: crate::ModelImportPreflightReport,
    pub warnings: Vec<ModelImportWarning>,
    pub animations: Vec<ModelImportAnimation>,
    /// Canonical material slot keys and the effective references used by model primitives.
    pub material_slots: BTreeMap<String, AssetProductRef>,
    /// Canonical texture slot keys and the effective references used by retained materials.
    pub texture_slots: BTreeMap<String, AssetProductRef>,
    /// Repaired triangle lists counted once per logical mesh, excluding generated LODs.
    pub lod0_triangles: u64,
    pub rig: Option<crate::ModelRigDiagnostics>,
    pub rest_bounds: Option<Aabb3d>,
    /// Unified VRM 1.0 character metadata (humanoid, SpringBone, constraints, LookAt, expressions).
    pub vrm: Option<crate::VrmCharacterMetadata>,
    /// Cooked `NCHR` v1 character rig subproduct reference, when emitted.
    pub character_rig: Option<AssetProductRef>,
    /// Typed `VRMC_materials_mtoon` descriptors extracted from the converted WGPU scene.
    pub mtoon_materials: Vec<crate::MToonMaterialInfo>,
}

/// An authored animation name and the exact cooked clip it produced.
#[derive(Debug)]
pub struct ModelImportAnimation {
    pub name: Option<String>,
    pub clip: AssetProductRef,
    /// Compressed `PCLIP` skeletal clip subproduct reference, when emitted for a skinned/character model.
    pub skeletal_clip: Option<AssetProductRef>,
    pub duration_secs: f32,
    /// Union of the rest pose and sampled TRS and morph key poses.
    pub sampled_bounds: Option<Aabb3d>,
    /// Sampled box diagonal divided by the nonzero rest box diagonal.
    pub bounds_drift_ratio: Option<f32>,
    /// Last minus first local translation on the first keyed root joint or scene root.
    pub root_motion_displacement: Option<[f32; 3]>,
}

#[derive(Debug, thiserror::Error)]
pub enum ModelImportError {
    #[error(
        "image {identity} variant {profile} exceeds cumulative artifact budget of {limit} bytes"
    )]
    ImageVariantBudgetExceeded {
        identity: String,
        profile: String,
        limit: u64,
    },
    #[error("LOD0 triangle budget exceeded: actual {actual}, limit {limit}")]
    Lod0TriangleBudgetExceeded { actual: u64, limit: u32 },
}

/// An import decision that can affect appearance or references after re-export.
/// glTF ordinals are zero-based indices in the source document.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModelImportWarning {
    /// A configured material slot has no matching primitive in this import.
    UnusedMaterialOverride {
        slot: String,
    },
    /// A configured texture slot has no matching binding in a retained material.
    UnusedTextureOverride {
        slot: String,
    },
    /// A non-unique material name uses an ordinal-scoped slot key.
    DuplicateMaterialName {
        name: String,
        count: usize,
        ordinal: u32,
        /// The embedded material product, when emitted.
        product: Option<AssetProductRef>,
    },
    /// A non-unique name among siblings produced an ordinal-scoped node ID.
    DuplicateNodeName {
        name: String,
        count: usize,
        ordinal: u32,
        node: EntityUuid,
    },
    /// A unique node name cannot form a stable path through an unnamed, generated, or duplicate ancestor.
    NodePathFallback {
        name: String,
        ordinal: u32,
        node: EntityUuid,
        ancestor: EntityUuid,
    },
    /// A repair to a mesh primitive. Mesh ordinals without glTF provenance index the imported mesh table.
    GeometryRepair {
        mesh_ordinal: usize,
        primitive: usize,
        kind: GeometryRepairKind,
    },
    RigIncompleteHumanoid {
        missing_bones: Vec<String>,
    },
    MissingBaseColorTexture {
        slot: String,
        material_ordinal: usize,
        material_name: String,
    },
    DegenerateUvTriangles {
        mesh_ordinal: usize,
        primitive: usize,
        degenerate_count: usize,
        total_triangles: usize,
    },
    MissingTexcoordAttribute {
        mesh_ordinal: usize,
        primitive: usize,
        expected_set: u32,
    },
    DuplicateGeometry {
        primary_mesh_ordinal: usize,
        primary_primitive: usize,
        duplicate_mesh_ordinal: usize,
        duplicate_primitive: usize,
        geometry_hash: String,
    },
    /// A `.vrm` file failed `ImportMode::Strict` validation and was retried in `ImportMode::Lenient`.
    VrmLenientFallback {
        strict_error: String,
    },
    /// A recoverable warning reported by a Baozi post-processing pass.
    PostProcess {
        pass: &'static str,
        code: &'static str,
        message: String,
    },
    /// A skeletal animation pre-cook or quantization diagnostic reported by `prepose-cook`/`prepose-baozi`.
    AnimationDiagnostic {
        clip_index: usize,
        clip_name: Option<String>,
        code: &'static str,
        message: String,
    },
    /// A character rig extraction diagnostic reported by `afterpose-baozi`.
    CharacterRigDiagnostic {
        code: &'static str,
        message: String,
    },
    /// A warning forwarded with Baozi's original code, message, and source location.
    Baozi(baozi::Diagnostic),
}

impl ModelImportWarning {
    /// A machine-readable code for this warning.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnusedMaterialOverride { .. } => "nara.model.unused_material_override",
            Self::UnusedTextureOverride { .. } => "nara.model.unused_texture_override",
            Self::DuplicateMaterialName { .. } => "nara.model.duplicate_material_name",
            Self::DuplicateNodeName { .. } => "nara.model.duplicate_node_name",
            Self::NodePathFallback { .. } => "nara.model.node_path_fallback",
            Self::GeometryRepair { kind, .. } => match kind {
                GeometryRepairKind::SynthesizedFlatNormals => "nara.model.synthesized_flat_normals",
                GeometryRepairKind::SynthesizedSmoothNormals => {
                    "nara.model.synthesized_smooth_normals"
                }
                GeometryRepairKind::IgnoredTangentsWithoutNormals => {
                    "nara.model.ignored_tangents_without_normals"
                }
                GeometryRepairKind::GeneratedTangents => "nara.model.generated_tangents",
                GeometryRepairKind::DerivativeTangentBasis => "nara.model.derivative_tangent_basis",
            },
            Self::RigIncompleteHumanoid { .. } => "nara.model.rig_incomplete_humanoid",
            Self::MissingBaseColorTexture { .. } => "nara.model.missing_base_color_texture",
            Self::DegenerateUvTriangles { .. } => "nara.model.degenerate_uv_triangles",
            Self::MissingTexcoordAttribute { .. } => "nara.model.missing_texcoord_attribute",
            Self::DuplicateGeometry { .. } => "nara.model.duplicate_geometry",
            Self::VrmLenientFallback { .. } => "nara.model.vrm_lenient_fallback",
            Self::PostProcess { code, .. } => code,
            Self::AnimationDiagnostic { code, .. } => code,
            Self::CharacterRigDiagnostic { code, .. } => code,
            Self::Baozi(diagnostic) => diagnostic.code,
        }
    }
}

/// How the importer handled missing or unusable geometry attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum GeometryRepairKind {
    SynthesizedFlatNormals,
    SynthesizedSmoothNormals,
    IgnoredTangentsWithoutNormals,
    GeneratedTangents,
    DerivativeTangentBasis,
}

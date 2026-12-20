use std::collections::BTreeMap;

use nara_asset::{AssetProductRef, ImportedBundle};
use nara_core::EntityUuid;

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
}

/// An authored animation name and the exact cooked clip it produced.
#[derive(Debug)]
pub struct ModelImportAnimation {
    pub name: Option<String>,
    pub clip: AssetProductRef,
}

/// An import decision that can affect appearance or references after re-export.
/// glTF ordinals are zero-based indices in the source document.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ModelImportWarning {
    /// A configured material slot has no matching primitive in this import.
    UnusedMaterialOverride { slot: String },
    /// A configured texture slot has no matching binding in a retained material.
    UnusedTextureOverride { slot: String },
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

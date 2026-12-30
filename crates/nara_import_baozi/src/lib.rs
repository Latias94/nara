//! Project-side model importing through Baozi.
#![forbid(unsafe_code)]
#![cfg(any(unix, windows))]

use std::collections::HashMap;

use nara_asset::{
    AssetImporter, AssetProductRef, ImportContext, ImportError, ImportedBundle, ImportedProduct,
    ImporterRegistry, MODEL_EXTENSIONS, NpakEntryKind, model::ModelAsset,
};
use nara_core::EntityUuid;
use uuid::Uuid;

mod animation;
mod appearance;
mod bounds;
mod geometry;
mod gltf_diagnostics;
mod gltf_displacement;
pub mod gridmap_kit;
mod io;
pub mod optimize;
mod preflight;
mod report;
mod rig;
mod settings;
mod vrm;

/// Importer ID written in model source sidecars.
pub use animation::{
    CookedPoseDatabase, CookedPoseDatabaseChunk, PoseDatabaseBudget, PoseDatabaseChunkTier,
    PoseDatabasePlan, cook_pose_database,
};
pub use nara_asset::MODEL_IMPORTER as IMPORTER_ID;
pub use preflight::{
    ModelImportPreflightReport, PreflightDisposition, PreflightFinding, preflight_gltf_bytes,
    preflight_model_source,
};
pub use report::{
    GeometryRepairKind, ModelImportAnimation, ModelImportError, ModelImportReport,
    ModelImportWarning,
};
pub use rig::{ModelRigDiagnostics, RigNamingConvention};
pub use settings::{
    BaoziImportSettings, GeometryOptimizationSettings, ImportCompatibilityPolicy,
    ModelImportSettings,
};
pub use vrm::{
    MToonMaterialInfo, MToonOutlineWidthMode, MToonTextureBinding, VrmCharacterMetadata,
    VrmColliderGroupMetadata, VrmColliderMetadata, VrmColliderShapeMetadata,
    VrmConstraintKindMetadata, VrmExpressionMetadata, VrmExpressionsMetadata, VrmLookAtMetadata,
    VrmLookAtRangeMetadata, VrmMaterialColorBindMetadata, VrmMorphTargetBindMetadata,
    VrmNodeConstraintMetadata, VrmSkeletonBone, VrmSpringBoneMetadata, VrmSpringChainMetadata,
    VrmSpringJointMetadata, VrmTextureTransformBindMetadata,
};

/// Registers STL, OBJ, PLY, glTF, GLB, and VRM source discovery and conversion.
pub fn register(registry: &mut ImporterRegistry) -> Result<(), ImportError> {
    registry.register(BaoziImporter)
}

struct BaoziImporter;

impl AssetImporter for BaoziImporter {
    fn id(&self) -> &str {
        IMPORTER_ID
    }

    fn version(&self) -> &str {
        "nara.baozi.v1+baozi-0.4.0"
    }

    fn extensions(&self) -> &[&str] {
        MODEL_EXTENSIONS
    }

    fn cache_settings_fingerprint(
        &self,
        ctx: &ImportContext<'_>,
    ) -> Result<Option<u64>, ImportError> {
        let settings = BaoziImportSettings::read(ctx)?;
        Ok(
            (settings.geometry != GeometryOptimizationSettings::default())
                .then(|| settings.geometry_settings_hash()),
        )
    }

    fn import(&self, bytes: &[u8], ctx: &ImportContext<'_>) -> Result<ImportedBundle, ImportError> {
        Ok(import_model(bytes, ctx, false)?.bundle)
    }
}

/// Imports model bytes and reports recoverable issues alongside the cooked products.
/// Warnings are available for the current import only.
///
/// Native `VRMC_materials_mtoon` surfaces are cooked directly to `NMAT` v1 (`ShadingModel3d::MToon`),
/// VRM character rigs are emitted as `NCHR` v1 (`NpakEntryKind::CharacterRig`), and skinned/character
/// animations emit compressed `PCLIP` (`NpakEntryKind::SkeletalClip`) products alongside `NPAN` v1
/// property clips.
///
/// The glTF vendor extension `NARA_materials_subsurface` is supported on materials with
/// `subsurfaceFactor` in `[0, 1]` (default zero), linear RGB `subsurfaceColorFactor` in
/// `[0, 1]` (default white), a nonnegative `subsurfaceRadius` (default zero), and optional
/// `subsurfaceTexture` textureInfo. Its red channel is a linear mask of the factor.
pub fn import_with_report(
    bytes: &[u8],
    ctx: &ImportContext<'_>,
) -> Result<ModelImportReport, ImportError> {
    import_model(bytes, ctx, true)
}
fn import_model(
    bytes: &[u8],
    ctx: &ImportContext<'_>,
    detail: bool,
) -> Result<ModelImportReport, ImportError> {
    let settings = BaoziImportSettings::read(ctx)?;
    let (outcome, mut preflight) = preflight::inspect_mode(bytes, ctx, &settings, detail)?;
    preflight.check(&settings.compatibility)?;
    let report = outcome.report;
    let format = report.format.id;
    let mut warnings = Vec::new();
    let vrm_lenient = outcome.vrm_lenient_fallback.is_some();
    if let Some(strict_error) = outcome.vrm_lenient_fallback {
        warnings.push(ModelImportWarning::VrmLenientFallback { strict_error });
    }
    collect_baozi_diagnostics(report.diagnostics, &mut warnings);
    if format == "gltf" {
        gltf_diagnostics::record_ignored_tangents(bytes, &report.scene, &mut warnings);
    }
    let mut prepared = geometry::prepare(report.scene, format, &mut warnings)?;
    // Count each decoded mesh once, before generating any LODs or split skin variants.
    let lod0_triangles = prepared.scene.meshes[..prepared.authored_mesh_count]
        .iter()
        .flat_map(|mesh| &mesh.primitives)
        .filter(|p| p.topology == baozi::scene::TopologyKind::Triangles)
        .map(|p| p.face_count() as u64)
        .sum::<u64>();
    if let Some(limit) = settings.max_lod0_triangles
        && lod0_triangles > u64::from(limit)
    {
        return Err(ImportError::adapter(
            ModelImportError::Lod0TriangleBudgetExceeded {
                actual: lod0_triangles,
                limit,
            },
        ));
    }
    // Extract typed MToon surface descriptors in converted WGPU UV space alongside native MToon
    // NMAT v1 cooking.
    let mtoon_materials = vrm::extract_mtoon_materials(&prepared.scene, format);
    preflight.apply(&mut prepared.scene, &settings.compatibility)?;
    let rig = rig::inspect(&prepared.scene, &mut warnings);
    appearance::prepare_vertex_color_materials(&mut prepared.scene, format);
    let mut products = Vec::new();
    let appearance = appearance::encode_with_ordinals(
        &prepared.scene,
        format,
        ctx,
        &settings,
        &prepared.split_mesh_ordinals,
        &mut products,
        &mut warnings,
    )?;
    let geometry::EncodedGeometry {
        lods,
        nodes,
        node_to_model,
        instance_nodes,
        mesh_bounds,
    } = geometry::encode(
        &prepared,
        format,
        ctx,
        &appearance,
        &settings,
        &mut products,
        &mut warnings,
    )?;
    let (vrm, character_rig) = match vrm::encode_character_rig_product(
        &prepared.scene,
        &nodes,
        &node_to_model,
        ctx,
        vrm_lenient,
        &mut products,
        &mut warnings,
    )? {
        Some((metadata, rig_ref)) => (Some(metadata), Some(rig_ref)),
        None => (None, None),
    };
    let bounds = detail
        .then(|| {
            bounds::ModelBounds::new(
                &prepared.scene,
                &nodes,
                &node_to_model,
                &instance_nodes,
                &mesh_bounds,
                &prepared.authored_joints,
            )
        })
        .transpose()?;
    let rest_bounds = bounds.as_ref().and_then(|b| b.rest);
    let (animations, typed_clips) = animation::encode(
        &prepared.scene,
        ctx,
        animation::Targets {
            nodes: &nodes,
            node_to_model: &node_to_model,
            instance_nodes: &instance_nodes,
        },
        bounds,
        vrm_lenient,
        &mut products,
        &mut warnings,
    )?;
    let clips = animations.iter().map(|animation| animation.clip).collect();
    let mut model = ModelAsset::with_animations(nodes, clips)
        .and_then(|model| model.with_primitive_lods(lods))
        .map_err(ImportError::adapter)?;
    if let Some(rig_ref) = character_rig {
        model = model
            .with_character_rig(rig_ref)
            .map_err(ImportError::adapter)?;
    }
    if !typed_clips.is_empty() {
        model = model
            .with_typed_clips(typed_clips)
            .map_err(ImportError::adapter)?;
    }
    let primary = ImportedProduct::new(
        AssetProductRef::primary(ctx.source_id()),
        NpakEntryKind::Model,
        model.encode_cooked().map_err(ImportError::adapter)?,
        model
            .dependencies()
            .map(|(reference, _)| reference)
            .collect(),
    );
    Ok(ModelImportReport {
        bundle: ImportedBundle::new(primary, products)?,
        preflight,
        warnings,
        animations,
        material_slots: appearance.material_slots,
        texture_slots: appearance.texture_slots,
        rig,
        lod0_triangles,
        rest_bounds,
        vrm,
        character_rig,
        mtoon_materials,
    })
}

pub(crate) fn collect_baozi_diagnostics(
    diagnostics: Vec<baozi::Diagnostic>,
    warnings: &mut Vec<ModelImportWarning>,
) {
    warnings.extend(
        diagnostics
            .into_iter()
            .filter(|diagnostic| {
                matches!(
                    diagnostic.severity,
                    baozi::Severity::Warning | baozi::Severity::Error
                )
            })
            .map(ModelImportWarning::Baozi),
    );
}

fn node_id(ctx: &ImportContext<'_>, name: &str) -> Result<EntityUuid, ImportError> {
    let uuid = Uuid::new_v5(&ctx.source_id().as_uuid(), name.as_bytes());
    EntityUuid::try_from_uuid(uuid).map_err(ImportError::adapter)
}

fn name_counts<'name>(names: impl Iterator<Item = &'name str>) -> HashMap<&'name str, usize> {
    let mut counts = HashMap::new();
    for name in names.filter(|name| !name.is_empty()) {
        *counts.entry(name).or_insert(0) += 1;
    }
    counts
}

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
mod io;
pub mod optimize;
mod preflight;
mod report;
mod rig;
mod settings;

/// Importer ID written in model source sidecars.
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

/// Registers STL, OBJ, PLY, glTF, and GLB source discovery and conversion.
pub fn register(registry: &mut ImporterRegistry) -> Result<(), ImportError> {
    registry.register(BaoziImporter)
}

struct BaoziImporter;

impl AssetImporter for BaoziImporter {
    fn id(&self) -> &str {
        IMPORTER_ID
    }

    fn version(&self) -> &str {
        "nara.baozi.v4+baozi-0.2.2"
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
        Ok(import_with_report(bytes, ctx)?.bundle)
    }
}

/// Imports model bytes and reports recoverable issues alongside the cooked products.
/// Warnings are available for the current import only.
///
/// The glTF vendor extension `NARA_materials_subsurface` is supported on materials with
/// `subsurfaceFactor` in `[0, 1]` (default zero), linear RGB `subsurfaceColorFactor` in
/// `[0, 1]` (default white), a nonnegative `subsurfaceRadius` (default zero), and optional
/// `subsurfaceTexture` textureInfo. Its red channel is a linear mask of the factor.
pub fn import_with_report(
    bytes: &[u8],
    ctx: &ImportContext<'_>,
) -> Result<ModelImportReport, ImportError> {
    let settings = BaoziImportSettings::read(ctx)?;
    let (mut report, mut preflight) = preflight::inspect(bytes, ctx, &settings)?;
    preflight.apply(&mut report.scene, &settings.compatibility)?;
    let format = report.format.id;
    let mut warnings = report
        .diagnostics
        .into_iter()
        .filter(|diagnostic| diagnostic.severity == baozi::Severity::Warning)
        .map(ModelImportWarning::Baozi)
        .collect();
    if format == "gltf" {
        gltf_diagnostics::record_ignored_tangents(bytes, &report.scene, &mut warnings);
    }
    let mut scene = geometry::prepare(report.scene, format, &mut warnings)?;
    // Count each decoded mesh once, before generating any LODs or skin variants.
    let lod0_triangles = scene
        .meshes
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
    let rig = rig::inspect(&scene, &mut warnings);
    appearance::prepare_vertex_color_materials(&mut scene, format);
    let mut products = Vec::new();
    let appearance::EncodedAppearance {
        materials,
        material_slots,
        texture_slots,
    } = appearance::encode(&scene, format, ctx, &settings, &mut products, &mut warnings)?;
    let geometry::EncodedGeometry {
        lods,
        nodes,
        instance_nodes,
        mesh_bounds,
    } = geometry::encode(
        &scene,
        format,
        ctx,
        &materials,
        &settings,
        &mut products,
        &mut warnings,
    )?;
    let bounds = bounds::ModelBounds::new(&scene, &nodes, &mesh_bounds)?;
    let rest_bounds = bounds.rest;
    let animations =
        animation::encode(&scene, ctx, &nodes, &instance_nodes, &bounds, &mut products)?;
    let clips = animations.iter().map(|animation| animation.clip).collect();
    let model = ModelAsset::with_animations(nodes, clips)
        .and_then(|model| model.with_primitive_lods(lods))
        .map_err(ImportError::adapter)?;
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
        material_slots,
        texture_slots,
        rig,
        lod0_triangles,
        rest_bounds,
    })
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

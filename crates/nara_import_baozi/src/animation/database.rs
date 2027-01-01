use super::{diagnostics, skeletal};
use crate::{
    BaoziImportSettings, ModelImportWarning, collect_baozi_diagnostics, geometry, gltf_diagnostics,
    preflight,
};
use baozi::Scene;
use nara_asset::{ImportContext, ImportError, ImportedProduct, NpakEntryKind};
use prepose::BulkTier;
use prepose_cook::{DatabaseBudget, DatabaseConfig, build_database, plan_database_budget};

/// Memory budget for planning a streaming `PDB0` pose database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoseDatabaseBudget {
    pub max_resident_bytes: usize,
}

/// Planned storage breakdown produced by `prepose_cook::plan_database_budget`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoseDatabasePlan {
    pub directory_bytes: usize,
    pub resident_bytes: usize,
    pub cold_bytes: usize,
    pub chunk_count: usize,
}

/// Streaming residency tier assigned to a `PBCK` bulk chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoseDatabaseChunkTier {
    Medium,
    Cold,
}

/// One cooked `PBCK` bulk chunk belonging to a [`CookedPoseDatabase`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CookedPoseDatabaseChunk {
    pub chunk_id: u32,
    pub tier: PoseDatabaseChunkTier,
    pub bytes: Vec<u8>,
}

/// Cooked `PDB0` streaming pose database, hot `PCLIP` anchors, `PBCK` bulk chunks, and diagnostics.
#[derive(Debug)]
pub struct CookedPoseDatabase {
    /// Primary `NpakEntryKind::PoseDatabase` (`PDB0`) product referencing all hot `PCLIP` products.
    pub database_product: ImportedProduct,
    /// Resident hot fallback `NpakEntryKind::SkeletalClip` (`PCLIP`) products in clip order.
    pub hot_clip_products: Vec<ImportedProduct>,
    /// Streamable `PBCK` bulk transform pages indexed by `chunk_id`.
    pub chunks: Vec<CookedPoseDatabaseChunk>,
    /// Budget plan when a [`PoseDatabaseBudget`] was supplied.
    pub plan: Option<PoseDatabasePlan>,
    pub hot_total_bytes: usize,
    pub cold_total_bytes: usize,
    pub full_standalone_bytes: usize,
    pub full_resident_max_ratio: f64,
    pub hot_fallback_max_mm: f64,
    pub warnings: Vec<ModelImportWarning>,
}

/// Cooks all animations in a glTF/GLB/VRM model into a `PDB0` (`NpakEntryKind::PoseDatabase`)
/// streaming database using `prepose-baozi` and `prepose-cook` (`plan_database_budget` +
/// `build_database`).
///
/// The decoded scene is conditioned once into `SceneSpace::WGPU` (`-Z` forward) by
/// `geometry::prepare` and passed directly to `prepose-baozi` without re-conditioning.
pub fn cook_pose_database(
    bytes: &[u8],
    ctx: &ImportContext<'_>,
    budget: Option<PoseDatabaseBudget>,
) -> Result<CookedPoseDatabase, ImportError> {
    let settings = BaoziImportSettings::read(ctx)?;
    let (outcome, preflight) = preflight::inspect(bytes, ctx, &settings)?;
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
    let prepared = geometry::prepare(report.scene, format, &mut warnings)?;
    cook_pose_database_from_scene(&prepared.scene, ctx, budget, vrm_lenient, warnings)
}

pub(crate) fn cook_pose_database_from_scene(
    scene: &Scene,
    ctx: &ImportContext<'_>,
    budget: Option<PoseDatabaseBudget>,
    lenient: bool,
    mut warnings: Vec<ModelImportWarning>,
) -> Result<CookedPoseDatabase, ImportError> {
    if scene.animations.is_empty() {
        return Err(ImportError::adapter(
            "pose database cooking requires at least one animation clip",
        ));
    }
    let pb_skeleton = skeletal::extract_skeleton(scene, lenient, &mut warnings)?;
    let extracted_clips = skeletal::extract_clips(scene, &pb_skeleton)?;
    let cook_cfg = skeletal::build_skeletal_cook_config(scene, &pb_skeleton);
    for clip in &extracted_clips {
        diagnostics::diagnose(&pb_skeleton, clip, &mut warnings);
    }

    let entries: Vec<_> = extracted_clips
        .iter()
        .map(|clip| (&pb_skeleton.raw, &clip.raw, &cook_cfg))
        .collect();

    let (db_config, plan) = if let Some(budget) = budget {
        let planned = plan_database_budget(
            &entries,
            &DatabaseBudget {
                max_resident_bytes: budget.max_resident_bytes,
            },
        )
        .map_err(ImportError::adapter)?;
        let summary = PoseDatabasePlan {
            directory_bytes: planned.directory_bytes,
            resident_bytes: planned.resident_bytes,
            cold_bytes: planned.cold_bytes,
            chunk_count: planned.chunk_count,
        };
        (planned.config, Some(summary))
    } else {
        (DatabaseConfig::default(), None)
    };

    let report = build_database(&entries, &db_config).map_err(ImportError::adapter)?;
    for (clip_index, diags) in report.diagnostics.iter().enumerate() {
        let clip_name = extracted_clips
            .get(clip_index)
            .and_then(|c| c.name.as_deref());
        diagnostics::push_cook_diagnostics(
            clip_index,
            clip_name,
            diags,
            cook_cfg.rebase_extreme_translations,
            &mut warnings,
        );
    }

    let mut hot_clip_products = Vec::with_capacity(report.hot_clips.len());
    let mut hot_deps = Vec::with_capacity(report.hot_clips.len());
    for (idx, hot_bytes) in report.hot_clips.into_iter().enumerate() {
        let hot_ref = ctx.named_subproduct(&format!("pose_database:hot:{idx}"))?;
        hot_deps.push(hot_ref);
        hot_clip_products.push(ImportedProduct::new(
            hot_ref,
            NpakEntryKind::SkeletalClip,
            hot_bytes,
            Vec::new(),
        ));
    }

    let db_ref = ctx.named_subproduct("pose_database:default")?;
    let database_product = ImportedProduct::new(
        db_ref,
        NpakEntryKind::PoseDatabase,
        report.database_header,
        hot_deps,
    );

    let chunks = report
        .chunks
        .into_iter()
        .map(|chunk| CookedPoseDatabaseChunk {
            chunk_id: chunk.chunk_id,
            tier: match chunk.tier {
                BulkTier::Medium => PoseDatabaseChunkTier::Medium,
                BulkTier::Cold => PoseDatabaseChunkTier::Cold,
            },
            bytes: chunk.bytes,
        })
        .collect();

    Ok(CookedPoseDatabase {
        database_product,
        hot_clip_products,
        chunks,
        plan,
        hot_total_bytes: report.hot_total_bytes,
        cold_total_bytes: report.cold_total_bytes,
        full_standalone_bytes: report.full_standalone_bytes,
        full_resident_max_ratio: report.full_resident_max_ratio,
        hot_fallback_max_mm: report.hot_fallback_max_mm,
        warnings,
    })
}

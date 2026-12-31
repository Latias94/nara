use std::path::Path;

use nara_asset::AssetProductRef;
use nara_core::{AssetId, ProjectWorkspaceLayout, fs::CanonicalPath};
use nara_manifest::{DeliveryAsset, ProjectDelivery, ProjectManifest};

use super::{
    CookOptions, CookPackLimits, CookPolicy, DeliveryError, DeliveryImporters, DeliveryReport,
    ImportCacheStats, SchemaPublication, assets, check_stop, default_importers,
    freshness::{CookInputs, CookReceipt},
    prepare, project_archive, segments, write_archive,
};
use crate::{
    cargo::BuildEvent,
    process::ProjectTrust,
    project::{AuthoringSession, read_manifest_config},
};

/// Bakes entry scenes and dependencies into `.nara/derived/cook/game.npak`,
/// `.nara/derived/cook/assets.manifest`, packs, `.nara/derived/cook/pso_manifest.json`, and
/// `.nara/derived/cook/pso_manifest.npso`.
/// Cook reads existing sidecars and writes derived project state. Trusted Cook may also
/// build and run the project's Schema exporter.
pub fn cook_project(
    project: &Path,
    trust: ProjectTrust,
    stop: impl FnMut() -> bool,
    emit: impl FnMut(BuildEvent),
) -> Result<DeliveryReport, DeliveryError> {
    cook_project_with_importers(project, trust, default_importers()?, stop, emit)
}

/// Bakes the project with explicit aggregate and per-segment payload budgets.
pub fn cook_project_with_limits(
    project: &Path,
    trust: ProjectTrust,
    limits: CookPackLimits,
    stop: impl FnMut() -> bool,
    emit: impl FnMut(BuildEvent),
) -> Result<DeliveryReport, DeliveryError> {
    cook_project_with_options(
        project,
        trust,
        CookOptions::default().with_limits(limits),
        default_importers()?,
        stop,
        emit,
    )
}

/// Bakes a project with the supplied stock and project-specific source importers.
pub fn cook_project_with_importers(
    project: &Path,
    trust: ProjectTrust,
    importers: impl Into<DeliveryImporters>,
    stop: impl FnMut() -> bool,
    emit: impl FnMut(BuildEvent),
) -> Result<DeliveryReport, DeliveryError> {
    cook_project_with_options(
        project,
        trust,
        CookOptions::default(),
        importers,
        stop,
        emit,
    )
}

/// Bakes a project with explicit [`CookOptions`] (including optional L2 Shared DDC) and importers.
pub fn cook_project_with_options(
    project: &Path,
    trust: ProjectTrust,
    options: CookOptions,
    importers: impl Into<DeliveryImporters>,
    stop: impl FnMut() -> bool,
    emit: impl FnMut(BuildEvent),
) -> Result<DeliveryReport, DeliveryError> {
    cook_project_with_cache_stats(project, trust, options, importers, stop, emit)
        .map(|(report, _)| report)
}

/// Like [`cook_project_with_options`], also returning L1/L2 [`ImportCacheStats`] telemetry.
pub fn cook_project_with_cache_stats(
    project: &Path,
    trust: ProjectTrust,
    options: CookOptions,
    importers: impl Into<DeliveryImporters>,
    stop: impl FnMut() -> bool,
    emit: impl FnMut(BuildEvent),
) -> Result<(DeliveryReport, ImportCacheStats), DeliveryError> {
    cook_with_policy(
        project,
        CookPolicy::new(trust, options),
        importers.into(),
        stop,
        emit,
    )
}

/// Builds one capture archive without publishing delivery products or caches.
pub fn cook_capture_archive(
    project: &Path,
    manifest: ProjectManifest,
    scene: AssetId,
    trust: ProjectTrust,
    mut stop: impl FnMut() -> bool,
    mut emit: impl FnMut(BuildEvent),
) -> Result<(tempfile::TempPath, Vec<crate::diagnostics::Diagnostic>), DeliveryError> {
    cook_capture_archive_inner(project, manifest, scene, trust, &mut stop, &mut emit)
}

fn cook_capture_archive_inner(
    project: &Path,
    mut manifest: ProjectManifest,
    scene: AssetId,
    trust: ProjectTrust,
    stop: &mut dyn FnMut() -> bool,
    emit: &mut dyn FnMut(BuildEvent),
) -> Result<(tempfile::TempPath, Vec<crate::diagnostics::Diagnostic>), DeliveryError> {
    let project = CanonicalPath::resolve_existing(project)?;
    let profile = manifest
        .delivery
        .get_or_insert_with(ProjectDelivery::default);
    profile.scenes = vec![DeliveryAsset::Id(scene)];
    let session = AuthoringSession::with_policy(&project, manifest, default_importers()?, trust)?;
    let manifest = session.manifest();
    let mut cooker = prepare(
        &session,
        None,
        CookPolicy {
            use_import_cache: false,
            discover_sources: false,
            schema_publication: SchemaPublication::None,
            ..trust.into()
        },
        stop,
        emit,
    )?;
    let profile = super::delivery_profile(manifest)?;
    let roots = cooker.resolve_roots(profile, stop)?;
    let pack = cooker.build_pack(&roots.scenes, &roots.assets, stop)?;
    check_stop(stop)?;
    let destination = std::env::temp_dir();
    super::archive_io::preflight(
        &destination,
        pack.archive_bytes(Some(AssetProductRef::primary(scene)), &[])?,
    )?;
    let archive = tempfile::Builder::new()
        .prefix("nara-shot-")
        .suffix(".npak")
        .tempfile_in(destination)?;
    write_archive(
        &pack,
        Some(AssetProductRef::primary(scene)),
        &[],
        archive.as_file(),
        assets::ArchiveKind::Standalone,
    )?;
    Ok((archive.into_temp_path(), cooker.scene_diagnostics()))
}

pub(super) fn cook_with_policy(
    project: &Path,
    policy: CookPolicy,
    importers: DeliveryImporters,
    mut stop: impl FnMut() -> bool,
    mut emit: impl FnMut(BuildEvent),
) -> Result<(DeliveryReport, ImportCacheStats), DeliveryError> {
    cook_with_policy_inner(project, policy, importers, &mut stop, &mut emit)
}

fn cook_with_policy_inner(
    project: &Path,
    policy: CookPolicy,
    importers: DeliveryImporters,
    stop: &mut dyn FnMut() -> bool,
    emit: &mut dyn FnMut(BuildEvent),
) -> Result<(DeliveryReport, ImportCacheStats), DeliveryError> {
    let project = CanonicalPath::resolve_existing(project)?;
    check_stop(stop)?;
    let session = AuthoringSession::with_policy(
        &project,
        read_manifest_config(&project)?,
        importers.importers,
        policy.trust,
    )?;
    let manifest = session.manifest();
    let profile = super::delivery_profile(manifest)?;
    let plan = super::ExportPlan::resolve(profile, policy.preset.as_deref(), None)?;
    let mut cooker = prepare(&session, Some(&plan), policy, stop, emit)?;
    cooker.contracts = importers.contracts;
    cooker.font_delivery = importers.font_delivery;
    let roots = cooker.resolve_roots(profile, stop)?;
    let mut inputs = CookInputs::default();
    let pack =
        cooker.build_pack_with_inputs(&roots.scenes, &roots.assets, Some(&mut inputs), stop)?;
    let state = ProjectWorkspaceLayout::new(&project).cook_dir();
    let archive = project_archive(&project);
    let (packs, bytes, digest) = segments::cook(
        &pack,
        &roots.scenes,
        &roots.boot_assets,
        &project,
        #[cfg(feature = "web-export")]
        (plan.target == super::ExportTarget::Web)
            .then(nara_asset::cooked::SegmentBudgetConfig::wasm_standard),
        CookReceipt::new(
            &manifest.paths.assets,
            Some(profile),
            &plan,
            cooker.catalog_fingerprint(),
            cooker.external_importer_fingerprints(),
            inputs,
        )?,
        stop,
    )?;
    let cache_stats = cooker.cache_stats();
    let mut report = cooker.report(
        archive,
        nara_asset::image::TexturePackageKind::NpakArchive,
        digest,
        None,
        bytes,
        pack.len(),
    );
    report.segmented = Some(packs.report(&state));
    report.diagnostics.extend(packs.cleanup_warning);
    Ok((report, cache_stats))
}

use std::{io, path::Path};
mod identity;

use crate::{
    diagnostics::{Diagnostic, DiagnosticSeverity},
    project::{AuthoringSession, CargoPackage, ProjectCheckError, resolve_delivery_asset},
    source::{IndexedAsset, Inspection},
};
use nara_asset::source::ProjectAssetSource;
use nara_asset::{
    AssetId, AssetMeta, AssetPathScope, AssetScanError, AssetScanReport, AssetSourcePath,
    ImportError, ImporterRegistry, NpakEntryKind, ProjectAssetDatabase,
};
use nara_asset_authoring::transaction::{
    AuthoringTransaction, TxBeforePublishHook, TxError, TxOp, TxPreCommitHook,
};

use nara_core::vfs::DirAssetSource;
use nara_manifest::ProjectManifest;

#[cfg(all(test, feature = "delivery"))]
#[path = "../tests/unit/check.rs"]
mod tests;

#[derive(Debug, Default, Clone, Copy)]
pub struct CheckOptions {
    pub fix_sidecars: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum CheckFixAction {
    CreateSidecar {
        path: String,
        asset_id: AssetId,
        importer: String,
    },
    RecoverRenamedSidecar {
        old_meta: String,
        new_meta: String,
        asset_id: AssetId,
    },
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SafeFixReport {
    pub transaction_id: Option<String>,
    pub dry_run: bool,
    pub applied: bool,
    pub actions: Vec<CheckFixAction>,
    pub affected_paths: Vec<String>,
    pub action: &'static str,
    pub diagnostics: Vec<Diagnostic>,
}

/// Build the same machine-applicable plan used for publication without taking a lease.
pub fn plan_safe_fixes(
    project_dir: &Path,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Vec<CheckFixAction>, ProjectCheckError> {
    Ok(apply_safe_fixes(project_dir, true, &mut |_| Ok(()), stop)?.actions)
}

pub fn apply_safe_fixes(
    project_dir: &Path,
    dry_run: bool,
    hook: &mut TxPreCommitHook<'_>,
    stop: &mut dyn FnMut() -> bool,
) -> Result<SafeFixReport, ProjectCheckError> {
    apply_safe_fixes_with_hooks(project_dir, dry_run, hook, &mut || Ok(()), stop)
}

pub fn apply_safe_fixes_with_hooks(
    project_dir: &Path,
    dry_run: bool,
    hook: &mut TxPreCommitHook<'_>,
    before_publish: &mut TxBeforePublishHook<'_>,
    stop: &mut dyn FnMut() -> bool,
) -> Result<SafeFixReport, ProjectCheckError> {
    if stop() {
        return Err(crate::source::Cancelled.into());
    }
    let session = AuthoringSession::open_metadata_only(project_dir)?;
    let scan = session.scan()?;
    fix_scan(&session, &scan, dry_run, hook, before_publish, stop)
}

fn fix_scan(
    session: &AuthoringSession,
    scan: &AssetScanReport,
    dry_run: bool,
    hook: &mut TxPreCommitHook<'_>,
    before_publish: &mut TxBeforePublishHook<'_>,
    stop: &mut dyn FnMut() -> bool,
) -> Result<SafeFixReport, ProjectCheckError> {
    let project = session.project();
    let map = |e| tx_project_error(project, e);
    let mut tx = AuthoringTransaction::new(project).map_err(map)?;
    let mut actions = vec![];
    let mut diagnostics = scan.errors.iter().map(Diagnostic::from).collect::<Vec<_>>();
    identity::analyze(
        project,
        session.asset_root(),
        scan,
        session.importers(),
        &mut diagnostics,
        stop,
    )?;
    // Any orphan could belong to a missing source. A historical cache hit cannot
    // establish ownership, so leave the entire inventory for manual review.
    let consistent = !session.external_importers_skipped()
        && scan.errors.iter().all(|e| {
            matches!(
                e,
                AssetScanError::MissingSidecar { .. }
                    | AssetScanError::AmbiguousImporter { .. }
                    | AssetScanError::UnsupportedDiscovery { .. }
            )
        });

    for error in &scan.errors {
        if stop() {
            return Err(crate::source::Cancelled.into());
        }
        let AssetScanError::MissingSidecar { path } = error else {
            continue;
        };
        if !consistent {
            continue;
        }
        let new_meta = path.meta_path();
        let importer = match session.importers().classify_for_discovery(path) {
            Some(nara_asset::SuffixClassification::Importer { importer, .. }) => importer,
            None => nara_asset::RAW_IMPORTER,
            _ => continue,
        };
        let mut input = tx
            .open_input(path.as_str())
            .map_err(map)?
            .ok_or_else(|| map(TxError::Conflict(path.to_string())))?;
        let digest = nara_core::fs::journal::hash_file(&mut input).map_err(|e| map(e.into()))?;
        tx.expect_digest(path.as_str(), Some(digest.into()));
        let asset_id = crate::asset_ops::fresh_id().map_err(|e| map(e.into()))?;
        let meta = AssetMeta::generated(asset_id, importer)
            .map_err(|e| map(io::Error::other(e).into()))?;
        tx.push(TxOp::WriteFile {
            rel_path: new_meta.clone(),
            bytes: meta.as_ron().as_bytes().to_vec(),
            overwrite: false,
        });
        actions.push(CheckFixAction::CreateSidecar {
            path: new_meta,
            asset_id,
            importer: importer.into(),
        });
    }
    if stop() {
        return Err(crate::source::Cancelled.into());
    }
    let (transaction_id, affected_paths) = if dry_run {
        (None, tx.preflight(&mut |_| Ok(())).map_err(map)?)
    } else {
        let result = tx.commit_with_hooks(
            &mut |paths| {
                hook(paths)?;
                if stop() {
                    return Err(TxError::Io(io::ErrorKind::Interrupted.into()));
                }
                let conflict = || {
                    TxError::Conflict(
                        "project asset inventory changed before commit; retry check --fix".into(),
                    )
                };
                let current = session.scan().map_err(|_| conflict())?;
                if !same_inventory(scan, &current) {
                    return Err(conflict());
                }
                Ok(())
            },
            before_publish,
        );
        if matches!(&result, Err(TxError::Io(e)) if e.kind() == io::ErrorKind::Interrupted) {
            return Err(crate::source::Cancelled.into());
        }
        let report = result.map_err(map)?;
        (
            (!report.transaction_id.is_empty()).then_some(report.transaction_id),
            report.affected_paths,
        )
    };
    diagnostics.retain(|d| {
        !actions.iter().any(|a| match a {
            CheckFixAction::CreateSidecar { path, .. } => {
                d.path.as_deref() == path.strip_suffix(".meta")
            }
            CheckFixAction::RecoverRenamedSidecar {
                old_meta, new_meta, ..
            } => {
                d.path.as_deref() == Some(old_meta.as_str())
                    || d.path.as_deref() == new_meta.strip_suffix(".meta")
            }
        })
    });
    Ok(SafeFixReport {
        transaction_id,
        action: "check_fix",
        dry_run,
        applied: !dry_run && !actions.is_empty(),
        actions,
        affected_paths,
        diagnostics,
    })
}

fn same_inventory(a: &AssetScanReport, b: &AssetScanReport) -> bool {
    a.errors
        .iter()
        .map(ToString::to_string)
        .eq(b.errors.iter().map(ToString::to_string))
        && a.database
            .records()
            .map(|r| (r, a.byte_size(r.path())))
            .eq(b.database.records().map(|r| (r, b.byte_size(r.path()))))
}

/// Recover the structured journal cause retained by the project error adapter.
pub fn fix_transaction_error(error: &ProjectCheckError) -> Option<&TxError> {
    let ProjectCheckError::Assets(AssetScanError::Io { source, .. }) = error else {
        return None;
    };
    source.get_ref()?.downcast_ref()
}

fn tx_project_error(project_dir: &Path, error: TxError) -> ProjectCheckError {
    ProjectCheckError::Assets(AssetScanError::Io {
        operation: "apply authoring transaction",
        path: project_dir.to_owned(),
        source: io::Error::other(error),
    })
}

/// Checks project manifests and reports rejected asset entries without changing the project.
pub fn check_project(project_dir: &Path) -> Result<Vec<Diagnostic>, ProjectCheckError> {
    check_project_with_options(project_dir, CheckOptions::default())
}

/// Checks project data without running project code. Sidecar discovery requires explicit opt-in.
pub fn check_project_with_options(
    project_dir: &Path,
    options: CheckOptions,
) -> Result<Vec<Diagnostic>, ProjectCheckError> {
    check_project_interruptible(project_dir, options, &mut || false)
}

pub fn check_project_interruptible(
    project_dir: &Path,
    options: CheckOptions,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Vec<Diagnostic>, ProjectCheckError> {
    check_project_with_observer(project_dir, options, stop, |_| {})
}

/// Notify the caller at commit, before a later rescan or diagnostic can fail.
pub fn check_project_with_observer(
    project_dir: &Path,
    options: CheckOptions,
    stop: &mut dyn FnMut() -> bool,
    committed: impl FnOnce(&SafeFixReport),
) -> Result<Vec<Diagnostic>, ProjectCheckError> {
    if stop() {
        return Err(crate::source::Cancelled.into());
    }
    let session = AuthoringSession::open_metadata_only(project_dir)?;
    let manifest = session.manifest();
    CargoPackage::read(project_dir)?;
    let root = session.asset_root();
    let before = session.scan()?;
    let mut diagnostics = Vec::new();
    if stop() {
        return Err(crate::source::Cancelled.into());
    }
    let scan = if options.fix_sidecars {
        let mut hook = |_: &[String]| Ok(());
        let fix_report = fix_scan(&session, &before, false, &mut hook, &mut || Ok(()), stop)?;
        committed(&fix_report);
        diagnostics.extend(fix_report.actions.iter().map(|action| match action {
            CheckFixAction::CreateSidecar { path, asset_id, .. } => {
                let mut diagnostic = Diagnostic::new(
                    "nara.assets.sidecar_created",
                    DiagnosticSeverity::Info,
                    "assets",
                    format!("{path} now records UUID {asset_id}"),
                )
                .at_path(path.clone());
                diagnostic.asset_id = Some(*asset_id);
                diagnostic
            }
            CheckFixAction::RecoverRenamedSidecar {
                new_meta, asset_id, ..
            } => {
                let mut diagnostic = Diagnostic::new(
                    "nara.assets.sidecar_recovered",
                    DiagnosticSeverity::Info,
                    "assets",
                    format!("{new_meta} recovered with UUID {asset_id}"),
                )
                .at_path(new_meta.clone());
                diagnostic.asset_id = Some(*asset_id);
                diagnostic
            }
        }));
        session.scan()?
    } else {
        before
    };
    diagnostics.extend(check_assets(
        project_dir,
        manifest,
        root,
        &scan,
        session.importers(),
        stop,
    )?);
    if let Some(profile) = &manifest.delivery {
        let index = Inspection::from_scan(&session, scan);
        let catalog = crate::source::inspection_catalog(project_dir, &mut diagnostics);
        if let Err(error) = &catalog {
            diagnostics.extend_from_slice(error.diagnostics());
        }
        let closure = index.inspect_dependencies(
            Some(profile),
            &[],
            catalog.as_deref().ok(),
            crate::source::InspectionMode::Validate,
            stop,
        )?;
        crate::source::DeliveryDependencyReport::retain_inventory_diagnostics(
            &closure.scenes,
            &mut diagnostics,
        );
        append_delivery_diagnostics(&mut diagnostics, closure.diagnostics);
        let mut seen = std::collections::BTreeSet::new();
        diagnostics.retain(|entry| seen.insert(entry.clone()));
    }
    if stop() {
        return Err(crate::source::Cancelled.into());
    }
    Ok(diagnostics)
}

fn append_delivery_diagnostics(diagnostics: &mut Vec<Diagnostic>, delivery: Vec<Diagnostic>) {
    #[cfg(feature = "delivery")]
    let validated: std::collections::BTreeMap<_, _> = diagnostics
        .iter()
        .enumerate()
        .filter(|(_, entry)| {
            entry.severity == DiagnosticSeverity::Error && entry.asset_id.is_some()
        })
        .map(|(index, entry)| {
            (
                (entry.asset_id, entry.path.clone(), entry.code.clone()),
                index,
            )
        })
        .collect();
    for entry in delivery {
        #[cfg(feature = "delivery")]
        // Dependency wrappers retain the diagnostic code of their source.
        if entry.severity == DiagnosticSeverity::Error
            && let Some(&index) =
                validated.get(&(entry.asset_id, entry.path.clone(), entry.code.clone()))
        {
            if !entry.dependency_chain.is_empty() {
                diagnostics[index] = diagnostics[index]
                    .clone()
                    .with_dependency_chain(&entry.dependency_chain);
            }
            continue;
        }
        diagnostics.push(entry);
    }
}

/// Importers used when checking a read-only project inventory.
pub fn inspection_importers() -> Result<ImporterRegistry, ImportError> {
    let mut importers = ImporterRegistry::new();
    nara_asset::heightfield::register_heightfield_importer(&mut importers)?;
    Ok(importers)
}

/// Checks a project's sources and delivery selections from an existing asset scan.
pub fn check_inventory(
    project: &Path,
    manifest: &ProjectManifest,
    index: &Inspection,
    importers: &ImporterRegistry,
) -> Result<Vec<Diagnostic>, ProjectCheckError> {
    check_inventory_interruptible(project, manifest, index, importers, &mut || false)
}

pub fn is_scene_or_prefab_path(path: &str) -> bool {
    let base = path.strip_suffix(".meta").unwrap_or(path);
    matches!(
        nara_asset::classify_authoring_filename(base),
        Some(nara_asset::SuffixClassification::Importer {
            importer: "nara.scene" | "nara.prefab",
            ..
        })
    )
}

pub fn check_inventory_interruptible(
    project: &Path,
    manifest: &ProjectManifest,
    index: &Inspection,
    importers: &ImporterRegistry,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Vec<Diagnostic>, ProjectCheckError> {
    check_assets(
        project,
        manifest,
        index.asset_root(),
        index.scan_report(),
        importers,
        stop,
    )
}

/// Shader checks cover every shader product and the offline VFX graph compiler.
pub fn is_shader_importer(importer: &str) -> bool {
    importer == nara_asset::VFX_GRAPH_IMPORTER
        || nara_asset::authoring_importer_primary_kind(importer)
            .is_some_and(NpakEntryKind::is_shader)
}

/// Validates authored Fret UI documents (resolving multi-file project imports and atlases)
/// and shader assets using an existing metadata-only `AuthoringSession` + `Inspection` snapshot.
pub fn check_project_sources_interruptible(
    session: &AuthoringSession,
    index: &Inspection,
    include_ui: bool,
    include_shaders: bool,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Vec<Diagnostic>, ProjectCheckError> {
    use nara_core::vfs::{VfsPath, read_bounded};

    let mut diagnostics = Vec::new();
    let directory =
        DirAssetSource::new(session.project()).map_err(|source| AssetScanError::Io {
            operation: "open project directory",
            path: session.project().to_owned(),
            source,
        })?;
    let read_project_bytes = |rel: &str| -> std::io::Result<Option<Vec<u8>>> {
        let Ok(vfs) = VfsPath::new(rel) else {
            return Ok(None);
        };
        match directory.open(&vfs) {
            Ok(mut file) => read_bounded(&mut file, 16 * 1024 * 1024).map(Some),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    };
    let check_fret = |path: &str, bytes: &[u8], out: &mut Vec<Diagnostic>| {
        #[cfg(feature = "delivery")]
        {
            use crate::diagnostics::{Applicability, DiagnosticSpan};
            use nara_ui::authoring::{FretDiagnosticSeverity, check_fret_project_source};
            let (entries, read_error) = check_fret_project_source(path, bytes, read_project_bytes);
            if let Some(error) = read_error {
                out.push(
                    Diagnostic::error("nara.import.dependency_io", "ui", error.to_string())
                        .at_path(path),
                );
            }
            for entry in entries {
                let severity = match entry.severity {
                    FretDiagnosticSeverity::Warning => DiagnosticSeverity::Warning,
                    FretDiagnosticSeverity::Error => DiagnosticSeverity::Error,
                };
                let span_path = if entry.path.is_empty() {
                    path.to_owned()
                } else {
                    entry.path
                };
                let mut diag = Diagnostic::new(
                    format!("nara.ui.fret.{}", entry.code),
                    severity,
                    "ui",
                    entry.message,
                )
                .with_primary_span(DiagnosticSpan {
                    path: span_path,
                    line: entry.line,
                    column: entry.column,
                    end_line: entry.end_line,
                    end_column: entry.end_column,
                    label: None,
                })
                .with_doc_ref("nara find fret");
                if let Some(suggestion) = entry.suggestion {
                    diag = diag.with_fix(Applicability::MaybeIncorrect, suggestion);
                }
                out.push(diag);
            }
        }
        #[cfg(not(feature = "delivery"))]
        {
            let _ = (path, bytes, out);
        }
    };

    // Uncataloged Fret sources (missing sidecar) still get single-pass validation.
    for diag in index.diagnostics() {
        if stop() {
            return Err(crate::source::Cancelled.into());
        }
        let Some(path) = diag.path.as_deref() else {
            continue;
        };
        let Ok(asset) = AssetSourcePath::new(path.trim_end_matches(".meta")) else {
            continue;
        };
        let Some(importer) = session.importers().importer_for_path(&asset) else {
            continue;
        };
        if include_ui && importer == "nara.fret" && diag.code == "nara.assets.missing_sidecar" {
            match read_project_bytes(path) {
                Ok(Some(bytes)) => check_fret(path, &bytes, &mut diagnostics),
                Ok(None) => {}
                Err(error) => diagnostics
                    .push(Diagnostic::error("nara.ui.read", "ui", error.to_string()).at_path(path)),
            }
        }
    }

    let source = index.source();
    let mut shaders = Vec::new();
    for asset in index
        .scan_report()
        .database
        .records()
        .filter_map(IndexedAsset::new)
    {
        if stop() {
            return Err(crate::source::Cancelled.into());
        }
        match asset.meta().importer() {
            "nara.fret" if include_ui => match asset.read(&source, 16 * 1024 * 1024) {
                Ok(bytes) => {
                    let mut fret_diags = Vec::new();
                    check_fret(asset.path(), &bytes, &mut fret_diags);
                    for mut diag in fret_diags {
                        if diag.path.is_none() {
                            diag = diag.at_path(asset.path());
                        }
                        diag.asset_id = Some(asset.id());
                        diagnostics.push(diag);
                    }
                }
                Err(error) => diagnostics.push(asset.locate(Diagnostic::error(
                    "nara.ui.read",
                    "ui",
                    error.to_string(),
                ))),
            },
            id if include_shaders && is_shader_importer(id) => shaders.push(asset),
            _ => {}
        }
    }
    if !shaders.is_empty() {
        let catalog = crate::source::inspection_catalog_with_cache(None).map_err(|error| {
            AssetScanError::Io {
                operation: "load inspection catalog",
                path: session.project().to_owned(),
                source: std::io::Error::other(error.to_string()),
            }
        })?;
        let report = index.inspect_dependencies(
            None,
            &shaders,
            Some(&catalog),
            crate::source::InspectionMode::Validate,
            stop,
        )?;
        diagnostics.extend(report.diagnostics);
    }
    Ok(diagnostics)
}

fn check_assets(
    project_dir: &Path,
    manifest: &ProjectManifest,
    root: &AssetSourcePath,
    scan: &AssetScanReport,
    importers: &ImporterRegistry,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Vec<Diagnostic>, ProjectCheckError> {
    let mut cancelled = false;
    let mut stop = || {
        cancelled = cancelled || stop();
        cancelled
    };
    let database = &scan.database;
    let mut diagnostics = scan.errors.iter().map(Diagnostic::from).collect::<Vec<_>>();
    identity::analyze(
        project_dir,
        root,
        scan,
        importers,
        &mut diagnostics,
        &mut stop,
    )?;
    #[cfg(not(feature = "baozi-importer"))]
    for record in database.records().filter(|record| {
        record.meta().is_some_and(|meta| {
            // An empty tuple accepts whitespace and comments inside the parentheses.
            meta.importer() == nara_asset::MODEL_IMPORTER && meta.settings::<[(); 0]>().is_err()
        })
    }) {
        if stop() {
            return Err(crate::source::Cancelled.into());
        }
        let path = record.path();
        let mut diagnostic = Diagnostic::error(
            "nara.import.baozi_unavailable", "import",
            format!("validating custom Baozi sidecar settings for {path} requires the baozi-importer feature"),
        ).at_path(path.to_string());
        diagnostic.asset_id = Some(record.stable_id());
        diagnostics.push(diagnostic);
    }
    #[cfg(feature = "baozi-importer")]
    diagnostics.extend(crate::source::check_model_settings(
        project_dir,
        root,
        database,
        &mut stop,
    )?);
    diagnostics.extend(crate::heightfield::check_sources(
        project_dir,
        root,
        database,
        importers,
        &mut stop,
    )?);
    diagnostics.extend(check_tabular_sources(project_dir, database, &mut stop)?);
    if let Some(profile) = &manifest.delivery {
        let scope = AssetPathScope::under(root.clone());
        for (field, assets) in [
            ("scenes", &profile.scenes),
            ("assets", &profile.assets),
            ("boot_assets", &profile.boot_assets),
        ] {
            diagnostics.extend(assets.iter().take_while(|_| !stop()).filter_map(|asset| {
                let id = match resolve_delivery_asset(database, &scope, field, asset) {
                    Ok(id) => id,
                    Err(error) => return Some(Diagnostic::from(&error)),
                };
                if field != "scenes" {
                    return None;
                }
                let record = database.record_for_stable_id(id)?;
                let importer = record.meta()?.importer();
                let kind = nara_asset::authoring_importer_primary_kind(importer);
                let no_scene = importer == nara_asset::SHADER_LIB_IMPORTER
                    || kind.is_some_and(|kind| kind != NpakEntryKind::Scene)
                    || crate::tabular::TabularFormat::for_importer(importer).is_some();
                no_scene.then(|| {
                    let mut diagnostic = Diagnostic::error(
                        "nara.manifest.wrong_scene_kind", "manifest",
                        format!("[delivery] scenes expects a Scene product, but '{asset}' uses importer '{importer}'"),
                    ).at_path(record.path().to_string());
                    diagnostic.asset_id = Some(id);
                    diagnostic
                })
            }));
        }
    }
    if stop() {
        return Err(crate::source::Cancelled.into());
    }
    Ok(diagnostics)
}

fn check_tabular_sources(
    project: &Path,
    database: &ProjectAssetDatabase,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Vec<Diagnostic>, ProjectCheckError> {
    use crate::tabular::TabularFormat;

    let mut assets = database
        .records()
        .filter_map(IndexedAsset::new)
        .filter_map(|asset| Some((asset, TabularFormat::for_importer(asset.meta().importer())?)))
        .peekable();
    if assets.peek().is_none() {
        return Ok(Vec::new());
    }
    let directory = DirAssetSource::new(project).map_err(|source| AssetScanError::Io {
        operation: "open project directory",
        path: project.to_owned(),
        source,
    })?;
    let source = ProjectAssetSource::new(&directory, database);
    Ok(assets
        .take_while(|_| !stop())
        .filter_map(|(asset, format)| {
            let result = asset
                .read(&source, format.source_limit() as u64)
                .map_err(|error| error.to_string())
                .and_then(|bytes| {
                    format
                        .validate(&bytes, asset.meta())
                        .map_err(|error| error.to_string())
                });
            result.err().map(|message| {
                asset.locate(Diagnostic::error("nara.import.tabular", "import", message))
            })
        })
        .collect())
}

use std::path::Path;

use crate::{
    diagnostics::{Diagnostic, DiagnosticSeverity},
    project::{AuthoringSession, CargoPackage, ProjectCheckError, resolve_delivery_asset},
    source::{IndexedAsset, Inspection},
};
use nara_asset::source::ProjectAssetSource;
use nara_asset::{
    AssetPathScope, AssetScanError, AssetScanReport, AssetSourcePath, ImportError,
    ImporterRegistry, NpakEntryKind, ProjectAssetDatabase,
};
use nara_core::vfs::DirAssetSource;
use nara_manifest::ProjectManifest;

#[cfg(test)]
#[path = "../tests/unit/check.rs"]
mod tests;

#[derive(Debug, Default, Clone, Copy)]
pub struct CheckOptions {
    pub fix_sidecars: bool,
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
    if stop() {
        return Err(crate::source::Cancelled.into());
    }
    let session = AuthoringSession::open(project_dir)?;
    let manifest = session.manifest();
    CargoPackage::read(project_dir)?;
    let root = session.asset_root();
    let before = session.scan()?;
    let mut diagnostics = Vec::new();
    if stop() {
        return Err(crate::source::Cancelled.into());
    }
    let scan = if options.fix_sidecars {
        let scan = ProjectAssetDatabase::discover_sidecars(
            project_dir,
            std::slice::from_ref(root),
            session.scan_options(),
            session.importers(),
        )?;
        diagnostics.extend(scan.database.records().filter_map(|record| {
            let path = record.path();
            if before.database.record_for_path(path).is_some() {
                return None;
            }
            let id = record.stable_id();
            let sidecar = format!("{path}.meta");
            let mut diagnostic = Diagnostic::new(
                "nara.assets.sidecar_created",
                DiagnosticSeverity::Info,
                "assets",
                format!("{sidecar} now records UUID {id}"),
            )
            .at_path(sidecar);
            diagnostic.asset_id = Some(id);
            Some(diagnostic)
        }));
        scan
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

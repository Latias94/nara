//! Read-only project asset inventory, bounded source reads, and Schema lookup.

use nara_asset::cook::hash;
use std::{borrow::Cow, collections::BTreeMap, fmt::Display, io, path::Path};

use nara_asset::{
    AssetMeta, AssetPathScope, AssetRecord, AssetScanReport, AssetSourcePath, BAKED_SCENE_IMPORTER,
    source::ProjectAssetSource,
};
#[cfg(feature = "baozi-importer")]
use nara_asset::{
    AssetScanError, ImportContext, ImportDependencyIo, MODEL_IMPORTER, ProjectAssetDatabase,
};
use nara_core::{AssetId, vfs::DirAssetSource};
#[cfg(feature = "baozi-importer")]
use nara_import_baozi::{BaoziImportSettings, ModelImportReport, ModelImportWarning};
use nara_manifest::{DeliveryAsset, ProjectManifest};
use nara_reflect::ComponentSchemaCatalog;
use thiserror::Error;

use crate::{
    baked_scene::{DeliveryScene, SceneFiles, SceneFreshness},
    diagnostics::Diagnostic,
    project::{
        AssetSelection, AuthoringSession, ProjectCheckError, resolve_delivery_asset, select_asset,
    },
    schema::{SCHEMA_CACHE_PATH, builtin_scene_catalog, read_schema_cache, scene_schema_refs},
};

mod documents;
mod scene;

mod scene_code {
    pub(super) const BAKED_PROVENANCE: &str = "nara.scene.baked_provenance";
    pub(super) const EXPANSION_SCHEMA: &str = "nara.scene.expansion_schema";
    pub(super) const INVALID_UTF8: &str = "nara.scene.invalid_utf8";
    pub(super) const MISSING_PREFAB: &str = "nara.scene.missing_prefab";
    pub(super) const READ: &str = "nara.scene.read";
    pub(super) const STALE_SOURCE: &str = "nara.scene.stale_source";
    pub(super) const WRONG_IMPORTER: &str = "nara.scene.wrong_importer";
    pub(super) const WRONG_PREFAB_IMPORTER: &str = "nara.scene.wrong_prefab_importer";
}

pub use crate::heightfield::import_heightfield;
pub use documents::{
    load_prefab, load_prefab_with_digest, read_scene_document, read_scene_document_with_digest,
};
pub(crate) use scene::baked_scene_settings;
pub use scene::{
    SceneProvenance, SceneSelection, baked_scene_id, baked_scene_provenance,
    resolve_scene_selection,
};

#[derive(serde::Deserialize)]
pub(crate) struct BakedSceneSettings {
    pub(crate) authored_scene: AssetId,
    #[serde(default)]
    pub(crate) freshness: bool,
}

#[derive(Clone, Debug, Error)]
#[error("{}", .diagnostics[0].message)]
pub struct InspectError {
    cancelled: bool,
    diagnostics: Vec<Diagnostic>,
}

impl InspectError {
    pub fn is_cancelled(&self) -> bool {
        self.cancelled
    }
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    pub fn at_asset(self, asset: IndexedAsset<'_>) -> Self {
        Self {
            cancelled: self.cancelled,
            diagnostics: self
                .diagnostics
                .into_iter()
                .map(|diagnostic| asset.locate(diagnostic))
                .collect(),
        }
    }

    pub fn with_context(mut self, extra: Vec<Diagnostic>) -> Self {
        self.diagnostics.extend(extra);
        self
    }
}

impl From<Diagnostic> for InspectError {
    fn from(diagnostic: Diagnostic) -> Self {
        Self {
            cancelled: false,
            diagnostics: vec![diagnostic],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("delivery inspection cancelled")]
pub struct Cancelled;

/// Browsing can skip binary leaf codecs. Checks and static verification must validate products.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InspectionMode {
    MetadataOnly,
    Validate,
}

impl From<Cancelled> for InspectError {
    fn from(_: Cancelled) -> Self {
        Self {
            cancelled: true,
            diagnostics: vec![Diagnostic::error(
                "nara.inspect.cancelled",
                "assets",
                "Inspection was cancelled",
            )],
        }
    }
}

pub struct Inspection {
    #[cfg(feature = "delivery")]
    import_target: String,
    #[cfg(feature = "delivery")]
    pub(crate) metadata_only: bool,
    #[cfg(feature = "delivery")]
    pub(crate) contracts: Option<crate::ProductContractRegistry>,
    #[cfg(feature = "delivery")]
    pub(crate) importers: std::sync::Arc<nara_asset::ImporterRegistry>,
    #[cfg(feature = "delivery")]
    pub(crate) tools: crate::external_importer::ToolRun,
    directory: DirAssetSource,
    scan: AssetScanReport,
    asset_root: AssetSourcePath,
    document_hashes: BTreeMap<AssetId, Result<hash::Hash, InspectError>>,
}

/// The effective delivery scene statuses and diagnostics from a read-only product walk.
#[derive(Default)]
pub struct DeliveryDependencyReport {
    pub scenes: Vec<DeliveryScene>,
    pub diagnostics: Vec<Diagnostic>,
}

impl DeliveryDependencyReport {
    /// Suppresses the retired sidecar of an intact pinned scene whose authoring file was removed.
    pub fn retain_inventory_diagnostics(
        scenes: &[DeliveryScene],
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let retired: std::collections::BTreeSet<_> = scenes
            .iter()
            .filter(|scene| {
                scene.freshness == SceneFreshness::Pinned && scene.source_digest.is_none()
            })
            .map(|scene| scene.authored_scene_path.as_str())
            .collect();
        diagnostics.retain(|diagnostic| {
            diagnostic.code != "nara.assets.orphan_sidecar"
                || diagnostic
                    .path
                    .as_deref()
                    .and_then(|path| path.strip_suffix(".meta"))
                    .is_none_or(|path| !retired.contains(path))
        });
    }
}

impl Inspection {
    /// Check custom host readers during dependency inspection.
    #[cfg(feature = "delivery")]
    #[must_use]
    pub fn with_product_contracts(mut self, contracts: crate::ProductContractRegistry) -> Self {
        self.contracts = Some(contracts);
        self
    }

    pub(crate) fn from_scan(session: &AuthoringSession, scan: AssetScanReport) -> Self {
        Self {
            #[cfg(feature = "delivery")]
            contracts: None,
            #[cfg(feature = "delivery")]
            metadata_only: session.is_metadata_only(),
            #[cfg(feature = "delivery")]
            import_target: session
                .manifest()
                .delivery
                .as_ref()
                .and_then(|d| crate::delivery::ExportPlan::resolve(d, None, None).ok())
                .map_or_else(nara_asset::cook::host_import_target, |plan| {
                    plan.import_target
                }),
            directory: session.directory().clone(),
            asset_root: session.asset_root().clone(),
            #[cfg(feature = "delivery")]
            importers: session.importers.clone(),
            #[cfg(feature = "delivery")]
            tools: session.tools.clone(),
            scan,
            document_hashes: BTreeMap::new(),
        }
    }

    #[cfg(feature = "delivery")]
    pub(crate) fn directory(&self) -> &DirAssetSource {
        &self.directory
    }

    #[cfg(feature = "delivery")]
    pub(crate) fn document_hashes(&self) -> &BTreeMap<AssetId, Result<hash::Hash, InspectError>> {
        &self.document_hashes
    }

    pub fn asset_root(&self) -> &AssetSourcePath {
        &self.asset_root
    }

    pub fn scan_report(&self) -> &AssetScanReport {
        &self.scan
    }

    pub fn open(project_dir: &Path) -> Result<Self, InspectError> {
        AuthoringSession::open(project_dir)
            .map_err(|error| Diagnostic::from(&error))?
            .inspect()
    }

    /// Opens a read-only project index without registering or executing external importers.
    pub fn open_metadata_only(project_dir: &Path) -> Result<Self, InspectError> {
        AuthoringSession::open_metadata_only(project_dir)
            .map_err(|error| Diagnostic::from(&error))?
            .inspect()
    }

    pub fn scan(project_dir: &Path, manifest: &ProjectManifest) -> Result<Self, InspectError> {
        AuthoringSession::from_manifest(project_dir, manifest.clone())
            .map_err(|error| Diagnostic::from(&error))?
            .inspect()
    }

    pub fn record_for_id(&self, id: AssetId) -> Option<&AssetRecord> {
        self.scan.database.record_for_stable_id(id)
    }

    pub fn indexed_asset<'a>(&self, record: &'a AssetRecord) -> Option<IndexedAsset<'a>> {
        self.scan.byte_size(record.path())?;
        IndexedAsset::new(record)
    }

    pub fn resolve(&self, target: &str) -> Result<IndexedAsset<'_>, InspectError> {
        self.resolve_with_options(target, true)
    }

    pub fn resolve_scoped(&self, target: &str) -> Result<IndexedAsset<'_>, InspectError> {
        self.resolve_with_options(target, false)
    }

    /// Resolves a configured delivery entry with the same scope and diagnostics as Cook.
    pub fn resolve_delivery(
        &self,
        field: &'static str,
        entry: &DeliveryAsset,
    ) -> Result<IndexedAsset<'_>, InspectError> {
        let scope = AssetPathScope::under(self.asset_root.clone());
        let id = resolve_delivery_asset(&self.scan.database, &scope, field, entry)
            .map_err(|error| Diagnostic::from(&error))?;
        self.record_for_id(id)
            .and_then(|record| self.indexed_asset(record))
            .ok_or_else(|| {
                Diagnostic::from(&ProjectCheckError::UnknownDeliveryAsset {
                    field,
                    reference: entry.clone(),
                })
                .into()
            })
    }

    fn resolve_with_options(
        &self,
        target: &str,
        include_unrelated: bool,
    ) -> Result<IndexedAsset<'_>, InspectError> {
        let selector = target.parse::<DeliveryAsset>().map_err(|error| {
            Diagnostic::error("nara.inspect.invalid_target", "assets", error.to_string())
                .at_path(target)
        })?;
        let scope = AssetPathScope::under(self.asset_root.clone());
        let selection = select_asset(&self.scan.database, &scope, &selector);
        let mut missing = Diagnostic::error(
            "nara.inspect.asset_not_found",
            "assets",
            format!("no unambiguous asset matches {target:?}"),
        );
        match selection {
            AssetSelection::Unique(record) => {
                if let Some(asset) = self.indexed_asset(record) {
                    return Ok(asset);
                }
            }
            AssetSelection::Ambiguous { root, scoped } => {
                return Err(Diagnostic::error(
                    "nara.manifest.ambiguous_delivery_path",
                    "assets",
                    format!(
                        "path '{target}' matches '{}' ({}) and '{}' ({}). Use the intended UUID",
                        root.path(),
                        root.stable_id(),
                        scoped.path(),
                        scoped.stable_id()
                    ),
                )
                .at_path(target)
                .into());
            }
            AssetSelection::Missing => {}
        }
        let context = match selector {
            DeliveryAsset::Id(id) => {
                missing.asset_id = Some(id);
                self.diagnostics()
                    .into_iter()
                    .filter(|diagnostic| include_unrelated || diagnostic.asset_id == Some(id))
                    .collect()
            }
            DeliveryAsset::Path(path) => {
                missing = missing.at_path(target);
                if include_unrelated {
                    self.diagnostics()
                } else {
                    let mut diagnostics = self.path_diagnostics(&path);
                    diagnostics.extend(self.path_diagnostics(&self.asset_root.joined(&path)));
                    diagnostics.sort_unstable();
                    diagnostics.dedup();
                    diagnostics
                }
            }
        };
        Err(InspectError::from(missing).with_context(context))
    }

    /// Reports delivery provenance without requiring the authored source of a pinned bake.
    pub fn delivery_scene(
        &self,
        asset: IndexedAsset<'_>,
        pinned_baked_scenes: &[AssetId],
        catalog: Option<&ComponentSchemaCatalog>,
    ) -> Result<DeliveryScene, InspectError> {
        self.delivery_scene_interruptible(asset, pinned_baked_scenes, catalog, &mut || false)
    }

    pub fn delivery_scene_interruptible(
        &self,
        asset: IndexedAsset<'_>,
        pinned_baked_scenes: &[AssetId],
        catalog: Option<&ComponentSchemaCatalog>,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<DeliveryScene, InspectError> {
        #[cfg(feature = "delivery")]
        let live = {
            crate::baked_scene::BakeValidation {
                importers: &self.importers,
                target: &self.import_target,
                inspecting: true,
            }
        };
        SceneFiles::new(&self.directory, &self.scan.database).delivery_scene(
            asset,
            pinned_baked_scenes.contains(&asset.id()),
            catalog,
            stop,
            #[cfg(feature = "delivery")]
            live,
        )
    }

    /// Follows the same exact product dependencies as Cook, including deferred scene links.
    /// Metadata-only enumeration skips decoding stock leaf payloads. Use
    /// `inspect_dependencies` with `InspectionMode::Validate` for full imports.
    pub fn delivery_dependencies(
        &self,
        profile: Option<&nara_manifest::ProjectDelivery>,
        additional: &[IndexedAsset<'_>],
        catalog: Option<&ComponentSchemaCatalog>,
    ) -> DeliveryDependencyReport {
        self.delivery_dependencies_cancellable(profile, additional, catalog, None)
            .expect("no cancellation signal")
    }

    pub fn delivery_dependencies_cancellable(
        &self,
        profile: Option<&nara_manifest::ProjectDelivery>,
        additional: &[IndexedAsset<'_>],
        catalog: Option<&ComponentSchemaCatalog>,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<DeliveryDependencyReport, Cancelled> {
        self.inspect_dependencies(
            profile,
            additional,
            catalog,
            InspectionMode::MetadataOnly,
            &mut || cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)),
        )
    }

    pub fn inspect_dependencies(
        &self,
        profile: Option<&nara_manifest::ProjectDelivery>,
        additional: &[IndexedAsset<'_>],
        catalog: Option<&ComponentSchemaCatalog>,
        mode: InspectionMode,
        requested: &mut dyn FnMut() -> bool,
    ) -> Result<DeliveryDependencyReport, Cancelled> {
        let mut cancelled = false;
        let mut stop = || {
            cancelled = cancelled || requested();
            cancelled
        };
        #[cfg(not(feature = "delivery"))]
        let _ = mode;
        if stop() {
            return Err(Cancelled);
        }
        let mut report = DeliveryDependencyReport::default();
        #[cfg(feature = "delivery")]
        if let Some(catalog) = catalog {
            match crate::delivery::inspect_delivery_closure(
                self,
                profile,
                additional,
                catalog,
                &mut report.diagnostics,
                (mode, &mut stop),
            ) {
                Err(crate::delivery::DeliveryError::Interrupted) => return Err(Cancelled),
                Ok(scenes) => report.scenes = scenes,
                Err(error) => report.diagnostics.push(Diagnostic::from(&error)),
            }
            return if stop() { Err(Cancelled) } else { Ok(report) };
        }

        let pinned = profile.map_or(&[][..], |profile| profile.pinned_baked_scenes.as_slice());
        let mut assets = Vec::new();
        for (field, entry) in profile
            .into_iter()
            .flat_map(crate::project::delivery_entries)
        {
            if stop() {
                return Err(Cancelled);
            }
            match self.resolve_delivery(field.as_str(), entry) {
                Ok(asset) if field.checks_scene_freshness(asset.meta().importer()) => {
                    assets.push(asset)
                }
                Ok(_) => {}
                Err(error) => report.diagnostics.extend_from_slice(error.diagnostics()),
            }
        }
        for &asset in additional {
            if stop() {
                return Err(Cancelled);
            }
            if asset.meta().importer() == BAKED_SCENE_IMPORTER {
                assets.push(asset);
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        for asset in assets.into_iter().filter(|asset| seen.insert(asset.id())) {
            if stop() {
                return Err(Cancelled);
            }
            match self.delivery_scene_interruptible(asset, pinned, catalog, &mut stop) {
                Err(error) if error.is_cancelled() => return Err(Cancelled),
                Ok(scene) => {
                    report.diagnostics.extend(scene.diagnostic());
                    report.scenes.push(scene);
                }
                Err(error) => report.diagnostics.extend_from_slice(error.diagnostics()),
            }
        }
        if stop() { Err(Cancelled) } else { Ok(report) }
    }

    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        self.scan.errors.iter().map(Diagnostic::from).collect()
    }

    pub fn path_diagnostics(&self, path: &AssetSourcePath) -> Vec<Diagnostic> {
        let sidecar = path.meta_path();
        self.diagnostics()
            .into_iter()
            .filter(|diagnostic| {
                [&diagnostic.path, &diagnostic.owner_path]
                    .into_iter()
                    .flatten()
                    .any(|entry| {
                        let entry = Path::new(entry);
                        let relative = entry.strip_prefix(self.directory.root()).unwrap_or(entry);
                        !relative.as_os_str().is_empty()
                            && (relative == Path::new(&sidecar)
                                || Path::new(path.as_str()).starts_with(relative))
                    })
            })
            .collect()
    }

    pub fn source(&self) -> ProjectAssetSource<'_> {
        ProjectAssetSource::new(&self.directory, &self.scan.database)
    }
}

#[derive(Clone, Copy)]
pub struct IndexedAsset<'a> {
    record: &'a AssetRecord,
    meta: &'a AssetMeta,
    id: AssetId,
}

impl<'a> IndexedAsset<'a> {
    pub fn new(record: &'a AssetRecord) -> Option<Self> {
        Some(Self {
            record,
            meta: record.meta()?,
            id: record.stable_id(),
        })
    }

    pub fn record(&self) -> &'a AssetRecord {
        self.record
    }

    pub fn meta(&self) -> &'a AssetMeta {
        self.meta
    }

    pub fn id(&self) -> AssetId {
        self.id
    }

    pub fn path(&self) -> &str {
        self.record.path().as_str()
    }

    pub fn locate(&self, mut diagnostic: Diagnostic) -> Diagnostic {
        diagnostic.asset_id.get_or_insert(self.id);
        diagnostic
            .path
            .get_or_insert_with(|| self.path().to_owned());
        diagnostic
    }

    pub fn read(&self, source: &ProjectAssetSource<'_>, limit: u64) -> io::Result<Vec<u8>> {
        nara_core::vfs::read_bounded(
            &mut source.open_verified_asset(self.id)?,
            usize::try_from(limit).unwrap_or(usize::MAX),
        )
    }
}

pub fn cached_schema(
    project_dir: &Path,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<ComponentSchemaCatalog> {
    match read_schema_cache(project_dir) {
        Ok(catalog) => catalog,
        Err(error) => {
            diagnostics.push(Diagnostic::from(&error).at_path(SCHEMA_CACHE_PATH));
            None
        }
    }
}

pub fn inspection_catalog(
    project_dir: &Path,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<Cow<'static, ComponentSchemaCatalog>, InspectError> {
    let cached = cached_schema(project_dir, diagnostics);
    inspection_catalog_with_cache(cached.as_ref())
}

/// Combines an already read project schema cache with the builtin scene schemas.
pub fn inspection_catalog_with_cache(
    cached: Option<&ComponentSchemaCatalog>,
) -> Result<Cow<'static, ComponentSchemaCatalog>, InspectError> {
    let builtin = builtin_scene_catalog().map_err(schema_expansion_error)?;
    let Some(cached) = cached else {
        return Ok(Cow::Borrowed(builtin));
    };
    let schemas = scene_schema_refs(cached).map_err(schema_expansion_error)?;
    if schemas.len() == builtin.components().len() {
        return Ok(Cow::Borrowed(builtin));
    }
    ComponentSchemaCatalog::from_components(schemas.into_iter().cloned())
        .map(Cow::Owned)
        .map_err(schema_expansion_error)
}

pub fn schema_expansion_error(error: impl Display) -> InspectError {
    Diagnostic::error(scene_code::EXPANSION_SCHEMA, "schema", error.to_string()).into()
}

#[cfg(feature = "baozi-importer")]
pub fn import_model(
    source: &ProjectAssetSource<'_>,
    asset_root: &AssetSourcePath,
    asset: IndexedAsset<'_>,
    observe_source: impl FnOnce(&[u8]),
) -> Result<ModelImportReport, InspectError> {
    let bytes = asset
        .read(source, ImportDependencyIo::MAX_FILE_BYTES as u64)
        .map_err(|error| {
            asset.locate(Diagnostic::error(
                "nara.import.read_source",
                "import",
                error.to_string(),
            ))
        })?;
    observe_source(&bytes);
    let platform = nara_asset::cook::host_import_target();
    let context = ImportContext::new(asset.meta, &platform)
        .with_project_source(source, AssetPathScope::under(asset_root.clone()));
    nara_import_baozi::import_with_report(&bytes, &context)
        .map_err(|error| asset.locate(Diagnostic::from(&error)).into())
}

#[cfg(feature = "baozi-importer")]
pub(crate) fn check_model_settings(
    project: &Path,
    asset_root: &AssetSourcePath,
    database: &ProjectAssetDatabase,
    stop: &mut dyn FnMut() -> bool,
) -> Result<Vec<Diagnostic>, AssetScanError> {
    let directory = DirAssetSource::new(project).map_err(|source| AssetScanError::Io {
        operation: "open project directory",
        path: project.to_owned(),
        source,
    })?;
    let source = ProjectAssetSource::new(&directory, database);
    let platform = nara_asset::cook::host_import_target();
    let mut diagnostics = Vec::new();
    for asset in database
        .records()
        .filter_map(IndexedAsset::new)
        .filter(|asset| asset.meta().importer() == MODEL_IMPORTER)
    {
        if stop() {
            break;
        }
        let context = ImportContext::new(asset.meta(), &platform);
        match BaoziImportSettings::read(&context) {
            Ok(settings)
                if settings.material_overrides.is_empty()
                    && settings.texture_overrides.is_empty()
                    && settings.max_lod0_triangles.is_none() =>
            {
                continue;
            }
            Ok(_) => {}
            Err(error) => {
                diagnostics.push(asset.locate(Diagnostic::from(&error)));
                continue;
            }
        }
        match import_model(&source, asset_root, asset, |_| {}) {
            Ok(report) => diagnostics.extend(
                report
                    .warnings
                    .iter()
                    .map(|warning| locate_model_warning(warning, asset_root, asset)),
            ),
            Err(error) => diagnostics.extend_from_slice(error.diagnostics()),
        }
    }
    diagnostics.sort_unstable();
    Ok(diagnostics)
}

#[cfg(feature = "baozi-importer")]
pub fn locate_model_warning(
    warning: &ModelImportWarning,
    asset_root: &AssetSourcePath,
    asset: IndexedAsset<'_>,
) -> Diagnostic {
    let mut diagnostic = Diagnostic::from(warning);
    if let Some(relative) = diagnostic.path.as_deref()
        && let Ok(parsed) = AssetSourcePath::new(relative)
        && !relative.starts_with(&format!("{}/", asset_root.as_str()))
    {
        diagnostic.path = Some(asset_root.joined(&parsed).to_string());
    }
    asset.locate(diagnostic)
}

//! Read-only project asset inventory, bounded source reads, and Schema lookup.

use std::{
    borrow::Cow,
    collections::BTreeMap,
    fmt::Display,
    io::{self, Read as _},
    path::Path,
};

use nara_asset::{
    AssetMeta, AssetPathScope, AssetProductRef, AssetRecord, AssetScanError, AssetScanReport,
    AssetSourcePath, BAKED_SCENE_IMPORTER, PREFAB_IMPORTER, ProjectAssetDatabase, SCENE_IMPORTER,
    source::ProjectAssetSource,
};
#[cfg(feature = "baozi-importer")]
use nara_asset::{ImportContext, ImportDependencyIo, MODEL_IMPORTER};
use nara_core::{AssetId, vfs::DirAssetSource};
#[cfg(feature = "baozi-importer")]
use nara_import_baozi::{BaoziImportSettings, ModelImportReport, ModelImportWarning};
use nara_manifest::{DeliveryAsset, ProjectManifest};
use nara_reflect::{ComponentSchema, ComponentSchemaCatalog};
use nara_scene::{MAX_SOURCE_DOCUMENT_BYTES, authoring::SceneDocument};
use thiserror::Error;

use crate::{
    baked_scene::{DeliveryScene, SceneFiles, SceneFreshness},
    diagnostics::Diagnostic,
    project::{
        AssetSelection, ProjectCheckError, read_manifest_config, resolve_delivery_asset,
        select_asset,
    },
    schema::{SCHEMA_CACHE_PATH, builtin_scene_catalog, read_schema_cache, scene_schema_refs},
};

pub use crate::heightfield::import_heightfield;

#[derive(Clone, Debug, Error)]
#[error("{}", .diagnostics[0].message)]
pub struct InspectError {
    diagnostics: Vec<Diagnostic>,
}

impl InspectError {
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    pub fn at_asset(self, asset: IndexedAsset<'_>) -> Self {
        Self {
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
            diagnostics: vec![diagnostic],
        }
    }
}

pub struct Inspection {
    directory: DirAssetSource,
    scan: AssetScanReport,
    asset_root: AssetSourcePath,
    document_hashes: BTreeMap<AssetId, Result<blake3::Hash, InspectError>>,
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
        diagnostics.retain(|diagnostic| {
            diagnostic.code != "nara.assets.orphan_sidecar"
                || !scenes.iter().any(|scene| {
                    scene.freshness == SceneFreshness::Pinned
                        && scene.source_digest.is_none()
                        && diagnostic
                            .path
                            .as_deref()
                            .and_then(|path| path.strip_suffix(".meta"))
                            == Some(scene.authored_scene_path.as_str())
                })
        });
    }
}

impl Inspection {
    pub(crate) fn from_scan(
        directory: DirAssetSource,
        scan: AssetScanReport,
        asset_root: AssetSourcePath,
    ) -> Self {
        Self {
            directory,
            scan,
            asset_root,
            document_hashes: BTreeMap::new(),
        }
    }

    #[cfg(feature = "delivery")]
    pub(crate) fn directory(&self) -> &DirAssetSource {
        &self.directory
    }

    #[cfg(feature = "delivery")]
    pub(crate) fn document_hashes(&self) -> &BTreeMap<AssetId, Result<blake3::Hash, InspectError>> {
        &self.document_hashes
    }

    pub fn asset_root(&self) -> &AssetSourcePath {
        &self.asset_root
    }

    pub fn scan_report(&self) -> &AssetScanReport {
        &self.scan
    }

    pub fn open(project_dir: &Path) -> Result<Self, InspectError> {
        let manifest =
            read_manifest_config(project_dir).map_err(|error| Diagnostic::from(&error))?;
        Self::scan(project_dir, &manifest)
    }

    pub fn scan(project_dir: &Path, manifest: &ProjectManifest) -> Result<Self, InspectError> {
        let asset_root = AssetSourcePath::new(manifest.paths.assets.as_str()).map_err(|_| {
            Diagnostic::from(&ProjectCheckError::AssetDirectory(
                manifest.paths.assets.clone(),
            ))
        })?;
        let directory = DirAssetSource::new(project_dir).map_err(|source| {
            Diagnostic::from(&AssetScanError::Io {
                operation: "open project directory",
                path: project_dir.to_owned(),
                source,
            })
        })?;
        let scan = ProjectAssetDatabase::scan_read_only_with_options(
            &directory,
            std::slice::from_ref(&asset_root),
            &(&manifest.paths).into(),
        )
        .map_err(|error| Diagnostic::from(&error))?;
        Ok(Self::from_scan(directory, scan, asset_root))
    }

    /// Pins scene and prefab contents to the inventory's byte counts for a Verify run.
    pub fn pin_scene_documents(&mut self) {
        self.document_hashes = self
            .scan
            .database
            .records()
            .filter_map(IndexedAsset::new)
            .filter(|asset| matches!(asset.meta().importer(), SCENE_IMPORTER | PREFAB_IMPORTER))
            .map(|asset| {
                (
                    asset.id(),
                    self.read_counted_document(asset)
                        .map(|bytes| blake3::hash(&bytes)),
                )
            })
            .collect();
    }

    fn read_counted_document(&self, asset: IndexedAsset<'_>) -> Result<Vec<u8>, InspectError> {
        let bytes = read_document_bytes(self, asset)?;
        if self.scan.byte_size(asset.record().path()) != Some(bytes.len() as u64) {
            return Err(stale_document(asset));
        }
        Ok(bytes)
    }

    fn document_bytes(&self, asset: IndexedAsset<'_>) -> Result<Vec<u8>, InspectError> {
        let Some(expected) = self.document_hashes.get(&asset.id()) else {
            return read_document_bytes(self, asset);
        };
        let expected = expected.as_ref().map_err(Clone::clone)?;
        let bytes = self.read_counted_document(asset)?;
        if blake3::hash(&bytes) != *expected {
            return Err(stale_document(asset));
        }
        Ok(bytes)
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

    /// Selects the runtime product without opening the editable source document.
    pub fn select_scene_product(
        &self,
        asset: IndexedAsset<'_>,
    ) -> Result<AssetProductRef, InspectError> {
        Ok(scene_selection(asset)?.delivery_product)
    }

    /// Resolves both products of a scene selection from the same indexed snapshot.
    pub fn select_scene(&self, asset: IndexedAsset<'_>) -> Result<SceneSelection, InspectError> {
        resolve_scene_selection(&self.scan.database, asset)
    }

    pub fn resolve_scene(&self, target: &str) -> Result<SceneSelection, InspectError> {
        self.select_scene(self.resolve_scoped(target)?)
    }

    /// Reports delivery provenance without requiring the authored source of a pinned bake.
    pub fn delivery_scene(
        &self,
        asset: IndexedAsset<'_>,
        pinned_baked_scenes: &[AssetId],
        catalog: Option<&ComponentSchemaCatalog>,
    ) -> Result<DeliveryScene, InspectError> {
        #[cfg(feature = "delivery")]
        let live = {
            use std::sync::OnceLock;

            static TARGET: OnceLock<String> = OnceLock::new();
            crate::baked_scene::BakeValidation {
                importers: crate::delivery::stock_importers()
                    .map_err(|error| Diagnostic::from(&error))?,
                target: TARGET.get_or_init(nara_asset::cook::host_import_target),
                inspecting: true,
            }
        };
        SceneFiles::new(&self.directory, &self.scan.database).delivery_scene(
            asset,
            pinned_baked_scenes.contains(&asset.id()),
            catalog,
            #[cfg(feature = "delivery")]
            live,
        )
    }

    /// Follows the same exact product dependencies as Cook, including deferred scene links.
    /// The stock importers run in memory using the indexed sources and active inspection catalog.
    pub fn delivery_dependencies(
        &self,
        profile: Option<&nara_manifest::ProjectDelivery>,
        additional: &[IndexedAsset<'_>],
        catalog: Option<&ComponentSchemaCatalog>,
    ) -> DeliveryDependencyReport {
        let mut report = DeliveryDependencyReport::default();
        #[cfg(feature = "delivery")]
        if let Some(catalog) = catalog {
            match crate::delivery::inspect_delivery_closure(
                self,
                profile,
                additional,
                catalog,
                &mut report.diagnostics,
            ) {
                Ok(scenes) => report.scenes = scenes,
                Err(error) => report.diagnostics.push(Diagnostic::from(&error)),
            }
            return report;
        }

        let pinned = profile.map_or(&[][..], |profile| profile.pinned_baked_scenes.as_slice());
        let mut assets = Vec::new();
        for (field, entry) in profile
            .into_iter()
            .flat_map(crate::project::delivery_entries)
        {
            match self.resolve_delivery(field.as_str(), entry) {
                Ok(asset) if field.checks_scene_freshness(asset.meta().importer()) => {
                    assets.push(asset)
                }
                Ok(_) => {}
                Err(error) => report.diagnostics.extend_from_slice(error.diagnostics()),
            }
        }
        assets.extend(
            additional
                .iter()
                .copied()
                .filter(|asset| asset.meta().importer() == BAKED_SCENE_IMPORTER),
        );
        let mut seen = std::collections::BTreeSet::new();
        for asset in assets.into_iter().filter(|asset| seen.insert(asset.id())) {
            match self.delivery_scene(asset, pinned, catalog) {
                Ok(scene) => {
                    report.diagnostics.extend(scene.diagnostic());
                    report.scenes.push(scene);
                }
                Err(error) => report.diagnostics.extend_from_slice(error.diagnostics()),
            }
        }
        report
    }

    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        self.scan.errors.iter().map(Diagnostic::from).collect()
    }

    pub fn path_diagnostics(&self, path: &AssetSourcePath) -> Vec<Diagnostic> {
        fn relevant(entry: &str, source: &str, sidecar: &str) -> bool {
            entry == sidecar
                || source == entry
                || source
                    .strip_prefix(entry)
                    .is_some_and(|tail| tail.starts_with('/'))
        }

        let sidecar = path.meta_path();
        self.diagnostics()
            .into_iter()
            .filter(|diagnostic| {
                [&diagnostic.path, &diagnostic.owner_path]
                    .into_iter()
                    .flatten()
                    .any(|entry| {
                        let relative = Path::new(entry)
                            .strip_prefix(self.directory.root())
                            .ok()
                            .and_then(Path::to_str)
                            .unwrap_or(entry)
                            .replace('\\', "/");
                        relevant(&relative, path.as_str(), &sidecar)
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
        let file = source.open_verified_asset(self.id)?;
        let too_large = || {
            io::Error::new(
                io::ErrorKind::FileTooLarge,
                format!("asset exceeds {limit} bytes"),
            )
        };
        if file.metadata()?.len() > limit {
            return Err(too_large());
        }
        let mut bytes = Vec::new();
        file.take(limit + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(too_large());
        }
        Ok(bytes)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SceneProvenance {
    Authored,
    Baked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SceneSelection {
    pub delivery_product: AssetProductRef,
    pub authored_asset: AssetId,
    pub provenance: SceneProvenance,
}

#[derive(serde::Deserialize)]
pub(crate) struct BakedSceneSettings {
    pub(crate) authored_scene: AssetId,
    #[serde(default)]
    pub(crate) freshness: bool,
}

pub fn baked_scene_id(authored: AssetId) -> Option<AssetId> {
    let reference = AssetProductRef::named(authored, "nara.bake-lighting.scene")?;
    AssetId::try_from_uuid(reference.product().as_subproduct()?).ok()
}

/// Reads the baked scene sidecar and verifies the derived identity of its published scene.
pub fn baked_scene_provenance(meta: &AssetMeta, baked: AssetId) -> Result<AssetId, String> {
    Ok(baked_scene_settings(meta, baked)?.authored_scene)
}

pub(crate) fn baked_scene_settings(
    meta: &AssetMeta,
    baked: AssetId,
) -> Result<BakedSceneSettings, String> {
    if meta.importer() != BAKED_SCENE_IMPORTER || meta.id() != baked {
        return Err(format!("asset UUID {baked} belongs to a different source"));
    }
    let settings = meta
        .settings::<BakedSceneSettings>()
        .map_err(|error| error.to_string())?;
    let authored = settings.authored_scene;
    if baked_scene_id(authored) != Some(baked) {
        return Err(format!(
            "invalid authored scene identity {authored} for baked scene {baked}"
        ));
    }
    Ok(settings)
}

pub fn resolve_scene_selection(
    database: &ProjectAssetDatabase,
    asset: IndexedAsset<'_>,
) -> Result<SceneSelection, InspectError> {
    let selected = scene_selection(asset)?;
    if selected.provenance == SceneProvenance::Baked
        && database
            .record_for_stable_id(selected.authored_asset)
            .and_then(AssetRecord::meta)
            .is_none_or(|meta| meta.importer() != SCENE_IMPORTER)
    {
        return Err(asset
            .locate(Diagnostic::error(
                "nara.scene.baked_provenance",
                "scene",
                format!(
                    "baked scene refers to missing or invalid authored scene {}",
                    selected.authored_asset
                ),
            ))
            .into());
    }
    Ok(selected)
}

fn scene_selection(asset: IndexedAsset<'_>) -> Result<SceneSelection, InspectError> {
    let delivery_product = AssetProductRef::primary(asset.id());
    let (authored_asset, provenance) = match asset.meta().importer() {
        SCENE_IMPORTER => (asset.id(), SceneProvenance::Authored),
        BAKED_SCENE_IMPORTER => {
            let invalid = |message| {
                asset.locate(Diagnostic::error(
                    "nara.scene.baked_provenance",
                    "scene",
                    message,
                ))
            };
            let authored = baked_scene_provenance(asset.meta(), asset.id()).map_err(invalid)?;
            (authored, SceneProvenance::Baked)
        }
        importer => {
            return Err(asset
                .locate(Diagnostic::error(
                    "nara.scene.wrong_importer",
                    "scene",
                    format!("expected an authored or baked scene, found importer {importer:?}"),
                ))
                .into());
        }
    };
    Ok(SceneSelection {
        delivery_product,
        authored_asset,
        provenance,
    })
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
    Diagnostic::error("nara.scene.expansion_schema", "schema", error.to_string()).into()
}

pub fn read_scene_document(
    index: &Inspection,
    asset: IndexedAsset<'_>,
    catalog: &ComponentSchemaCatalog,
) -> Result<SceneDocument, InspectError> {
    check_scene_importer(asset)?;
    read_document(index, asset, catalog.components())
}

pub fn read_scene_document_with_digest(
    index: &Inspection,
    asset: IndexedAsset<'_>,
    catalog: &ComponentSchemaCatalog,
) -> Result<(SceneDocument, blake3::Hash), InspectError> {
    check_scene_importer(asset)?;
    read_document_with_digest(index, asset, catalog.components())
}

fn check_scene_importer(asset: IndexedAsset<'_>) -> Result<(), InspectError> {
    if !matches!(asset.meta.importer(), SCENE_IMPORTER | PREFAB_IMPORTER) {
        return Err(asset
            .locate(Diagnostic::error(
                "nara.scene.wrong_importer",
                "scene",
                format!(
                    "expected a scene or prefab, found importer {:?}",
                    asset.meta.importer()
                ),
            ))
            .into());
    }
    Ok(())
}

fn read_document(
    index: &Inspection,
    asset: IndexedAsset<'_>,
    schemas: &[ComponentSchema],
) -> Result<SceneDocument, InspectError> {
    let bytes = index.document_bytes(asset)?;
    parse_document(asset, schemas, &bytes)
}

fn read_document_with_digest(
    index: &Inspection,
    asset: IndexedAsset<'_>,
    schemas: &[ComponentSchema],
) -> Result<(SceneDocument, blake3::Hash), InspectError> {
    let bytes = index.document_bytes(asset)?;
    let document = parse_document(asset, schemas, &bytes)?;
    Ok((document, blake3::hash(&bytes)))
}

fn parse_document(
    asset: IndexedAsset<'_>,
    schemas: &[ComponentSchema],
    bytes: &[u8],
) -> Result<SceneDocument, InspectError> {
    let text = std::str::from_utf8(bytes).map_err(|error| {
        asset.locate(Diagnostic::error(
            "nara.scene.invalid_utf8",
            "scene",
            error.to_string(),
        ))
    })?;
    SceneDocument::parse_with(text, schemas)
        .map_err(|error| asset.locate(Diagnostic::from(&error)).into())
}

fn read_document_bytes(
    index: &Inspection,
    asset: IndexedAsset<'_>,
) -> Result<Vec<u8>, InspectError> {
    asset
        .read(&index.source(), MAX_SOURCE_DOCUMENT_BYTES as u64)
        .map_err(|error| {
            asset
                .locate(Diagnostic::error(
                    "nara.scene.read",
                    "scene",
                    error.to_string(),
                ))
                .into()
        })
}

fn stale_document(asset: IndexedAsset<'_>) -> InspectError {
    asset.locate(Diagnostic::error(
        "nara.scene.stale_source", "scene",
        "Scene or prefab changed during verification. Rerun Verify to measure the current file.",
    )).into()
}

pub fn load_prefab(
    index: &Inspection,
    id: AssetId,
    schema: &[ComponentSchema],
) -> Result<SceneDocument, InspectError> {
    read_document(index, prefab_asset(index, id)?, schema)
}

pub fn load_prefab_with_digest<'a>(
    index: &'a Inspection,
    id: AssetId,
    schema: &[ComponentSchema],
) -> Result<(IndexedAsset<'a>, SceneDocument, blake3::Hash), InspectError> {
    let asset = prefab_asset(index, id)?;
    let (document, digest) = read_document_with_digest(index, asset, schema)?;
    Ok((asset, document, digest))
}

fn prefab_asset(index: &Inspection, id: AssetId) -> Result<IndexedAsset<'_>, InspectError> {
    let Some(asset) = index
        .record_for_id(id)
        .and_then(|record| index.indexed_asset(record))
    else {
        let mut diagnostic = Diagnostic::error(
            "nara.scene.missing_prefab",
            "scene",
            format!("prefab {id} is not in the asset inventory"),
        );
        diagnostic.asset_id = Some(id);
        return Err(diagnostic.into());
    };
    if asset.meta.importer() != PREFAB_IMPORTER {
        return Err(asset
            .locate(Diagnostic::error(
                "nara.scene.wrong_prefab_importer",
                "scene",
                format!(
                    "expected a prefab, found importer {:?}",
                    asset.meta.importer()
                ),
            ))
            .into());
    }
    Ok(asset)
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
        let context = ImportContext::new(asset.meta(), &platform);
        match BaoziImportSettings::read(&context) {
            Ok(settings)
                if settings.material_overrides.is_empty()
                    && settings.texture_overrides.is_empty() =>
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

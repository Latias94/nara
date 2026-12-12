//! Read-only project asset inventory, bounded source reads, and Schema lookup.

use std::{
    borrow::Cow,
    fmt::Display,
    io::{self, Read as _},
    path::Path,
};

use nara_asset::{
    AssetMeta, AssetRecord, AssetScanError, AssetScanReport, AssetSourcePath, PREFAB_IMPORTER,
    ProjectAssetDatabase, SCENE_IMPORTER, source::ProjectAssetSource,
};
#[cfg(feature = "baozi-importer")]
use nara_asset::{AssetPathScope, ImportContext, ImportDependencyIo, MODEL_IMPORTER};
use nara_core::{AssetId, vfs::DirAssetSource};
#[cfg(feature = "baozi-importer")]
use nara_import_baozi::{BaoziImportSettings, ModelImportReport, ModelImportWarning};
use nara_manifest::ProjectManifest;
use nara_reflect::{ComponentSchema, ComponentSchemaCatalog};
use nara_scene::authoring::SceneDocument;
use thiserror::Error;

use crate::{
    diagnostics::Diagnostic,
    project::{ProjectCheckError, asset_scan_options, read_manifest_config},
    schema::{SCHEMA_CACHE_PATH, builtin_scene_catalog, read_schema_cache, scene_schema_refs},
};

pub use crate::heightfield::import_heightfield;

const DOCUMENT_BYTE_LIMIT: u64 = 64 * 1024 * 1024;

#[derive(Debug, Error)]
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
}

impl Inspection {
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
            &asset_scan_options(&manifest.paths),
        )
        .map_err(|error| Diagnostic::from(&error))?;
        Ok(Self {
            directory,
            scan,
            asset_root,
        })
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

    fn resolve_with_options(
        &self,
        target: &str,
        include_unrelated: bool,
    ) -> Result<IndexedAsset<'_>, InspectError> {
        let mut missing = Diagnostic::error(
            "nara.inspect.asset_not_found",
            "assets",
            format!("no unambiguous asset matches {target:?}"),
        );
        if let Ok(id) = target.parse() {
            if let Some(asset) = self
                .record_for_id(id)
                .and_then(|row| self.indexed_asset(row))
            {
                return Ok(asset);
            }
            missing.asset_id = Some(id);
            let context = if include_unrelated {
                self.diagnostics()
            } else {
                self.diagnostics()
                    .into_iter()
                    .filter(|diagnostic| diagnostic.asset_id == Some(id))
                    .collect()
            };
            return Err(InspectError::from(missing).with_context(context));
        }
        let path = AssetSourcePath::new(target).map_err(|error| {
            Diagnostic::error("nara.inspect.invalid_target", "assets", error.to_string())
                .at_path(target)
        })?;
        let relative = self.asset_root.joined(&path);
        let paths = [&path, &relative];
        if let Some(asset) = paths.iter().find_map(|path| {
            self.scan
                .database
                .record_for_path(path)
                .and_then(|row| self.indexed_asset(row))
        }) {
            return Ok(asset);
        }
        let context = if include_unrelated {
            self.diagnostics()
        } else {
            let mut matches: Vec<_> = paths
                .into_iter()
                .flat_map(|path| self.path_diagnostics(path))
                .collect();
            matches.sort_unstable();
            matches.dedup();
            matches
        };
        Err(InspectError::from(missing.at_path(target)).with_context(context))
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
    let cached = cached_schema(project_dir, diagnostics).unwrap_or_default();
    let builtin = builtin_scene_catalog().map_err(schema_expansion_error)?;
    let schemas = scene_schema_refs(&cached).map_err(schema_expansion_error)?;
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
    read_document(index, asset, catalog.components())
}

fn read_document(
    index: &Inspection,
    asset: IndexedAsset<'_>,
    schemas: &[ComponentSchema],
) -> Result<SceneDocument, InspectError> {
    let bytes = asset
        .read(&index.source(), DOCUMENT_BYTE_LIMIT)
        .map_err(|error| {
            asset.locate(Diagnostic::error(
                "nara.scene.read",
                "scene",
                error.to_string(),
            ))
        })?;
    let text = std::str::from_utf8(&bytes).map_err(|error| {
        asset.locate(Diagnostic::error(
            "nara.scene.invalid_utf8",
            "scene",
            error.to_string(),
        ))
    })?;
    SceneDocument::parse_with(text, schemas)
        .map_err(|error| asset.locate(Diagnostic::from(&error)).into())
}

pub fn load_prefab(
    index: &Inspection,
    id: AssetId,
    schema: &[ComponentSchema],
) -> Result<SceneDocument, InspectError> {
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
    read_document(index, asset, schema)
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

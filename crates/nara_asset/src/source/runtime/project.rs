use super::{
    Arc, AssetError, AssetId, AssetLoadError, AssetPath, AssetProductRef, NpakEntryKind,
    RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetPayload, RuntimeAssetSource,
    read_kind_error, validate_kind, validate_product_kind,
};
use crate::AssetDependencyEdge;
#[cfg(feature = "hot-reload")]
use crate::AssetSourcePath;
use std::{
    collections::BTreeMap,
    sync::{PoisonError, RwLock},
};
#[cfg(feature = "hot-reload")]
use std::{collections::BTreeSet, path::PathBuf};

pub(crate) struct ProjectImport {
    pub(crate) bundle: crate::ImportedBundle,
    pub(crate) inputs: Arc<ProjectImportInputs>,
    pub(crate) dependency_edges: BTreeMap<AssetProductRef, Vec<AssetDependencyEdge>>,
}

#[cfg_attr(feature = "hot-reload", derive(PartialEq, Eq))]
pub(crate) struct ProjectImportInputs {
    #[cfg(feature = "hot-reload")]
    pub(crate) mount: crate::revision::RevisionIdentity,
    pub(crate) content: blake3::Hash,
    pub(crate) sidecar: blake3::Hash,
    pub(crate) source_path: Option<crate::AssetSourcePath>,
    pub(crate) dependencies: Option<crate::importer::project_dependencies::DependencyManifest>,
}

impl RuntimeAssetSource {
    /// Opens a read-only index of the project's existing sidecars. Logical load paths are
    /// relative to `asset_root`, which is itself relative to `project_root`.
    pub fn from_project_dir(
        project_root: impl AsRef<std::path::Path>,
        asset_root: &str,
    ) -> Result<Self, AssetLoadError> {
        Self::from_project_dir_with_scan_options(project_root, asset_root, Default::default())
    }

    /// Opens a project source using the same ignore patterns as its authoring scan.
    pub fn from_project_dir_with_scan_options(
        project_root: impl AsRef<std::path::Path>,
        asset_root: &str,
        scan_options: crate::AssetScanOptions,
    ) -> Result<Self, AssetLoadError> {
        Self::open_project(project_root.as_ref(), asset_root, scan_options, None)
    }

    /// Opens a project with adapters and an in-memory bundle cache. This mount does not write
    /// to the project's import cache.
    pub fn from_project_dir_with_importers(
        project_root: impl AsRef<std::path::Path>,
        asset_root: &str,
        importers: crate::ImporterRegistry,
        target: impl Into<String>,
    ) -> Result<Self, AssetLoadError> {
        Self::from_project_dir_with_importers_and_scan_options(
            project_root,
            asset_root,
            importers,
            target,
            Default::default(),
        )
    }

    /// Opens a project preview mount with custom importers and ignore rules.
    pub fn from_project_dir_with_importers_and_scan_options(
        project_root: impl AsRef<std::path::Path>,
        asset_root: &str,
        importers: crate::ImporterRegistry,
        target: impl Into<String>,
        scan_options: crate::AssetScanOptions,
    ) -> Result<Self, AssetLoadError> {
        let imports = project_imports::ProjectImports::new(importers, target.into());
        Self::open_project(
            project_root.as_ref(),
            asset_root,
            scan_options,
            Some(imports),
        )
    }

    /// Opens a development mount with the host Cook target and the project's shared disk cache.
    /// Cache I/O is best-effort and starts only when a cacheable import needs it.
    #[cfg(all(feature = "cook", any(unix, windows)))]
    pub fn from_project_dir_with_importers_and_cache(
        project_root: impl AsRef<std::path::Path>,
        asset_root: &str,
        importers: crate::ImporterRegistry,
    ) -> Result<Self, AssetLoadError> {
        Self::from_project_dir_with_cache_and_scan_options(
            project_root,
            asset_root,
            importers,
            Default::default(),
        )
    }

    /// Opens a cached development mount with the project's ignore rules.
    #[cfg(all(feature = "cook", any(unix, windows)))]
    pub fn from_project_dir_with_cache_and_scan_options(
        project_root: impl AsRef<std::path::Path>,
        asset_root: &str,
        importers: crate::ImporterRegistry,
        scan_options: crate::AssetScanOptions,
    ) -> Result<Self, AssetLoadError> {
        Self::from_project_dir_with_cache_budget(
            project_root,
            asset_root,
            importers,
            scan_options,
            crate::cook::DEFAULT_MAX_CACHE_BYTES,
        )
    }

    /// Opens a cached development mount with a custom NIC1 idle sweep budget.
    #[cfg(all(feature = "cook", any(unix, windows)))]
    pub fn from_project_dir_with_cache_budget(
        project_root: impl AsRef<std::path::Path>,
        asset_root: &str,
        importers: crate::ImporterRegistry,
        scan_options: crate::AssetScanOptions,
        max_cache_bytes: u64,
    ) -> Result<Self, AssetLoadError> {
        let imports =
            project_imports::ProjectImports::new(importers, crate::cook::host_import_target())
                .with_disk_cache(max_cache_bytes);
        Self::open_project(
            project_root.as_ref(),
            asset_root,
            scan_options,
            Some(imports),
        )
    }

    fn open_project(
        project_root: &std::path::Path,
        asset_root: &str,
        scan_options: crate::AssetScanOptions,
        imports: Option<project_imports::ProjectImports>,
    ) -> Result<Self, AssetLoadError> {
        use crate::{AssetPathScope, AssetSourcePath, ProjectAssetDatabase};
        use nara_core::vfs::DirAssetSource;

        let asset_root = AssetSourcePath::new(asset_root)?;
        let directory = DirAssetSource::new(project_root)?;
        let report = ProjectAssetDatabase::scan_read_only_with_options(
            &directory,
            std::slice::from_ref(&asset_root),
            &scan_options,
        )?;
        if let Some(error) = report.errors.into_iter().next() {
            return Err(error.into());
        }
        let project = ProjectBackend {
            directory,
            catalogue: RwLock::new(ProjectCatalogue {
                database: report.database,
                #[cfg(feature = "hot-reload")]
                ignore_rules: report.ignore_rules,
                #[cfg(feature = "hot-reload")]
                conflicts: Default::default(),
                #[cfg(feature = "hot-reload")]
                revisions: Default::default(),
            }),
            scope: AssetPathScope::under(asset_root),
            imports,
            #[cfg(feature = "hot-reload")]
            scan_options,
        };
        #[cfg(feature = "hot-reload")]
        {
            let project = Arc::new(project);
            Ok(Self {
                backend: project.clone(),
                residency: Arc::default(),
                import_project: Some(project),
                product_overrides: Arc::default(),
            })
        }
        #[cfg(not(feature = "hot-reload"))]
        Ok(Self::new(project))
    }
}

#[cfg(feature = "hot-reload")]
impl RuntimeAssetSource {
    pub(crate) fn has_product_override(&self, reference: AssetProductRef) -> bool {
        self.product_overrides.contains(&reference)
    }

    pub(crate) fn project_import_watch_root(&self) -> Option<(&std::path::Path, &str)> {
        let project = self.import_project.as_ref()?;
        Some((project.directory.root(), project.scope.prefix()?.as_str()))
    }

    pub(crate) fn ignores_project_watch_path(
        &self,
        path: &std::path::Path,
        folder_event: bool,
    ) -> bool {
        let Some(project) = &self.import_project else {
            return false;
        };
        let Some(relative) =
            path.strip_prefix(project.directory.root())
                .ok()
                .and_then(|relative| {
                    relative
                        .iter()
                        .map(|part| part.to_str())
                        .collect::<Option<Vec<_>>>()
                        .map(|parts| parts.join("/"))
                })
        else {
            return false;
        };
        let source = match relative.rsplit_once('.') {
            Some((source, suffix)) if suffix.eq_ignore_ascii_case("meta") => source,
            _ => &relative,
        };
        let (file_ignored, directory_ignored, has_exceptions) = {
            let catalogue = project
                .catalogue
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            (
                catalogue.ignore_rules.matches(source, false),
                catalogue.ignore_rules.matches(&relative, true),
                catalogue.ignore_rules.has_exceptions(),
            )
        };
        if folder_event || file_ignored != directory_ignored && path.is_dir() {
            directory_ignored && !has_exceptions
        } else {
            file_ignored
        }
    }

    pub(crate) fn project_changed_paths(
        &self,
        paths: &BTreeSet<PathBuf>,
    ) -> Option<BTreeSet<crate::AssetSourcePath>> {
        let (root, _) = self.project_import_watch_root()?;
        if paths.is_empty() {
            return None;
        }
        paths
            .iter()
            .map(|path| {
                let relative = path
                    .strip_prefix(root)
                    .ok()?
                    .iter()
                    .map(|part| part.to_str())
                    .collect::<Option<Vec<_>>>()?
                    .join("/");
                let source = match relative.rsplit_once('.') {
                    Some((source, "meta")) => source,
                    // The full scan can detect an incorrectly cased sidecar or a collision.
                    Some((_, suffix)) if suffix.eq_ignore_ascii_case("meta") => return None,
                    _ => &relative,
                };
                crate::AssetSourcePath::new(source).ok()
            })
            .collect()
    }

    pub(crate) fn project_inputs_at(
        &self,
        paths: &BTreeSet<AssetSourcePath>,
    ) -> BTreeSet<ProjectInput> {
        let Some(project) = &self.import_project else {
            return BTreeSet::new();
        };
        inputs_at(&project.database(), paths)
    }

    pub(crate) fn read_project_catalogue(
        &self,
        paths: Option<&BTreeSet<crate::AssetSourcePath>>,
    ) -> Result<Option<ProjectCatalogueUpdate>, crate::AssetScanError> {
        let Some(project) = &self.import_project else {
            return Ok(None);
        };
        let (previous, conflicts) = {
            let catalogue = project
                .catalogue
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            (catalogue.database.clone(), Arc::clone(&catalogue.conflicts))
        };
        if let Some(paths) = paths
            && let Some(database) =
                project.update_known_sources(previous.clone(), &conflicts, paths)
        {
            return Ok(Some(ProjectCatalogueUpdate {
                database,
                conflicts,
                changed: Some(inputs_at(&previous, paths)),
                ignore_rules: None,
            }));
        }
        project
            .scope
            .prefix()
            .map(|root| {
                crate::ProjectAssetDatabase::scan_read_only_with_options(
                    &project.directory,
                    std::slice::from_ref(root),
                    &project.scan_options,
                )
                .map(|report| {
                    use crate::{AssetDatabaseError, AssetScanError};
                    let conflicts = report
                        .errors
                        .into_iter()
                        .filter_map(|error| match error {
                            AssetScanError::Database(
                                AssetDatabaseError::DuplicateStableId {
                                    existing_path,
                                    new_path,
                                    ..
                                }
                                | AssetDatabaseError::CaseInsensitivePathCollision {
                                    existing_path,
                                    new_path,
                                },
                            ) => Some([existing_path, new_path]),
                            _ => None,
                        })
                        .flatten()
                        .collect();
                    let changed = paths.map(|paths| {
                        let mut changed = inputs_at(&previous, paths);
                        changed.extend(inputs_at(&report.database, paths));
                        for (old, new) in
                            [(&previous, &report.database), (&report.database, &previous)]
                        {
                            for record in old.records().filter(|record| {
                                new.record_for_stable_id(record.stable_id()) != Some(*record)
                            }) {
                                changed.insert(ProjectInput::Path(record.path().clone()));
                                changed.insert(ProjectInput::Source(record.stable_id()));
                            }
                        }
                        changed
                    });
                    ProjectCatalogueUpdate {
                        database: report.database,
                        conflicts: Arc::new(conflicts),
                        changed,
                        ignore_rules: Some(report.ignore_rules),
                    }
                })
            })
            .transpose()
    }

    pub(crate) fn publish_project_catalogue(&self, update: ProjectCatalogueUpdate) {
        if let Some(project) = &self.import_project {
            let mut catalogue = project
                .catalogue
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            catalogue.database = update.database;
            catalogue.conflicts = update.conflicts;
            if let Some(ignores) = update.ignore_rules {
                catalogue.ignore_rules = ignores;
            }
            catalogue.revisions.advance(update.changed.as_ref());
        }
    }

    pub(crate) fn advance_project_inputs(&self, changed: Option<&BTreeSet<ProjectInput>>) {
        if let Some(project) = &self.import_project {
            project
                .catalogue
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .revisions
                .advance(changed);
        }
    }

    pub(crate) fn project_snapshot(&self) -> Option<(crate::ProjectAssetDatabase, u64)> {
        let catalogue = self
            .import_project
            .as_ref()?
            .catalogue
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        Some((catalogue.database.clone(), catalogue.revisions.current))
    }

    pub(crate) fn project_inputs_changed(
        &self,
        stamp: u64,
        observed: impl Fn(&ProjectInput) -> bool,
    ) -> bool {
        self.import_project.as_ref().is_some_and(|project| {
            let catalogue = project
                .catalogue
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            let revisions = &catalogue.revisions;
            stamp < revisions.full
                || (stamp != revisions.current
                    && revisions
                        .changed
                        .iter()
                        .any(|(input, &revision)| stamp < revision && observed(input)))
        })
    }

    #[cfg(test)]
    pub(crate) fn project_import(
        &self,
        reference: AssetProductRef,
    ) -> Result<Option<Arc<ProjectImport>>, AssetLoadError> {
        match &self.import_project {
            Some(project) => project.imported(reference, &project.database()),
            None => Ok(None),
        }
    }

    pub(crate) fn project_read(
        &self,
        reference: AssetProductRef,
        database: &crate::ProjectAssetDatabase,
    ) -> Result<Option<Arc<ProjectImport>>, AssetLoadError> {
        self.import_project
            .as_ref()
            .expect("project snapshot requires a project mount")
            .imported(reference, database)
    }

    pub(crate) fn read_project_raw(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
        database: &crate::ProjectAssetDatabase,
    ) -> Result<(RuntimeAssetPayload, crate::AssetMeta), AssetLoadError> {
        self.import_project
            .as_ref()
            .expect("project snapshot requires a project mount")
            .read_raw(reference, expected, database)
    }

    pub(crate) fn probe_project_raw(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
        database: &crate::ProjectAssetDatabase,
    ) -> Result<(), AssetLoadError> {
        self.import_project
            .as_ref()
            .expect("project snapshot requires a project mount")
            .open_raw(reference, expected, database)
            .map(drop)
    }
}

#[cfg(feature = "hot-reload")]
pub(crate) struct ProjectCatalogueUpdate {
    database: crate::ProjectAssetDatabase,
    conflicts: Arc<BTreeSet<crate::AssetSourcePath>>,
    pub(crate) changed: Option<BTreeSet<ProjectInput>>,
    ignore_rules: Option<crate::scan::IgnoreRules>,
}

#[cfg(feature = "hot-reload")]
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ProjectInput {
    Source(AssetId),
    Path(AssetSourcePath),
}

#[cfg(feature = "hot-reload")]
fn inputs_at(
    database: &crate::ProjectAssetDatabase,
    paths: &BTreeSet<AssetSourcePath>,
) -> BTreeSet<ProjectInput> {
    let mut inputs: BTreeSet<_> = paths.iter().cloned().map(ProjectInput::Path).collect();
    for path in paths {
        inputs.extend(
            database
                .record_for_path_ignoring_case(path)
                .into_iter()
                .chain(database.records_with_prefix(&format!("{path}/")))
                .map(|record| ProjectInput::Source(record.stable_id())),
        );
    }
    inputs
}

#[cfg(feature = "hot-reload")]
#[derive(Default)]
struct ProjectRevisions {
    current: u64,
    full: u64,
    changed: BTreeMap<ProjectInput, u64>,
}

#[cfg(feature = "hot-reload")]
impl ProjectRevisions {
    fn advance(&mut self, changed: Option<&BTreeSet<ProjectInput>>) {
        self.current += 1;
        if let Some(changed) = changed {
            self.changed
                .extend(changed.iter().cloned().map(|input| (input, self.current)));
            if self.changed.len() <= 8192 {
                return;
            }
        }
        self.changed.clear();
        self.full = self.current;
    }
}

pub(super) struct ProjectBackend {
    directory: nara_core::vfs::DirAssetSource,
    catalogue: RwLock<ProjectCatalogue>,
    scope: crate::AssetPathScope,
    imports: Option<project_imports::ProjectImports>,
    #[cfg(feature = "hot-reload")]
    scan_options: crate::AssetScanOptions,
}

struct ProjectCatalogue {
    database: crate::ProjectAssetDatabase,
    #[cfg(feature = "hot-reload")]
    ignore_rules: crate::scan::IgnoreRules,
    #[cfg(feature = "hot-reload")]
    conflicts: Arc<BTreeSet<crate::AssetSourcePath>>,
    #[cfg(feature = "hot-reload")]
    revisions: ProjectRevisions,
}

#[path = "project_imports.rs"]
mod project_imports;

impl RuntimeAssetBackend for ProjectBackend {
    fn mode(&self) -> RuntimeAssetMode {
        RuntimeAssetMode::Source
    }

    fn has_product_kind_index(&self) -> bool {
        true
    }

    fn read_asset(
        &self,
        id: AssetId,
        expected: Option<NpakEntryKind>,
    ) -> Result<Vec<u8>, AssetLoadError> {
        self.read_product(AssetProductRef::primary(id), expected)
            .map(|payload| payload.bytes)
    }

    fn read_product(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        let database = self.database();
        if let Some(import) = self.imported(reference, &database)? {
            return import.read_product(reference, expected);
        }
        self.read_raw(reference, expected, &database)
            .map(|(payload, _)| payload)
    }

    fn probe_resident(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<(), AssetLoadError> {
        let database = self.database();
        let id = reference.source_id();
        let record = database
            .record_for_stable_id(id)
            .ok_or(AssetLoadError::NotFound { reference })?;
        let uses_importer = self
            .imports
            .as_ref()
            .is_some_and(|imports| imports.handles(record));
        if uses_importer && (!reference.is_primary() || expected.is_some()) {
            return Err(AssetLoadError::ResidencyUnknown { reference });
        }
        self.open_raw(reference, expected, &database).map(drop)
    }

    fn resolve_path(&self, path: &AssetPath) -> Option<AssetId> {
        let database = self.database();
        let record = database.record_for_path(&self.scope.resolve(path))?;
        Some(record.stable_id())
    }

    fn supports_path_lookup(&self) -> bool {
        true
    }

    fn kind(&self, id: AssetId) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        self.product_kind(AssetProductRef::primary(id))
    }

    fn product_kind(
        &self,
        reference: AssetProductRef,
    ) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        self.kind_in_catalogue(reference, &self.database())
    }

    fn validate_kind(&self, id: AssetId, expected: NpakEntryKind) -> Result<(), AssetError> {
        let database = self.database();
        let reference = AssetProductRef::primary(id);
        let actual = self
            .kind_in_catalogue(reference, &database)
            .map_err(|error| error.into_kind_request(reference))?;
        Self::validate_primary_kind(&database, id, expected, actual)
    }

    fn validate_product_kind(
        &self,
        reference: AssetProductRef,
        expected: NpakEntryKind,
    ) -> Result<(), AssetError> {
        if reference.is_primary() {
            return self.validate_kind(reference.source_id(), expected);
        }
        let actual = self
            .product_kind(reference)
            .map_err(|error| error.into_kind_request(reference))?
            .ok_or(AssetError::UnknownRuntimeProductKind(reference))?;
        validate_product_kind(reference, expected, Some(actual))
    }

    fn meta(&self, id: AssetId) -> Option<crate::AssetMeta> {
        self.database().record_for_stable_id(id)?.meta().cloned()
    }
}

impl ProjectBackend {
    fn read_raw(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
        database: &crate::ProjectAssetDatabase,
    ) -> Result<(RuntimeAssetPayload, crate::AssetMeta), AssetLoadError> {
        let id = reference.source_id();
        let (mut file, meta) = self.open_raw(reference, expected, database)?;
        let actual = crate::builtin_importer_primary_kind(meta.importer());
        let limit = match (expected, actual) {
            (Some(NpakEntryKind::TileSet), _) => crate::tilemap::MAX_TILESET_SOURCE_BYTES,
            (Some(NpakEntryKind::AnimationGraph), _)
            | (None, Some(NpakEntryKind::AnimationGraph)) => {
                crate::MAX_ANIMATION_GRAPH_SOURCE_BYTES
            }
            (Some(NpakEntryKind::SpriteAnimation | NpakEntryKind::PropertyAnimation), _)
            | (_, Some(NpakEntryKind::SpriteAnimation | NpakEntryKind::PropertyAnimation)) => {
                8 * 1024 * 1024
            }
            _ => crate::importer::DEFAULT_SOURCE_LIMIT,
        };
        let bytes = nara_core::vfs::read_bounded(&mut file, limit)
            .map_err(|source| AssetLoadError::Read { id, source })?;
        Ok((RuntimeAssetPayload::new(bytes, self.mode()), meta))
    }

    fn open_raw(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
        database: &crate::ProjectAssetDatabase,
    ) -> Result<(std::fs::File, crate::AssetMeta), AssetLoadError> {
        let id = reference.source_id();
        let record = database
            .record_for_stable_id(id)
            .filter(|_| reference.is_primary())
            .ok_or(AssetLoadError::NotFound { reference })?;
        let (file, meta) = crate::source::open_indexed_source(&self.directory, record)
            .map_err(|source| AssetLoadError::Read { id, source })?;
        if record.meta() != Some(&meta) {
            return Err(AssetLoadError::Read {
                id,
                source: std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "asset sidecar changed since scanning",
                ),
            });
        }
        if let Some(expected) = expected {
            Self::validate_primary_kind(
                database,
                id,
                expected,
                crate::builtin_importer_primary_kind(meta.importer()),
            )
            .map_err(read_kind_error)?;
        }
        Ok((file, meta))
    }
}

impl ProjectImport {
    pub(crate) fn product(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<&crate::ImportedProduct, AssetLoadError> {
        let product = self
            .bundle
            .get(reference)
            .ok_or(AssetLoadError::NotFound { reference })?;
        if let Some(expected) = expected {
            if reference.is_primary() {
                validate_kind(reference.source_id(), expected, Some(product.kind))
                    .map_err(read_kind_error)?;
            } else {
                validate_product_kind(reference, expected, Some(product.kind))?;
            }
        }
        Ok(product)
    }

    pub(crate) fn read_product(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        let product = self.product(reference, expected)?;
        Ok(RuntimeAssetPayload {
            bytes: product.bytes.clone(),
            mode: RuntimeAssetMode::Cooked,
            dependencies: product.dependencies.clone(),
            dependency_edges: self
                .dependency_edges
                .get(&reference)
                .cloned()
                .unwrap_or_default(),
        })
    }

    #[cfg(feature = "hot-reload")]
    pub(crate) fn validate_product_kind(
        &self,
        reference: AssetProductRef,
        expected: NpakEntryKind,
    ) -> Result<(), AssetError> {
        let actual = self.bundle.get(reference).map(|product| product.kind);
        if reference.is_primary() {
            let actual = actual.ok_or(AssetError::UnknownRuntimeKind(reference.source_id()))?;
            validate_kind(reference.source_id(), expected, Some(actual))
        } else {
            let actual = actual.ok_or(AssetError::UnknownRuntimeProductKind(reference))?;
            validate_product_kind(reference, expected, Some(actual))
        }
    }
}

impl ProjectBackend {
    /// Holds a consistent catalogue snapshot without locking during I/O.
    fn database(&self) -> crate::ProjectAssetDatabase {
        self.catalogue
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .database
            .clone()
    }

    fn kind_in_catalogue(
        &self,
        reference: AssetProductRef,
        database: &crate::ProjectAssetDatabase,
    ) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        if let Some(import) = self.imported(reference, database)? {
            return Ok(import.bundle.get(reference).map(|product| product.kind));
        }
        Ok(reference
            .is_primary()
            .then(|| Self::source_kind(database, reference.source_id()))
            .flatten())
    }

    fn source_kind(database: &crate::ProjectAssetDatabase, id: AssetId) -> Option<NpakEntryKind> {
        let record = database.record_for_stable_id(id)?;
        crate::builtin_importer_primary_kind(record.meta()?.importer())
    }

    fn validate_primary_kind(
        database: &crate::ProjectAssetDatabase,
        id: AssetId,
        expected: NpakEntryKind,
        actual: Option<NpakEntryKind>,
    ) -> Result<(), AssetError> {
        if actual.is_none() && database.record_for_stable_id(id).is_some() {
            return Err(AssetError::UnknownRuntimeKind(id));
        }
        validate_kind(id, expected, actual)
    }
}

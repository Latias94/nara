#[cfg(feature = "hot-reload")]
use super::next_source_revision;
use super::{
    Arc, AssetError, AssetId, AssetLoadError, AssetPath, AssetProductRef, NpakEntryKind,
    ProductSnapshotResolution, RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetPayload,
    RuntimeAssetSource, read_kind_error, validate_kind, validate_product_kind,
};
#[cfg(feature = "hot-reload")]
use crate::AssetSourcePath;
pub(crate) use nara_asset_authoring::source::ProjectImport;
#[cfg(feature = "hot-reload")]
pub(crate) use nara_asset_authoring::source::{
    ProjectCatalogueUpdate, ProjectImportInputs, ProjectInput,
};
use nara_asset_authoring::source::{ProjectImportError, ProjectImports, ProjectMount};
#[cfg(feature = "hot-reload")]
use std::{collections::BTreeSet, path::PathBuf};

#[cfg(test)]
#[path = "../../../tests/unit/project_imports.rs"]
mod tests;

pub(super) struct ProjectBackend(ProjectMount);

impl From<ProjectImportError> for AssetLoadError {
    fn from(error: ProjectImportError) -> Self {
        match error {
            ProjectImportError::Read { id, source } => Self::Read { id, source },
            ProjectImportError::ReadProduct { reference, source } => {
                Self::ReadProduct { reference, source }
            }
            ProjectImportError::ImportProduct { reference, source } => {
                Self::ImportProduct { reference, source }
            }
        }
    }
}
impl ProjectBackend {
    fn imported(
        &self,
        reference: AssetProductRef,
        database: &crate::ProjectAssetDatabase,
    ) -> Result<Option<Arc<ProjectImport>>, AssetLoadError> {
        crate::runtime::catch_asset_load(reference, || {
            self.0.imported(reference, database).map_err(Into::into)
        })
    }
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
        let imports = ProjectImports::new(importers, target.into());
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
        let imports = ProjectImports::new(importers, crate::cook::host_import_target())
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
        imports: Option<ProjectImports>,
    ) -> Result<Self, AssetLoadError> {
        use crate::AssetSourcePath;
        use nara_core::vfs::DirAssetSource;

        let asset_root = AssetSourcePath::new(asset_root)?;
        let directory = DirAssetSource::new(project_root)?;
        let project = ProjectBackend(ProjectMount::new(
            directory,
            asset_root,
            scan_options,
            imports,
        )?);
        #[cfg(feature = "hot-reload")]
        {
            let project = Arc::new(project);
            Ok(Self {
                backend: project.clone(),
                residency: Arc::default(),
                source_revision: next_source_revision(),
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
        self.import_project.as_ref()?.0.project_import_watch_root()
    }

    pub(crate) fn ignores_project_watch_path(
        &self,
        path: &std::path::Path,
        folder_event: bool,
    ) -> bool {
        self.import_project
            .as_ref()
            .is_some_and(|project| project.0.ignores_project_watch_path(path, folder_event))
    }

    pub(crate) fn project_changed_paths(
        &self,
        paths: &BTreeSet<PathBuf>,
    ) -> Option<BTreeSet<crate::AssetSourcePath>> {
        self.import_project.as_ref()?.0.project_changed_paths(paths)
    }

    pub(crate) fn project_inputs_at(
        &self,
        paths: &BTreeSet<AssetSourcePath>,
    ) -> BTreeSet<ProjectInput> {
        self.import_project
            .as_ref()
            .map(|project| project.0.project_inputs_at(paths))
            .unwrap_or_default()
    }

    pub(crate) fn read_project_catalogue(
        &self,
        paths: Option<&BTreeSet<crate::AssetSourcePath>>,
    ) -> Result<Option<ProjectCatalogueUpdate>, crate::AssetScanError> {
        match &self.import_project {
            Some(project) => project.0.read_project_catalogue(paths),
            None => Ok(None),
        }
    }

    pub(crate) fn publish_project_catalogue(&self, update: ProjectCatalogueUpdate) {
        if let Some(project) = &self.import_project {
            project.0.publish_project_catalogue(update)
        }
    }

    pub(crate) fn advance_project_inputs(&self, changed: Option<&BTreeSet<ProjectInput>>) {
        if let Some(project) = &self.import_project {
            project.0.advance_project_inputs(changed)
        }
    }

    pub(crate) fn project_snapshot(&self) -> Option<(crate::ProjectAssetDatabase, u64)> {
        self.import_project.as_ref()?.0.project_snapshot()
    }

    pub(crate) fn project_inputs_changed(
        &self,
        stamp: u64,
        observed: impl Fn(&ProjectInput) -> bool,
    ) -> bool {
        self.import_project
            .as_ref()
            .is_some_and(|project| project.0.project_inputs_changed(stamp, observed))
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

    /// Fingerprint a watched direct image without allocating or decoding its payload.
    pub(crate) fn project_image_fingerprint(
        &self,
        reference: AssetProductRef,
        database: &crate::ProjectAssetDatabase,
    ) -> Result<(blake3::Hash, blake3::Hash), AssetLoadError> {
        use std::io::{self, Read};
        let (file, meta) = self
            .import_project
            .as_ref()
            .expect("project snapshot requires a project mount")
            .open_raw(reference, Some(NpakEntryKind::Image), database)?;
        let limit = crate::importer::DEFAULT_SOURCE_LIMIT as u64;
        let mut hash = blake3::Hasher::new();
        let read_error = |source| AssetLoadError::Read {
            id: reference.source_id(),
            source,
        };
        if io::copy(&mut file.take(limit + 1), &mut hash).map_err(read_error)? > limit {
            return Err(read_error(io::Error::new(
                io::ErrorKind::InvalidData,
                "image exceeds source limit",
            )));
        }
        Ok((hash.finalize(), blake3::hash(meta.as_ron().as_bytes())))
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

impl RuntimeAssetBackend for ProjectBackend {
    fn mode(&self) -> RuntimeAssetMode {
        RuntimeAssetMode::Source
    }

    fn import_kind(&self, reference: AssetProductRef) -> Option<Option<NpakEntryKind>> {
        let database = self.0.database();
        let id = reference.source_id();
        let record = database.record_for_stable_id(id)?;
        self.0.handles(record).then(|| {
            if reference.is_primary() {
                self.0.declared_primary_kind(id)
            } else {
                None
            }
        })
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
        let database = self.0.database();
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
        let database = self.0.database();
        let id = reference.source_id();
        let record = database
            .record_for_stable_id(id)
            .ok_or(AssetLoadError::NotFound { reference })?;
        let uses_importer = self.0.handles(record);
        if uses_importer && (!reference.is_primary() || expected.is_some()) {
            return Err(AssetLoadError::ResidencyUnknown { reference });
        }
        self.open_raw(reference, expected, &database).map(drop)
    }

    fn resolve_path(&self, path: &AssetPath) -> Option<AssetId> {
        let database = self.0.database();
        let record = database.record_for_path(&self.0.scope().resolve(path))?;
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
        if reference.is_primary()
            && self.0.declared_primary_kind(reference.source_id()) == Some(NpakEntryKind::Video)
        {
            return Ok(Some(NpakEntryKind::Video));
        }
        self.kind_in_catalogue(reference, &self.0.database())
    }

    fn validate_kind(&self, id: AssetId, expected: NpakEntryKind) -> Result<(), AssetError> {
        let database = self.0.database();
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
        // A project mount cannot provide positional snapshots, including for named products.
        if expected == NpakEntryKind::Video {
            if reference.is_primary() {
                validate_kind(
                    reference.source_id(),
                    expected,
                    self.0.declared_primary_kind(reference.source_id()),
                )?;
            }
            return Err(
                AssetLoadError::StreamingRequired { reference }.into_kind_request(reference)
            );
        }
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
        self.0.database().record_for_stable_id(id)?.meta().cloned()
    }

    fn read_product_range(
        &self,
        product: AssetProductRef,
        _offset: u64,
        _len: usize,
    ) -> std::io::Result<Option<Vec<u8>>> {
        self.ensure_product_present(product)?;
        Ok(None)
    }

    fn open_product_slice(
        &self,
        product: AssetProductRef,
    ) -> std::io::Result<Option<Arc<dyn nara_core::ReopenableBytes>>> {
        self.ensure_product_present(product)?;
        Ok(None)
    }

    fn product_uncompressed_len(&self, product: AssetProductRef) -> std::io::Result<Option<u64>> {
        self.ensure_product_present(product)?;
        Ok(None)
    }

    fn resolve_product_snapshot(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<ProductSnapshotResolution, AssetLoadError> {
        // A project import is a whole-source operation even when it produces a
        // streamable cooked bundle. Reject before starting the importer.
        if expected == Some(NpakEntryKind::Video) {
            return Ok(ProductSnapshotResolution::WholeReadRequired);
        }
        let database = self.0.database();
        if let Some(import) = self.imported(reference, &database)? {
            import.product(reference, expected)?;
            return Ok(ProductSnapshotResolution::WholeReadRequired);
        }
        let id = reference.source_id();
        if !reference.is_primary() || database.record_for_stable_id(id).is_none() {
            return Err(AssetLoadError::NotFound { reference });
        }
        if let Some(expected) = expected {
            Self::validate_primary_kind(&database, id, expected, Self::source_kind(&database, id))
                .map_err(read_kind_error)?;
        }
        Ok(ProductSnapshotResolution::WholeReadRequired)
    }
}

impl ProjectBackend {
    fn ensure_product_present(&self, product: AssetProductRef) -> std::io::Result<()> {
        let database = self.0.database();
        match self.imported(product, &database) {
            Ok(Some(import)) => {
                if import.bundle.get(product).is_some() {
                    Ok(())
                } else {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("project import does not contain product '{product}'"),
                    ))
                }
            }
            Ok(None) => {
                if product.is_primary()
                    && database.record_for_stable_id(product.source_id()).is_some()
                {
                    Ok(())
                } else {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("project does not contain product '{product}'"),
                    ))
                }
            }
            Err(AssetLoadError::NotFound { .. }) => Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("project does not contain product '{product}'"),
            )),
            // Preserve failures on catalogued project assets as non-NotFound so overlays never
            // silently fall through to stale fallback bytes.
            Err(error) => Err(std::io::Error::other(error)),
        }
    }

    fn read_raw(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
        database: &crate::ProjectAssetDatabase,
    ) -> Result<(RuntimeAssetPayload, crate::AssetMeta), AssetLoadError> {
        let id = reference.source_id();
        let (mut file, meta) = self.open_raw(reference, expected, database)?;
        let actual = Self::source_kind(database, id);
        let limit = match (expected, actual) {
            (Some(NpakEntryKind::TileSet), _) => crate::tilemap::MAX_TILESET_SOURCE_BYTES,
            (Some(NpakEntryKind::AnimationGraph), _)
            | (None, Some(NpakEntryKind::AnimationGraph)) => {
                crate::MAX_ANIMATION_GRAPH_SOURCE_BYTES
            }
            (Some(NpakEntryKind::SpriteAnimation), _)
            | (None, Some(NpakEntryKind::SpriteAnimation)) => {
                crate::MAX_SPRITE_ANIMATION_SOURCE_BYTES
            }
            (Some(NpakEntryKind::PropertyAnimation), _)
            | (None, Some(NpakEntryKind::PropertyAnimation)) => 8 * 1024 * 1024,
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
        let (file, meta) = crate::source::open_indexed_source(self.0.directory(), record)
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
            Self::validate_primary_kind(database, id, expected, Self::source_kind(database, id))
                .map_err(read_kind_error)?;
        }
        Ok((file, meta))
    }
}

pub(crate) trait ImportPayload {
    fn product(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<&crate::ImportedProduct, AssetLoadError>;
    fn read_product(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError>;
    #[cfg(feature = "hot-reload")]
    fn validate_product_kind(
        &self,
        reference: AssetProductRef,
        expected: NpakEntryKind,
    ) -> Result<(), AssetError>;
}
impl ImportPayload for ProjectImport {
    fn product(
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

    fn read_product(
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
    fn validate_product_kind(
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
        crate::direct_source_kind(record.meta()?.importer(), record.path())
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

#[cfg(all(feature = "authoring", any(unix, windows)))]
use std::sync::{PoisonError, RwLock};
use std::{collections::BTreeMap, fmt, sync::Arc};
#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
use std::{collections::BTreeSet, path::PathBuf};

use nara_core::{
    AssetId,
    vfs::{AssetSource, MemoryAssetSource},
};
use nara_ecs::Resource;

use crate::{
    AssetError, AssetLeaseRegistry, AssetLoadError, AssetPath, AssetProductRef, ImportedProductId,
    NpakEntryKind,
};

mod overlay;
#[cfg(feature = "cooked")]
pub(crate) mod segments;
#[cfg(feature = "cooked")]
pub use segments::{
    SegmentBudgetConfig, SegmentBudgetLease, SegmentCancellation, SegmentError, SegmentGet,
    SegmentHttpResponse, SegmentMemory, SegmentSink, SegmentTransport, SegmentedAssetBackend,
};

#[cfg(feature = "cooked")]
pub type RuntimeAssetRequest<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), AssetLoadError>> + Send + 'a>>;

/// Selects the byte format the runtime loader should decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeAssetMode {
    Source,
    Cooked,
}

/// The selected product's bytes, format, and import-time dependencies.
pub struct RuntimeAssetPayload {
    pub bytes: Vec<u8>,
    pub mode: RuntimeAssetMode,
    pub dependencies: Vec<AssetProductRef>,
}

impl RuntimeAssetPayload {
    pub fn new(bytes: Vec<u8>, mode: RuntimeAssetMode) -> Self {
        Self {
            bytes,
            mode,
            dependencies: Vec::new(),
        }
    }
}

/// Holds a backend's GPU upload reservation until dropped.
#[must_use]
pub struct GpuStagingLease {
    _guard: Box<dyn Send + Sync>,
}

impl GpuStagingLease {
    pub fn new(guard: impl Send + Sync + 'static) -> Self {
        Self {
            _guard: Box::new(guard),
        }
    }
}

/// A shareable byte source indexed by persistent asset product references.
pub trait RuntimeAssetBackend: Send + Sync + 'static {
    fn mode(&self) -> RuntimeAssetMode;

    /// Reserves upload bytes. `Ok(None)` means this backend does not track staging.
    /// Return [`AssetLoadError::GpuStagingBusy`] if active leases temporarily prevent a fit.
    fn reserve_gpu_staging(
        &self,
        _bytes: usize,
    ) -> Result<Option<GpuStagingLease>, AssetLoadError> {
        Ok(None)
    }

    fn read_asset(
        &self,
        id: AssetId,
        expected_cooked_kind: Option<NpakEntryKind>,
    ) -> Result<Vec<u8>, AssetLoadError>;

    /// Reads an exact product. A primary-only source may implement `read_asset` alone.
    fn read_product(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        if !reference.is_primary() {
            return Err(AssetLoadError::NotFound { reference });
        }
        self.read_asset(reference.source_id(), expected)
            .map(|bytes| RuntimeAssetPayload::new(bytes, self.mode()))
    }

    /// Reads only locally available bytes. Network-backed sources must never fetch here.
    fn read_resident(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        self.read_product(reference, expected)
    }

    /// Checks local availability without fetching. Indexed backends use metadata and do not
    /// verify payload readability. The fallback reads resident bytes. Project mounts also use
    /// metadata for indexed files when no import is needed to resolve the product or kind.
    #[must_use]
    fn is_resident(&self, reference: AssetProductRef, expected: Option<NpakEntryKind>) -> bool {
        self.probe_resident(reference, expected).is_ok()
    }

    /// The detailed residency check. Indexed backends override this with a metadata lookup.
    /// A cold product returns `NotResident` so overlays can distinguish it from an absent key.
    fn probe_resident(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<(), AssetLoadError> {
        self.read_resident(reference, expected).map(drop)
    }

    /// Associates a mount's pins with an evictable cache. Keep a weak reference so replacing
    /// the mounted source expires the registration even if the byte cache is retained.
    fn attach_lease_registry(&self, _leases: &Arc<AssetLeaseRegistry>) {}

    /// Ensures a product is locally readable before invoking a synchronous loader.
    #[cfg(feature = "cooked")]
    fn request<'a>(
        &'a self,
        reference: AssetProductRef,
        cancel: &'a SegmentCancellation,
    ) -> RuntimeAssetRequest<'a> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(SegmentError::Cancelled.into());
            }
            self.read_resident(reference, None).map(drop)
        })
    }

    fn resolve_path(&self, _path: &AssetPath) -> Option<AssetId> {
        None
    }

    /// Reports the primary product's kind when the source has a type index.
    fn kind(&self, _id: AssetId) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        Ok(None)
    }

    /// Whether linked typed requests must validate against the build index before claiming a slot.
    fn has_verified_product_kinds(&self) -> bool {
        false
    }

    /// Whether a missing kind indicates a missing entry in the product index.
    fn has_product_kind_index(&self) -> bool {
        self.has_verified_product_kinds()
    }

    /// Reports the exact product's kind. Development sources may import the bundle to resolve it.
    fn product_kind(
        &self,
        reference: AssetProductRef,
    ) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        if reference.is_primary() {
            self.kind(reference.source_id())
        } else {
            Ok(None)
        }
    }

    /// Checks a typed request before the server claims a handle. Sources without a type index
    /// can leave format validation to the loader.
    fn validate_kind(&self, id: AssetId, expected: NpakEntryKind) -> Result<(), AssetError> {
        let actual = self
            .kind(id)
            .map_err(|error| error.into_kind_request(AssetProductRef::primary(id)))?;
        validate_kind(id, expected, actual)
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
            .map_err(|error| error.into_kind_request(reference))?;
        validate_product_kind(reference, expected, actual)
    }

    #[cfg(feature = "authoring")]
    fn meta(&self, _id: AssetId) -> Option<crate::AssetMeta> {
        None
    }
}

#[cfg(all(feature = "cooked", target_arch = "wasm32", target_os = "unknown"))]
thread_local! {
    static WEB_PRELOAD: std::cell::RefCell<Option<RuntimeAssetSource>> = const { std::cell::RefCell::new(None) };
}

/// A byte source shared between the asset server and its loader jobs.
#[derive(Clone, Resource)]
pub struct RuntimeAssetSource {
    backend: Arc<dyn RuntimeAssetBackend>,
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    import_project: Option<Arc<ProjectBackend>>,
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    product_overrides: Arc<std::collections::BTreeSet<AssetProductRef>>,
}

impl RuntimeAssetSource {
    pub fn new(backend: impl RuntimeAssetBackend) -> Self {
        Self {
            backend: Arc::new(backend),
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            import_project: None,
            #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
            product_overrides: Arc::default(),
        }
    }

    #[must_use]
    pub fn backend(&self) -> &dyn RuntimeAssetBackend {
        self.backend.as_ref()
    }

    #[must_use]
    pub fn is_resident(&self, reference: AssetProductRef, expected: Option<NpakEntryKind>) -> bool {
        self.backend.is_resident(reference, expected)
    }

    /// Reserves upload bytes if the mounted backend tracks staging.
    pub fn reserve_gpu_staging(
        &self,
        bytes: usize,
    ) -> Result<Option<GpuStagingLease>, AssetLoadError> {
        self.backend.reserve_gpu_staging(bytes)
    }

    #[cfg(feature = "cooked")]
    pub async fn request_product(
        &self,
        reference: AssetProductRef,
        cancel: &SegmentCancellation,
    ) -> Result<(), AssetLoadError> {
        self.backend.request(reference, cancel).await
    }

    /// Uses the virtual UUID paths returned by [`super::asset_id_path`].
    pub fn from_memory(mode: RuntimeAssetMode, files: MemoryAssetSource) -> Self {
        Self::from_memory_with_kinds(mode, files, [])
    }

    /// Adds a type index for UUIDs that must be resolved through untyped dependency references.
    /// Bytes use the same virtual paths as [`Self::from_memory`].
    pub fn from_memory_with_kinds(
        mode: RuntimeAssetMode,
        files: MemoryAssetSource,
        kinds: impl IntoIterator<Item = (AssetId, NpakEntryKind)>,
    ) -> Self {
        Self::from_memory_products(
            mode,
            files,
            kinds
                .into_iter()
                .map(|(id, kind)| (AssetProductRef::primary(id), kind)),
        )
    }

    /// Uses [`super::asset_product_path`] for both primary and auxiliary products.
    pub fn from_memory_products(
        mode: RuntimeAssetMode,
        files: MemoryAssetSource,
        kinds: impl IntoIterator<Item = (AssetProductRef, NpakEntryKind)>,
    ) -> Self {
        Self::new(MemoryBackend {
            mode,
            entries: MemoryBackend::index(&files),
            files,
            kinds: kinds.into_iter().collect(),
        })
    }

    #[cfg(all(feature = "cooked", any(unix, windows)))]
    pub fn from_npak(path: impl AsRef<std::path::Path>) -> Result<Self, AssetLoadError> {
        let archive = crate::cooked::NpakArchive::open(path)?;
        Ok(Self::from_npak_archive(Arc::new(archive)))
    }

    /// Mounts an immutable cooked archive already loaded into memory.
    #[cfg(feature = "cooked")]
    pub fn from_npak_bytes(bytes: impl Into<Arc<[u8]>>) -> Result<Self, AssetLoadError> {
        let archive = crate::cooked::NpakArchive::from_bytes(bytes)?;
        Ok(Self::from_npak_archive(Arc::new(archive)))
    }

    /// Fetches only the boot pack and stages the verified backend for synchronous app construction.
    #[cfg(all(feature = "cooked", target_arch = "wasm32", target_os = "unknown"))]
    pub async fn preload_web(config: SegmentBudgetConfig) -> Result<(), AssetLoadError> {
        let backend = SegmentedAssetBackend::from_web_boot(config).await?;
        WEB_PRELOAD.with(|source| source.replace(Some(Self::new(backend))));
        Ok(())
    }

    /// Takes the backend after `preload_web`. Later products still require an async request.
    #[cfg(all(feature = "cooked", target_arch = "wasm32", target_os = "unknown"))]
    pub fn from_web_preload() -> Result<Option<Self>, AssetLoadError> {
        Ok(WEB_PRELOAD.with(|source| source.take()))
    }

    #[cfg(feature = "cooked")]
    pub fn from_npak_archive(archive: Arc<crate::cooked::NpakArchive>) -> Self {
        Self::new(ArchiveBackend(archive))
    }

    /// Opens a read-only index of the project's existing sidecars. Logical load paths are
    /// relative to `asset_root`, which is itself relative to `project_root`.
    #[cfg(all(feature = "authoring", any(unix, windows)))]
    pub fn from_project_dir(
        project_root: impl AsRef<std::path::Path>,
        asset_root: &str,
    ) -> Result<Self, AssetLoadError> {
        Self::open_project(project_root.as_ref(), asset_root, None)
    }

    /// Opens a project with adapters and an in-memory bundle cache. This mount does not write
    /// to the project's import cache.
    #[cfg(all(feature = "authoring", any(unix, windows)))]
    pub fn from_project_dir_with_importers(
        project_root: impl AsRef<std::path::Path>,
        asset_root: &str,
        importers: crate::ImporterRegistry,
        target: impl Into<String>,
    ) -> Result<Self, AssetLoadError> {
        let imports = project_imports::ProjectImports::new(importers, target.into());
        Self::open_project(project_root.as_ref(), asset_root, Some(imports))
    }

    /// Opens a development mount with the host Cook target and the project's shared disk cache.
    /// Cache I/O is best-effort and starts only when a cacheable import needs it.
    #[cfg(all(feature = "cook", any(unix, windows)))]
    pub fn from_project_dir_with_importers_and_cache(
        project_root: impl AsRef<std::path::Path>,
        asset_root: &str,
        importers: crate::ImporterRegistry,
    ) -> Result<Self, AssetLoadError> {
        let imports =
            project_imports::ProjectImports::new(importers, crate::cook::host_import_target())
                .with_disk_cache();
        Self::open_project(project_root.as_ref(), asset_root, Some(imports))
    }

    #[cfg(all(feature = "authoring", any(unix, windows)))]
    fn open_project(
        project_root: &std::path::Path,
        asset_root: &str,
        imports: Option<project_imports::ProjectImports>,
    ) -> Result<Self, AssetLoadError> {
        use crate::{AssetPathScope, AssetScanMode, AssetSourcePath, ProjectAssetDatabase};
        use nara_core::vfs::DirAssetSource;

        let asset_root = AssetSourcePath::new(asset_root)?;
        let directory = DirAssetSource::new(project_root)?;
        let database = ProjectAssetDatabase::scan(
            directory.root(),
            std::slice::from_ref(&asset_root),
            AssetScanMode::ReadOnly,
        )?;
        let project = ProjectBackend {
            directory,
            database: RwLock::new(database),
            scope: AssetPathScope::under(asset_root),
            imports,
        };
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        {
            let project = Arc::new(project);
            Ok(Self {
                backend: project.clone(),
                import_project: Some(project),
                product_overrides: Arc::default(),
            })
        }
        #[cfg(not(all(feature = "hot-reload", any(unix, windows))))]
        Ok(Self::new(project))
    }
}

#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
impl RuntimeAssetSource {
    pub(crate) fn has_product_override(&self, reference: AssetProductRef) -> bool {
        self.product_overrides.contains(&reference)
    }

    pub(crate) fn project_import_watch_root(&self) -> Option<(&std::path::Path, &str)> {
        let project = self.import_project.as_ref()?;
        Some((project.directory.root(), project.scope.prefix()?.as_str()))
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

    pub(crate) fn project_sources_at(
        &self,
        paths: &BTreeSet<crate::AssetSourcePath>,
    ) -> BTreeSet<AssetId> {
        let Some(project) = &self.import_project else {
            return BTreeSet::new();
        };
        let database = project.database();
        paths
            .iter()
            .filter_map(|path| {
                let record = database.record_for_path_ignoring_case(path)?;
                AssetId::try_from(record.stable_id()).ok()
            })
            .collect()
    }

    pub(crate) fn read_project_catalogue(
        &self,
        paths: Option<&BTreeSet<crate::AssetSourcePath>>,
    ) -> Result<Option<ProjectCatalogueUpdate>, crate::AssetScanError> {
        let Some(project) = &self.import_project else {
            return Ok(None);
        };
        if let Some(paths) = paths
            && let Some(database) = project.update_known_sources(paths)
        {
            return Ok(Some(ProjectCatalogueUpdate {
                database,
                changed: Some(self.project_sources_at(paths)),
            }));
        }
        project
            .scope
            .prefix()
            .map(|root| {
                crate::ProjectAssetDatabase::scan_read_only(
                    &project.directory,
                    std::slice::from_ref(root),
                )
                .map(|report| ProjectCatalogueUpdate {
                    database: report.database,
                    changed: None,
                })
            })
            .transpose()
    }

    pub(crate) fn publish_project_catalogue(&self, database: crate::ProjectAssetDatabase) {
        if let Some(project) = &self.import_project {
            *project
                .database
                .write()
                .unwrap_or_else(PoisonError::into_inner) = database;
        }
    }

    pub(crate) fn project_import(
        &self,
        reference: AssetProductRef,
    ) -> Result<Option<Arc<crate::runtime::ProjectImport>>, AssetLoadError> {
        match &self.import_project {
            Some(project) => project.imported(reference, &project.database()),
            None => Ok(None),
        }
    }
}

#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
pub(crate) struct ProjectCatalogueUpdate {
    pub(crate) database: crate::ProjectAssetDatabase,
    pub(crate) changed: Option<BTreeSet<AssetId>>,
}

impl fmt::Debug for RuntimeAssetSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RuntimeAssetSource")
            .field("mode", &self.backend.mode())
            .finish_non_exhaustive()
    }
}

impl PartialEq for RuntimeAssetSource {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.backend, &other.backend)
    }
}

impl Eq for RuntimeAssetSource {}

struct MemoryBackend {
    mode: RuntimeAssetMode,
    files: MemoryAssetSource,
    kinds: BTreeMap<AssetProductRef, NpakEntryKind>,
    // UUID-named directories are tracked too, so an overlay only falls back for absent keys.
    entries: BTreeMap<AssetProductRef, bool>,
}

impl MemoryBackend {
    fn index(files: &MemoryAssetSource) -> BTreeMap<AssetProductRef, bool> {
        files
            .list_dir(&nara_core::vfs::AssetPath::ROOT)
            .into_iter()
            .flatten()
            .filter_map(|path| {
                let (source, product) = match path.as_str().split_once('.') {
                    Some((source, product)) => {
                        (source, ImportedProductId::parse_subproduct(product).ok()?)
                    }
                    None => (path.as_str(), ImportedProductId::PRIMARY),
                };
                let id: AssetId = source.parse().ok()?;
                if id.as_uuid().hyphenated().encode_lower(&mut [0; 36]) != source {
                    return None;
                }
                let is_file = files.list_dir(&path).is_err();
                Some((AssetProductRef::from_asset_id(id, product), is_file))
            })
            .collect()
    }
}

impl RuntimeAssetBackend for MemoryBackend {
    fn mode(&self) -> RuntimeAssetMode {
        self.mode
    }

    fn has_product_kind_index(&self) -> bool {
        !self.kinds.is_empty()
    }

    fn read_asset(
        &self,
        id: AssetId,
        expected: Option<NpakEntryKind>,
    ) -> Result<Vec<u8>, AssetLoadError> {
        let reference = AssetProductRef::primary(id);
        check_read_kind(self, id, expected)?;
        let bytes = super::read_asset(&self.files, id).map_err(|source| {
            if source.kind() == std::io::ErrorKind::NotFound {
                AssetLoadError::NotFound { reference }
            } else {
                AssetLoadError::Read { id, source }
            }
        })?;
        Ok(bytes)
    }

    fn kind(&self, id: AssetId) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        self.product_kind(AssetProductRef::primary(id))
    }

    fn product_kind(
        &self,
        reference: AssetProductRef,
    ) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        Ok(self.kinds.get(&reference).copied())
    }

    fn probe_resident(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<(), AssetLoadError> {
        if reference.is_primary() {
            check_read_kind(self, reference.source_id(), expected)?;
        } else if let Some(expected) = expected {
            self.validate_product_kind(reference, expected)?;
        }
        match self.entries.get(&reference) {
            Some(true) => Ok(()),
            Some(false) => {
                let source = std::io::ErrorKind::IsADirectory.into();
                Err(if reference.is_primary() {
                    AssetLoadError::Read {
                        id: reference.source_id(),
                        source,
                    }
                } else {
                    AssetLoadError::ReadProduct { reference, source }
                })
            }
            None => Err(AssetLoadError::NotFound { reference }),
        }
    }

    fn read_product(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        if reference.is_primary() {
            let bytes = self.read_asset(reference.source_id(), expected)?;
            return Ok(RuntimeAssetPayload::new(bytes, self.mode));
        }
        if let Some(expected) = expected {
            self.validate_product_kind(reference, expected)?;
        }
        let bytes = self
            .files
            .read_bytes(&super::asset_product_path(reference))
            .map_err(|source| {
                if source.kind() == std::io::ErrorKind::NotFound {
                    AssetLoadError::NotFound { reference }
                } else {
                    AssetLoadError::ReadProduct { reference, source }
                }
            })?;
        Ok(RuntimeAssetPayload::new(bytes, self.mode))
    }
}

#[cfg(feature = "cooked")]
struct ArchiveBackend(Arc<crate::cooked::NpakArchive>);

#[cfg(feature = "cooked")]
impl RuntimeAssetBackend for ArchiveBackend {
    fn mode(&self) -> RuntimeAssetMode {
        RuntimeAssetMode::Cooked
    }

    fn has_product_kind_index(&self) -> bool {
        true
    }

    fn read_asset(
        &self,
        id: AssetId,
        kind: Option<NpakEntryKind>,
    ) -> Result<Vec<u8>, AssetLoadError> {
        self.read_product(AssetProductRef::primary(id), kind)
            .map(|payload| payload.bytes)
    }

    fn kind(&self, id: AssetId) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        self.product_kind(AssetProductRef::primary(id))
    }

    fn product_kind(
        &self,
        reference: AssetProductRef,
    ) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        Ok(self.0.entry_product(reference).map(|entry| entry.kind))
    }

    fn probe_resident(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<(), AssetLoadError> {
        let entry = self
            .0
            .entry_product(reference)
            .ok_or(AssetLoadError::NotFound { reference })?;
        check_resident_kind(reference, expected, entry.kind)
    }

    fn read_product(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        let result = match expected {
            Some(kind) => self.0.read_product_kind(reference, kind),
            None => self.0.read_product(reference),
        };
        let bytes = result.map_err(|error| match error {
            crate::cooked::NpakError::NotFound(reference) => AssetLoadError::NotFound { reference },
            error => error.into(),
        })?;
        Ok(RuntimeAssetPayload::new(bytes, self.mode()))
    }
}

#[cfg(feature = "cooked")]
fn check_resident_kind(
    reference: AssetProductRef,
    expected: Option<NpakEntryKind>,
    actual: NpakEntryKind,
) -> Result<(), AssetLoadError> {
    if let Some(expected) = expected.filter(|&kind| kind != actual) {
        return Err(crate::cooked::NpakError::WrongKind {
            reference,
            expected,
            actual,
        }
        .into());
    }
    Ok(())
}

fn validate_product_kind(
    reference: AssetProductRef,
    expected: NpakEntryKind,
    actual: Option<NpakEntryKind>,
) -> Result<(), AssetError> {
    if let Some(actual) = actual.filter(|&actual| actual != expected) {
        return Err(AssetError::WrongRuntimeProductKind {
            reference,
            expected,
            actual,
        });
    }
    Ok(())
}

#[cfg(all(feature = "authoring", any(unix, windows)))]
struct ProjectBackend {
    directory: nara_core::vfs::DirAssetSource,
    database: RwLock<crate::ProjectAssetDatabase>,
    scope: crate::AssetPathScope,
    imports: Option<project_imports::ProjectImports>,
}

#[cfg(all(feature = "authoring", any(unix, windows)))]
mod project_imports;

#[cfg(all(feature = "authoring", any(unix, windows)))]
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
        let id = reference.source_id();
        if !reference.is_primary() || database.record_for_stable_id(id.into()).is_none() {
            return Err(AssetLoadError::NotFound { reference });
        }
        let actual = Self::source_kind(&database, id);
        if let Some(expected) = expected {
            Self::validate_primary_kind(&database, id, expected, actual)
                .map_err(read_kind_error)?;
        }
        let limit = match (expected, actual) {
            (Some(NpakEntryKind::TileSet), _) => crate::tilemap::MAX_TILESET_SOURCE_BYTES,
            (Some(NpakEntryKind::AnimationGraph), _)
            | (None, Some(NpakEntryKind::AnimationGraph)) => {
                crate::MAX_ANIMATION_GRAPH_SOURCE_BYTES
            }
            (Some(NpakEntryKind::SpriteAnimation | NpakEntryKind::PropertyAnimation), _) => {
                8 * 1024 * 1024
            }
            _ => crate::importer::DEFAULT_SOURCE_LIMIT,
        };
        let bytes = self.read_source(&database, id, limit as u64)?;
        Ok(RuntimeAssetPayload::new(bytes, self.mode()))
    }

    fn probe_resident(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<(), AssetLoadError> {
        let database = self.database();
        let id = reference.source_id();
        let record = database
            .record_for_stable_id(id.into())
            .ok_or(AssetLoadError::NotFound { reference })?;
        let uses_importer = self
            .imports
            .as_ref()
            .is_some_and(|imports| imports.handles(record));
        if uses_importer && (!reference.is_primary() || expected.is_some()) {
            return self.read_resident(reference, expected).map(drop);
        }
        if !reference.is_primary() {
            return Err(AssetLoadError::NotFound { reference });
        }
        if let Some(expected) = expected {
            Self::validate_primary_kind(&database, id, expected, Self::source_kind(&database, id))
                .map_err(read_kind_error)?;
        }
        super::ProjectAssetSource::new(&self.directory, &database)
            .open_asset(id)
            .map(drop)
            .map_err(|source| AssetLoadError::Read { id, source })
    }

    fn resolve_path(&self, path: &AssetPath) -> Option<AssetId> {
        let database = self.database();
        let record = database.record_for_path(&self.scope.resolve(path))?;
        AssetId::try_from_uuid(record.stable_id().as_uuid()).ok()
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
        self.database()
            .record_for_stable_id(id.into())?
            .meta()
            .cloned()
    }
}

#[cfg(all(feature = "authoring", any(unix, windows)))]
impl crate::runtime::ProjectImport {
    pub(crate) fn read_product(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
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
        Ok(RuntimeAssetPayload {
            bytes: product.bytes.clone(),
            mode: RuntimeAssetMode::Cooked,
            dependencies: product.dependencies.clone(),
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

#[cfg(all(feature = "authoring", any(unix, windows)))]
impl ProjectBackend {
    /// Holds a consistent catalogue snapshot without locking during I/O.
    fn database(&self) -> crate::ProjectAssetDatabase {
        self.database
            .read()
            .unwrap_or_else(PoisonError::into_inner)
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
        let record = database.record_for_stable_id(id.into())?;
        crate::builtin_importer_primary_kind(record.meta()?.importer())
    }

    fn validate_primary_kind(
        database: &crate::ProjectAssetDatabase,
        id: AssetId,
        expected: NpakEntryKind,
        actual: Option<NpakEntryKind>,
    ) -> Result<(), AssetError> {
        if actual.is_none() && database.record_for_stable_id(id.into()).is_some() {
            return Err(AssetError::UnknownRuntimeKind(id));
        }
        validate_kind(id, expected, actual)
    }
}

fn validate_kind(
    id: AssetId,
    expected: NpakEntryKind,
    actual: Option<NpakEntryKind>,
) -> Result<(), AssetError> {
    if let Some(actual) = actual.filter(|&actual| actual != expected) {
        return Err(AssetError::WrongRuntimeKind {
            id,
            expected,
            actual,
        });
    }
    Ok(())
}

fn check_read_kind(
    backend: &impl RuntimeAssetBackend,
    id: AssetId,
    expected: Option<NpakEntryKind>,
) -> Result<(), AssetLoadError> {
    if let Some(expected) = expected {
        backend
            .validate_kind(id, expected)
            .map_err(read_kind_error)?;
    }
    Ok(())
}

fn read_kind_error(error: AssetError) -> AssetLoadError {
    match error {
        AssetError::WrongRuntimeKind {
            id,
            expected,
            actual,
        } => AssetLoadError::WrongKind {
            id,
            expected,
            actual,
        },
        error => AssetLoadError::Request(error),
    }
}

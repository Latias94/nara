#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
use crate::AssetSourcePath;
#[cfg(all(feature = "authoring", any(unix, windows)))]
use std::sync::{PoisonError, RwLock};
#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
use std::{collections::BTreeSet, path::PathBuf};
use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    sync::{Arc, Mutex},
};

use nara_core::{
    AssetId,
    vfs::{AssetSource, MemoryAssetSource},
};
use nara_ecs::Resource;

use crate::{
    AssetDependencyEdge, AssetError, AssetLeaseRegistry, AssetLoadError, AssetPath,
    AssetProductRef, ImportedProductId, NpakEntryKind,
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

/// A metadata-only observation of one exact product in a mounted source.
#[derive(Debug, Clone)]
pub enum AssetResidency {
    Resident,
    Cold(AssetProductRef),
    Missing(AssetProductRef),
    Error(Arc<AssetLoadError>),
    Unknown,
}

impl AssetResidency {
    pub fn into_result(self, reference: AssetProductRef) -> Result<(), AssetLoadError> {
        match self {
            Self::Resident => Ok(()),
            Self::Cold(reference) => Err(AssetLoadError::NotResident { reference }),
            Self::Missing(reference) => Err(AssetLoadError::NotFound { reference }),
            Self::Error(error) => {
                Err(Arc::try_unwrap(error).unwrap_or_else(AssetLoadError::ResidencyProbe))
            }
            Self::Unknown => Err(AssetLoadError::ResidencyUnknown { reference }),
        }
    }
}

impl From<Result<(), AssetLoadError>> for AssetResidency {
    fn from(result: Result<(), AssetLoadError>) -> Self {
        match result {
            Ok(()) => Self::Resident,
            Err(AssetLoadError::NotResident { reference }) => Self::Cold(reference),
            Err(AssetLoadError::NotFound { reference }) => Self::Missing(reference),
            Err(AssetLoadError::ResidencyUnknown { .. }) => Self::Unknown,
            Err(error) => Self::Error(Arc::new(error)),
        }
    }
}

/// The selected product's bytes, format, and import-time dependencies.
pub struct RuntimeAssetPayload {
    pub bytes: Vec<u8>,
    pub mode: RuntimeAssetMode,
    pub dependencies: Vec<AssetProductRef>,
    pub dependency_edges: Vec<AssetDependencyEdge>,
}

impl RuntimeAssetPayload {
    pub fn new(bytes: Vec<u8>, mode: RuntimeAssetMode) -> Self {
        Self {
            bytes,
            mode,
            dependencies: Vec::new(),
            dependency_edges: Vec::new(),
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

    /// Checks local availability without fetching or validating payload bytes.
    #[must_use]
    fn is_resident(&self, reference: AssetProductRef, expected: Option<NpakEntryKind>) -> bool {
        matches!(
            self.residency(reference, expected),
            AssetResidency::Resident
        )
    }

    /// Observes resident metadata without opening the product payload.
    fn residency(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> AssetResidency {
        self.probe_resident(reference, expected).into()
    }

    /// A metadata-only check. Return `NotResident` for a known cold product, `NotFound`
    /// for an absent one, or `ResidencyUnknown` when local availability cannot be determined.
    /// Backends that can return `NotResident` from a read should report when the product warms.
    fn probe_resident(
        &self,
        reference: AssetProductRef,
        _expected: Option<NpakEntryKind>,
    ) -> Result<(), AssetLoadError> {
        Err(AssetLoadError::ResidencyUnknown { reference })
    }

    /// Changes whenever the answers to `probe_resident` can change. Immutable backends can
    /// return a constant. `None` leaves metadata lookups uncached.
    fn residency_generation(&self) -> Option<u64> {
        None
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

    /// Reports whether this backend provides an asset-root-relative path index.
    fn supports_path_lookup(&self) -> bool {
        false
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
    residency: Arc<Mutex<ResidencyCache>>,
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    import_project: Option<Arc<ProjectBackend>>,
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    product_overrides: Arc<std::collections::BTreeSet<AssetProductRef>>,
}

#[derive(Default)]
struct ResidencyCache {
    generation: u64,
    products: HashMap<(AssetProductRef, Option<NpakEntryKind>), AssetResidency>,
}

impl RuntimeAssetSource {
    pub fn new(backend: impl RuntimeAssetBackend) -> Self {
        Self {
            backend: Arc::new(backend),
            residency: Arc::default(),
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

    /// Resolves an asset-root-relative path using the mounted source or archive index.
    #[must_use]
    pub fn resolve_path(&self, path: &AssetPath) -> Option<AssetId> {
        self.backend.resolve_path(path)
    }

    /// Reports whether this mounted source can resolve asset-root-relative paths.
    /// Source mounts and path-indexed archives return `true`; segmented Web mounts return `false`.
    #[must_use]
    pub fn supports_path_lookup(&self) -> bool {
        self.backend.supports_path_lookup()
    }

    #[must_use]
    pub fn is_resident(&self, reference: AssetProductRef, expected: Option<NpakEntryKind>) -> bool {
        matches!(
            self.residency(reference, expected),
            AssetResidency::Resident
        )
    }

    /// Probes local availability without reading, importing, or downloading a payload.
    #[must_use]
    pub fn residency(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> AssetResidency {
        let Some(generation) = self.backend.residency_generation() else {
            return self.backend.residency(reference, expected);
        };
        let mut cache = self
            .residency
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.generation != generation {
            cache.products.clear();
            cache.generation = generation;
        }
        let key = (reference, expected);
        if let Some(result) = cache.products.get(&key) {
            return result.clone();
        }
        if cache.products.len() >= 4_096 {
            cache.products.clear();
        }
        let result = self.backend.residency(reference, expected);
        cache.products.insert(key, result.clone());
        result
    }

    pub(crate) fn reset_residency_cache(&mut self) {
        self.residency = Arc::default();
    }

    /// Validates bytes when an explicit load needs to check a dependency on an unindexed source.
    pub fn require_resident(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<(), AssetLoadError> {
        match self.residency(reference, expected) {
            AssetResidency::Unknown => self.backend.read_resident(reference, expected).map(drop),
            result => result.into_result(reference),
        }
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
        Self::from_project_dir_with_scan_options(project_root, asset_root, Default::default())
    }

    /// Opens a project source using the same ignore patterns as its authoring scan.
    #[cfg(all(feature = "authoring", any(unix, windows)))]
    pub fn from_project_dir_with_scan_options(
        project_root: impl AsRef<std::path::Path>,
        asset_root: &str,
        scan_options: crate::AssetScanOptions,
    ) -> Result<Self, AssetLoadError> {
        Self::open_project(project_root.as_ref(), asset_root, scan_options, None)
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
        Self::from_project_dir_with_importers_and_scan_options(
            project_root,
            asset_root,
            importers,
            target,
            Default::default(),
        )
    }

    /// Opens a project preview mount with custom importers and ignore rules.
    #[cfg(all(feature = "authoring", any(unix, windows)))]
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
        let imports =
            project_imports::ProjectImports::new(importers, crate::cook::host_import_target())
                .with_disk_cache();
        Self::open_project(
            project_root.as_ref(),
            asset_root,
            scan_options,
            Some(imports),
        )
    }

    #[cfg(all(feature = "authoring", any(unix, windows)))]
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
        #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
        {
            let project = Arc::new(project);
            Ok(Self {
                backend: project.clone(),
                residency: Arc::default(),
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
    ) -> Result<Option<Arc<crate::runtime::ProjectImport>>, AssetLoadError> {
        match &self.import_project {
            Some(project) => project.imported(reference, &project.database()),
            None => Ok(None),
        }
    }

    pub(crate) fn project_read(
        &self,
        reference: AssetProductRef,
        database: &crate::ProjectAssetDatabase,
    ) -> Result<Option<Arc<crate::runtime::ProjectImport>>, AssetLoadError> {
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

#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
pub(crate) struct ProjectCatalogueUpdate {
    database: crate::ProjectAssetDatabase,
    conflicts: Arc<BTreeSet<crate::AssetSourcePath>>,
    pub(crate) changed: Option<BTreeSet<ProjectInput>>,
    ignore_rules: Option<crate::scan::IgnoreRules>,
}

#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ProjectInput {
    Source(AssetId),
    Path(AssetSourcePath),
}

#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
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

#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
#[derive(Default)]
struct ProjectRevisions {
    current: u64,
    full: u64,
    changed: BTreeMap<ProjectInput, u64>,
}

#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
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
            .list_dir(&nara_core::vfs::VfsPath::ROOT)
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
                Some((AssetProductRef::new(id, product), is_file))
            })
            .collect()
    }
}

impl RuntimeAssetBackend for MemoryBackend {
    fn mode(&self) -> RuntimeAssetMode {
        self.mode
    }

    fn residency_generation(&self) -> Option<u64> {
        Some(0)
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

    fn residency_generation(&self) -> Option<u64> {
        Some(0)
    }

    fn resolve_path(&self, path: &AssetPath) -> Option<AssetId> {
        self.0.resolve_path_str(path.as_str())
    }

    fn supports_path_lookup(&self) -> bool {
        self.0.has_path_index()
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
    catalogue: RwLock<ProjectCatalogue>,
    scope: crate::AssetPathScope,
    imports: Option<project_imports::ProjectImports>,
    #[cfg(feature = "hot-reload")]
    scan_options: crate::AssetScanOptions,
}

#[cfg(all(feature = "authoring", any(unix, windows)))]
struct ProjectCatalogue {
    database: crate::ProjectAssetDatabase,
    #[cfg(feature = "hot-reload")]
    ignore_rules: crate::scan::IgnoreRules,
    #[cfg(feature = "hot-reload")]
    conflicts: Arc<BTreeSet<crate::AssetSourcePath>>,
    #[cfg(feature = "hot-reload")]
    revisions: ProjectRevisions,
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

#[cfg(all(feature = "authoring", any(unix, windows)))]
impl ProjectBackend {
    fn read_raw(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
        database: &crate::ProjectAssetDatabase,
    ) -> Result<(RuntimeAssetPayload, crate::AssetMeta), AssetLoadError> {
        let id = reference.source_id();
        let (file, meta) = self.open_raw(reference, expected, database)?;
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
        let bytes = super::read_bounded(file, limit as u64)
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
        let (file, meta) = super::open_indexed_source(&self.directory, record)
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

#[cfg(all(feature = "authoring", any(unix, windows)))]
impl crate::runtime::ProjectImport {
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

#[cfg(all(feature = "authoring", any(unix, windows)))]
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

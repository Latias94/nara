use std::{
    collections::HashMap,
    fmt,
    sync::{Arc, Mutex},
};

use nara_core::AssetId;
use nara_ecs::Resource;

use crate::{
    AssetDependencyEdge, AssetError, AssetLeaseRegistry, AssetLoadError, AssetPath,
    AssetProductRef, NpakEntryKind,
};

#[cfg(feature = "cooked-portable")]
mod archive;
mod memory;
mod overlay;
#[cfg(all(feature = "authoring", any(unix, windows)))]
mod project;
#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
use project::ProjectBackend;
#[cfg(all(
    feature = "authoring",
    feature = "hot-reload",
    feature = "tasks",
    any(unix, windows)
))]
pub(crate) use project::ProjectCatalogueUpdate;
#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
pub(crate) use project::ProjectImport;
#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
pub(crate) use project::{ProjectImportInputs, ProjectInput};
#[cfg(feature = "cooked-portable")]
pub(crate) mod segments;
#[cfg(feature = "cooked-portable")]
pub use segments::{
    SegmentBudgetConfig, SegmentBudgetLease, SegmentCancellation, SegmentError, SegmentGet,
    SegmentHttpResponse, SegmentMemory, SegmentSink, SegmentTransport, SegmentedAssetBackend,
};

#[cfg(feature = "cooked-portable")]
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
    #[cfg(feature = "cooked-portable")]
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

#[cfg(all(
    feature = "cooked-portable",
    target_arch = "wasm32",
    target_os = "unknown"
))]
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

const RESIDENCY_CAPACITY: usize = 16_384;
type ResidencyKey = (AssetProductRef, Option<NpakEntryKind>);

#[derive(Default)]
struct ResidencyCache {
    generation: u64,
    stamp: u64,
    products: HashMap<ResidencyKey, (u64, AssetResidency)>,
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
        cache.stamp = cache.stamp.wrapping_add(1);
        let now = cache.stamp;
        if let Some((stamp, result)) = cache.products.get_mut(&key) {
            *stamp = now;
            return result.clone();
        }
        if cache.products.len() >= RESIDENCY_CAPACITY {
            // Select by age so the oldest quarter is independent of hash iteration order.
            let mut ages: Vec<_> = cache
                .products
                .values()
                .map(|(stamp, _)| now.wrapping_sub(*stamp))
                .collect();
            let cutoff = *ages.select_nth_unstable(RESIDENCY_CAPACITY * 3 / 4).1;
            cache
                .products
                .retain(|_, (stamp, _)| now.wrapping_sub(*stamp) < cutoff);
        }
        let result = self.backend.residency(reference, expected);
        cache.products.insert(key, (now, result.clone()));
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

    #[cfg(feature = "cooked-portable")]
    pub async fn request_product(
        &self,
        reference: AssetProductRef,
        cancel: &SegmentCancellation,
    ) -> Result<(), AssetLoadError> {
        self.backend.request(reference, cancel).await
    }

    /// Fetches only the boot pack and stages the verified backend for synchronous app construction.
    #[cfg(all(
        feature = "cooked-portable",
        target_arch = "wasm32",
        target_os = "unknown"
    ))]
    pub async fn preload_web(config: SegmentBudgetConfig) -> Result<(), AssetLoadError> {
        let backend = SegmentedAssetBackend::from_web_boot(config).await?;
        WEB_PRELOAD.with(|source| source.replace(Some(Self::new(backend))));
        Ok(())
    }

    /// Takes the backend after `preload_web`. Later products still require an async request.
    #[cfg(all(
        feature = "cooked-portable",
        target_arch = "wasm32",
        target_os = "unknown"
    ))]
    pub fn from_web_preload() -> Result<Option<Self>, AssetLoadError> {
        Ok(WEB_PRELOAD.with(|source| source.take()))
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

#[cfg(feature = "cooked-portable")]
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

#[test]
fn residency_cache_retains_recent_hits_across_capacity_eviction() {
    let source = RuntimeAssetSource::from_memory(RuntimeAssetMode::Cooked, Default::default());
    let id = "0193f300-657f-7000-8000-000000000101".parse().unwrap();
    let product = |i: usize| AssetProductRef::named(id, &i.to_string()).unwrap();
    for i in 0..RESIDENCY_CAPACITY {
        let _ = source.residency(product(i), None);
    }
    let _ = source.residency(product(0), None);
    let _ = source.residency(product(RESIDENCY_CAPACITY), None);
    let cache = source.residency.lock().unwrap();
    assert_eq!(cache.products.len(), RESIDENCY_CAPACITY * 3 / 4 + 1);
    assert!(cache.products.contains_key(&(product(0), None)));
    assert!(!cache.products.contains_key(&(product(1), None)));
    assert!(
        cache
            .products
            .contains_key(&(product(RESIDENCY_CAPACITY), None))
    );
}

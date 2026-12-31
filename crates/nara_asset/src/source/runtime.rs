use std::{
    collections::HashMap,
    fmt, io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use nara_core::{AssetId, PositionalRead, ReopenableBytes, SeekableRead};
use nara_ecs::Resource;

use crate::{
    AssetDependencyEdge, AssetError, AssetLeaseRegistry, AssetLoadError, AssetPath,
    AssetProductRef, AssetResidencyPolicy, AssetResidencyStats, NpakEntryKind,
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
pub(crate) use project::{ImportPayload, ProjectImport};
#[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
pub(crate) use project::{ProjectImportInputs, ProjectInput};
#[cfg(feature = "cooked-portable")]
pub(crate) mod segments;
#[cfg(feature = "cooked-portable")]
pub use segments::{
    SegmentBudgetConfig, SegmentBudgetLease, SegmentCancellation, SegmentError, SegmentGet,
    SegmentHttpResponse, SegmentMemory, SegmentSink, SegmentTransport, SegmentedAssetBackend,
    SharedProductBytes,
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

static NEXT_SOURCE_REVISION: AtomicU64 = AtomicU64::new(1);

pub(super) fn next_source_revision() -> u64 {
    NEXT_SOURCE_REVISION.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone)]
pub(super) struct SharedArcBytes(pub(super) Arc<[u8]>);

impl AsRef<[u8]> for SharedArcBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl PositionalRead for SharedArcBytes {
    fn byte_len(&self) -> u64 {
        self.0.len() as u64
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.0.read_exact_at(offset, buf)
    }
}

impl ReopenableBytes for SharedArcBytes {
    fn byte_len(&self) -> u64 {
        self.0.len() as u64
    }

    fn open_reader(&self) -> io::Result<Box<dyn SeekableRead>> {
        Ok(Box::new(io::Cursor::new(self.clone())))
    }
}

pub(super) fn slice_arc_range(bytes: &[u8], offset: u64, len: usize) -> io::Result<Vec<u8>> {
    let start = usize::try_from(offset)
        .map_err(|_| io::Error::new(io::ErrorKind::UnexpectedEof, "offset exceeds usize"))?;
    let end = start
        .checked_add(len)
        .filter(|&end| end <= bytes.len())
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "range exceeds product"))?;
    let mut out = Vec::new();
    out.try_reserve_exact(len)
        .map_err(|error| io::Error::new(io::ErrorKind::OutOfMemory, error))?;
    out.extend_from_slice(&bytes[start..end]);
    Ok(out)
}

/// Single-resolution immutable handle pinned to one resolved backend layer and source revision.
///
/// Prefix inspection, tail mip decoding, on-demand `ImageMipProvider` range reads, and reopenable
/// audio streams all read from this exact pinned backing so concurrent overlay mounts or reloads
/// can never mix bytes across generations.
#[derive(Clone)]
pub struct ProductSnapshot {
    reference: AssetProductRef,
    mode: RuntimeAssetMode,
    kind: Option<NpakEntryKind>,
    byte_len: u64,
    source_revision: u64,
    pub(crate) import_edges: Vec<AssetDependencyEdge>,
    backing: ProductSnapshotBacking,
}

#[derive(Clone)]
enum ProductSnapshotBacking {
    Pinned {
        positional: Arc<dyn PositionalRead>,
        reopenable: Arc<dyn ReopenableBytes>,
    },
    Backend(Arc<dyn RuntimeAssetBackend>),
}

impl ProductSnapshot {
    /// Carries import metadata from the same source generation without opening the payload.
    pub fn with_import_edges(mut self, edges: Vec<AssetDependencyEdge>) -> Self {
        self.import_edges = edges;
        self
    }
    #[must_use]
    pub fn from_positional_and_reopenable(
        reference: AssetProductRef,
        mode: RuntimeAssetMode,
        kind: Option<NpakEntryKind>,
        source_revision: u64,
        positional: Arc<dyn PositionalRead>,
        reopenable: Arc<dyn ReopenableBytes>,
    ) -> Self {
        let byte_len = positional.byte_len();
        Self {
            reference,
            mode,
            kind,
            byte_len,
            source_revision,
            import_edges: Vec::new(),
            backing: ProductSnapshotBacking::Pinned {
                positional,
                reopenable,
            },
        }
    }

    #[must_use]
    pub fn from_shared_bytes(
        reference: AssetProductRef,
        mode: RuntimeAssetMode,
        kind: Option<NpakEntryKind>,
        source_revision: u64,
        bytes: Arc<[u8]>,
    ) -> Self {
        let byte_len = bytes.len() as u64;
        let shared = Arc::new(SharedArcBytes(bytes));
        Self {
            reference,
            mode,
            kind,
            byte_len,
            source_revision,
            import_edges: Vec::new(),
            backing: ProductSnapshotBacking::Pinned {
                positional: shared.clone(),
                reopenable: shared,
            },
        }
    }

    #[must_use]
    pub const fn reference(&self) -> AssetProductRef {
        self.reference
    }

    #[must_use]
    pub const fn mode(&self) -> RuntimeAssetMode {
        self.mode
    }

    #[must_use]
    pub const fn kind(&self) -> Option<NpakEntryKind> {
        self.kind
    }

    #[must_use]
    pub const fn byte_len(&self) -> u64 {
        self.byte_len
    }

    #[must_use]
    pub const fn source_revision(&self) -> u64 {
        self.source_revision
    }

    /// Reads `[offset, offset + len)` from the pinned snapshot backing.
    pub fn read_range(&self, offset: u64, len: usize) -> io::Result<Option<Vec<u8>>> {
        match &self.backing {
            ProductSnapshotBacking::Pinned { positional, .. } => {
                let _end = offset
                    .checked_add(len as u64)
                    .filter(|&end| end <= self.byte_len)
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "range exceeds product snapshot length",
                        )
                    })?;
                let mut buf = Vec::new();
                buf.try_reserve_exact(len)
                    .map_err(|error| io::Error::new(io::ErrorKind::OutOfMemory, error))?;
                buf.resize(len, 0);
                if len > 0 {
                    positional.read_exact_at(offset, &mut buf)?;
                }
                Ok(Some(buf))
            }
            ProductSnapshotBacking::Backend(backend) => {
                backend.read_product_range(self.reference, offset, len)
            }
        }
    }

    /// Opens a reopenable stream factory backed by this exact pinned snapshot.
    pub fn open_slice(&self) -> io::Result<Option<Arc<dyn ReopenableBytes>>> {
        match &self.backing {
            ProductSnapshotBacking::Pinned { reopenable, .. } => Ok(Some(Arc::clone(reopenable))),
            ProductSnapshotBacking::Backend(backend) => backend.open_product_slice(self.reference),
        }
    }
}

impl fmt::Debug for ProductSnapshot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProductSnapshot")
            .field("reference", &self.reference)
            .field("mode", &self.mode)
            .field("kind", &self.kind)
            .field("byte_len", &self.byte_len)
            .field("source_revision", &self.source_revision)
            .finish_non_exhaustive()
    }
}

/// Outcome of resolving a product for positional/sliced reads on one backend layer.
pub enum ProductSnapshotResolution {
    /// Product resolved on this winning layer with a pinned sliceable/range-readable backing.
    Resolved(ProductSnapshot),
    /// Product exists on this winning layer, but requires a whole-entry read (e.g. outer
    /// compression or raw source import). Overlays must NOT fall through to lower layers.
    WholeReadRequired,
    /// Backend does not override snapshot resolution; [`RuntimeAssetSource`] probes
    /// `product_uncompressed_len`, `read_product_range`, and `open_product_slice` directly.
    Unsupported,
}

/// A shareable byte source indexed by persistent asset product references.
pub trait RuntimeAssetBackend: Send + Sync + 'static {
    /// Bytes charged for a whole read, including cold segment dependencies if applicable.
    /// Unknown backends receive a conservative nonzero admission charge.
    fn estimated_read_bytes(&self, _product: AssetProductRef) -> Option<u64> {
        None
    }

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

    #[cfg(feature = "cooked-portable")]
    fn segment_id(&self, _reference: AssetProductRef) -> Option<crate::cooked::SegmentId> {
        None
    }

    /// Associates a mount's pins with an evictable cache. Keep a weak reference so replacing
    /// the mounted source expires the registration even if the byte cache is retained.
    fn attach_lease_registry(&self, _leases: &Arc<AssetLeaseRegistry>) {}

    /// Associates a unified [`nara_core::MemoryLedger`] with cache-backed runtime sources so
    /// resident segment bytes are reflected in [`nara_core::MemoryDomain::CpuSegmentCache`].
    fn attach_memory_ledger(&self, _ledger: &nara_core::MemoryLedger) {}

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

    /// An import-dependent kind may only be resolved after read admission.
    /// The inner option is the kind already known from the catalogue, if any.
    fn import_kind(&self, _reference: AssetProductRef) -> Option<Option<NpakEntryKind>> {
        None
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

    /// Reads `[offset, offset + len)` of an uncompressed product without fetching the full entry.
    /// Returns `Ok(None)` when the entry is outer-compressed or range reads are unsupported.
    fn read_product_range(
        &self,
        _product: AssetProductRef,
        _offset: u64,
        _len: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        Ok(None)
    }

    /// Opens a reopenable byte-stream factory over an uncompressed product entry.
    /// Returns `Ok(None)` when the entry is outer-compressed or slicing is unsupported.
    fn open_product_slice(
        &self,
        _product: AssetProductRef,
    ) -> io::Result<Option<Arc<dyn ReopenableBytes>>> {
        Ok(None)
    }

    /// Returns the uncompressed byte length of a product when range/slice reads are supported.
    /// Returns `Ok(None)` when range/slice reads are unavailable for this product.
    fn product_uncompressed_len(&self, _product: AssetProductRef) -> io::Result<Option<u64>> {
        Ok(None)
    }

    /// Resolves a single-layer pinned [`ProductSnapshot`] preserving overlay priority, tombstones,
    /// residency errors, and actual payload mode.
    fn resolve_product_snapshot(
        &self,
        _reference: AssetProductRef,
        _expected: Option<NpakEntryKind>,
    ) -> Result<ProductSnapshotResolution, AssetLoadError> {
        Ok(ProductSnapshotResolution::Unsupported)
    }

    /// Advances streaming residency accounting and evicts unpinned segments according to `policy`.
    fn maintain_residency(&self, _policy: AssetResidencyPolicy) -> Option<AssetResidencyStats> {
        None
    }

    #[cfg(all(feature = "authoring", not(target_family = "wasm")))]
    fn meta(&self, _id: AssetId) -> Option<crate::AssetMeta> {
        None
    }
}

/// A byte source shared between the asset server and its loader jobs.
#[derive(Clone, Resource)]
pub struct RuntimeAssetSource {
    backend: Arc<dyn RuntimeAssetBackend>,
    residency: Arc<Mutex<ResidencyCache>>,
    source_revision: u64,
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    import_project: Option<Arc<ProjectBackend>>,
    #[cfg(all(feature = "authoring", feature = "hot-reload", any(unix, windows)))]
    product_overrides: Arc<std::collections::BTreeSet<AssetProductRef>>,
}

const RESIDENCY_CAPACITY: usize = 16_384;
type ResidencyKey = (AssetProductRef, Option<NpakEntryKind>);

#[derive(Default)]
struct ResidencyCache {
    generation: Option<u64>,
    stamp: u64,
    products: HashMap<ResidencyKey, (u64, AssetResidency)>,
}

impl RuntimeAssetSource {
    pub fn new(backend: impl RuntimeAssetBackend) -> Self {
        Self {
            backend: Arc::new(backend),
            residency: Arc::default(),
            source_revision: next_source_revision(),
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
        let key = (reference, expected);
        let cache_generation = {
            let mut cache = self.residency_cache();
            let current = *cache.generation.get_or_insert(generation);
            if current == generation {
                cache.stamp = cache.stamp.wrapping_add(1);
                let now = cache.stamp;
                if let Some((stamp, result)) = cache.products.get_mut(&key) {
                    *stamp = now;
                    return result.clone();
                }
            }
            current
        };

        // Neither callback may run under the cache lock. A slow probe can outlive a
        // generation change, including another thread already filling the new cache.
        let result = self.backend.residency(reference, expected);
        if self.backend.residency_generation() != Some(generation) {
            return result;
        }
        let mut cache = self.residency_cache();
        if cache.generation != Some(cache_generation) {
            return result;
        }
        if cache_generation != generation {
            cache.products.clear();
            cache.generation = Some(generation);
        } else if cache.products.contains_key(&key) {
            return result;
        }
        cache.stamp = cache.stamp.wrapping_add(1);
        let now = cache.stamp;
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
        cache.products.insert(key, (now, result.clone()));
        result
    }

    fn residency_cache(&self) -> std::sync::MutexGuard<'_, ResidencyCache> {
        self.residency.lock().unwrap_or_else(|poisoned| {
            let mut cache = poisoned.into_inner();
            *cache = ResidencyCache::default();
            self.residency.clear_poison();
            cache
        })
    }

    pub(crate) fn reset_residency_cache(&mut self) {
        if let Some(cache) = Arc::get_mut(&mut self.residency) {
            *cache = Mutex::default();
        } else {
            self.residency = Arc::default();
        }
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

    /// Reads `[offset, offset + len)` of an uncompressed product without fetching the full entry.
    pub fn read_product_range(
        &self,
        product: AssetProductRef,
        offset: u64,
        len: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        self.backend.read_product_range(product, offset, len)
    }

    /// Opens a reopenable stream over an uncompressed product entry.
    pub fn open_product_slice(
        &self,
        product: AssetProductRef,
    ) -> io::Result<Option<Arc<dyn ReopenableBytes>>> {
        self.backend.open_product_slice(product)
    }

    /// Returns the uncompressed byte length of a range-readable product.
    pub fn product_uncompressed_len(&self, product: AssetProductRef) -> io::Result<Option<u64>> {
        self.backend.product_uncompressed_len(product)
    }

    /// Resolves a single-layer pinned [`ProductSnapshot`] for streaming mip/audio reads.
    ///
    /// Returns `Ok(None)` when the winning layer requires a full-entry read (e.g. outer-compressed
    /// NPAK entry or backend without range/slice support).
    pub fn resolve_product_snapshot(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<Option<ProductSnapshot>, AssetLoadError> {
        match self.backend.resolve_product_snapshot(reference, expected)? {
            ProductSnapshotResolution::Resolved(snapshot) => Ok(Some(snapshot)),
            ProductSnapshotResolution::WholeReadRequired => Ok(None),
            ProductSnapshotResolution::Unsupported => {
                if let Some(expected) = expected {
                    self.backend
                        .validate_product_kind(reference, expected)
                        .map_err(read_kind_error)?;
                }
                let byte_len = match self.backend.product_uncompressed_len(reference) {
                    Ok(Some(len)) => len,
                    Ok(None) => return Ok(None),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        return Err(AssetLoadError::NotFound { reference });
                    }
                    Err(error) => return Err(io_read_error(reference, error)),
                };
                Ok(Some(ProductSnapshot {
                    reference,
                    mode: self.backend.mode(),
                    kind: expected,
                    byte_len,
                    source_revision: self.source_revision,
                    import_edges: Vec::new(),
                    backing: ProductSnapshotBacking::Backend(Arc::clone(&self.backend)),
                }))
            }
        }
    }

    /// Advances streaming segment residency eviction when backed by a segmented archive.
    pub fn maintain_residency(&self, policy: AssetResidencyPolicy) -> Option<AssetResidencyStats> {
        self.backend.maintain_residency(policy)
    }

    #[cfg(feature = "cooked-portable")]
    pub async fn request_product(
        &self,
        reference: AssetProductRef,
        cancel: &SegmentCancellation,
    ) -> Result<(), AssetLoadError> {
        self.backend.request(reference, cancel).await
    }

    /// Returns an independently owned boot source. Pass it directly to the app being built.
    #[cfg(all(
        feature = "cooked-portable",
        target_arch = "wasm32",
        target_os = "unknown"
    ))]
    pub async fn preload_web_source(config: SegmentBudgetConfig) -> Result<Self, AssetLoadError> {
        Ok(Self::new(
            SegmentedAssetBackend::from_web_boot(config).await?,
        ))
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

fn io_read_error(reference: AssetProductRef, source: io::Error) -> AssetLoadError {
    if source.kind() == io::ErrorKind::NotFound {
        AssetLoadError::NotFound { reference }
    } else if reference.is_primary() {
        AssetLoadError::Read {
            id: reference.source_id(),
            source,
        }
    } else {
        AssetLoadError::ReadProduct { reference, source }
    }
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

#[cfg(test)]
#[path = "../../tests/unit/runtime_source.rs"]
mod tests;

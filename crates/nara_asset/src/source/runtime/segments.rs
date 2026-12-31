use std::io;

use nara_core::ReopenableBytes;

use super::{
    GpuStagingLease, ProductSnapshot, ProductSnapshotResolution, RuntimeAssetBackend,
    RuntimeAssetMode, RuntimeAssetPayload, RuntimeAssetRequest, check_resident_kind,
    slice_arc_range,
};
pub use crate::cooked::{
    SegmentBudgetConfig,
    segments::{
        SegmentBudgetLease, SegmentCancellation, SegmentError, SegmentGet, SegmentHttpResponse,
        SegmentMemory, SegmentSink, SegmentTransport, SharedProductBytes,
    },
};
use crate::{
    AssetId, AssetLeaseRegistry, AssetLoadError, AssetProductRef, AssetResidencyPolicy,
    AssetResidencyStats, NpakEntryKind,
    cooked::{AssetBuildManifest, SegmentId, segments::SegmentedArchive},
};
use std::sync::Arc;

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub(super) mod web;

/// Runtime mount of a verified, incrementally fetched NPAK build.
#[derive(Clone)]
pub struct SegmentedAssetBackend(SegmentedArchive);

impl SegmentedAssetBackend {
    /// Consumes the manifest staged by the web bootstrap. Packs are fetched only on request.
    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    pub fn from_web_manifest(config: SegmentBudgetConfig) -> Result<Self, AssetLoadError> {
        web::browser_backend(config)
    }

    /// Opens the browser build and verifies only its boot pack.
    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    pub async fn from_web_boot(config: SegmentBudgetConfig) -> Result<Self, AssetLoadError> {
        Self::from_web_manifest(config)?.preload_boot().await
    }

    #[cfg(any(test, all(target_arch = "wasm32", target_os = "unknown")))]
    async fn preload_boot(self) -> Result<Self, AssetLoadError> {
        self.request_segment(SegmentId::BOOT, &SegmentCancellation::default())
            .await?;
        Ok(self)
    }

    pub fn new(
        manifest: AssetBuildManifest,
        transport: impl SegmentTransport,
        budgets: SegmentBudgetConfig,
    ) -> Self {
        Self(SegmentedArchive::new(manifest, transport, budgets))
    }

    /// Associates a unified [`nara_core::MemoryLedger`] so resident segment bytes are mirrored
    /// into [`nara_core::MemoryDomain::CpuSegmentCache`].
    #[must_use]
    pub fn with_memory_ledger(self, ledger: nara_core::MemoryLedger) -> Self {
        Self(self.0.with_memory_ledger(ledger))
    }

    /// Attaches or replaces the [`nara_core::MemoryLedger`] mirrored by resident segment leases.
    pub fn attach_memory_ledger(&self, ledger: &nara_core::MemoryLedger) {
        self.0.attach_memory_ledger(ledger);
    }

    pub fn manifest(&self) -> &AssetBuildManifest {
        self.0.manifest()
    }

    pub fn budget_used(&self, memory: SegmentMemory) -> usize {
        self.0.budget_used(memory)
    }

    pub fn reserve_gpu_staging(&self, bytes: usize) -> Result<SegmentBudgetLease, SegmentError> {
        self.0.reserve_gpu_staging(bytes)
    }

    /// Evicts a non-boot pack if none of its products are pinned.
    pub fn evict_segment(&self, id: SegmentId) -> bool {
        self.0.evict_segment(id)
    }

    /// Ends the streaming frame and evicts unpinned packs above the soft budget.
    pub fn maintain_residency(&self, policy: AssetResidencyPolicy) -> AssetResidencyStats {
        self.0.maintain_residency(policy)
    }

    /// Reads budget-owned shared bytes for one resident product without copying its payload.
    pub fn read_product_shared(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<Option<SharedProductBytes>, SegmentError> {
        self.0.read_product_shared(reference, expected)
    }

    fn build_revision(&self) -> u64 {
        let build_id = self.manifest().build_id();
        let bytes = build_id.as_bytes();
        u64::from_le_bytes(bytes[..8].try_into().expect("32-byte blake3 digest"))
    }

    pub async fn request_segment(
        &self,
        id: SegmentId,
        cancel: &SegmentCancellation,
    ) -> Result<(), SegmentError> {
        self.0.request_segment(id, cancel).await
    }

    pub async fn request_build_segment(
        &self,
        build: blake3::Hash,
        id: SegmentId,
        cancel: &SegmentCancellation,
    ) -> Result<(), SegmentError> {
        self.0.request_build_segment(build, id, cancel).await
    }

    /// Fetches the product's pack and its cross-pack dependencies before a typed load.
    pub async fn request_product(
        &self,
        reference: AssetProductRef,
        cancel: &SegmentCancellation,
    ) -> Result<(), AssetLoadError> {
        self.request_product_pinned(reference, cancel)
            .await
            .map(drop)
    }

    /// Keep a standalone request resident through a later decode. Mounted consumers
    /// can instead hold the server's product lease across the publication boundary.
    pub async fn request_product_pinned(
        &self,
        reference: AssetProductRef,
        cancel: &SegmentCancellation,
    ) -> Result<crate::AssetLease, AssetLoadError> {
        if cancel.is_cancelled() {
            return Err(SegmentError::Cancelled.into());
        }
        let id = self
            .segment_id(reference)
            .ok_or(AssetLoadError::NotFound { reference })?;
        Ok(self.0.request_closure_pinned(id, cancel).await?)
    }
}
impl RuntimeAssetBackend for SegmentedAssetBackend {
    fn estimated_read_bytes(&self, product: AssetProductRef) -> Option<u64> {
        let id = self.segment_id(product)?;
        let manifest = self.manifest();
        let closure = SegmentBudgetConfig::dependency_closure(id, |segment| {
            Some(&manifest.descriptor(segment)?.dependencies)
        })
        .ok()?;
        // The manifest has no individual decoded lengths. Charge the target pack
        // once even if it warms during the quote, without touching its LRU entry.
        let mut bytes = manifest.descriptor(id)?.byte_len;
        for segment in closure {
            if segment != id && !self.0.is_resident(segment) {
                bytes = bytes.saturating_add(manifest.descriptor(segment)?.byte_len);
            }
        }
        Some(bytes)
    }

    fn mode(&self) -> RuntimeAssetMode {
        RuntimeAssetMode::Cooked
    }

    fn attach_lease_registry(&self, leases: &Arc<AssetLeaseRegistry>) {
        self.0.attach_lease_registry(leases);
    }

    fn attach_memory_ledger(&self, ledger: &nara_core::MemoryLedger) {
        self.0.attach_memory_ledger(ledger);
    }

    fn reserve_gpu_staging(&self, bytes: usize) -> Result<Option<GpuStagingLease>, AssetLoadError> {
        match self.0.reserve_gpu_staging(bytes) {
            Ok(lease) => Ok(Some(GpuStagingLease::new(lease))),
            Err(SegmentError::Budget {
                requested, limit, ..
            }) if requested <= limit => Err(AssetLoadError::GpuStagingBusy { requested, limit }),
            Err(error) => Err(error.into()),
        }
    }

    fn has_verified_product_kinds(&self) -> bool {
        true
    }

    fn segment_id(&self, reference: AssetProductRef) -> Option<SegmentId> {
        Some(self.manifest().index().get(&reference)?.segment)
    }

    fn read_asset(
        &self,
        id: AssetId,
        expected: Option<NpakEntryKind>,
    ) -> Result<Vec<u8>, AssetLoadError> {
        self.read_resident(AssetProductRef::primary(id), expected)
            .map(|payload| payload.bytes)
    }

    fn read_product(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        match self.0.read_product(reference, expected) {
            Ok(Some(bytes)) => Ok(RuntimeAssetPayload::new(bytes, RuntimeAssetMode::Cooked)),
            Ok(None) if !self.manifest().index().contains_key(&reference) => {
                Err(AssetLoadError::NotFound { reference })
            }
            Ok(None) => Err(AssetLoadError::NotResident { reference }),
            Err(SegmentError::WrongKind {
                reference,
                expected,
                actual,
            }) => Err(crate::cooked::NpakError::WrongKind {
                reference,
                expected,
                actual,
            }
            .into()),
            Err(error) => Err(error.into()),
        }
    }

    fn residency_generation(&self) -> Option<u64> {
        Some(self.0.residency_generation())
    }

    fn probe_resident(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<(), AssetLoadError> {
        let product = self
            .manifest()
            .index()
            .get(&reference)
            .ok_or(AssetLoadError::NotFound { reference })?;
        if !self.0.is_resident(product.segment) {
            return Err(AssetLoadError::NotResident { reference });
        }
        check_resident_kind(reference, expected, product.kind)
    }

    fn kind(&self, id: AssetId) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        self.product_kind(AssetProductRef::primary(id))
    }

    fn product_kind(
        &self,
        reference: AssetProductRef,
    ) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        Ok(self
            .manifest()
            .index()
            .get(&reference)
            .map(|product| product.kind))
    }

    fn request<'a>(
        &'a self,
        reference: AssetProductRef,
        cancel: &'a SegmentCancellation,
    ) -> RuntimeAssetRequest<'a> {
        Box::pin(self.request_product(reference, cancel))
    }

    fn read_product_range(
        &self,
        product: AssetProductRef,
        offset: u64,
        len: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        match self.0.read_product_shared(product, None) {
            Ok(Some(shared)) => slice_arc_range(shared.as_slice(), offset, len).map(Some),
            Ok(None) if !self.manifest().index().contains_key(&product) => {
                Err(io::ErrorKind::NotFound.into())
            }
            Ok(None) => Ok(None),
            Err(error) => Err(io::Error::other(error)),
        }
    }

    fn open_product_slice(
        &self,
        product: AssetProductRef,
    ) -> io::Result<Option<Arc<dyn ReopenableBytes>>> {
        match self.0.read_product_shared(product, None) {
            Ok(Some(shared)) => Ok(Some(shared.into_reopenable())),
            Ok(None) if !self.manifest().index().contains_key(&product) => {
                Err(io::ErrorKind::NotFound.into())
            }
            Ok(None) => Ok(None),
            Err(error) => Err(io::Error::other(error)),
        }
    }

    fn product_uncompressed_len(&self, product: AssetProductRef) -> io::Result<Option<u64>> {
        match self.0.read_product_shared(product, None) {
            Ok(Some(shared)) => Ok(Some(shared.len() as u64)),
            Ok(None) if !self.manifest().index().contains_key(&product) => {
                Err(io::ErrorKind::NotFound.into())
            }
            Ok(None) => Ok(None),
            Err(error) => Err(io::Error::other(error)),
        }
    }

    fn resolve_product_snapshot(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<ProductSnapshotResolution, AssetLoadError> {
        let Some(entry) = self.manifest().index().get(&reference) else {
            return Err(AssetLoadError::NotFound { reference });
        };
        match self.0.read_product_shared(reference, expected) {
            Ok(Some(shared)) => Ok(ProductSnapshotResolution::Resolved(
                ProductSnapshot::from_positional_and_reopenable(
                    reference,
                    RuntimeAssetMode::Cooked,
                    Some(entry.kind),
                    self.build_revision(),
                    shared.clone().into_positional(),
                    shared.into_reopenable(),
                ),
            )),
            Ok(None) => Err(AssetLoadError::NotResident { reference }),
            Err(SegmentError::WrongKind {
                reference,
                expected,
                actual,
            }) => Err(crate::cooked::NpakError::WrongKind {
                reference,
                expected,
                actual,
            }
            .into()),
            Err(error) => Err(error.into()),
        }
    }

    fn maintain_residency(&self, policy: AssetResidencyPolicy) -> Option<AssetResidencyStats> {
        Some(self.0.maintain_residency(policy))
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/segment_accounting.rs"]
mod tests;

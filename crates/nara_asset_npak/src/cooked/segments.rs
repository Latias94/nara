mod budget;
mod cancellation;
mod transfer;

use budget::Budgets;
pub(super) use budget::SharedProductBacking;
pub use budget::{SegmentBudgetLease, SegmentMemory, SharedProductBytes};
pub use cancellation::SegmentCancellation;
use transfer::{Flight, Staging};
pub use transfer::{SegmentGet, SegmentHttpResponse, SegmentSink, SegmentTransport};

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex, PoisonError, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use super::{
    AssetBuildManifest, AssetSegmentDescriptor, NpakEntry, SegmentBudgetConfig, SegmentId,
    decode_staged, segment_budget::ResidentProduct, staged_decode_workspace, staged_entries,
};
use nara_asset_core::{
    AssetLease, AssetLeaseRegistry, AssetProductRef, AssetResidencyPolicy, AssetResidencyStats,
    AssetResidencyTracker, NpakEntryKind,
};
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SegmentError {
    #[error("unknown asset segment {0:?}")]
    UnknownSegment(SegmentId),
    #[error("asset segment is for a different build")]
    BuildMismatch,
    #[error("asset segment request cancelled")]
    Cancelled,
    #[error("segment transfer failed: {0}")]
    Transport(String),
    #[error("unexpected HTTP response for the asset segment")]
    HttpResponse,
    #[error("segment byte length was {actual}, expected {expected}")]
    Length { expected: u64, actual: u64 },
    #[error("segment BLAKE3 digest does not match its manifest")]
    Digest,
    #[error("segment products do not match their manifest index")]
    ProductIndex,
    #[error("asset product '{reference}' has kind {actual:?}; expected {expected:?}")]
    WrongKind {
        reference: AssetProductRef,
        expected: NpakEntryKind,
        actual: NpakEntryKind,
    },
    #[error("invalid segment archive: {0}")]
    Archive(String),
    #[error("{memory:?} budget exceeded (requested {requested} bytes, limit {limit})")]
    Budget {
        memory: SegmentMemory,
        requested: usize,
        limit: usize,
    },
    #[error("could not allocate segment input")]
    Allocation,
}

struct ResidentSegment {
    products: Box<[ResidentProduct]>,
    total_bytes: usize,
}

#[derive(Default)]
struct Storage {
    inflight: BTreeMap<SegmentId, Flight>,
    resident: BTreeMap<SegmentId, ResidentSegment>,
    // The mount is immutable. An authenticated TOC remains authoritative after
    // eviction and after a rejected output reservation.
    verified_cost: BTreeMap<SegmentId, (usize, usize)>,
    residency: AssetResidencyTracker<SegmentId>,
    frame: u64,
    residency_generation: u64,
    leases: Vec<Weak<AssetLeaseRegistry>>,
}

impl Storage {
    fn touch(&mut self, id: SegmentId) {
        if let Some(segment) = self.resident.get(&id) {
            self.residency
                .touch(id, self.frame, segment.total_bytes, id == SegmentId::BOOT);
        }
    }
}

struct Inner {
    manifest: AssetBuildManifest,
    members: BTreeMap<SegmentId, Vec<AssetProductRef>>,
    storage: Mutex<Storage>,
    prefetch: Arc<AssetLeaseRegistry>,
    budgets: Arc<Budgets>,
    transport: Arc<dyn SegmentTransport>,
}

impl Inner {
    fn storage(&self) -> std::sync::MutexGuard<'_, Storage> {
        self.storage.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn verify<F: Future<Output = Result<(), SegmentError>>>(
        &self,
        id: SegmentId,
        flight: &Staging,
        cancelled: &AtomicBool,
        yield_turn: &mut impl FnMut() -> F,
    ) -> Result<ResidentSegment, SegmentError> {
        let descriptor = self
            .manifest
            .descriptor(id)
            .ok_or(SegmentError::UnknownSegment(id))?;
        if !flight.response {
            return Err(SegmentError::HttpResponse);
        }
        if flight.bytes.len() as u64 != descriptor.byte_len {
            return Err(SegmentError::Length {
                expected: descriptor.byte_len,
                actual: flight.bytes.len() as u64,
            });
        }
        if flight.digest.finalize() != descriptor.digest {
            return Err(SegmentError::Digest);
        }
        const BATCH_BYTES: usize = 1024 * 1024;
        const BATCH_PRODUCTS: usize = 32;
        if flight.bytes.len() >= BATCH_BYTES || descriptor.product_count as usize >= BATCH_PRODUCTS
        {
            yield_turn().await?;
            if cancelled.load(Ordering::Acquire) {
                return Err(SegmentError::Cancelled);
            }
        }
        let archive_error =
            |error: crate::cooked::NpakError| SegmentError::Archive(error.to_string());
        let entries = staged_entries(&flight.bytes, descriptor.product_count as usize)
            .map_err(archive_error)?;
        if !entries.iter().map(NpakEntry::reference).eq(self
            .members
            .get(&id)
            .into_iter()
            .flatten()
            .copied())
            || entries
                .iter()
                .any(|entry| self.manifest.index()[&entry.reference()].kind != entry.kind)
        {
            return Err(SegmentError::ProductIndex);
        }
        let output_bytes = entries.iter().try_fold(0usize, |total, entry| {
            let cost = SegmentBudgetConfig::resident_product_bytes(entry.uncompressed_len);
            let cost = usize::try_from(cost).map_err(|_| SegmentError::Allocation)?;
            total.checked_add(cost).ok_or(SegmentError::Allocation)
        })?;
        let mut scratch = 0;
        for (index, chunk) in entries.chunks(BATCH_PRODUCTS).enumerate() {
            if index != 0 {
                yield_turn().await?;
            }
            if cancelled.load(Ordering::Acquire) {
                return Err(SegmentError::Cancelled);
            }
            scratch = scratch.max(
                SegmentBudgetConfig::decode_peak(chunk, |entry| {
                    staged_decode_workspace(&flight.bytes, entry)
                })
                .map_err(archive_error)?,
            );
        }
        self.storage()
            .verified_cost
            .insert(id, (output_bytes, scratch));
        let _scratch = self.budgets.reserve(SegmentMemory::InputDecode, scratch)?;
        let mut output = self
            .budgets
            .reserve(SegmentMemory::ResidentOutput, output_bytes)?;
        let mut products = Vec::new();
        products
            .try_reserve_exact(entries.len())
            .map_err(|_| SegmentError::Allocation)?;
        let mut batch_bytes = 0usize;
        for (index, entry) in entries.into_iter().enumerate() {
            if (index != 0 && index.is_multiple_of(BATCH_PRODUCTS))
                || batch_bytes >= BATCH_BYTES
                || entry.uncompressed_len >= BATCH_BYTES as u64
            {
                yield_turn().await?;
                batch_bytes = 0;
            }
            if cancelled.load(Ordering::Acquire) {
                return Err(SegmentError::Cancelled);
            }
            let cost = usize::try_from(SegmentBudgetConfig::resident_product_bytes(
                entry.uncompressed_len,
            ))
            .map_err(|_| SegmentError::Allocation)?;
            let bytes = decode_staged(&flight.bytes, &entry).map_err(archive_error)?;
            batch_bytes = batch_bytes.saturating_add(cost);
            let product_lease = output.split(cost);
            products.push(ResidentProduct {
                entry,
                bytes: SharedProductBytes::new(bytes, product_lease),
            });
        }
        debug_assert_eq!(output.bytes, 0);
        Ok(ResidentSegment {
            products: products.into_boxed_slice(),
            total_bytes: output_bytes,
        })
    }
}

/// An immutable build mounted with explicit async requests and synchronous resident-only reads.
#[derive(Clone)]
pub struct SegmentedArchive(Arc<Inner>);

impl SegmentedArchive {
    pub fn new(
        manifest: AssetBuildManifest,
        transport: impl SegmentTransport,
        budgets: SegmentBudgetConfig,
    ) -> Self {
        let mut members = BTreeMap::<_, Vec<_>>::new();
        for (&reference, product) in manifest.index() {
            members.entry(product.segment).or_default().push(reference);
        }
        Self(Arc::new(Inner {
            manifest,
            members,
            storage: Mutex::default(),
            prefetch: Arc::default(),
            budgets: Arc::new(Budgets::new(budgets)),
            transport: Arc::new(transport),
        }))
    }

    pub fn manifest(&self) -> &AssetBuildManifest {
        &self.0.manifest
    }

    /// Evicts a non-boot pack only if none of its products are pinned by a mounted asset server.
    pub fn evict_segment(&self, id: SegmentId) -> bool {
        if id == SegmentId::BOOT {
            return false;
        }
        let removed = {
            let mut storage = self.0.storage();
            let mounts = self.mounts(&mut storage);
            let pins = AssetLeaseRegistry::read_for_eviction(&mounts);
            if self.protected_segments(&pins).contains(&id) {
                return false;
            }
            #[cfg(all(test, feature = "write", not(target_family = "wasm")))]
            accounting_tests::pause_before_removal();
            let removed = storage.resident.remove(&id);
            if removed.is_some() {
                storage.residency.remove(id);
                storage.residency_generation = storage.residency_generation.wrapping_add(1);
            }
            removed
        };
        removed.is_some()
    }

    /// End a streaming frame and advance the clock for subsequent loads and reads.
    /// Boot and every segment containing a leased product stay resident. This soft
    /// budget is independent of the hard reservation limit checked during decoding.
    pub fn maintain_residency(&self, policy: AssetResidencyPolicy) -> AssetResidencyStats {
        let mut retired = Vec::new();
        let mut storage = self.0.storage();
        let mounts = self.mounts(&mut storage);
        let pins = AssetLeaseRegistry::read_for_eviction(&mounts);
        let pinned = self.protected_segments(&pins);
        let Storage {
            resident,
            residency,
            frame,
            residency_generation,
            ..
        } = &mut *storage;
        for &id in resident.keys() {
            residency.set_pinned(id, pinned.contains(&id));
        }
        let Ok(()) = residency.evict_with(*frame, policy, |id| {
            let removed = resident.remove(&id);
            if let Some(segment) = removed {
                retired.push(segment);
                *residency_generation = residency_generation.wrapping_add(1);
            } else {
                return Ok::<_, std::convert::Infallible>(false);
            }
            Ok(true)
        });
        *frame = frame.saturating_add(1);
        residency.stats()
    }

    fn mounts(&self, storage: &mut Storage) -> Vec<Arc<AssetLeaseRegistry>> {
        storage.leases.retain(|mount| mount.strong_count() != 0);
        let mut mounts: Vec<_> = storage.leases.iter().filter_map(Weak::upgrade).collect();
        mounts.push(self.0.prefetch.clone());
        mounts
    }

    fn protected_segments(
        &self,
        pins: &nara_asset_core::AssetLeaseReadGuard<'_>,
    ) -> BTreeSet<SegmentId> {
        let mut pending: Vec<_> = pins
            .products()
            .filter_map(|key| self.manifest().index().get(&key).map(|item| item.segment))
            .collect();
        let mut protected = BTreeSet::from([SegmentId::BOOT]);
        while let Some(id) = pending.pop() {
            if protected.insert(id)
                && let Some(pack) = self.manifest().descriptor(id)
            {
                pending.extend_from_slice(&pack.dependencies);
            }
        }
        protected
    }

    /// Pin the full pack closure before starting I/O. NMAN records encoded lengths,
    /// so cold output admission uses the guaranteed per-product charge. Exact
    /// uncompressed lengths become available only in the verified pack TOC.
    pub fn pin_prefetch(
        &self,
        root: SegmentId,
    ) -> Result<(BTreeSet<SegmentId>, AssetLease), SegmentError> {
        let closure = SegmentBudgetConfig::dependency_closure(root, |id| {
            self.manifest()
                .descriptor(id)
                .map(|pack| pack.dependencies.as_slice())
        })
        .map_err(SegmentError::UnknownSegment)?;
        let mut storage = self.0.storage();
        let config = self.0.budgets.config;
        let mounts = self.mounts(&mut storage);
        let pins = AssetLeaseRegistry::read_for_eviction(&mounts);
        let protected = self.protected_segments(&pins);
        let mut total = protected
            .difference(&closure)
            .filter_map(|id| storage.resident.get(id))
            .fold(0usize, |sum, pack| sum.saturating_add(pack.total_bytes));
        for &id in &closure {
            if let Some(segment) = storage.resident.get(&id) {
                total = total.saturating_add(segment.total_bytes);
                continue;
            }
            let pack = self
                .manifest()
                .descriptor(id)
                .ok_or(SegmentError::UnknownSegment(id))?;
            let verified = storage.verified_cost.get(&id);
            let input = SegmentBudgetConfig::staged_input_bytes(pack.byte_len, pack.product_count)
                .saturating_add(verified.map_or(0, |&(_, scratch)| scratch as u64));
            if input > config.input_decode_bytes as u64 {
                return Err(SegmentError::Budget {
                    memory: SegmentMemory::InputDecode,
                    requested: usize::try_from(input).unwrap_or(usize::MAX),
                    limit: config.input_decode_bytes,
                });
            }
            let cost = SegmentBudgetConfig::resident_product_bytes(0)
                .saturating_mul(u64::from(pack.product_count));
            let bytes = verified
                .map(|&(output, _)| output)
                .unwrap_or_else(|| usize::try_from(cost).unwrap_or(usize::MAX));
            total = total.saturating_add(bytes);
        }
        if total > config.resident_output_bytes {
            return Err(SegmentError::Budget {
                memory: SegmentMemory::ResidentOutput,
                requested: total,
                limit: config.resident_output_bytes,
            });
        }
        drop(pins);
        // One representative product pins each whole pack. BOOT may be empty.
        let pin = self.0.prefetch.acquire_products(
            closure
                .iter()
                .filter_map(|id| self.0.members.get(id)?.first().copied()),
        );
        Ok((closure, pin))
    }

    pub fn attach_lease_registry(&self, leases: &Arc<AssetLeaseRegistry>) {
        let mut storage = self.0.storage();
        let registries = &mut storage.leases;
        registries.retain(|registry| registry.strong_count() != 0);
        let registry = Arc::downgrade(leases);
        if let Err(index) = registries.binary_search_by_key(&registry.as_ptr(), Weak::as_ptr) {
            registries.insert(index, registry);
        }
    }

    pub fn residency_generation(&self) -> u64 {
        self.0.storage().residency_generation
    }

    pub fn is_resident(&self, id: SegmentId) -> bool {
        self.0.storage().resident.contains_key(&id)
    }

    /// Returns budget-owned shared bytes for one verified product without copying its payload,
    /// touching its pack for the next residency sweep.
    pub fn read_product_shared(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<Option<SharedProductBytes>, SegmentError> {
        let Some(product) = self.manifest().index().get(&reference) else {
            return Ok(None);
        };
        let segment = product.segment;
        let mut storage = self.0.storage();
        storage.touch(segment);
        let Some(resident) = storage.resident.get(&segment) else {
            return Ok(None);
        };
        let position = resident
            .products
            .binary_search_by_key(&reference.to_bytes(), |product| {
                product.entry.reference().to_bytes()
            })
            .map_err(|_| SegmentError::ProductIndex)?;
        let product = &resident.products[position];
        if let Some(expected) = expected
            && expected != product.entry.kind
        {
            return Err(SegmentError::WrongKind {
                reference,
                expected,
                actual: product.entry.kind,
            });
        }
        Ok(Some(product.bytes.clone()))
    }

    /// Copies one verified product and touches its pack for the next residency sweep.
    pub fn read_product(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<Option<Vec<u8>>, SegmentError> {
        self.read_product_shared(reference, expected)
            .map(|shared| shared.map(|bytes| bytes.as_slice().to_vec()))
    }
}

#[cfg(all(test, feature = "write", not(target_family = "wasm")))]
#[path = "../../tests/unit/segment_accounting.rs"]
mod accounting_tests;

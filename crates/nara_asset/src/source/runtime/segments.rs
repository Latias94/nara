use std::{
    collections::BTreeMap,
    future::poll_fn,
    sync::{
        Arc, Mutex, PoisonError, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Poll, Waker},
};

use nara_core::AssetId;

pub use crate::cooked::SegmentBudgetConfig;
use crate::{
    AssetLeaseRegistry, AssetLoadError, AssetProductRef, AssetResidencyPolicy, AssetResidencyStats,
    AssetResidencyTracker, NpakEntryKind,
    cooked::{
        AssetBuildManifest, AssetSegmentDescriptor, NpakEntry, SegmentId, decode_staged,
        segment_budget::ResidentProduct, staged_decode_workspace, staged_entries,
    },
};

use super::{
    GpuStagingLease, RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetPayload,
    RuntimeAssetRequest, check_resident_kind,
};

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub(super) mod web;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum SegmentMemory {
    Transfer,
    InputDecode,
    ResidentOutput,
    GpuStaging,
}

impl SegmentBudgetConfig {
    fn limit(self, memory: SegmentMemory) -> usize {
        match memory {
            SegmentMemory::Transfer => self.transfer_bytes,
            SegmentMemory::InputDecode => self.input_decode_bytes,
            SegmentMemory::ResidentOutput => self.resident_output_bytes,
            SegmentMemory::GpuStaging => self.gpu_staging_bytes,
        }
    }
}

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

struct Budgets {
    config: SegmentBudgetConfig,
    used: [AtomicUsize; 4],
}

impl Budgets {
    fn reserve(
        self: &Arc<Self>,
        memory: SegmentMemory,
        bytes: usize,
    ) -> Result<SegmentBudgetLease, SegmentError> {
        let limit = self.config.limit(memory);
        self.used[memory as usize]
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(bytes).filter(|&next| next <= limit)
            })
            .map_err(|_| SegmentError::Budget {
                memory,
                requested: bytes,
                limit,
            })?;
        Ok(SegmentBudgetLease {
            budgets: self.clone(),
            memory,
            bytes,
        })
    }
}

/// A reservation held until the transfer, resident storage, or GPU upload releases it.
#[must_use]
pub struct SegmentBudgetLease {
    budgets: Arc<Budgets>,
    memory: SegmentMemory,
    bytes: usize,
}

impl Drop for SegmentBudgetLease {
    fn drop(&mut self) {
        self.budgets.used[self.memory as usize].fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

#[derive(Clone, Default)]
pub struct SegmentCancellation(Arc<Mutex<CancellationState>>);

#[derive(Default)]
struct CancellationState {
    cancelled: bool,
    waiters: Vec<Weak<Waiter>>,
}

impl SegmentCancellation {
    pub fn cancel(&self) {
        let waiters = {
            let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            state.cancelled = true;
            std::mem::take(&mut state.waiters)
        };
        for waiter in waiters.into_iter().filter_map(|waiter| waiter.upgrade()) {
            waiter.cancel();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .cancelled
    }

    fn register(&self, waiter: &Arc<Waiter>) {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if state.cancelled {
            drop(state);
            waiter.cancel();
        } else {
            state.waiters.retain(|waiter| waiter.strong_count() != 0);
            state.waiters.push(Arc::downgrade(waiter));
        }
    }
}

#[derive(Clone, Debug)]
pub struct SegmentGet {
    pub build_id: blake3::Hash,
    pub segment: SegmentId,
    pub relative_url: String,
    pub byte_len: u64,
    pub max_chunk_bytes: usize,
}

#[derive(Debug, Clone, Copy)]
pub enum SegmentHttpResponse {
    Full,
    Partial {
        start: u64,
        end_inclusive: u64,
        total: u64,
    },
}

/// A streaming HTTP GET adapter. A transport may request a range covering the entire pack
/// and accept a full 200 response or retry without Range. It must not deliver partial coverage.
/// `get` starts the request without waiting for I/O. Deliver sink calls sequentially, then call
/// `complete` at EOF or error. Dropping the returned handle must abort/release the transfer.
/// Compared to a fetch-all API, this interface allows each chunk to be copied directly into its
/// final location in the bounded input buffer.
pub trait SegmentTransport: Send + Sync + 'static {
    fn get(
        &self,
        request: SegmentGet,
        sink: SegmentSink,
    ) -> Result<Box<dyn Send + Sync>, SegmentError>;
}

#[derive(Clone)]
pub struct SegmentSink {
    inner: Weak<Inner>,
    segment: SegmentId,
    generation: Arc<AtomicBool>,
}

impl SegmentSink {
    pub fn response(&self, response: SegmentHttpResponse) -> Result<(), SegmentError> {
        self.with_flight(|flight| {
            let valid = match response {
                SegmentHttpResponse::Full => true,
                SegmentHttpResponse::Partial {
                    start,
                    end_inclusive,
                    total,
                } => {
                    start == 0
                        && total == flight.expected
                        && end_inclusive.checked_add(1) == Some(total)
                }
            };
            if !valid || flight.response {
                return Err(SegmentError::HttpResponse);
            }
            flight.response = true;
            Ok(())
        })
    }

    pub fn push(&self, chunk: &[u8]) -> Result<(), SegmentError> {
        self.copy_chunk(chunk.len(), |output| output.copy_from_slice(chunk))
    }

    /// Copies a live transfer chunk synchronously. The adapter can release it immediately.
    pub fn copy_chunk(&self, len: usize, copy: impl FnOnce(&mut [u8])) -> Result<(), SegmentError> {
        struct CopyGuard<'a> {
            sink: &'a SegmentSink,
            inner: &'a Inner,
            staging: Option<Box<Staging>>,
        }

        impl CopyGuard<'_> {
            fn restore(mut self) -> bool {
                let Some(staging) = self.staging.take() else {
                    return false;
                };
                let mut storage = self
                    .inner
                    .storage
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                storage
                    .inflight
                    .get_mut(&self.sink.segment)
                    .filter(|flight| Arc::ptr_eq(&flight.generation, &self.sink.generation))
                    .map(|flight| flight.state = FlightState::Receiving(staging))
                    .is_some()
            }
        }

        impl Drop for CopyGuard<'_> {
            fn drop(&mut self) {
                if let Some(staging) = self.staging.take() {
                    let restored = {
                        let mut storage = self
                            .inner
                            .storage
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        storage
                            .inflight
                            .get_mut(&self.sink.segment)
                            .filter(|flight| Arc::ptr_eq(&flight.generation, &self.sink.generation))
                            .map(|flight| flight.state = FlightState::Receiving(staging))
                            .is_some()
                    };
                    if restored {
                        self.sink
                            .complete(Err(SegmentError::Transport("chunk copy panicked".into())));
                    }
                }
            }
        }

        let inner = self.inner.upgrade().ok_or(SegmentError::Cancelled)?;
        let checked = {
            let mut storage = inner.storage.lock().unwrap_or_else(PoisonError::into_inner);
            let flight = storage
                .inflight
                .get_mut(&self.segment)
                .filter(|flight| Arc::ptr_eq(&flight.generation, &self.generation))
                .ok_or(SegmentError::Cancelled)?;
            let end = {
                let FlightState::Receiving(staging) = &mut flight.state else {
                    return Err(SegmentError::Cancelled);
                };
                Self::chunk_end(staging, len).and_then(|end| {
                    staging.bytes.try_reserve(len).map_err(|_| {
                        SegmentError::Transport("failed to allocate segment chunk buffer".into())
                    })?;
                    Ok(end)
                })
            };
            end.map(|end| {
                let FlightState::Receiving(staging) =
                    std::mem::replace(&mut flight.state, FlightState::Copying)
                else {
                    unreachable!("receiving flight is locked");
                };
                (staging, end)
            })
        };
        let (staging, end) = match checked {
            Ok(checked) => checked,
            Err(error) => {
                self.complete(Err(error.clone()));
                return Err(error);
            }
        };
        let mut guard = CopyGuard {
            sink: self,
            inner: &inner,
            staging: Some(staging),
        };
        let staging = guard
            .staging
            .as_mut()
            .expect("copy guard owns staging buffer");
        let start = staging.bytes.len();
        staging.bytes.resize(end, 0);
        copy(&mut staging.bytes[start..end]);
        staging.digest.update(&staging.bytes[start..end]);
        if !guard.restore() {
            return Err(SegmentError::Cancelled);
        }
        Ok(())
    }

    fn chunk_end(flight: &Staging, len: usize) -> Result<usize, SegmentError> {
        if !flight.response {
            return Err(SegmentError::HttpResponse);
        }
        if len > flight.transfer.bytes {
            return Err(SegmentError::Budget {
                memory: SegmentMemory::Transfer,
                requested: len,
                limit: flight.transfer.bytes,
            });
        }
        let end = flight.bytes.len().saturating_add(len);
        if end as u64 > flight.expected {
            return Err(SegmentError::Length {
                expected: flight.expected,
                actual: end as u64,
            });
        }
        Ok(end)
    }

    pub fn complete(&self, result: Result<(), SegmentError>) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let (staging, transport) = {
            let mut storage = inner.storage.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(flight) = storage
                .inflight
                .get_mut(&self.segment)
                .filter(|flight| Arc::ptr_eq(&flight.generation, &self.generation))
            else {
                return;
            };
            let staging = match &flight.state {
                FlightState::Receiving(_) => {
                    let FlightState::Receiving(staging) =
                        std::mem::replace(&mut flight.state, FlightState::Verifying)
                    else {
                        unreachable!("receiving flight is locked");
                    };
                    staging
                }
                FlightState::Copying | FlightState::Verifying => return,
            };
            (staging, flight.transport.take())
        };
        drop(transport);
        let verified = result.and_then(|()| inner.verify(self.segment, &staging, &self.generation));
        drop(staging);
        let (flight, result) = {
            let mut storage = inner.storage.lock().unwrap_or_else(PoisonError::into_inner);
            if !storage
                .inflight
                .get(&self.segment)
                .is_some_and(|flight| Arc::ptr_eq(&flight.generation, &self.generation))
            {
                return;
            }
            let flight = storage.inflight.remove(&self.segment).unwrap();
            let result = verified.map(|resident| {
                storage.resident.insert(self.segment, resident);
                storage.touch(self.segment);
                storage.residency_generation = storage.residency_generation.wrapping_add(1);
            });
            (flight, result)
        };
        for waiter in flight.waiters {
            waiter.finish(result.clone());
        }
    }

    fn with_flight(
        &self,
        work: impl FnOnce(&mut Staging) -> Result<(), SegmentError>,
    ) -> Result<(), SegmentError> {
        let inner = self.inner.upgrade().ok_or(SegmentError::Cancelled)?;
        let result = {
            let mut storage = inner.storage.lock().unwrap_or_else(PoisonError::into_inner);
            let flight = storage
                .inflight
                .get_mut(&self.segment)
                .filter(|flight| Arc::ptr_eq(&flight.generation, &self.generation))
                .ok_or(SegmentError::Cancelled)?;
            let FlightState::Receiving(staging) = &mut flight.state else {
                return Err(SegmentError::Cancelled);
            };
            work(staging)
        };
        if let Err(error) = &result {
            self.complete(Err(error.clone()));
        }
        result
    }
}

struct Flight {
    generation: Arc<AtomicBool>,
    waiters: Vec<Arc<Waiter>>,
    transport: Option<Box<dyn Send + Sync>>,
    state: FlightState,
}

// A terminated generation has no entry in Storage::inflight. Copying and verifying both own
// the staging buffer outside the storage lock, but only copying still needs the transport.
enum FlightState {
    Receiving(Box<Staging>),
    Copying,
    Verifying,
}

impl FlightState {
    fn needs_transport(&self) -> bool {
        matches!(self, Self::Receiving(_) | Self::Copying)
    }
}

struct Staging {
    bytes: Vec<u8>,
    digest: blake3::Hasher,
    expected: u64,
    response: bool,
    transfer: SegmentBudgetLease,
    _input: SegmentBudgetLease,
}

struct Waiter {
    inner: Weak<Inner>,
    segment: SegmentId,
    state: Mutex<WaiterState>,
}

#[derive(Default)]
struct WaiterState {
    result: Option<Result<(), SegmentError>>,
    waker: Option<Waker>,
}

impl Waiter {
    fn finish(&self, result: Result<(), SegmentError>) {
        let waker = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.result.is_some() {
                return;
            }
            state.result = Some(result);
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn cancel(self: &Arc<Self>) {
        if let Some(inner) = self.inner.upgrade() {
            let abandoned = {
                let mut storage = inner.storage.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(flight) = storage.inflight.get_mut(&self.segment) {
                    flight.waiters.retain(|waiter| !Arc::ptr_eq(waiter, self));
                    if flight.waiters.is_empty() {
                        flight.generation.store(true, Ordering::Release);
                        storage.inflight.remove(&self.segment)
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            drop(abandoned);
        }
        self.finish(Err(SegmentError::Cancelled));
    }
}

struct Subscription(Arc<Waiter>);

impl Drop for Subscription {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

struct ResidentSegment {
    products: Box<[ResidentProduct]>,
    _output: SegmentBudgetLease,
}

#[derive(Default)]
struct Storage {
    inflight: BTreeMap<SegmentId, Flight>,
    resident: BTreeMap<SegmentId, ResidentSegment>,
    residency: AssetResidencyTracker<SegmentId>,
    frame: u64,
    residency_generation: u64,
    leases: Vec<Weak<AssetLeaseRegistry>>,
}

impl Storage {
    fn touch(&mut self, id: SegmentId) {
        if let Some(segment) = self.resident.get(&id) {
            self.residency
                .touch(id, self.frame, segment._output.bytes, id == SegmentId::BOOT);
        }
    }
}

struct Inner {
    manifest: AssetBuildManifest,
    members: BTreeMap<SegmentId, Vec<AssetProductRef>>,
    storage: Mutex<Storage>,
    budgets: Arc<Budgets>,
    transport: Arc<dyn SegmentTransport>,
}

impl Inner {
    fn verify(
        &self,
        id: SegmentId,
        flight: &Staging,
        cancelled: &AtomicBool,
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
        let scratch = SegmentBudgetConfig::decode_peak(&entries, |entry| {
            staged_decode_workspace(&flight.bytes, entry)
        })
        .map_err(archive_error)?;
        let _scratch = self.budgets.reserve(SegmentMemory::InputDecode, scratch)?;
        let output = self
            .budgets
            .reserve(SegmentMemory::ResidentOutput, output_bytes)?;
        let mut products = Vec::new();
        products
            .try_reserve_exact(entries.len())
            .map_err(|_| SegmentError::Allocation)?;
        for entry in entries {
            if cancelled.load(Ordering::Acquire) {
                return Err(SegmentError::Cancelled);
            }
            let bytes = decode_staged(&flight.bytes, &entry).map_err(archive_error)?;
            products.push(ResidentProduct { entry, bytes });
        }
        Ok(ResidentSegment {
            products: products.into_boxed_slice(),
            _output: output,
        })
    }
}

/// An immutable build mounted with explicit async requests and synchronous resident-only reads.
#[derive(Clone)]
pub struct SegmentedAssetBackend(Arc<Inner>);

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
        let mut members = BTreeMap::<_, Vec<_>>::new();
        for (&reference, product) in manifest.index() {
            members.entry(product.segment).or_default().push(reference);
        }
        Self(Arc::new(Inner {
            manifest,
            members,
            storage: Mutex::default(),
            budgets: Arc::new(Budgets {
                config: budgets,
                used: Default::default(),
            }),
            transport: Arc::new(transport),
        }))
    }

    pub fn manifest(&self) -> &AssetBuildManifest {
        &self.0.manifest
    }

    pub fn budget_used(&self, memory: SegmentMemory) -> usize {
        self.0.budgets.used[memory as usize].load(Ordering::Acquire)
    }

    pub fn reserve_gpu_staging(&self, bytes: usize) -> Result<SegmentBudgetLease, SegmentError> {
        self.0.budgets.reserve(SegmentMemory::GpuStaging, bytes)
    }

    /// Evicts a non-boot pack only if none of its products are pinned by a mounted asset server.
    pub fn evict_segment(&self, id: SegmentId) -> bool {
        if id == SegmentId::BOOT {
            return false;
        }
        self.with_segment_pins(|storage, pinned| {
            if pinned(id) {
                return false;
            }
            let removed = storage.resident.remove(&id);
            if removed.is_some() {
                storage.residency.remove(id);
                storage.residency_generation = storage.residency_generation.wrapping_add(1);
            }
            removed.is_some()
        })
    }

    /// End a streaming frame and advance the clock for subsequent loads and reads.
    /// Boot and every segment containing a leased product stay resident. This soft
    /// budget is independent of the hard reservation limit checked during decoding.
    pub fn maintain_residency(&self, policy: AssetResidencyPolicy) -> AssetResidencyStats {
        self.with_segment_pins(|storage, pinned| {
            let Storage {
                resident,
                residency,
                frame,
                residency_generation,
                ..
            } = storage;
            for &id in resident.keys() {
                residency.set_pinned(id, pinned(id));
            }
            let Ok(()) = residency.evict_with(*frame, policy, |id| {
                let removed = resident.remove(&id).is_some();
                if removed {
                    *residency_generation = residency_generation.wrapping_add(1);
                }
                Ok::<_, std::convert::Infallible>(removed)
            });
            *frame = frame.saturating_add(1);
            residency.stats()
        })
    }

    fn with_segment_pins<R>(
        &self,
        apply: impl FnOnce(&mut Storage, &dyn Fn(SegmentId) -> bool) -> R,
    ) -> R {
        let mut storage = self
            .0
            .storage
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        storage.leases.retain(|mount| mount.strong_count() != 0);
        let mut registries: Vec<_> = storage.leases.iter().filter_map(Weak::upgrade).collect();
        // Mounts may overlap while replacing an overlay. Lock each distinct registry once
        // in pointer order and hold the guards through removal.
        registries.sort_unstable_by_key(|mount| Arc::as_ptr(&mount.0));
        registries.dedup_by(|a, b| Arc::ptr_eq(&a.0, &b.0));
        let counts: Vec<_> = registries
            .iter()
            .map(|registry| registry.0.read().unwrap_or_else(PoisonError::into_inner))
            .collect();
        let pinned = |id| {
            id == SegmentId::BOOT
                || self
                    .0
                    .members
                    .get(&id)
                    .into_iter()
                    .flatten()
                    .any(|reference| {
                        counts
                            .iter()
                            .any(|registry| registry.contains_key(reference))
                    })
        };
        apply(&mut storage, &pinned)
    }

    pub async fn request_segment(
        &self,
        id: SegmentId,
        cancel: &SegmentCancellation,
    ) -> Result<(), SegmentError> {
        self.request_build_segment(self.manifest().build_id(), id, cancel)
            .await
    }

    pub async fn request_build_segment(
        &self,
        build: blake3::Hash,
        id: SegmentId,
        cancel: &SegmentCancellation,
    ) -> Result<(), SegmentError> {
        if build != self.manifest().build_id() {
            return Err(SegmentError::BuildMismatch);
        }
        if cancel.is_cancelled() {
            return Err(SegmentError::Cancelled);
        }
        let descriptor = self
            .manifest()
            .descriptor(id)
            .ok_or(SegmentError::UnknownSegment(id))?;
        let waiter = Arc::new(Waiter {
            inner: Arc::downgrade(&self.0),
            segment: id,
            state: Mutex::default(),
        });
        let subscription = Subscription(waiter.clone());
        let start = {
            let mut storage = self
                .0
                .storage
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if storage.resident.contains_key(&id) {
                storage.touch(id);
                return Ok(());
            }
            if let Some(flight) = storage.inflight.get_mut(&id) {
                flight.waiters.push(waiter.clone());
                None
            } else {
                let staging = self.make_staging(descriptor)?;
                let request = SegmentGet {
                    build_id: build,
                    segment: id,
                    relative_url: descriptor.relative_url(),
                    byte_len: descriptor.byte_len,
                    max_chunk_bytes: staging.transfer.bytes,
                };
                let flight = Flight {
                    generation: Arc::new(AtomicBool::new(false)),
                    waiters: vec![waiter.clone()],
                    transport: None,
                    state: FlightState::Receiving(Box::new(staging)),
                };
                let sink = SegmentSink {
                    inner: Arc::downgrade(&self.0),
                    segment: id,
                    generation: flight.generation.clone(),
                };
                storage.inflight.insert(id, flight);
                Some((request, sink))
            }
        };
        cancel.register(&waiter);
        if let Some((request, sink)) = start {
            self.start(request, sink);
        }
        let result = poll_fn(|context| {
            let mut state = waiter.state.lock().unwrap_or_else(PoisonError::into_inner);
            match &state.result {
                Some(result) => Poll::Ready(result.clone()),
                None => {
                    state.waker = Some(context.waker().clone());
                    Poll::Pending
                }
            }
        })
        .await;
        drop(subscription);
        result
    }

    fn make_staging(&self, descriptor: &AssetSegmentDescriptor) -> Result<Staging, SegmentError> {
        let len = usize::try_from(descriptor.byte_len).map_err(|_| SegmentError::Allocation)?;
        let config = self.0.budgets.config;
        let window = len.min(64 * 1024).min(config.transfer_bytes.max(1));
        let transfer = self.0.budgets.reserve(SegmentMemory::Transfer, window)?;
        let input_bytes =
            SegmentBudgetConfig::staged_input_bytes(descriptor.byte_len, descriptor.product_count);
        let input = self.0.budgets.reserve(
            SegmentMemory::InputDecode,
            usize::try_from(input_bytes).map_err(|_| SegmentError::Allocation)?,
        )?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(len)
            .map_err(|_| SegmentError::Allocation)?;
        Ok(Staging {
            bytes,
            digest: blake3::Hasher::new(),
            expected: descriptor.byte_len,
            response: false,
            transfer,
            _input: input,
        })
    }

    fn start(&self, request: SegmentGet, sink: SegmentSink) {
        if !self
            .0
            .storage
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .inflight
            .get(&sink.segment)
            .is_some_and(|flight| Arc::ptr_eq(&flight.generation, &sink.generation))
        {
            return;
        }
        match self.0.transport.get(request, sink.clone()) {
            Ok(handle) => {
                let mut storage = self
                    .0
                    .storage
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some(flight) = storage.inflight.get_mut(&sink.segment).filter(|flight| {
                    Arc::ptr_eq(&flight.generation, &sink.generation)
                        && flight.state.needs_transport()
                }) {
                    flight.transport = Some(handle);
                }
            }
            Err(error) => sink.complete(Err(error)),
        }
    }

    /// Fetches the product's pack and its cross-pack dependencies before a typed load.
    pub async fn request_product(
        &self,
        reference: AssetProductRef,
        cancel: &SegmentCancellation,
    ) -> Result<(), AssetLoadError> {
        let id = self
            .manifest()
            .index()
            .get(&reference)
            .ok_or(AssetLoadError::NotFound { reference })?
            .segment;
        let seen = SegmentBudgetConfig::dependency_closure(id, |id| {
            self.manifest()
                .descriptor(id)
                .map(|pack| pack.dependencies.as_slice())
        })
        .map_err(SegmentError::UnknownSegment)?;
        for id in seen {
            self.request_segment(id, cancel).await?;
        }
        Ok(())
    }

    fn with_product<T>(
        &self,
        reference: AssetProductRef,
        read: impl FnOnce(&ResidentProduct) -> Result<T, AssetLoadError>,
    ) -> Result<T, AssetLoadError> {
        let Some(product) = self.manifest().index().get(&reference) else {
            return Err(AssetLoadError::NotFound { reference });
        };
        let mut storage = self
            .0
            .storage
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        storage.touch(product.segment);
        let resident = storage
            .resident
            .get(&product.segment)
            .ok_or(AssetLoadError::NotResident { reference })?;
        let position = resident
            .products
            .binary_search_by_key(&reference.to_bytes(), |product| {
                product.entry.reference().to_bytes()
            })
            .map_err(|_| SegmentError::ProductIndex)?;
        read(&resident.products[position])
    }
}

impl RuntimeAssetBackend for SegmentedAssetBackend {
    fn mode(&self) -> RuntimeAssetMode {
        RuntimeAssetMode::Cooked
    }

    fn attach_lease_registry(&self, leases: &Arc<AssetLeaseRegistry>) {
        let mut storage = self
            .0
            .storage
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let registries = &mut storage.leases;
        registries.retain(|registry| registry.strong_count() != 0);
        let registry = Arc::downgrade(leases);
        if let Err(index) = registries.binary_search_by_key(&registry.as_ptr(), Weak::as_ptr) {
            registries.insert(index, registry);
        }
    }

    fn reserve_gpu_staging(&self, bytes: usize) -> Result<Option<GpuStagingLease>, AssetLoadError> {
        match self.reserve_gpu_staging(bytes) {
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
        self.read_resident(reference, expected)
    }

    fn read_resident(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        self.with_product(reference, |product| {
            check_resident_kind(reference, expected, product.entry.kind)?;
            Ok(RuntimeAssetPayload::new(
                product.bytes.clone(),
                RuntimeAssetMode::Cooked,
            ))
        })
    }

    fn residency_generation(&self) -> Option<u64> {
        Some(
            self.0
                .storage
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .residency_generation,
        )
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
        let storage = self
            .0
            .storage
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !storage.resident.contains_key(&product.segment) {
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
}

#[cfg(test)]
#[path = "../../../tests/unit/segment_accounting.rs"]
mod tests;

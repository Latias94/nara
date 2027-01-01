use std::{
    collections::{BTreeMap, BTreeSet},
    future::poll_fn,
    sync::{
        Arc, Mutex, PoisonError, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Poll, Waker},
};

use super::{
    AssetBuildManifest, AssetSegmentDescriptor, NpakEntry, SegmentBudgetConfig, SegmentId,
    decode_staged, segment_budget::ResidentProduct, staged_decode_workspace, staged_entries,
};
use nara_asset_core::{
    AssetLease, AssetLeaseRegistry, AssetProductRef, AssetResidencyPolicy, AssetResidencyStats,
    AssetResidencyTracker, NpakEntryKind,
};
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum SegmentMemory {
    Transfer,
    InputDecode,
    ResidentOutput,
    GpuStaging,
}

impl SegmentMemory {
    fn limit(self, config: SegmentBudgetConfig) -> usize {
        match self {
            SegmentMemory::Transfer => config.transfer_bytes,
            SegmentMemory::InputDecode => config.input_decode_bytes,
            SegmentMemory::ResidentOutput => config.resident_output_bytes,
            SegmentMemory::GpuStaging => config.gpu_staging_bytes,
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

struct LedgerBinding {
    ledger: nara_core::MemoryLedger,
    reservation: Option<nara_core::MemoryReservation>,
}

struct Budgets {
    config: SegmentBudgetConfig,
    used: [AtomicUsize; 4],
    ledger: Mutex<Option<LedgerBinding>>,
}

impl Budgets {
    fn sync_ledger(&self) {
        let mut guard = self.ledger.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(binding) = guard.as_mut() else {
            return;
        };
        let used = self.used[SegmentMemory::ResidentOutput as usize].load(Ordering::Acquire) as u64;
        if binding.reservation.as_ref().map_or(0, |r| r.bytes()) == used {
            return;
        }
        // Drop the previous reservation BEFORE recording the updated total so
        // MemoryDomain::CpuSegmentCache never transiently double-counts.
        binding.reservation = None;
        if used != 0 {
            binding.reservation = Some(
                binding
                    .ledger
                    .record_unbounded(nara_core::MemoryDomain::CpuSegmentCache, used),
            );
        }
    }

    fn reserve(
        self: &Arc<Self>,
        memory: SegmentMemory,
        bytes: usize,
    ) -> Result<SegmentBudgetLease, SegmentError> {
        let limit = memory.limit(self.config);
        self.used[memory as usize]
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(bytes).filter(|&next| next <= limit)
            })
            .map_err(|_| SegmentError::Budget {
                memory,
                requested: bytes,
                limit,
            })?;
        if memory == SegmentMemory::ResidentOutput && bytes != 0 {
            self.sync_ledger();
        }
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

impl SegmentBudgetLease {
    fn split(&mut self, bytes: usize) -> Self {
        self.bytes = self
            .bytes
            .checked_sub(bytes)
            .expect("split bytes must not exceed segment budget lease");
        Self {
            budgets: self.budgets.clone(),
            memory: self.memory,
            bytes,
        }
    }
}

impl Drop for SegmentBudgetLease {
    fn drop(&mut self) {
        if self.bytes != 0 {
            self.budgets.used[self.memory as usize].fetch_sub(self.bytes, Ordering::AcqRel);
            if self.memory == SegmentMemory::ResidentOutput {
                self.budgets.sync_ledger();
            }
        }
    }
}

pub(super) struct SharedProductBacking {
    bytes: Box<[u8]>,
    _lease: SegmentBudgetLease,
}

/// Verified product bytes paired with their [`SegmentBudgetLease`].
///
/// Cloning shares one immutable backing and keeps its `ResidentOutput` budget accounted for until
/// the final consumer (including any external audio stream or streamable image mip provider) drops,
/// even after the originating segment is evicted from the archive cache.
#[derive(Clone)]
pub struct SharedProductBytes(Arc<SharedProductBacking>);

impl SharedProductBytes {
    fn new(bytes: Vec<u8>, lease: SegmentBudgetLease) -> Self {
        Self(Arc::new(SharedProductBacking {
            bytes: bytes.into_boxed_slice(),
            _lease: lease,
        }))
    }

    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.0.bytes
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.bytes.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.bytes.is_empty()
    }

    #[must_use]
    pub fn reserved_bytes(&self) -> usize {
        self.0._lease.bytes
    }

    #[must_use]
    pub fn into_reopenable(self) -> Arc<dyn nara_core::ReopenableBytes> {
        Arc::new(self)
    }

    #[must_use]
    pub fn into_positional(self) -> Arc<dyn nara_core::PositionalRead> {
        Arc::new(self)
    }
}

impl AsRef<[u8]> for SharedProductBytes {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl std::ops::Deref for SharedProductBytes {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl std::fmt::Debug for SharedProductBytes {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SharedProductBytes")
            .field("len", &self.len())
            .field("reserved_bytes", &self.reserved_bytes())
            .finish()
    }
}

impl nara_core::PositionalRead for SharedProductBytes {
    fn byte_len(&self) -> u64 {
        self.len() as u64
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        let start = usize::try_from(offset).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "offset exceeds usize")
        })?;
        let end = start
            .checked_add(buf.len())
            .filter(|&end| end <= self.len())
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "range exceeds shared segment product",
                )
            })?;
        buf.copy_from_slice(&self.as_slice()[start..end]);
        Ok(())
    }
}

impl nara_core::ReopenableBytes for SharedProductBytes {
    fn byte_len(&self) -> u64 {
        self.len() as u64
    }

    fn open_reader(&self) -> std::io::Result<Box<dyn nara_core::SeekableRead>> {
        Ok(Box::new(std::io::Cursor::new(self.clone())))
    }
}

#[derive(Clone, Default)]
pub struct SegmentCancellation(Arc<Mutex<CancellationState>>);

#[derive(Default)]
struct CancellationState {
    cancelled: bool,
    listeners: Vec<Arc<Waker>>,
    waiters: Vec<Weak<Waiter>>,
    pins: Vec<Weak<Mutex<Option<AssetLease>>>>,
}

impl SegmentCancellation {
    pub fn cancel(&self) {
        let (waiters, pins, listeners) = {
            let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            state.cancelled = true;
            (
                std::mem::take(&mut state.waiters),
                std::mem::take(&mut state.pins),
                std::mem::take(&mut state.listeners),
            )
        };
        for pin in pins.into_iter().filter_map(|p| p.upgrade()) {
            let released = pin.lock().unwrap_or_else(PoisonError::into_inner).take();
            drop(released);
        }
        for listener in listeners {
            let _ =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| listener.wake_by_ref()));
        }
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

    /// Wait for cancellation before a transfer has been started. Dropping the
    /// future unregisters its waker without affecting any other subscriber.
    pub async fn cancelled(&self) {
        struct Listener<'a>(&'a SegmentCancellation, Arc<Waker>);
        impl Drop for Listener<'_> {
            fn drop(&mut self) {
                let mut state = self.0.0.lock().unwrap_or_else(PoisonError::into_inner);
                state.listeners.retain(|w| !Arc::ptr_eq(w, &self.1));
            }
        }
        let mut listener: Option<Listener<'_>> = None;
        poll_fn(|cx| {
            if listener
                .as_ref()
                .is_none_or(|old| !old.1.will_wake(cx.waker()))
            {
                let waker = Arc::new(cx.waker().clone());
                self.0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .listeners
                    .push(waker.clone());
                listener = Some(Listener(self, waker));
            }
            if self.is_cancelled() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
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
            fn restore(&mut self) -> bool {
                let Some(staging) = self.staging.take() else {
                    return false;
                };
                let mut storage = self.inner.storage();
                let Some(flight) = storage.flight(self.sink) else {
                    return false;
                };
                flight.state = FlightState::Receiving(staging);
                true
            }
        }

        impl Drop for CopyGuard<'_> {
            fn drop(&mut self) {
                if self.restore() {
                    self.sink
                        .complete(Err(SegmentError::Transport("chunk copy panicked".into())));
                }
            }
        }

        let inner = self.inner.upgrade().ok_or(SegmentError::Cancelled)?;
        let checked = {
            let mut storage = inner.storage();
            let flight = storage.flight(self).ok_or(SegmentError::Cancelled)?;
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
        // The synchronous adapter never suspends. Both adapters share verification,
        // accounting, cancellation and the final atomic publication.
        let mut work =
            std::pin::pin!(self.complete_cooperatively(result, || std::future::ready(Ok(()))));
        let mut context = std::task::Context::from_waker(Waker::noop());
        assert!(work.as_mut().poll(&mut context).is_ready());
    }

    /// Yield between decode batches without holding storage locks or publishing
    /// partial output. A single product and TOC parsing remain indivisible.
    pub async fn complete_cooperatively<F: Future<Output = Result<(), SegmentError>>>(
        &self,
        result: Result<(), SegmentError>,
        mut yield_turn: impl FnMut() -> F,
    ) {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        let (staging, transport) = {
            let mut storage = inner.storage();
            let Some(flight) = storage.flight(self) else {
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
        struct PendingVerification<'a>(&'a SegmentSink, &'a Inner);
        impl Drop for PendingVerification<'_> {
            fn drop(&mut self) {
                self.0
                    .finish_verification(self.1, Err(SegmentError::Cancelled));
            }
        }
        let guard = PendingVerification(self, &inner);
        let verified = match result {
            Ok(()) => {
                inner
                    .verify(self.segment, &staging, &self.generation, &mut yield_turn)
                    .await
            }
            Err(error) => Err(error),
        };
        drop(staging);
        self.finish_verification(&inner, verified);
        drop(guard);
    }

    fn finish_verification(&self, inner: &Inner, verified: Result<ResidentSegment, SegmentError>) {
        let (flight, result) = {
            let mut storage = inner.storage();
            if storage.flight(self).is_none() {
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
        let waiters = flight.waiters;
        drop(flight.state);
        drop(flight.transport);
        for waiter in waiters {
            waiter.finish(result.clone());
        }
    }

    fn with_flight(
        &self,
        work: impl FnOnce(&mut Staging) -> Result<(), SegmentError>,
    ) -> Result<(), SegmentError> {
        let inner = self.inner.upgrade().ok_or(SegmentError::Cancelled)?;
        let result = {
            let mut storage = inner.storage();
            let flight = storage.flight(self).ok_or(SegmentError::Cancelled)?;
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
                let mut storage = inner.storage();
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
    fn flight(&mut self, sink: &SegmentSink) -> Option<&mut Flight> {
        self.inflight
            .get_mut(&sink.segment)
            .filter(|flight| Arc::ptr_eq(&flight.generation, &sink.generation))
    }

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
            budgets: Arc::new(Budgets {
                config: budgets,
                used: Default::default(),
                ledger: Mutex::new(None),
            }),
            transport: Arc::new(transport),
        }))
    }

    /// Associates a unified [`nara_core::MemoryLedger`] so resident segment bytes are mirrored
    /// into [`nara_core::MemoryDomain::CpuSegmentCache`] via RAII reservations.
    #[must_use]
    pub fn with_memory_ledger(self, ledger: nara_core::MemoryLedger) -> Self {
        self.attach_memory_ledger(&ledger);
        self
    }

    /// Attaches or replaces the [`nara_core::MemoryLedger`] mirrored by resident segment leases,
    /// rebinding any already-resident segment products without double-counting.
    pub fn attach_memory_ledger(&self, ledger: &nara_core::MemoryLedger) {
        {
            let mut guard = self
                .0
                .budgets
                .ledger
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            // Drop any previous ledger binding before mirroring into the new ledger.
            *guard = Some(LedgerBinding {
                ledger: ledger.clone(),
                reservation: None,
            });
        }
        self.0.budgets.sync_ledger();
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

    /// Cancellation and handoff serialize on the token. A dropped future
    /// releases its strong reference even if the token outlives the request.
    pub async fn request_closure_pinned(
        &self,
        id: SegmentId,
        cancel: &SegmentCancellation,
    ) -> Result<AssetLease, SegmentError> {
        let (closure, lease) = self.pin_prefetch(id)?;
        let pin = Arc::new(Mutex::new(Some(lease)));
        {
            let mut state = cancel.0.lock().unwrap_or_else(PoisonError::into_inner);
            if state.cancelled {
                return Err(SegmentError::Cancelled);
            }
            state.pins.retain(|weak| weak.strong_count() != 0);
            state.pins.push(Arc::downgrade(&pin));
        }
        for segment in closure {
            self.request_segment(segment, cancel).await?;
        }
        let state = cancel.0.lock().unwrap_or_else(PoisonError::into_inner);
        if state.cancelled {
            return Err(SegmentError::Cancelled);
        }
        pin.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .ok_or(SegmentError::Cancelled)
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
            let mut storage = self.0.storage();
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
            // Both cloning and dropping a Waker can invoke executor code.
            let waker = context.waker().clone();
            let previous = {
                let mut state = waiter.state.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(result) = &state.result {
                    return Poll::Ready(result.clone());
                }
                state.waker.replace(waker)
            };
            drop(previous);
            Poll::Pending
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
        if self.0.storage().flight(&sink).is_none() {
            return;
        }
        struct Startup<'a> {
            sink: &'a SegmentSink,
            inner: &'a Inner,
            armed: bool,
        }
        impl Drop for Startup<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.sink.finish_verification(
                        self.inner,
                        Err(SegmentError::Transport("transport startup panicked".into())),
                    );
                }
            }
        }
        let mut guard = Startup {
            sink: &sink,
            inner: &self.0,
            armed: true,
        };
        match self.0.transport.get(request, sink.clone()) {
            Ok(handle) => {
                let mut storage = self.0.storage();
                if let Some(flight) = storage.flight(&sink)
                    && flight.state.needs_transport()
                {
                    flight.transport = Some(handle);
                }
            }
            Err(error) => sink.finish_verification(&self.0, Err(error)),
        }
        guard.armed = false;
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

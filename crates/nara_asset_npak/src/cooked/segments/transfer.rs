use super::{
    AssetSegmentDescriptor, Inner, ResidentSegment, SegmentBudgetConfig, SegmentBudgetLease,
    SegmentError, SegmentId, SegmentMemory, SegmentedArchive, Storage, cancellation::Waiter,
};
use std::{
    sync::{Arc, Weak, atomic::AtomicBool},
    task::Waker,
};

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

pub(super) struct Flight {
    pub(super) generation: Arc<AtomicBool>,
    pub(super) waiters: Vec<Arc<Waiter>>,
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

pub(super) struct Staging {
    pub(super) bytes: Vec<u8>,
    pub(super) digest: blake3::Hasher,
    expected: u64,
    pub(super) response: bool,
    transfer: SegmentBudgetLease,
    _input: SegmentBudgetLease,
}

impl Storage {
    fn flight(&mut self, sink: &SegmentSink) -> Option<&mut Flight> {
        self.inflight
            .get_mut(&sink.segment)
            .filter(|flight| Arc::ptr_eq(&flight.generation, &sink.generation))
    }
}

impl SegmentedArchive {
    pub(super) fn begin_flight(
        &self,
        storage: &mut Storage,
        id: SegmentId,
        descriptor: &AssetSegmentDescriptor,
        waiter: Arc<Waiter>,
    ) -> Result<(SegmentGet, SegmentSink), SegmentError> {
        let staging = self.make_staging(descriptor)?;
        let request = SegmentGet {
            build_id: self.manifest().build_id(),
            segment: id,
            relative_url: descriptor.relative_url(),
            byte_len: descriptor.byte_len,
            max_chunk_bytes: staging.transfer.bytes,
        };
        let flight = Flight {
            generation: Arc::new(AtomicBool::new(false)),
            waiters: vec![waiter],
            transport: None,
            state: FlightState::Receiving(Box::new(staging)),
        };
        let sink = SegmentSink {
            inner: Arc::downgrade(&self.0),
            segment: id,
            generation: flight.generation.clone(),
        };
        storage.inflight.insert(id, flight);
        Ok((request, sink))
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

    pub(super) fn start(&self, request: SegmentGet, sink: SegmentSink) {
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
                let displaced = {
                    let mut storage = self.0.storage();
                    match storage.flight(&sink) {
                        Some(flight) if flight.state.needs_transport() => {
                            flight.transport.replace(handle)
                        }
                        _ => Some(handle),
                    }
                };
                // Startup only guards `transport.get()`; dropping a displaced or
                // unattached handle must never abort a live flight or double-panic.
                guard.armed = false;
                drop(displaced);
            }
            Err(error) => {
                guard.armed = false;
                sink.finish_verification(&self.0, Err(error));
            }
        }
    }
}

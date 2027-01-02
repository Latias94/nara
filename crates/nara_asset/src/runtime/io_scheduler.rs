//! Shared admission for typed reads and asynchronous segment subscriptions.
use super::{AssetLoadError, AssetProductRef, AssetServer, RuntimeAssetSource};
use std::{
    cmp::Reverse,
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::Waker,
};

#[derive(Debug, Default, Copy, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub enum IoPriority {
    Low,
    #[default]
    Normal,
    High,
    Critical,
}

/// A zero limit rejects new reads. Lowering limits never interrupts admitted work.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct IoLimits {
    pub max_in_flight_reads: usize,
    pub max_in_flight_bytes: u64,
}
impl Default for IoLimits {
    fn default() -> Self {
        Self {
            max_in_flight_reads: 16,
            max_in_flight_bytes: 512 << 20,
        }
    }
}

#[derive(Debug, Default, Copy, Clone, PartialEq, Eq)]
pub struct IoSchedulerStats {
    pub in_flight_reads: usize,
    pub in_flight_bytes: u64,
    pub queued_requests: usize,
    pub rejected_requests: u64,
    pub cancelled_requests: u64,
    pub aged_promotions: u64,
}

const AGING_INTERVAL: u64 = 4;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(super) struct Order {
    priority: IoPriority,
    queued_at: u64,
    sequence: u64,
}
impl Order {
    pub(super) fn merge(&mut self, other: Self) {
        self.priority = self.priority.max(other.priority);
        self.queued_at = self.queued_at.min(other.queued_at);
        self.sequence = self.sequence.min(other.sequence);
    }
    pub(super) fn rank(self, epoch: u64) -> (Reverse<u64>, u64) {
        let steps = epoch.saturating_sub(self.queued_at) / AGING_INTERVAL;
        (
            Reverse((self.priority as u64 + steps).min(IoPriority::Critical as u64)),
            self.sequence,
        )
    }
}

struct Waiter {
    order: Order,
    waker: Arc<Waker>,
    // An unpolled frame group must not indefinitely reserve capacity for a paused consumer.
    last_frame: Option<u64>,
}

impl Waiter {
    fn active(&self, epoch: u64) -> bool {
        self.last_frame
            .is_none_or(|frame| epoch.saturating_sub(frame) <= 1)
    }
}

#[derive(Default)]
struct Budget {
    #[cfg(feature = "cooked-portable")]
    generation: u64,
    #[cfg(feature = "cooked-portable")]
    transfers: BTreeMap<u64, (u64, crate::SegmentCancellation)>,
    epoch: u64,
    next: u64,
    limits: IoLimits,
    stats: IoSchedulerStats,
    // A completed synchronous decode still consumes this update's dispatch budget.
    dispatched: usize,
    bytes: u64,
    reserved: Option<Order>,
    waiting: BTreeMap<u64, Waiter>,
}

#[derive(Default, Clone)]
pub(crate) struct IoScheduler(Arc<Mutex<Budget>>);

impl std::fmt::Debug for IoScheduler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.lock().stats.fmt(f)
    }
}

pub(super) fn charge(source: &RuntimeAssetSource, product: AssetProductRef) -> u64 {
    source
        .backend()
        .estimated_read_bytes(product)
        .unwrap_or(8 << 20)
        .max(1)
}

impl AssetServer {
    pub fn set_io_limits(&mut self, limits: IoLimits) {
        self.io.lock().limits = limits;
        self.io.notify();
    }
    pub fn io_limits(&self) -> IoLimits {
        self.io.lock().limits
    }
    pub fn io_scheduler_stats(&self) -> IoSchedulerStats {
        let state = self.io.lock();
        IoSchedulerStats {
            queued_requests: self.runtime.requests.len() + state.waiting.len(),
            ..state.stats
        }
    }
}

impl IoScheduler {
    fn lock(&self) -> MutexGuard<'_, Budget> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
    fn notify(&self) {
        let waiters: Vec<_> = self
            .lock()
            .waiting
            .values()
            .map(|waiter| Arc::clone(&waiter.waker))
            .collect();
        Self::wake_all(waiters);
    }

    fn wake_all(waiters: impl IntoIterator<Item = Arc<Waker>>) {
        for waiter in waiters {
            // Executor callbacks can panic during both wake and waker destruction.
            // Isolate them separately so a wake panic followed by a drop panic cannot abort.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| waiter.wake_by_ref()));
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(waiter)));
        }
    }
    pub(super) fn epoch(&self) -> u64 {
        self.lock().epoch
    }
    pub(super) fn tick(&self) {
        let mut state = self.lock();
        state.epoch = state.epoch.saturating_add(1);
        state.dispatched = 0;
        state.bytes = 0;
        drop(state);
        self.notify();
    }
    pub(super) fn release_reservation(&self, order: Order) {
        let mut state = self.lock();
        if state
            .reserved
            .is_some_and(|held| held.sequence == order.sequence)
        {
            state.reserved = None;
            drop(state);
            self.notify();
        }
    }
    pub(super) fn order(&self, priority: IoPriority) -> Order {
        let mut state = self.lock();
        state.next = state.next.wrapping_add(1);
        Order {
            priority,
            queued_at: state.epoch,
            sequence: state.next,
        }
    }
    pub(super) fn cancel(&self) {
        self.lock().stats.cancelled_requests += 1;
    }
    pub(super) fn admit(
        &self,
        reference: AssetProductRef,
        bytes: u64,
        order: Option<Order>,
    ) -> Result<Option<Permit>, AssetLoadError> {
        self.admit_with_headroom(reference, bytes, bytes, order)
    }
    pub(super) fn admit_with_headroom(
        &self,
        reference: AssetProductRef,
        used_bytes: u64,
        reserved_bytes: u64,
        order: Option<Order>,
    ) -> Result<Option<Permit>, AssetLoadError> {
        self.try_acquire(
            reference,
            used_bytes,
            reserved_bytes.max(used_bytes),
            order,
            order.is_some(),
            None,
        )
    }
    fn try_acquire(
        &self,
        reference: AssetProductRef,
        used_bytes: u64,
        reserved_bytes: u64,
        order: Option<Order>,
        frame_bound: bool,
        waker: Option<&Waker>,
    ) -> Result<Option<Permit>, AssetLoadError> {
        // RawWaker clone and drop can run arbitrary executor code. Declare both
        // registrations before the guard so every return path unlocks first.
        let registration = waker.cloned().map(Arc::new);
        let _replaced;
        let mut admitted = None;
        let mut state = self.lock();
        let limits = state.limits;
        if reserved_bytes > limits.max_in_flight_bytes || limits.max_in_flight_reads == 0 {
            state.stats.rejected_requests += 1;
            return Err(AssetLoadError::IoAdmission {
                reference,
                estimated_bytes: reserved_bytes,
                limits,
            });
        }
        let epoch = state.epoch;
        let mut order = order;
        if let Some(order) = &mut order {
            if let Some(waker) = registration {
                if let Some(previous) = state.waiting.get(&order.sequence) {
                    order.merge(previous.order);
                }
                _replaced = state.waiting.insert(
                    order.sequence,
                    Waiter {
                        order: *order,
                        waker,
                        last_frame: frame_bound.then_some(epoch),
                    },
                );
            }
            if state
                .waiting
                .values()
                .filter(|waiter| waiter.active(epoch))
                .map(|waiter| &waiter.order)
                .chain(state.reserved.as_ref())
                .any(|other| other.rank(epoch) < order.rank(epoch))
            {
                return Ok(None);
            }
        }
        if state.stats.in_flight_reads >= limits.max_in_flight_reads
            || reserved_bytes
                > limits
                    .max_in_flight_bytes
                    .saturating_sub(state.stats.in_flight_bytes)
            || frame_bound
                && (state.dispatched >= limits.max_in_flight_reads
                    || reserved_bytes > limits.max_in_flight_bytes.saturating_sub(state.bytes))
        {
            if let Some(order) = order
                && waker.is_none()
                && epoch.saturating_sub(order.queued_at) >= AGING_INTERVAL
            {
                state.reserved = Some(order);
            }
            return Ok(None);
        }
        let mut released_reservation = false;
        if let Some(order) = order {
            if state
                .reserved
                .is_some_and(|held| held.sequence == order.sequence)
            {
                state.reserved = None;
                released_reservation = true;
            }
            admitted = state.waiting.remove(&order.sequence);
            if order.rank(epoch).0.0 > order.priority as u64 {
                state.stats.aged_promotions += 1;
            }
        }
        if frame_bound {
            state.dispatched += 1;
            state.bytes += reserved_bytes;
        }
        state.stats.in_flight_reads += 1;
        state.stats.in_flight_bytes += reserved_bytes;
        let unblocked = (admitted.is_some() || released_reservation)
            && !state.waiting.is_empty()
            && state.stats.in_flight_reads < limits.max_in_flight_reads
            && state.stats.in_flight_bytes < limits.max_in_flight_bytes;
        drop(state);
        let permit = Permit {
            #[cfg(feature = "cooked-portable")]
            transfer: None,
            frame: frame_bound.then_some(epoch),
            io: self.clone(),
            reserved_bytes,
            used_bytes,
        };
        if unblocked {
            self.notify();
        }
        Ok(Some(permit))
    }
}

#[derive(Debug)]
pub(super) enum ReserveError {
    Busy {
        reference: AssetProductRef,
        required_bytes: u64,
    },
    Failed(AssetLoadError),
}

pub(super) struct Permit {
    #[cfg(feature = "cooked-portable")]
    transfer: Option<u64>,
    io: IoScheduler,
    frame: Option<u64>,
    reserved_bytes: u64,
    used_bytes: u64,
}
impl Permit {
    pub(super) fn reserved_bytes(&self) -> u64 {
        self.reserved_bytes
    }

    pub(super) fn used_bytes(&self) -> u64 {
        self.used_bytes
    }

    // Never wait for a second slot while holding the root read.
    pub(super) fn try_reserve_additional(
        &mut self,
        reference: AssetProductRef,
        extra: u64,
    ) -> Result<(), ReserveError> {
        if extra == 0 {
            return Ok(());
        }
        let Some(new_used) = self.used_bytes.checked_add(extra) else {
            let mut state = self.io.lock();
            let limits = state.limits;
            state.stats.rejected_requests += 1;
            return Err(ReserveError::Failed(AssetLoadError::IoAdmission {
                reference,
                estimated_bytes: u64::MAX,
                limits,
            }));
        };
        #[cfg(feature = "cooked-portable")]
        let is_transfer = self.transfer.is_some();
        #[cfg(not(feature = "cooked-portable"))]
        let is_transfer = false;
        if !is_transfer && new_used <= self.reserved_bytes {
            self.used_bytes = new_used;
            return Ok(());
        }
        let mut state = self.io.lock();
        #[cfg(feature = "cooked-portable")]
        if let Some(id) = self.transfer
            && !state.transfers.contains_key(&id)
        {
            return Err(ReserveError::Failed(crate::SegmentError::Cancelled.into()));
        }
        if new_used <= self.reserved_bytes {
            self.used_bytes = new_used;
            return Ok(());
        }
        let limits = state.limits;
        if new_used > limits.max_in_flight_bytes {
            state.stats.rejected_requests += 1;
            return Err(ReserveError::Failed(AssetLoadError::IoAdmission {
                reference,
                estimated_bytes: new_used,
                limits,
            }));
        }
        let delta = new_used - self.reserved_bytes;
        if delta
            > limits
                .max_in_flight_bytes
                .saturating_sub(state.stats.in_flight_bytes)
        {
            return Err(ReserveError::Busy {
                reference,
                required_bytes: new_used,
            });
        }
        state.stats.in_flight_bytes += delta;
        if self.frame == Some(state.epoch) {
            state.bytes = state.bytes.saturating_add(delta);
        }
        self.reserved_bytes = new_used;
        self.used_bytes = new_used;
        #[cfg(feature = "cooked-portable")]
        if let Some(id) = self.transfer
            && let Some((recorded, _)) = state.transfers.get_mut(&id)
        {
            *recorded = self.reserved_bytes;
        }
        Ok(())
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        let mut state = self.io.lock();
        #[cfg(feature = "cooked-portable")]
        if let Some(id) = self.transfer
            && state.transfers.remove(&id).is_none()
        {
            // The old mount already cancelled and released this transfer.
            return;
        }
        state.stats.in_flight_reads -= 1;
        state.stats.in_flight_bytes -= self.reserved_bytes;
        drop(state);
        self.io.notify();
    }
}

#[cfg(feature = "cooked-portable")]
impl IoScheduler {
    pub(super) fn remount(&self, generation: u64) {
        let mut state = self.lock();
        state.generation = generation;
        state.reserved = None;
        let transfers = std::mem::take(&mut state.transfers);
        let waiting = std::mem::take(&mut state.waiting);
        state.stats.cancelled_requests += (transfers.len() + waiting.len()) as u64;
        drop(state);
        // The detached transfers own their charges now. Finish cancelling all of them
        // and wake both generations before propagating a transport panic.
        let mut panic = None;
        for (bytes, cancel) in transfers.into_values() {
            if let Err(payload) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cancel.cancel()))
            {
                panic.get_or_insert(payload);
            }
            let mut state = self.lock();
            state.stats.in_flight_reads -= 1;
            state.stats.in_flight_bytes -= bytes;
        }
        Self::wake_all(waiting.into_values().map(|waiter| waiter.waker));
        self.notify();
        if let Some(payload) = panic {
            std::panic::resume_unwind(payload);
        }
    }

    pub(super) fn promote(&self, order: Order, priority: IoPriority) {
        if let Some(waiter) = self.lock().waiting.get_mut(&order.sequence) {
            waiter.order.priority = waiter.order.priority.max(priority);
        }
    }

    pub(super) async fn prefetch(
        &self,
        reference: AssetProductRef,
        source: &RuntimeAssetSource,
        order: Order,
        frame_bound: bool,
        cancel: &crate::SegmentCancellation,
        generation: u64,
    ) -> Result<Permit, AssetLoadError> {
        struct Waiting<'a>(&'a IoScheduler, u64);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                let removed = self.0.lock().waiting.remove(&self.1);
                if removed.is_some() {
                    self.0.cancel();
                    self.0.notify();
                }
            }
        }
        let _waiting = Waiting(self, order.sequence);
        let mut cancelled = std::pin::pin!(cancel.cancelled());
        std::future::poll_fn(|cx| {
            use std::task::Poll;
            if cancel.is_cancelled() || generation != self.lock().generation {
                return Poll::Ready(Err(crate::SegmentError::Cancelled.into()));
            }
            // Other subscriptions can warm a segment or release a lease while we wait.
            let bytes = super::catch_asset_load(reference, || Ok(charge(source, reference)))?;
            match self.try_acquire(
                reference,
                bytes,
                bytes,
                Some(order),
                frame_bound,
                Some(cx.waker()),
            ) {
                Ok(None) => {
                    // Both queues must be registered before the final state check.
                    if cancelled.as_mut().poll(cx).is_ready()
                        || generation != self.lock().generation
                    {
                        Poll::Ready(Err(crate::SegmentError::Cancelled.into()))
                    } else {
                        Poll::Pending
                    }
                }
                Ok(Some(mut permit)) => {
                    let mut state = self.lock();
                    if generation != state.generation || cancel.is_cancelled() {
                        return Poll::Ready(Err(crate::SegmentError::Cancelled.into()));
                    }
                    state
                        .transfers
                        .insert(order.sequence, (permit.reserved_bytes(), cancel.clone()));
                    permit.transfer = Some(order.sequence);
                    Poll::Ready(Ok(permit))
                }
                Err(error) => Poll::Ready(Err(error)),
            }
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use IoPriority::*;
    fn key() -> AssetProductRef {
        AssetProductRef::primary("0193a100-1111-7000-8000-000000000009".parse().unwrap())
    }
    fn scheduler(reads: usize, bytes: u64) -> IoScheduler {
        let io = IoScheduler::default();
        io.lock().limits = IoLimits {
            max_in_flight_reads: reads,
            max_in_flight_bytes: bytes,
        };
        io
    }
    #[derive(Default)]
    struct Signal(std::sync::atomic::AtomicBool);
    impl std::task::Wake for Signal {
        fn wake(self: Arc<Self>) {
            self.0.store(true, std::sync::atomic::Ordering::Release);
        }
    }
    impl Signal {
        fn take(&self) -> bool {
            self.0.swap(false, std::sync::atomic::Ordering::AcqRel)
        }
    }

    #[cfg(feature = "cooked-portable")]
    #[test]
    fn remount_releases_all_charges_and_wakes_waiters_when_a_transport_panics() {
        use crate::cooked::{AssetBuildManifest, AssetSegmentDescriptor, SegmentId};
        use std::task::{Context, Poll};

        struct CancelHandle;
        impl Drop for CancelHandle {
            fn drop(&mut self) {
                panic!("transport failed to cancel");
            }
        }
        struct Transport;
        impl crate::SegmentTransport for Transport {
            fn get(
                &self,
                _: crate::SegmentGet,
                _: crate::SegmentSink,
            ) -> Result<Box<dyn Send + Sync>, crate::SegmentError> {
                Ok(Box::new(CancelHandle))
            }
        }
        let boot = AssetSegmentDescriptor {
            byte_len: 128,
            digest: blake3::hash(&[0; 128]),
            product_count: 0,
            dependencies: vec![],
        };
        let manifest = AssetBuildManifest::new(boot, vec![], Default::default()).unwrap();
        let backend = crate::SegmentedAssetBackend::new(manifest, Transport, Default::default());
        let io = scheduler(2, 16 << 20);
        let source = RuntimeAssetSource::from_memory(
            crate::RuntimeAssetMode::Cooked,
            crate::source::MemoryAssetSource::new(),
        );
        let first = crate::SegmentCancellation::default();
        let second = crate::SegmentCancellation::default();
        let mut cx = Context::from_waker(Waker::noop());
        let permits = [&first, &second].map(|token| {
            let mut request =
                std::pin::pin!(io.prefetch(key(), &source, io.order(Normal), false, token, 0));
            let Poll::Ready(Ok(permit)) = request.as_mut().poll(&mut cx) else {
                panic!("expected immediate admission");
            };
            permit
        });
        let mut transfer = std::pin::pin!(backend.request_segment(SegmentId::BOOT, &first));
        assert!(transfer.as_mut().poll(&mut cx).is_pending());
        let signal = Arc::new(Signal::default());
        let order = io.order(Normal);
        assert!(
            io.try_acquire(
                key(),
                1,
                1,
                Some(order),
                false,
                Some(&signal.clone().into())
            )
            .unwrap()
            .is_none()
        );

        assert!(std::panic::catch_unwind(|| io.remount(1)).is_err());
        assert!(second.is_cancelled());
        assert!(signal.take());
        assert_eq!(io.lock().stats.in_flight_reads, 0);
        assert_eq!(io.lock().stats.in_flight_bytes, 0);
        let next = io.admit(key(), 16 << 20, None).unwrap().unwrap();
        drop(permits);
        assert_eq!(io.lock().stats.in_flight_reads, 1);
        drop(next);
    }

    #[test]
    fn panicking_wake_does_not_orphan_the_next_waiter() {
        struct Panics;
        impl std::task::Wake for Panics {
            fn wake(self: Arc<Self>) {
                panic!("broken executor");
            }
        }
        let io = scheduler(1, 40);
        let active = io.admit(key(), 40, None).unwrap().unwrap();
        let first = io.order(Low);
        let second = io.order(High);
        let signal = Arc::new(Signal::default());
        let poll = |order, waker: Waker| {
            io.try_acquire(key(), 40, 40, Some(order), false, Some(&waker))
                .unwrap()
        };
        assert!(poll(first, Arc::new(Panics).into()).is_none());
        assert!(poll(second, signal.clone().into()).is_none());
        drop(active);
        assert!(signal.take());
        let permit = poll(second, signal.clone().into()).unwrap();
        assert_eq!(io.lock().stats.in_flight_reads, 1);
        drop(permit);
        assert!(poll(first, Waker::noop().clone()).is_some());
    }

    #[cfg(feature = "cooked-portable")]
    #[test]
    fn admitting_the_leader_wakes_a_waiter_polled_first_after_capacity_increases() {
        use std::task::Context;
        let io = scheduler(1, 32 << 20);
        let _active = io.admit(key(), 1, None).unwrap().unwrap();
        let source = RuntimeAssetSource::from_memory(
            crate::RuntimeAssetMode::Cooked,
            crate::source::MemoryAssetSource::new(),
        );
        let token = crate::SegmentCancellation::default();
        let mut first = Box::pin(io.prefetch(key(), &source, io.order(High), false, &token, 0));
        let mut second = Box::pin(io.prefetch(key(), &source, io.order(Low), false, &token, 0));
        let signal = Arc::new(Signal::default());
        let waker = Waker::from(signal.clone());
        let mut a = Context::from_waker(Waker::noop());
        let mut b = Context::from_waker(&waker);
        assert!(first.as_mut().poll(&mut a).is_pending());
        assert!(second.as_mut().poll(&mut b).is_pending());
        io.lock().limits.max_in_flight_reads = 3;
        io.notify();
        assert!(signal.take());
        assert!(second.as_mut().poll(&mut b).is_pending());
        let std::task::Poll::Ready(Ok(_first)) = first.as_mut().poll(&mut a) else {
            panic!("leader stalled")
        };
        assert!(signal.take());
        let std::task::Poll::Ready(Ok(_second)) = second.as_mut().poll(&mut b) else {
            panic!("successor stalled")
        };
        assert_eq!(io.lock().stats.in_flight_reads, 3);
        token.cancel();
        assert!(!signal.take(), "admission must unsubscribe budget waiters");
    }

    #[cfg(feature = "cooked-portable")]
    #[test]
    fn cancellation_wakes_budget_waiters_without_releasing_the_active_permit() {
        use std::task::{Context, Poll};
        let io = scheduler(1, 32 << 20);
        let _active = io.admit(key(), 1, None).unwrap().unwrap();
        let source = RuntimeAssetSource::from_memory(
            crate::RuntimeAssetMode::Cooked,
            crate::source::MemoryAssetSource::new(),
        );
        for abandon in [false, true] {
            let token = crate::SegmentCancellation::default();
            let mut queued =
                Box::pin(io.prefetch(key(), &source, io.order(Normal), false, &token, 0));
            let signal = Arc::new(Signal::default());
            let waker = Waker::from(signal.clone());
            let mut cx = Context::from_waker(&waker);
            assert!(queued.as_mut().poll(&mut cx).is_pending());
            assert!(!signal.take());
            if abandon {
                drop(queued);
                token.cancel();
                assert!(!signal.take());
            } else {
                token.cancel();
                assert!(signal.take());
                assert!(matches!(
                    queued.as_mut().poll(&mut cx),
                    Poll::Ready(Err(AssetLoadError::Segment(crate::SegmentError::Cancelled)))
                ));
            }
            assert!(io.lock().waiting.is_empty());
            assert_eq!(io.lock().stats.in_flight_reads, 1);
        }
    }

    #[test]
    fn replacing_and_admitting_waiters_release_the_budget_before_waker_drop() {
        struct Probe(IoScheduler);
        impl std::task::Wake for Probe {
            fn wake(self: Arc<Self>) {
                assert!(self.0.0.try_lock().is_ok());
            }
        }
        impl Drop for Probe {
            fn drop(&mut self) {
                assert!(self.0.0.try_lock().is_ok());
            }
        }
        let io = scheduler(1, 40);
        let active = io.admit(key(), 40, None).unwrap().unwrap();
        let order = io.order(Normal);
        let poll = || {
            let waker = Waker::from(Arc::new(Probe(io.clone())));
            io.try_acquire(key(), 40, 40, Some(order), false, Some(&waker))
                .unwrap()
        };
        assert!(poll().is_none());
        assert!(poll().is_none());
        drop(active);
        assert!(poll().is_some());
        assert!(io.lock().waiting.is_empty());
    }

    #[test]
    fn bounded_dispatch_charges_bytes_until_drop_and_counts_finished_reads_this_epoch() {
        for (reads, bytes, expected) in [(3, 200, 3), (8, 80, 2)] {
            let io = scheduler(reads, bytes);
            let mut permits = vec![];
            for _ in 0..100 {
                let order = io.order(Normal);
                if let Some(p) = io.admit(key(), 40, Some(order)).unwrap() {
                    permits.push(p);
                }
                assert!(io.lock().stats.in_flight_reads <= reads);
                assert!(io.lock().stats.in_flight_bytes <= bytes);
            }
            assert_eq!(permits.len(), expected);
            drop(permits);
            assert_eq!(io.lock().stats.in_flight_bytes, 0);
            assert!(
                io.admit(key(), 40, Some(io.order(Normal)))
                    .unwrap()
                    .is_none()
            );
            io.tick();
            assert!(
                io.admit(key(), 40, Some(io.order(Normal)))
                    .unwrap()
                    .is_some()
            );
        }
    }
    #[test]
    fn oldest_low_beats_new_critical_and_reserves_room_for_a_large_read() {
        let io = scheduler(4, 100);
        let old = io.order(Low);
        let active = io.admit(key(), 20, None).unwrap().unwrap();
        for _ in 0..3 * AGING_INTERVAL {
            io.tick();
        }
        let newer = io.order(Critical);
        assert!(old.rank(io.epoch()) < newer.rank(io.epoch()));
        assert!(io.admit(key(), 90, Some(old)).unwrap().is_none());
        assert!(io.admit(key(), 20, Some(newer)).unwrap().is_none());
        struct Competitor(IoScheduler, Order);
        impl std::task::Wake for Competitor {
            fn wake(self: Arc<Self>) {
                // Simulate an executor polling the small request immediately
                // from notify(), before the typed queue gets its turn.
                assert!(
                    self.0
                        .try_acquire(key(), 20, 20, Some(self.1), false, Some(Waker::noop()))
                        .unwrap()
                        .is_none()
                );
            }
        }
        drop(active);
        let waker = Waker::from(Arc::new(Competitor(io.clone(), newer)));
        assert!(
            io.try_acquire(key(), 20, 20, Some(newer), false, Some(&waker))
                .unwrap()
                .is_none()
        );
        io.tick();
        assert!(io.admit(key(), 90, Some(old)).unwrap().is_some());
        assert!(io.lock().reserved.is_none());
        assert_eq!(io.lock().stats.aged_promotions, 1);
    }
    #[cfg(feature = "cooked-portable")]
    #[test]
    fn paused_frame_prefetch_can_resume_with_original_age_and_priority() {
        let io = scheduler(1, 40);
        let active = io.admit(key(), 40, None).unwrap().unwrap();
        let order = io.order(Low);
        let poll = || {
            io.try_acquire(key(), 40, 40, Some(order), true, Some(Waker::noop()))
                .unwrap()
        };
        assert!(poll().is_none());
        io.promote(order, High);
        drop(active);
        io.tick();
        assert!(
            io.admit(key(), 40, Some(io.order(Normal)))
                .unwrap()
                .is_none()
        );
        io.tick();
        assert!(
            io.admit(key(), 40, Some(io.order(Normal)))
                .unwrap()
                .is_some()
        );
        for _ in 0..AGING_INTERVAL {
            io.tick();
        }
        assert!(poll().is_some());
        assert!(io.lock().waiting.is_empty());
        assert_eq!(io.lock().stats.aged_promotions, 1);
    }

    #[test]
    fn unknown_backend_has_a_nonzero_charge_without_a_read() {
        struct Unknown;
        impl crate::RuntimeAssetBackend for Unknown {
            fn mode(&self) -> crate::RuntimeAssetMode {
                crate::RuntimeAssetMode::Source
            }
            fn read_asset(
                &self,
                _: nara_core::AssetId,
                _: Option<crate::NpakEntryKind>,
            ) -> Result<Vec<u8>, AssetLoadError> {
                panic!("estimation must not read a payload")
            }
        }
        let source = RuntimeAssetSource::new(Unknown);
        assert_eq!(charge(&source, key()), 8 << 20);
    }

    #[test]
    fn promotion_does_not_lose_fifo_position() {
        let io = scheduler(1, 100);
        let mut first = io.order(Low);
        let second = io.order(Critical);
        io.tick();
        first.merge(io.order(Critical));
        assert_eq!(first.queued_at, 0);
        let mut jobs = [
            io.order(Normal),
            io.order(Low),
            second,
            io.order(High),
            first,
        ];
        jobs.sort_by_key(|o| o.rank(io.epoch()));
        assert_eq!(
            jobs.map(|o| o.priority),
            [Critical, Critical, High, Normal, Low]
        );
        assert_eq!(jobs[0], first);
    }
    #[test]
    fn impossible_requests_are_terminal_and_unwind_releases_permits() {
        for (reads, bytes) in [(0, 100), (3, 0), (1, 39)] {
            let io = scheduler(reads, bytes);
            assert!(matches!(
                io.admit(key(), 40, None),
                Err(AssetLoadError::IoAdmission { .. })
            ));
            assert_eq!(io.lock().stats.rejected_requests, 1);
        }
        let io = scheduler(1, 100);
        assert!(
            std::panic::catch_unwind(|| {
                let _permit = io.admit(key(), 40, None).unwrap().unwrap();
                panic!("loader failed")
            })
            .is_err()
        );
        assert_eq!(io.lock().stats, IoSchedulerStats::default());
    }

    #[test]
    fn try_reserve_additional_distinguishes_transient_busy_from_permanent_admission() {
        let io = scheduler(2, 10);
        let permit_a = io.admit(key(), 6, None).unwrap().unwrap();
        let mut permit_b = io.admit(key(), 2, None).unwrap().unwrap();

        // Total 2 + 5 = 7 <= 10, but only 2 bytes are free while permit_a holds 6.
        assert!(matches!(
            permit_b.try_reserve_additional(key(), 5),
            Err(ReserveError::Busy {
                required_bytes: 7,
                ..
            })
        ));
        assert_eq!(io.lock().stats.rejected_requests, 0);
        assert_eq!(permit_b.used_bytes(), 2);
        assert_eq!(permit_b.reserved_bytes(), 2);
        assert_eq!(io.lock().stats.in_flight_bytes, 8);

        // Total 2 + 9 = 11 > 10 can never fit even alone: permanent IoAdmission.
        assert!(matches!(
            permit_b.try_reserve_additional(key(), 9),
            Err(ReserveError::Failed(AssetLoadError::IoAdmission {
                estimated_bytes: 11,
                ..
            }))
        ));
        assert_eq!(io.lock().stats.rejected_requests, 1);

        // Once sibling permit_a releases, permit_b reserves +5 cleanly.
        drop(permit_a);
        permit_b.try_reserve_additional(key(), 5).unwrap();
        assert_eq!(permit_b.used_bytes(), 7);
        assert_eq!(permit_b.reserved_bytes(), 7);
        assert_eq!(io.lock().stats.in_flight_bytes, 7);
        assert_eq!(io.lock().stats.rejected_requests, 1);

        drop(permit_b);
        assert_eq!(io.lock().stats.in_flight_reads, 0);
        assert_eq!(io.lock().stats.in_flight_bytes, 0);
    }

    #[test]
    fn admit_with_headroom_draws_used_bytes_before_charging_delta() {
        let io = scheduler(2, 10);
        let mut permit = io.admit_with_headroom(key(), 2, 7, None).unwrap().unwrap();
        assert_eq!(permit.used_bytes(), 2);
        assert_eq!(permit.reserved_bytes(), 7);
        assert_eq!(io.lock().stats.in_flight_bytes, 7);

        // Drawing within pre-reserved headroom updates used_bytes without charging more capacity.
        permit.try_reserve_additional(key(), 5).unwrap();
        assert_eq!(permit.used_bytes(), 7);
        assert_eq!(permit.reserved_bytes(), 7);
        assert_eq!(io.lock().stats.in_flight_bytes, 7);

        // Exceeding pre-reserved headroom charges only the delta above reserved_bytes.
        permit.try_reserve_additional(key(), 2).unwrap();
        assert_eq!(permit.used_bytes(), 9);
        assert_eq!(permit.reserved_bytes(), 9);
        assert_eq!(io.lock().stats.in_flight_bytes, 9);

        drop(permit);
        assert_eq!(io.lock().stats.in_flight_reads, 0);
        assert_eq!(io.lock().stats.in_flight_bytes, 0);
    }

    #[test]
    fn wake_all_isolates_panicking_wake_and_panicking_waker_drop_without_aborting() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct DoublePanicWaker {
            wake_ran: Arc<AtomicBool>,
            drop_ran: Arc<AtomicBool>,
        }
        impl std::task::Wake for DoublePanicWaker {
            fn wake(self: Arc<Self>) {
                self.wake_by_ref();
            }
            fn wake_by_ref(self: &Arc<Self>) {
                self.wake_ran.store(true, Ordering::Release);
                panic!("wake callback panicked");
            }
        }
        impl Drop for DoublePanicWaker {
            fn drop(&mut self) {
                self.drop_ran.store(true, Ordering::Release);
                panic!("waker drop panicked");
            }
        }

        let wake_ran = Arc::new(AtomicBool::new(false));
        let drop_ran = Arc::new(AtomicBool::new(false));
        let bad_waker = Arc::new(Waker::from(Arc::new(DoublePanicWaker {
            wake_ran: Arc::clone(&wake_ran),
            drop_ran: Arc::clone(&drop_ran),
        })));
        let signal = Arc::new(Signal::default());
        let good_waker = Arc::new(Waker::from(Arc::clone(&signal)));

        // bad_waker has strong count 1 here so drop(waiter) inside wake_all executes
        // DoublePanicWaker::drop immediately after wake_by_ref() panics.
        IoScheduler::wake_all([bad_waker, good_waker]);

        assert!(
            wake_ran.load(Ordering::Acquire),
            "bad waker wake_by_ref should have executed"
        );
        assert!(
            drop_ran.load(Ordering::Acquire),
            "bad waker drop should have executed inside wake_all"
        );
        assert!(
            signal.take(),
            "subsequent waiter must still be woken after wake+drop double panic"
        );
    }

    #[cfg(feature = "cooked-portable")]
    #[test]
    fn remount_releases_updated_bytes_after_transfer_try_reserve_additional() {
        use std::task::{Context, Poll};
        let io = scheduler(2, 32 << 20);
        let source = RuntimeAssetSource::from_memory(
            crate::RuntimeAssetMode::Cooked,
            crate::source::MemoryAssetSource::new(),
        );
        let cancel = crate::SegmentCancellation::default();
        let mut cx = Context::from_waker(Waker::noop());
        let mut request =
            std::pin::pin!(io.prefetch(key(), &source, io.order(Normal), false, &cancel, 0));
        let Poll::Ready(Ok(mut permit)) = request.as_mut().poll(&mut cx) else {
            panic!("expected immediate admission");
        };
        let initial = permit.reserved_bytes();
        permit.try_reserve_additional(key(), 1024).unwrap();
        assert_eq!(io.lock().stats.in_flight_bytes, initial + 1024);

        io.remount(1);
        assert_eq!(io.lock().stats.in_flight_reads, 0);
        assert_eq!(io.lock().stats.in_flight_bytes, 0);
        assert!(matches!(
            permit.try_reserve_additional(key(), 64),
            Err(ReserveError::Failed(AssetLoadError::Segment(
                crate::SegmentError::Cancelled
            )))
        ));
        assert_eq!(io.lock().stats.in_flight_bytes, 0);
        drop(permit);
        assert_eq!(io.lock().stats.in_flight_reads, 0);
        assert_eq!(io.lock().stats.in_flight_bytes, 0);
    }
}

use super::{Inner, SegmentError, SegmentId, SegmentedArchive};
use nara_asset_core::AssetLease;
use std::{
    future::poll_fn,
    sync::{Arc, Mutex, PoisonError, Weak, atomic::Ordering},
    task::{Poll, Waker},
};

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
        let mut first_panic = None;
        for waiter in waiters.into_iter().filter_map(|waiter| waiter.upgrade()) {
            if let Err(payload) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| waiter.cancel()))
                && first_panic.is_none()
            {
                first_panic = Some(payload);
            }
        }
        if let Some(payload) = first_panic {
            std::panic::resume_unwind(payload);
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

    #[cfg(all(test, feature = "write", not(target_family = "wasm")))]
    pub(super) fn assert_waiter_unlocked(&self) {
        let waiter = self.0.lock().unwrap().waiters[0].upgrade().unwrap();
        assert!(waiter.state.try_lock().is_ok());
    }
}

pub(super) struct Waiter {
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
    pub(super) fn finish(&self, result: Result<(), SegmentError>) {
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
        let abandoned = self.inner.upgrade().and_then(|inner| {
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
        });
        // Complete and wake the waiter before dropping any abandoned transport handle
        // so a panicking transport drop cannot leave the future permanently pending.
        self.finish(Err(SegmentError::Cancelled));
        drop(abandoned);
    }
}

struct Subscription(Arc<Waiter>);

impl Drop for Subscription {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

impl SegmentedArchive {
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
                Some(self.begin_flight(&mut storage, id, descriptor, waiter.clone())?)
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
}

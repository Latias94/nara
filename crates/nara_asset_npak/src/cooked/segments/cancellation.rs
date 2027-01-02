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
            // Executor callbacks can panic during both wake and waker destruction.
            // Isolate them separately so a wake panic followed by a drop panic cannot abort.
            let _ =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| listener.wake_by_ref()));
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(listener)));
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
        struct Listener<'a> {
            cancel: &'a SegmentCancellation,
            waker: Arc<Waker>,
            registered: bool,
        }
        impl Drop for Listener<'_> {
            fn drop(&mut self) {
                if !self.registered {
                    return;
                }
                let removed = {
                    let mut state = self.cancel.0.lock().unwrap_or_else(PoisonError::into_inner);
                    state
                        .listeners
                        .iter()
                        .position(|w| Arc::ptr_eq(w, &self.waker))
                        .map(|pos| state.listeners.swap_remove(pos))
                };
                drop(removed);
            }
        }
        let mut listener: Option<Listener<'_>> = None;
        poll_fn(|cx| {
            let state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            if state.cancelled {
                if let Some(old) = listener.as_mut() {
                    old.registered = false;
                }
                return Poll::Ready(());
            }
            if listener
                .as_ref()
                .is_some_and(|old| old.waker.will_wake(cx.waker()))
            {
                return Poll::Pending;
            }
            drop(state);
            // Cloning and dropping a Waker can invoke arbitrary executor code.
            let waker = Arc::new(cx.waker().clone());
            let mut replaced = None;
            let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            if state.cancelled {
                if let Some(old) = listener.as_mut() {
                    old.registered = false;
                }
                drop(state);
                drop(waker);
                return Poll::Ready(());
            }
            if let Some(old) = listener.as_mut() {
                if let Some(pos) = state
                    .listeners
                    .iter()
                    .position(|w| Arc::ptr_eq(w, &old.waker))
                {
                    replaced = Some(state.listeners.swap_remove(pos));
                }
                state.listeners.push(Arc::clone(&waker));
                let previous = std::mem::replace(&mut old.waker, waker);
                old.registered = true;
                drop(state);
                drop(replaced);
                drop(previous);
            } else {
                state.listeners.push(Arc::clone(&waker));
                drop(state);
                listener = Some(Listener {
                    cancel: self,
                    waker,
                    registered: true,
                });
            }
            Poll::Pending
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
            // Executor callbacks can panic during both wake and waker destruction.
            // Isolate them separately so a wake panic followed by a drop panic cannot abort,
            // and sibling waiters in a shared flight still receive their result.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                waker.wake_by_ref();
            }));
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(waker)));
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
        // Isolate both steps so a panic in one never aborts during unwind of the other.
        let finish_panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.finish(Err(SegmentError::Cancelled));
        }))
        .err();
        let drop_panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            drop(abandoned);
        }))
        .err();
        if let Some(payload) = drop_panic.or(finish_panic) {
            std::panic::resume_unwind(payload);
        }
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
            {
                let state = waiter.state.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(result) = &state.result {
                    return Poll::Ready(result.clone());
                }
                if state
                    .waker
                    .as_ref()
                    .is_some_and(|existing| existing.will_wake(context.waker()))
                {
                    return Poll::Pending;
                }
            }
            // Both cloning and dropping a Waker can invoke executor code.
            let waker = context.waker().clone();
            let (ready, dropped_waker) = {
                let mut state = waiter.state.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(result) = &state.result {
                    (Some(result.clone()), Some(waker))
                } else {
                    (None, state.waker.replace(waker))
                }
            };
            drop(dropped_waker);
            match ready {
                Some(result) => Poll::Ready(result),
                None => Poll::Pending,
            }
        })
        .await;
        drop(subscription);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::Future,
        pin::Pin,
        sync::atomic::{AtomicBool, AtomicUsize},
        task::{Context, RawWaker, RawWakerVTable, Wake},
    };

    #[derive(Default)]
    struct Signal(AtomicBool);
    impl Wake for Signal {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }
    impl Signal {
        fn take(&self) -> bool {
            self.0.swap(false, Ordering::AcqRel)
        }
    }

    #[test]
    fn panicking_waker_drop_still_wakes_other_listeners_and_cancels_waiters() {
        type BoxFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

        struct DropPanicWaker {
            holder: Arc<Mutex<Option<BoxFuture>>>,
            drop_ran: Arc<AtomicBool>,
        }
        impl Wake for DropPanicWaker {
            fn wake(self: Arc<Self>) {
                self.wake_by_ref();
            }
            fn wake_by_ref(self: &Arc<Self>) {
                // Dropping the cancelled() future during wake releases its Arc<Waker>,
                // leaving cancel() with the sole strong reference so drop(listener)
                // runs DropPanicWaker::drop inside cancel().
                let future = self.holder.lock().unwrap().take();
                drop(future);
            }
        }
        impl Drop for DropPanicWaker {
            fn drop(&mut self) {
                self.drop_ran.store(true, Ordering::Release);
                panic!("custom waker drop panicked");
            }
        }

        let cancel = SegmentCancellation::default();
        let holder: Arc<Mutex<Option<BoxFuture>>> = Arc::new(Mutex::new(None));
        let drop_ran = Arc::new(AtomicBool::new(false));

        let cancel_clone = cancel.clone();
        let mut first_fut: BoxFuture = Box::pin(async move { cancel_clone.cancelled().await });
        {
            let waker = Waker::from(Arc::new(DropPanicWaker {
                holder: Arc::clone(&holder),
                drop_ran: Arc::clone(&drop_ran),
            }));
            let mut cx = Context::from_waker(&waker);
            assert!(first_fut.as_mut().poll(&mut cx).is_pending());
        }
        *holder.lock().unwrap() = Some(first_fut);

        let signal2 = Arc::new(Signal::default());
        let waker2 = Waker::from(Arc::clone(&signal2));
        let mut second_fut = std::pin::pin!(cancel.cancelled());
        assert!(
            second_fut
                .as_mut()
                .poll(&mut Context::from_waker(&waker2))
                .is_pending()
        );

        let waiter_signal = Arc::new(Signal::default());
        let waiter = Arc::new(Waiter {
            inner: Weak::new(),
            segment: SegmentId::BOOT,
            state: Mutex::new(WaiterState {
                result: None,
                waker: Some(Waker::from(Arc::clone(&waiter_signal))),
            }),
        });
        cancel.register(&waiter);

        cancel.cancel();

        assert!(
            drop_ran.load(Ordering::Acquire),
            "DropPanicWaker::drop should have executed inside cancel()"
        );
        assert!(
            signal2.take(),
            "second listener must still be woken after first waker drop panics"
        );
        assert!(
            waiter_signal.take(),
            "waiter must still be cancelled after listener waker drop panics"
        );
        assert_eq!(
            waiter.state.lock().unwrap().result,
            Some(Err(SegmentError::Cancelled))
        );
        assert_eq!(
            second_fut.as_mut().poll(&mut Context::from_waker(&waker2)),
            Poll::Ready(())
        );
    }

    #[test]
    fn already_cancelled_fast_path_skips_waker_clone_and_replaces_old_waker_outside_lock() {
        let cancel = SegmentCancellation::default();
        cancel.cancel();

        static CLONES: AtomicUsize = AtomicUsize::new(0);
        unsafe fn clone(data: *const ()) -> RawWaker {
            CLONES.fetch_add(1, Ordering::Relaxed);
            RawWaker::new(data, &VTABLE)
        }
        unsafe fn noop(_: *const ()) {}
        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);

        let before = CLONES.load(Ordering::Relaxed);
        // SAFETY: VTABLE functions never dereference the null data pointer.
        let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
        let mut fut = std::pin::pin!(cancel.cancelled());
        assert_eq!(
            fut.as_mut().poll(&mut Context::from_waker(&waker)),
            Poll::Ready(())
        );
        assert_eq!(
            CLONES.load(Ordering::Relaxed),
            before,
            "already-cancelled poll must not clone or allocate a waker"
        );

        // Replacing an active waker and dropping the future must drop old wakers outside the lock.
        struct ProbeWaker {
            cancel: SegmentCancellation,
            drops: Arc<AtomicUsize>,
        }
        impl Wake for ProbeWaker {
            fn wake(self: Arc<Self>) {
                assert!(
                    self.cancel.0.try_lock().is_ok(),
                    "waker must be woken outside SegmentCancellation lock"
                );
            }
        }
        impl Drop for ProbeWaker {
            fn drop(&mut self) {
                assert!(
                    self.cancel.0.try_lock().is_ok(),
                    "waker must be dropped outside SegmentCancellation lock"
                );
                self.drops.fetch_add(1, Ordering::Relaxed);
            }
        }

        let live = SegmentCancellation::default();
        let drops = Arc::new(AtomicUsize::new(0));
        {
            let mut fut = std::pin::pin!(live.cancelled());
            {
                let first = Waker::from(Arc::new(ProbeWaker {
                    cancel: live.clone(),
                    drops: Arc::clone(&drops),
                }));
                assert!(
                    fut.as_mut()
                        .poll(&mut Context::from_waker(&first))
                        .is_pending()
                );
            }
            assert_eq!(drops.load(Ordering::Relaxed), 0);
            {
                let second = Waker::from(Arc::new(ProbeWaker {
                    cancel: live.clone(),
                    drops: Arc::clone(&drops),
                }));
                assert!(
                    fut.as_mut()
                        .poll(&mut Context::from_waker(&second))
                        .is_pending()
                );
            }
            assert_eq!(drops.load(Ordering::Relaxed), 1);
        }
        assert_eq!(drops.load(Ordering::Relaxed), 2);
        assert!(live.0.lock().unwrap().listeners.is_empty());
    }

    #[test]
    fn waiter_finish_isolates_double_panicking_waker_and_request_build_segment_skips_redundant_clones()
     {
        struct DoublePanicWaker {
            wake_ran: Arc<AtomicBool>,
            drop_ran: Arc<AtomicBool>,
        }
        impl Wake for DoublePanicWaker {
            fn wake(self: Arc<Self>) {
                self.wake_by_ref();
            }
            fn wake_by_ref(self: &Arc<Self>) {
                self.wake_ran.store(true, Ordering::Release);
                panic!("waiter wake panicked");
            }
        }
        impl Drop for DoublePanicWaker {
            fn drop(&mut self) {
                self.drop_ran.store(true, Ordering::Release);
                panic!("waiter waker drop panicked");
            }
        }

        let wake_ran = Arc::new(AtomicBool::new(false));
        let drop_ran = Arc::new(AtomicBool::new(false));
        let waiter = Arc::new(Waiter {
            inner: Weak::new(),
            segment: SegmentId::BOOT,
            state: Mutex::new(WaiterState {
                result: None,
                waker: Some(Waker::from(Arc::new(DoublePanicWaker {
                    wake_ran: Arc::clone(&wake_ran),
                    drop_ran: Arc::clone(&drop_ran),
                }))),
            }),
        });
        waiter.finish(Err(SegmentError::Cancelled));
        assert!(wake_ran.load(Ordering::Acquire));
        assert!(drop_ran.load(Ordering::Acquire));
        assert_eq!(
            waiter.state.lock().unwrap().result,
            Some(Err(SegmentError::Cancelled))
        );

        // Verify request_build_segment avoids cloning on same-waker re-polls and ready polls.
        static SEG_CLONES: AtomicUsize = AtomicUsize::new(0);
        unsafe fn seg_clone(data: *const ()) -> RawWaker {
            SEG_CLONES.fetch_add(1, Ordering::Relaxed);
            RawWaker::new(data, &SEG_VTABLE)
        }
        unsafe fn seg_noop(_: *const ()) {}
        static SEG_VTABLE: RawWakerVTable =
            RawWakerVTable::new(seg_clone, seg_noop, seg_noop, seg_noop);

        struct HoldTransport;
        impl super::super::SegmentTransport for HoldTransport {
            fn get(
                &self,
                _: super::super::SegmentGet,
                _: super::super::SegmentSink,
            ) -> Result<Box<dyn Send + Sync>, SegmentError> {
                Ok(Box::new(()))
            }
        }

        let boot = super::super::AssetSegmentDescriptor {
            byte_len: 128,
            digest: blake3::hash(&[0; 128]),
            product_count: 0,
            dependencies: vec![],
        };
        let manifest =
            super::super::AssetBuildManifest::new(boot, vec![], Default::default()).unwrap();
        let archive = SegmentedArchive::new(manifest, HoldTransport, Default::default());
        let cancel = SegmentCancellation::default();
        let mut fut = std::pin::pin!(archive.request_segment(SegmentId::BOOT, &cancel));

        let before = SEG_CLONES.load(Ordering::Relaxed);
        // SAFETY: SEG_VTABLE functions never dereference the null data pointer.
        let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &SEG_VTABLE)) };
        let mut cx = Context::from_waker(&waker);
        assert!(fut.as_mut().poll(&mut cx).is_pending());
        assert_eq!(
            SEG_CLONES.load(Ordering::Relaxed) - before,
            1,
            "initial pending poll should clone waker once"
        );
        // Re-polling with an equivalent waker (will_wake == true) must not clone again.
        assert!(fut.as_mut().poll(&mut cx).is_pending());
        assert_eq!(
            SEG_CLONES.load(Ordering::Relaxed) - before,
            1,
            "re-polling with same waker must take will_wake fast path"
        );
        // Completing the waiter and polling ready must not clone again.
        cancel.cancel();
        assert_eq!(
            fut.as_mut().poll(&mut cx),
            Poll::Ready(Err(SegmentError::Cancelled))
        );
        assert_eq!(
            SEG_CLONES.load(Ordering::Relaxed) - before,
            1,
            "ready poll must not clone waker"
        );
    }
}

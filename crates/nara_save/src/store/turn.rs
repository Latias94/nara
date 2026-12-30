//! Move the baseline into a single owner. Waiting never parks a pool worker.
use super::BlockingBaseline;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    task::{Poll, Waker},
};

#[derive(Debug, Default)]
pub(super) struct Slot(Mutex<State>);
#[derive(Debug, Default)]
struct State {
    value: BlockingBaseline,
    busy: bool,
    waiting: VecDeque<(Arc<()>, Option<Waker>)>,
}
struct Waiter<'a>(&'a Slot, Arc<()>);
pub(super) struct Turn<'a> {
    slot: &'a Slot,
    pub(super) value: BlockingBaseline,
}
impl Slot {
    pub(super) fn releasable(&self, explicit: bool) -> bool {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        !state.busy
            && state.waiting.is_empty()
            && state.value.unresolved.is_none()
            && (explicit || state.value.revision.is_none())
    }
    pub(super) async fn acquire(&self) -> Turn<'_> {
        let waiter = Waiter(self, Arc::new(()));
        std::future::poll_fn(|cx| {
            // RawWaker callbacks may re-enter this slot. Drop the displaced registration
            // after the guard, including on the ready path.
            let mut registration = Some(cx.waker().clone());
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if !state.busy
                && state
                    .waiting
                    .front()
                    .is_none_or(|(id, _)| Arc::ptr_eq(id, &waiter.1))
            {
                let removed = state.waiting.pop_front();
                state.busy = true;
                let value = std::mem::take(&mut state.value);
                drop(state);
                drop(removed);
                return Poll::Ready(Turn { slot: self, value });
            }
            if let Some((_, wake)) = state
                .waiting
                .iter_mut()
                .find(|(id, _)| Arc::ptr_eq(id, &waiter.1))
            {
                std::mem::swap(wake, &mut registration);
            } else {
                state.waiting.push_back((waiter.1.clone(), registration));
            }
            Poll::Pending
        })
        .await
    }
    fn update<R>(&self, change: impl FnOnce(&mut State) -> R) {
        let (removed, wake) = {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let removed = change(&mut state);
            let wake = if state.busy {
                None
            } else {
                state.waiting.front_mut().and_then(|(_, wake)| wake.take())
            };
            (removed, wake)
        };
        drop(removed);
        if let Some(wake) = wake {
            wake.wake();
        }
    }
}
impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        self.0.update(|state| {
            let index = state
                .waiting
                .iter()
                .position(|(id, _)| Arc::ptr_eq(id, &self.1))?;
            state.waiting.remove(index)
        });
    }
}
impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.slot.update(|state| {
            state.value = std::mem::take(&mut self.value);
            state.busy = false;
        });
    }
}

#[test]
fn replacing_cancelling_and_waking_waiters_release_the_lock_first() {
    use std::task::{Context, Wake};
    struct Probe {
        slot: Arc<Slot>,
    }
    impl Wake for Probe {
        fn wake(self: Arc<Self>) {
            assert!(self.slot.0.try_lock().is_ok());
        }
    }
    impl Drop for Probe {
        fn drop(&mut self) {
            assert!(self.slot.0.try_lock().is_ok());
        }
    }
    let slot = Arc::new(Slot::default());
    let holder = nara_app::tasks::block_on(slot.acquire());
    let mut first = Box::pin(slot.acquire());
    let mut second = Box::pin(slot.acquire());
    for i in 0..3 {
        let waiter = if i < 2 { &mut first } else { &mut second };
        let waker = Waker::from(Arc::new(Probe { slot: slot.clone() }));
        assert!(
            waiter
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
    }
    drop(first);
    drop(holder);
    assert!(
        second
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_ready()
    );
}

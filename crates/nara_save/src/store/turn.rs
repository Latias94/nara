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
    waiting: VecDeque<(Arc<()>, Waker)>,
}
struct Waiter<'a>(&'a Slot, Arc<()>);
pub(super) struct Turn<'a> {
    slot: &'a Slot,
    pub(super) value: BlockingBaseline,
}
impl Slot {
    pub(super) async fn acquire(&self) -> Turn<'_> {
        let waiter = Waiter(self, Arc::new(()));
        std::future::poll_fn(|cx| {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if !state.busy
                && state
                    .waiting
                    .front()
                    .is_none_or(|(id, _)| Arc::ptr_eq(id, &waiter.1))
            {
                state.waiting.pop_front();
                state.busy = true;
                return Poll::Ready(Turn {
                    slot: self,
                    value: std::mem::take(&mut state.value),
                });
            }
            if let Some((_, wake)) = state
                .waiting
                .iter_mut()
                .find(|(id, _)| Arc::ptr_eq(id, &waiter.1))
            {
                wake.clone_from(cx.waker());
            } else {
                state
                    .waiting
                    .push_back((waiter.1.clone(), cx.waker().clone()));
            }
            Poll::Pending
        })
        .await
    }
    fn update(&self, change: impl FnOnce(&mut State)) {
        let wake = {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            change(&mut state);
            if state.busy {
                None
            } else {
                state.waiting.front().map(|(_, wake)| wake.clone())
            }
        };
        if let Some(wake) = wake {
            wake.wake();
        }
    }
}
impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        self.0
            .update(|state| state.waiting.retain(|(id, _)| !Arc::ptr_eq(id, &self.1)));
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

//! Control owns publication and destruction. The renderer moves boxes between
//! two bounded rings and never runs the destructor of a displaced payload.
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

pub(crate) const CAPACITY: usize = 16;

struct Control<T> {
    pending: Producer<(u64, Box<T>)>,
    retired: Consumer<Box<T>>,
    deferred: Option<Box<T>>,
}

pub(crate) struct AudioSender<T> {
    // ECS resources require Sync. Exclusive control access uses get_mut, never lock.
    control: Mutex<Control<T>>,
    revision: Arc<AtomicU64>,
}
pub(crate) struct AudioReceiver<T> {
    pending: Consumer<(u64, Box<T>)>,
    retired: Producer<Box<T>>,
    revision: Arc<AtomicU64>,
}

pub(crate) fn handoff<T>() -> (AudioSender<T>, AudioReceiver<T>) {
    let (tx, pending) = RingBuffer::new(CAPACITY);
    // Allow a whole burst to be rejected plus the active value to expire.
    let (retired, rx) = RingBuffer::new(CAPACITY + 1);
    let revision = Arc::new(AtomicU64::new(0));
    (
        AudioSender {
            control: Mutex::new(Control {
                pending: tx,
                retired: rx,
                deferred: None,
            }),
            revision: revision.clone(),
        },
        AudioReceiver {
            pending,
            retired,
            revision,
        },
    )
}

impl<T> AudioSender<T> {
    pub(crate) fn has_space(&mut self) -> bool {
        !self.control.get_mut().unwrap().pending.is_full()
    }
    pub(crate) fn publish(&mut self, item: Box<T>) {
        self.discard_pending();
        self.control.get_mut().unwrap().deferred = Some(item);
        self.reap();
    }
    /// For ordered publishers that already reserved space. Never drain the
    /// reverse ring here: the owning protocol must observe every returned order.
    pub(crate) fn publish_reserved(&mut self, item: Box<T>) {
        let revision = self.revision.load(Ordering::Relaxed);
        self.control
            .get_mut()
            .unwrap()
            .pending
            .push((revision, item))
            .expect("reserved publication");
    }
    pub(crate) fn discard_pending(&mut self) {
        self.revision.fetch_add(1, Ordering::Release);
        self.control.get_mut().unwrap().deferred = None;
    }
    pub(crate) fn reap(&mut self) {
        self.reap_with(|_| {});
    }
    pub(crate) fn reap_with(&mut self, mut acknowledge: impl FnMut(&T)) {
        let control = self.control.get_mut().unwrap();
        while let Ok(item) = control.retired.pop() {
            acknowledge(&item);
            drop(item);
        }
        // DSP edits beyond ring capacity coalesce on control until its next pump.
        // Time-sensitive publishers check space before committing a transition.
        if !control.pending.is_full()
            && let Some(item) = control.deferred.take()
        {
            let revision = self.revision.load(Ordering::Relaxed);
            control
                .pending
                .push((revision, item))
                .expect("single producer reserved a slot");
        }
    }
}

impl<T> AudioReceiver<T> {
    pub(crate) fn can_retire(&self) -> bool {
        !self.retired.is_full()
    }

    /// Bound work to the visible prefix even if the producer continually refills.
    /// Each pop reserves one return slot, including across a graph crossfade.
    pub(crate) fn discard_stale(&mut self) {
        for _ in 0..self.pending.slots() {
            if !self.can_retire()
                || self
                    .pending
                    .peek()
                    .is_ok_and(|(revision, _)| *revision == self.revision.load(Ordering::Acquire))
            {
                break;
            }
            let (_, stale) = self.pending.pop().expect("visible prefix");
            self.retire(stale);
        }
    }
    /// Leave a newer handoff queued if publication races an obsolete cue.
    pub(crate) fn take_matching(&mut self, matches: impl FnOnce(&T) -> bool) -> Option<Box<T>> {
        self.discard_stale();
        if !self.can_retire() || !matches(&self.pending.peek().ok()?.1) {
            return None;
        }
        let (revision, item) = self.pending.pop().ok()?;
        if revision == self.revision.load(Ordering::Acquire) {
            Some(item)
        } else {
            self.retire(item);
            None
        }
    }
    pub(crate) fn take_pending(&mut self) -> Option<Box<T>> {
        self.discard_stale();
        if !self.can_retire() {
            return None;
        }
        let (revision, item) = self.pending.pop().ok()?;
        if revision == self.revision.load(Ordering::Acquire) {
            Some(item)
        } else {
            self.retire(item);
            None
        }
    }
    pub(crate) fn retire(&mut self, item: Box<T>) {
        self.retired
            .push(item)
            .expect("single producer reserved a return slot");
    }
    pub(crate) fn update(
        &mut self,
        current: &mut Option<Box<T>>,
        accept: impl FnOnce(&T) -> bool,
        keep: impl FnOnce(&T) -> bool,
    ) {
        let retired = match self.take_pending() {
            Some(next) if accept(&next) => current.replace(next),
            Some(stale) => Some(stale),
            None if self.can_retire() && current.as_deref().is_some_and(|item| !keep(item)) => {
                current.take()
            }
            None => None,
        };
        if let Some(retired) = retired {
            self.retire(retired);
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::test_allocations::{CallbackCounts, measure_callback};

    #[test]
    fn coalescing_cancellation_and_retirement_are_heap_free() {
        let (mut tx, mut rx) = handoff();
        let mut current = Some(Box::new(0));
        for value in 1..=CAPACITY {
            tx.publish(Box::new(value));
        }
        assert!(!tx.has_space());
        let counts = measure_callback(|| {
            rx.update(&mut current, |_| true, |_| true);
            assert_eq!(current.as_deref(), Some(&CAPACITY));
            rx.update(&mut current, |_| true, |_| false);
            assert!(!rx.can_retire());
        });
        assert_eq!(counts, CallbackCounts::default());
        assert_eq!(measure_callback(|| tx.reap()).deallocations, CAPACITY + 1);
        tx.publish(Box::new(7));
        tx.discard_pending();
        assert_eq!(
            measure_callback(|| assert!(rx.take_pending().is_none())),
            CallbackCounts::default()
        );
        tx.publish(Box::new(9));
        assert_eq!(
            measure_callback(|| rx.update(&mut current, |_| false, |_| true)),
            CallbackCounts::default()
        );
        assert!(current.is_none());
        assert_eq!(measure_callback(|| tx.reap()).deallocations, 1);
    }
    #[test]
    fn saturated_dsp_updates_keep_only_the_latest_deferred_value() {
        let (mut tx, mut rx) = handoff();
        for value in 0..=CAPACITY * 3 {
            tx.publish(Box::new(value));
        }
        assert_eq!(
            measure_callback(|| assert!(rx.take_pending().is_none())),
            CallbackCounts::default()
        );
        tx.reap();
        let mut current = None;
        assert_eq!(
            measure_callback(|| current = rx.take_pending()),
            CallbackCounts::default()
        );
        assert_eq!(current.as_deref(), Some(&(CAPACITY * 3)));
    }
}

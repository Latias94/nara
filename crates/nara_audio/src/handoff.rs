use std::{
    marker::PhantomData,
    ptr,
    sync::{
        Arc,
        atomic::{AtomicPtr, Ordering},
    },
};

/// Passes owned state to the renderer and returns displaced state to the control thread.
pub(crate) struct AudioSender<T: Send>(Arc<Exchange<T>>);
pub(crate) struct AudioReceiver<T: Send>(Arc<Exchange<T>>);

pub(crate) fn handoff<T: Send>() -> (AudioSender<T>, AudioReceiver<T>) {
    let exchange = Arc::new(Exchange {
        pending: OwnedSlot::new(),
        retired: OwnedSlot::new(),
    });
    (AudioSender(exchange.clone()), AudioReceiver(exchange))
}

impl<T: Send> AudioSender<T> {
    pub(crate) fn publish(&mut self, item: Box<T>) {
        self.reap();
        drop(self.0.pending.replace(item));
    }

    pub(crate) fn reap(&self) {
        drop(self.0.retired.take());
    }

    pub(crate) fn discard_pending(&mut self) {
        drop(self.0.pending.take());
    }
}

impl<T: Send> AudioReceiver<T> {
    /// A graph keeps the old value during its transition. Only this receiver can
    /// populate the return slot, so a successful take reserves that slot.
    pub(crate) fn can_retire(&self) -> bool {
        self.0.retired.is_empty()
    }
    pub(crate) fn take_pending(&mut self) -> Option<Box<T>> {
        self.0
            .retired
            .is_empty()
            .then(|| self.0.pending.take())
            .flatten()
    }
    pub(crate) fn retire(&mut self, item: Box<T>) {
        let previous = self.0.retired.replace(item);
        debug_assert!(previous.is_none());
    }
    pub(crate) fn update(
        &mut self,
        current: &mut Option<Box<T>>,
        accept: impl FnOnce(&T) -> bool,
        keep: impl FnOnce(&T) -> bool,
    ) {
        if !self.0.retired.is_empty() {
            return;
        }

        let retired = match self.0.pending.take() {
            Some(next) if accept(&next) => current.replace(next),
            Some(stale) => Some(stale),
            None if current.as_deref().is_some_and(|item| !keep(item)) => current.take(),
            None => None,
        };
        if let Some(retired) = retired {
            // Only this receiver publishes here. The sender can only empty the slot.
            self.0
                .retired
                .ptr
                .store(Box::into_raw(retired), Ordering::Release);
        }
    }
}

struct Exchange<T: Send> {
    pending: OwnedSlot<T>,
    retired: OwnedSlot<T>,
}

pub(crate) struct OwnedSlot<T: Send> {
    ptr: AtomicPtr<T>,
    owned: PhantomData<Box<T>>,
}

// SAFETY: The slot transfers sole ownership of each item and never shares a reference to it.
unsafe impl<T: Send> Sync for OwnedSlot<T> {}

impl<T: Send> OwnedSlot<T> {
    pub(crate) fn new() -> Self {
        Self {
            ptr: AtomicPtr::new(ptr::null_mut()),
            owned: PhantomData,
        }
    }

    pub(crate) fn replace(&self, item: Box<T>) -> Option<Box<T>> {
        self.swap(Box::into_raw(item))
    }

    pub(crate) fn take(&self) -> Option<Box<T>> {
        if self.is_empty() {
            None
        } else {
            self.swap(ptr::null_mut())
        }
    }

    fn is_empty(&self) -> bool {
        self.ptr.load(Ordering::Acquire).is_null()
    }

    fn swap(&self, replacement: *mut T) -> Option<Box<T>> {
        let previous = self.ptr.swap(replacement, Ordering::AcqRel);
        if previous.is_null() {
            None
        } else {
            // SAFETY: Each non-null pointer comes from Box::into_raw. The swap transfers ownership.
            Some(unsafe { Box::from_raw(previous) })
        }
    }
}

impl<T: Send> Drop for OwnedSlot<T> {
    fn drop(&mut self) {
        drop(self.take());
    }
}

//! Exclusive access to a Send-only value stored in a Sync ECS resource.
use std::sync::{Mutex, PoisonError};

/// No shared access or locking, including on the audio thread.
pub(crate) struct SyncCell<T>(Mutex<T>);

impl<T> SyncCell<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(Mutex::new(value))
    }

    pub(crate) fn get_mut(&mut self) -> &mut T {
        self.0.get_mut().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn into_inner(self) -> T {
        self.0.into_inner().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(panic = "unwind")]
#[test]
fn exclusive_access_recovers_poisoned_contents() {
    let mut cell = SyncCell::new(41);
    let _ = std::panic::catch_unwind(|| {
        let _guard = cell.0.lock().unwrap();
        panic!("injected poison");
    });
    *cell.get_mut() += 1;
    assert_eq!(cell.into_inner(), 42);
}

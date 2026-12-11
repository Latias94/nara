use std::cell::RefCell;

use crate::PointerCaptureToken;

/// Tracks the intent and the asynchronous acquisition for one browser canvas.
#[derive(Default)]
pub(super) struct PointerLockState {
    requested: bool,
    next_request: u64,
    pending: Option<u64>,
    pending_unlock: Option<Option<PointerCaptureToken>>,
    was_locked: bool,
    deferred_loss: Option<PointerCaptureToken>,
}

impl PointerLockState {
    pub(super) fn dispatch_capture_loss(
        state: &RefCell<Self>,
        token: PointerCaptureToken,
        cancelled: bool,
        owned: bool,
        dispatch: impl FnOnce(PointerCaptureToken),
    ) {
        let lost = state.borrow_mut().capture_lost(token, cancelled, owned);
        if let Some(lost) = lost {
            dispatch(lost);
        }
    }

    pub(super) fn request(&mut self, owned: bool) -> Option<u64> {
        self.requested = true;
        self.was_locked |= owned;
        if owned || self.pending_unlock.is_some() || self.pending.is_some() {
            return None;
        }
        self.next_request += 1;
        self.pending = Some(self.next_request);
        self.pending
    }

    pub(super) fn release(&mut self) {
        self.requested = false;
    }

    pub(super) fn pending(&self) -> Option<u64> {
        self.pending
    }

    /// A late acquisition must respect the latest intent, even after a release request.
    pub(super) fn begin_unlock(
        &mut self,
        owned: bool,
        capture: Option<PointerCaptureToken>,
    ) -> bool {
        if !owned || self.requested || self.pending_unlock.is_some() {
            return false;
        }
        self.was_locked = true;
        self.pending_unlock = Some(capture);
        true
    }

    pub(super) fn unlock_failed(&mut self) {
        self.pending_unlock = None;
    }

    pub(super) fn lock_changed(
        &mut self,
        owned: bool,
        capture: Option<PointerCaptureToken>,
    ) -> (Option<PointerCaptureToken>, bool) {
        let was_locked = std::mem::replace(&mut self.was_locked, owned);
        if owned {
            self.pending = None;
            self.deferred_loss = None;
            return (None, false);
        }
        if let Some(capture) = self.pending_unlock.take() {
            return (capture, self.requested);
        }
        (capture.filter(|_| was_locked), false)
    }

    pub(super) fn settled(&mut self, request: u64, acquired: bool) -> Option<PointerCaptureToken> {
        if self.pending != Some(request) {
            return None;
        }
        self.pending = None;
        let deferred = self.deferred_loss.take();
        if acquired { None } else { deferred }
    }

    pub(super) fn capture_lost(
        &mut self,
        token: PointerCaptureToken,
        cancelled: bool,
        owned: bool,
    ) -> Option<PointerCaptureToken> {
        if cancelled {
            self.deferred_loss = None;
            return Some(token);
        }
        self.was_locked |= owned;
        if self.was_locked {
            return None;
        }
        if self.pending.is_some() {
            // The capture change may precede pointerlockchange. A failed acquisition must
            // still deliver a genuine loss, subject to the input lifecycle's token check.
            self.deferred_loss = Some(token);
            return None;
        }
        Some(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{WindowId, WindowInputLifecycle};

    #[test]
    fn capture_loss_allows_synchronous_cursor_release() {
        let mut lifecycle = WindowInputLifecycle::new(WindowId::PRIMARY);
        lifecycle.set_focused(true);
        let token = lifecycle.begin_capture().unwrap();
        for cancelled in [false, true] {
            let state = RefCell::new(PointerLockState::default());
            let mut delivered = None;
            PointerLockState::dispatch_capture_loss(&state, token, cancelled, false, |lost| {
                state.borrow_mut().release();
                delivered = Some(lost);
            });
            assert_eq!(delivered, Some(token));
        }
    }
}

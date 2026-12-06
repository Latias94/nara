use crate::PointerCaptureToken;

/// Tracks the intent and the asynchronous acquisition for one browser canvas.
#[derive(Default)]
pub(super) struct PointerLockState {
    requested: bool,
    next_request: u64,
    pending: Option<u64>,
    deferred_loss: Option<PointerCaptureToken>,
}

impl PointerLockState {
    pub(super) fn request(&mut self, owned: bool) -> Option<u64> {
        self.requested = true;
        if owned || self.pending.is_some() {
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
    pub(super) fn should_release(&self, owned: bool) -> bool {
        owned && !self.requested
    }

    pub(super) fn lock_changed(&mut self, owned: bool) {
        if owned {
            self.pending = None;
            self.deferred_loss = None;
        }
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
        if owned {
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

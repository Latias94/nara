use std::{
    collections::BTreeMap,
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering},
};

use crate::{WindowId, WindowLogicalRect};
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputRevocationReason {
    WindowBlur,
    ApplicationSuspend,
    SurfaceDetached,
    GeometryChanged,
    ZeroExtent,
    CaptureLost,
    DeviceDisconnected,
    ImeClientChanged,
    WindowClosing,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputRevocation {
    pub reason: InputRevocationReason,
    pub release_pointer: bool,
    pub release_touches: bool,
    pub cancel_composition: bool,
    pub invalidate_candidate: bool,
    pub clear_held_controls: bool,
}

impl InputRevocation {
    /// Held controls are scoped to the affected device, pointer, window or application.
    pub fn new(reason: InputRevocationReason, client_available: bool) -> Self {
        use InputRevocationReason::*;
        let (
            release_pointer,
            release_touches,
            cancel_composition,
            invalidate_candidate,
            clear_held_controls,
        ) = match reason {
            WindowBlur | ApplicationSuspend | WindowClosing => (true, true, true, true, true),
            SurfaceDetached | ZeroExtent => (true, true, !client_available, true, true),
            GeometryChanged => (true, true, false, true, false),
            CaptureLost => (true, false, false, false, true),
            DeviceDisconnected => (false, false, false, false, true),
            ImeClientChanged => (false, false, true, true, false),
        };
        Self {
            reason,
            release_pointer,
            release_touches,
            cancel_composition,
            invalidate_candidate,
            clear_held_controls,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerCaptureToken {
    pub window: WindowId,
    pub capture_serial: NonZeroU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImeFocusToken {
    window: WindowId,
    generation: NonZeroU64,
    client: WindowImeClient,
}

/// Process-local identity of the text client that owns the active IME session.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "runtime", derive(nara_ecs::Component))]
pub struct WindowImeClient(Option<NonZeroU64>);

impl WindowImeClient {
    pub fn allocate() -> Self {
        Self(Some(serial().expect("window input serial exhausted")))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TouchCaptureToken {
    pub window: WindowId,
    pub touch_id: u64,
    pub generation: NonZeroU64,
}

impl TouchCaptureToken {
    /// Native and injected contacts share one non-reusing physical ID allocator.
    pub fn allocate(window: WindowId, touch_id: u64) -> Option<Self> {
        Some(Self {
            window,
            touch_id,
            generation: serial()?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImeCompositionToken {
    focus: ImeFocusToken,
    serial: NonZeroU64,
}

impl ImeFocusToken {
    pub fn next_composition(self) -> Option<ImeCompositionToken> {
        Some(ImeCompositionToken {
            focus: self,
            serial: serial()?,
        })
    }
}

/// Admission for a window's pointer capture and text composition. Hosts stamp deferred samples
/// when they originate and return their original token on release, update, or commit.
pub struct WindowInputLifecycle {
    window: WindowId,
    capture: Option<PointerCaptureToken>,
    candidate_rect: Option<WindowLogicalRect>,
    touches: BTreeMap<u64, TouchCaptureToken>,
    client: WindowImeClient,
    focus: Option<ImeFocusToken>,
    composition: Option<ImeCompositionToken>,
    last_composition: Option<NonZeroU64>,
}

impl WindowInputLifecycle {
    pub const fn new(window: WindowId) -> Self {
        Self {
            window,
            capture: None,
            candidate_rect: None,
            touches: BTreeMap::new(),
            client: WindowImeClient(None),
            focus: None,
            composition: None,
            last_composition: None,
        }
    }

    pub const fn is_focused(&self) -> bool {
        self.focus.is_some()
    }

    /// Returns the capture revoked by the focus transition, if the host must deliver a cancel.
    pub fn set_focused(&mut self, focused: bool) -> Option<PointerCaptureToken> {
        if focused == self.is_focused() {
            return None;
        }
        self.candidate_rect = None;
        self.composition = None;
        self.touches.clear();
        self.focus = if focused { self.next_focus() } else { None };
        self.capture_lost()
    }

    pub fn begin_capture(&mut self) -> Option<PointerCaptureToken> {
        if !self.is_focused() || self.capture.is_some() {
            return None;
        }
        let token = PointerCaptureToken {
            window: self.window,
            capture_serial: serial()?,
        };
        self.capture = Some(token);
        Some(token)
    }

    pub const fn capture(&self) -> Option<PointerCaptureToken> {
        self.capture
    }

    pub fn release_capture(&mut self, token: PointerCaptureToken) -> bool {
        if self.capture != Some(token) {
            return false;
        }
        self.capture = None;
        true
    }

    pub fn capture_lost(&mut self) -> Option<PointerCaptureToken> {
        self.capture.take()
    }

    pub fn begin_touch(&mut self, touch_id: u64) -> Option<TouchCaptureToken> {
        if !self.is_focused() || self.touches.contains_key(&touch_id) {
            return None;
        }
        let token = TouchCaptureToken::allocate(self.window, touch_id)?;
        self.touches.insert(touch_id, token);
        Some(token)
    }

    pub fn accepts_touch(&self, token: TouchCaptureToken) -> bool {
        self.touches.get(&token.touch_id) == Some(&token)
    }

    pub fn release_touch(&mut self, token: TouchCaptureToken) -> bool {
        self.accepts_touch(token) && self.touches.remove(&token.touch_id).is_some()
    }

    pub const fn ime_client(&self) -> WindowImeClient {
        self.client
    }

    pub fn set_ime_client(&mut self, client: WindowImeClient) {
        if self.client != client {
            self.client = client;
            self.candidate_rect = None;
            self.invalidate_composition();
        }
    }

    pub fn candidate_rect(&self) -> Option<WindowLogicalRect> {
        self.candidate_rect
    }
    pub fn set_candidate_rect(
        &mut self,
        client: WindowImeClient,
        rect: Option<WindowLogicalRect>,
    ) -> bool {
        if self.client != client
            || !self.is_focused()
            || rect.is_some_and(|r| r.validate().is_err())
        {
            return false;
        }
        self.candidate_rect = rect;
        true
    }
    pub fn revoke(&mut self, plan: InputRevocation) -> Option<PointerCaptureToken> {
        let token = self.revoke_tokens(plan);
        self.finish_revocation(plan);
        token
    }

    pub(crate) fn finish_revocation(&mut self, plan: InputRevocation) {
        if plan.invalidate_candidate {
            self.candidate_rect = None;
        }
    }

    /// Fence focus and remove tokens before the host drains contact snapshots.
    pub(crate) fn revoke_tokens(&mut self, plan: InputRevocation) -> Option<PointerCaptureToken> {
        if matches!(
            plan.reason,
            InputRevocationReason::WindowBlur
                | InputRevocationReason::WindowClosing
                | InputRevocationReason::ApplicationSuspend
        ) {
            self.focus = None;
        }
        if plan.cancel_composition {
            self.invalidate_composition()
        }
        if plan.release_touches {
            self.touches.clear()
        }
        if plan.release_pointer {
            self.capture_lost()
        } else {
            None
        }
    }
    pub const fn ime_focus(&self) -> Option<ImeFocusToken> {
        self.focus
    }

    pub const fn composition(&self) -> Option<ImeCompositionToken> {
        self.composition
    }

    pub fn begin_composition(&mut self, token: ImeCompositionToken) -> bool {
        if self.focus != Some(token.focus)
            || self
                .last_composition
                .is_some_and(|last| last >= token.serial)
        {
            return false;
        }
        self.last_composition = Some(token.serial);
        self.composition = Some(token);
        true
    }

    pub fn accepts_preedit(&self, token: ImeCompositionToken) -> bool {
        self.composition == Some(token)
    }

    pub fn commit_composition(&mut self, token: ImeCompositionToken) -> bool {
        if !self.accepts_preedit(token) {
            return false;
        }
        self.composition = None;
        true
    }

    pub fn invalidate_composition(&mut self) {
        self.composition = None;
        if self.is_focused() {
            self.focus = self.next_focus();
        }
    }

    fn next_focus(&self) -> Option<ImeFocusToken> {
        Some(ImeFocusToken {
            window: self.window,
            generation: serial()?,
            client: self.client,
        })
    }
}

fn serial() -> Option<NonZeroU64> {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    SERIAL
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
            value.checked_add(1)
        })
        .ok()
        .and_then(|previous| NonZeroU64::new(previous + 1))
}

#[test]
fn resize_keeps_composition_while_blur_suspend_and_close_cancel_it() {
    for reason in [
        InputRevocationReason::WindowBlur,
        InputRevocationReason::ApplicationSuspend,
        InputRevocationReason::WindowClosing,
    ] {
        let mut state = WindowInputLifecycle::new(WindowId::new(1));
        let client = WindowImeClient::allocate();
        state.set_focused(true);
        state.set_ime_client(client);
        let token = state.ime_focus().unwrap().next_composition().unwrap();
        assert!(state.begin_composition(token));
        assert!(state.set_candidate_rect(client, Some(WindowLogicalRect::default())));
        state.revoke(InputRevocation::new(
            InputRevocationReason::GeometryChanged,
            true,
        ));
        assert!(state.candidate_rect().is_none());
        assert!(state.accepts_preedit(token));
        state.revoke(InputRevocation::new(reason, true));
        assert!(!state.accepts_preedit(token));
    }
}

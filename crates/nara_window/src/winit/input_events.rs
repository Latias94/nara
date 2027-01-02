use nara_core::Vec2;
use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use crate::{
    ImeCompositionToken, ImeFocusToken, InputRevocation, InputRevocationReason as Reason,
    PointerCaptureToken, TouchCaptureToken, WindowImeClient, WindowInputLifecycle,
    backend::{WindowSurfaceStamp, WindowSurfaceState},
};
use nara_input::{
    ImeEventKind, InputEdgeKind, InputPointerId, KeyCode, KeyboardContext, MouseWheelUnit,
    TouchPhase,
};
use winit::event::{
    DeviceId, ElementState, Ime, MouseScrollDelta, Touch, TouchPhase as WinitTouchPhase,
};

use super::{
    AppRunError, MouseButton, WindowId, WinitApp, WinitWindowEvent, button_phase, window_input,
};

/// A logical key remains down until the final physical keyboard releases it.
struct HeldKeys<D> {
    owners: BTreeMap<D, BTreeSet<KeyCode>>,
    counts: BTreeMap<KeyCode, usize>,
    // Win32 window events and browser DOM events carry an aggregate device.
    // Only these events own text/IME.
    logical: BTreeSet<KeyCode>,
}
impl<D: Ord> Default for HeldKeys<D> {
    fn default() -> Self {
        Self {
            owners: BTreeMap::new(),
            counts: BTreeMap::new(),
            logical: BTreeSet::new(),
        }
    }
}
impl<D: Ord + Copy> HeldKeys<D> {
    fn transition(&mut self, device: D, key: KeyCode, state: ElementState) -> bool {
        if state == ElementState::Pressed {
            if !self.owners.entry(device).or_default().insert(key) {
                return false;
            }
            let count = self.counts.entry(key).or_default();
            *count += 1;
            return *count == 1;
        }
        let Some(keys) = self.owners.get_mut(&device) else {
            return false;
        };
        if !keys.remove(&key) {
            return false;
        }
        if keys.is_empty() {
            self.owners.remove(&device);
        }
        let count = self.counts.get_mut(&key).expect("held key owner");
        *count -= 1;
        if *count == 0 {
            self.counts.remove(&key);
            true
        } else {
            false
        }
    }
    fn window_transition(
        &mut self,
        aggregate: bool,
        device: Option<D>,
        key: KeyCode,
        state: ElementState,
    ) -> bool {
        if !aggregate && let Some(device) = device {
            return self.transition(device, key, state);
        }
        match state {
            ElementState::Pressed => self.logical.insert(key),
            ElementState::Released => !self.counts.contains_key(&key) && self.logical.remove(&key),
        }
    }
    #[cfg(any(test, target_os = "windows"))]
    fn raw_transition(&mut self, device: D, key: KeyCode, state: ElementState) -> bool {
        self.transition(device, key, state)
            && state == ElementState::Released
            && self.logical.remove(&key)
    }
    fn disconnect_keyboard(&mut self, device: D, aggregate: bool) -> Vec<KeyCode> {
        let mut released = self.disconnect(device);
        if aggregate {
            released.retain(|key| self.logical.remove(key));
        }
        released
    }
    fn disconnect(&mut self, device: D) -> Vec<KeyCode> {
        let keys = self.owners.get(&device).cloned().unwrap_or_default();
        keys.into_iter()
            .filter(|&key| self.transition(device, key, ElementState::Released))
            .collect()
    }
}
#[test]
fn disconnect_releases_backspace_only_for_the_last_keyboard() {
    let mut keys = HeldKeys::default();
    assert!(keys.transition(1, KeyCode::Backspace, ElementState::Pressed));
    assert!(!keys.transition(2, KeyCode::Backspace, ElementState::Pressed));
    assert!(keys.disconnect(1).is_empty());
    assert_eq!(keys.disconnect(2), [KeyCode::Backspace]);
    assert!(keys.disconnect(2).is_empty());
}

#[test]
fn windows_aggregate_key_uses_raw_owners_in_either_order() {
    use ElementState::*;
    let mut held = HeldKeys::default();
    for key in [KeyCode::Backspace, KeyCode::ArrowLeft, KeyCode::ShiftLeft] {
        assert!(held.window_transition(true, Some(0), key, Pressed));
        assert!(!held.raw_transition(41, key, Pressed));
        assert!(!held.raw_transition(42, key, Pressed));
        assert!(!held.window_transition(true, Some(0), key, Released));
        assert!(held.disconnect_keyboard(41, true).is_empty());
        assert_eq!(held.disconnect_keyboard(42, true), [key]);
        assert!(!held.logical.contains(&key));
        assert!(!held.raw_transition(41, key, Pressed));
        assert!(held.window_transition(true, Some(0), key, Pressed));
        assert!(held.raw_transition(41, key, Released));
        assert!(!held.window_transition(true, Some(0), key, Released));
    }
}

pub(super) struct WindowInput {
    keyboards: HeldKeys<DeviceId>,
    aggregate_keyboard: bool,
    pub(super) lifecycle: WindowInputLifecycle,
    pub(super) published_focused: Option<bool>,
    mouse: Option<CapturedMouse>,
    touches: BTreeMap<(DeviceId, u64), CapturedTouch>,
    native_ime: Option<ImeFocusToken>,
    direct_commit_armed: bool,
    viewport: Option<crate::WindowViewportMetrics>,
    surface: Option<(WindowSurfaceStamp, WindowSurfaceState)>,
    #[cfg(target_arch = "wasm32")]
    pub(super) browser_capture: std::rc::Rc<std::cell::Cell<Option<PointerCaptureToken>>>,
}

struct CapturedMouse {
    token: PointerCaptureToken,
    device: DeviceId,
    buttons: BTreeSet<MouseButton>,
    left_window: bool,
}

struct CapturedTouch {
    token: TouchCaptureToken,
    position: Vec2,
    force: Option<f32>,
}

impl CapturedTouch {
    fn edge(&self, phase: TouchPhase) -> InputEdgeKind {
        InputEdgeKind::Touch {
            id: self.token.generation.get(),
            phase,
            position: self.position,
            force: self.force,
        }
    }
}

impl WindowInput {
    pub(super) fn key_transition(
        &mut self,
        device: Option<DeviceId>,
        key: KeyCode,
        state: ElementState,
    ) -> bool {
        self.keyboards
            .window_transition(self.aggregate_keyboard, device, key, state)
    }

    pub(super) fn clear_held_keys(&mut self) {
        self.keyboards = Default::default();
    }
    pub(super) fn note_cursor_entered(&mut self) {
        if let Some(mouse) = self.mouse.as_mut() {
            mouse.left_window = false;
        }
    }

    pub(super) fn note_cursor_left(&mut self) {
        if let Some(mouse) = self.mouse.as_mut() {
            mouse.left_window = true;
        }
    }

    fn release_mouse(&mut self, token: PointerCaptureToken) -> bool {
        if !self.lifecycle.release_capture(token) {
            return false;
        }
        self.mouse = None;
        #[cfg(target_arch = "wasm32")]
        self.browser_capture.set(None);
        true
    }
}

impl WinitApp {
    pub(super) fn is_window_focused(&self, id: WindowId) -> bool {
        self.input_windows
            .get(&id)
            .is_none_or(|input| input.lifecycle.is_focused())
    }

    pub(super) fn window_input_state(&mut self, id: WindowId) -> &mut WindowInput {
        let surface = self
            .backend_windows
            .surface_lifecycle(id)
            .map(|state| (state.stamp, state.state));
        self.input_windows.entry(id).or_insert_with(|| {
            let mut lifecycle = WindowInputLifecycle::new(id);
            lifecycle.set_focused(true);
            WindowInput {
                lifecycle,
                published_focused: None,
                keyboards: Default::default(),
                aggregate_keyboard: cfg!(any(target_os = "windows", target_arch = "wasm32")),
                mouse: None,
                touches: BTreeMap::new(),
                native_ime: None,
                direct_commit_armed: false,
                viewport: self.backend_windows.viewport_metrics(id),
                surface,
                #[cfg(target_arch = "wasm32")]
                browser_capture: Default::default(),
            }
        })
    }

    pub(super) fn sync_surface_input(&mut self) -> Result<(), AppRunError> {
        let mut invalidated = Vec::new();
        for (&id, input) in &mut self.input_windows {
            let surface = self.backend_windows.surface_lifecycle(id);
            let current = surface.map(|state| (state.stamp, state.state));
            let viewport = self.backend_windows.viewport_metrics(id);
            if current != input.surface || viewport != input.viewport {
                let binding = |surface: Option<(WindowSurfaceStamp, WindowSurfaceState)>| {
                    surface.map(|(stamp, _)| stamp.binding)
                };
                // A release and rebind can both happen between two input polls.
                let detached = input.surface.is_some_and(|(old, state)| {
                    old.binding.get() != 0
                        && state != WindowSurfaceState::SurfaceDetached
                        && (binding(current) != binding(input.surface)
                            || current.is_some_and(|(_, state)| {
                                state == WindowSurfaceState::SurfaceDetached
                            }))
                });
                let reason = match current {
                    Some((_, WindowSurfaceState::Closing)) => Reason::WindowClosing,
                    _ if detached => Reason::SurfaceDetached,
                    _ if surface.is_some_and(|s| s.resolution.is_zero_sized()) => {
                        Reason::ZeroExtent
                    }
                    _ => Reason::GeometryChanged,
                };
                let changed = viewport.filter(|m| {
                    input.viewport.is_some_and(|old| {
                        old.visible_rect != m.visible_rect
                            || old.keyboard_mode != m.keyboard_mode
                            || old.ime_occlusion != m.ime_occlusion
                            || old.resolution.safe_area_insets != m.resolution.safe_area_insets
                    })
                });
                let retired = detached.then(|| input.surface.unwrap().0.binding);
                input.surface = current;
                input.viewport = viewport;
                invalidated.push((id, reason, changed, retired));
            }
        }
        for (id, reason, changed, retired) in invalidated {
            super::with_runtime_driver_scope(&mut self.runtime, |scope| {
                scope.with_world_mut(|w| crate::sync_window_lifecycle(w, id))
            })?;
            self.revoke_endpoint(
                id,
                InputRevocation::new(reason, self.backend_windows.is_surface_target_active(id)),
                retired,
            )?;
            if let Some(m) = changed {
                let usable = m
                    .usable_region(Default::default())
                    .largest_rect()
                    .unwrap_or_default();
                let [logical_width, logical_height] = m.screen_rect().max.map(|v| v as f32);
                self.submit_input(
                    id,
                    InputEdgeKind::Window(nara_input::InputWindowEvent::ViewportMetricsChanged {
                        geometry_revision: m.geometry_revision,
                        logical_width,
                        logical_height,
                        usable_min: usable.min.map(|v| v as f32),
                        usable_max: usable.max.map(|v| v as f32),
                    }),
                )?;
            }
        }
        Ok(())
    }

    #[cfg(target_os = "windows")]
    pub(super) fn raw_keyboard(
        &mut self,
        device: DeviceId,
        key: KeyCode,
        state: ElementState,
    ) -> Result<(), AppRunError> {
        let focused = self.platform_windows.keys().copied().find(|&id| {
            self.platform_window_has_focus(id) == Some(true) && self.accepts_focused_input(id)
        });
        if let Some(id) = focused
            && self
                .window_input_state(id)
                .keyboards
                .raw_transition(device, key, state)
        {
            self.submit_input(
                id,
                InputEdgeKind::Key {
                    key,
                    phase: button_phase(state),
                },
            )?;
        }
        Ok(())
    }

    pub(super) fn disconnect_device(&mut self, device: DeviceId) -> Result<(), AppRunError> {
        for id in self.input_windows.keys().copied().collect::<Vec<_>>() {
            let input = self.window_input_state(id);
            let released = input
                .keyboards
                .disconnect_keyboard(device, input.aggregate_keyboard);
            let mouse = input.mouse.as_ref().is_some_and(|m| m.device == device);
            let contacts = input
                .touches
                .extract_if(.., |(owner, _), _| *owner == device)
                .map(|(_, c)| c)
                .collect::<Vec<_>>();
            if mouse {
                self.revoke_input(id, InputRevocation::new(Reason::CaptureLost, true))?;
            }
            for key in released {
                self.submit_input(
                    id,
                    InputEdgeKind::Key {
                        key,
                        phase: button_phase(ElementState::Released),
                    },
                )?;
            }
            for touch in contacts {
                self.submit_input(id, touch.edge(TouchPhase::Cancelled))?;
            }
        }
        Ok(())
    }

    pub(super) fn apply_mouse_button(
        &mut self,
        id: WindowId,
        device: DeviceId,
        button: MouseButton,
        state: ElementState,
    ) -> Result<(), AppRunError> {
        self.sync_surface_input()?;
        if !self.accepts_device_input(id) {
            return Ok(());
        }
        let input = self.window_input_state(id);
        // Winit delivers native button transitions sequentially on the event thread.
        // Asynchronous capture completions must instead retain their original token
        // and enter through apply_mouse_release/cancel_mouse_capture.
        if state == ElementState::Released {
            if let Some(token) = input
                .mouse
                .as_ref()
                .filter(|mouse| mouse.device == device)
                .map(|mouse| mouse.token)
            {
                self.apply_mouse_release(id, token, button)?;
            }
            return Ok(());
        }
        if input.mouse.is_none() {
            let Some(token) = input.lifecycle.begin_capture() else {
                return Ok(());
            };
            input.mouse = Some(CapturedMouse {
                token,
                device,
                buttons: BTreeSet::new(),
                left_window: false,
            });
            #[cfg(target_arch = "wasm32")]
            input.browser_capture.set(Some(token));
        }
        if let Some(mouse) = input.mouse.as_mut()
            && mouse.device == device
            && mouse.buttons.insert(button)
        {
            self.submit_mouse_button(id, button, state)?;
        }
        Ok(())
    }

    fn apply_mouse_release(
        &mut self,
        id: WindowId,
        token: PointerCaptureToken,
        button: MouseButton,
    ) -> Result<(), AppRunError> {
        let Some(input) = self
            .input_windows
            .get_mut(&id)
            .filter(|input| input.lifecycle.capture() == Some(token))
        else {
            return Ok(());
        };
        let Some(mouse) = input.mouse.as_mut().filter(|mouse| mouse.token == token) else {
            return Ok(());
        };
        if !mouse.buttons.remove(&button) {
            return Ok(());
        }
        let left_window = mouse.left_window;
        let ended_capture = mouse.buttons.is_empty();
        if ended_capture {
            input.release_mouse(token);
        }
        if ended_capture && left_window {
            self.submit_input(
                id,
                InputEdgeKind::PointerLeft {
                    pointer: InputPointerId::PRIMARY,
                },
            )?;
        }
        self.submit_mouse_button(id, button, ElementState::Released)
    }

    fn submit_mouse_button(
        &mut self,
        id: WindowId,
        button: MouseButton,
        state: ElementState,
    ) -> Result<(), AppRunError> {
        self.submit_input(
            id,
            InputEdgeKind::PointerButton {
                pointer: InputPointerId::PRIMARY,
                button,
                phase: button_phase(state),
                position: None,
            },
        )?;
        Ok(())
    }

    pub(super) fn cancel_pointer_capture(&mut self, id: WindowId) -> Result<bool, AppRunError> {
        self.revoke_input(id, InputRevocation::new(Reason::GeometryChanged, true))
    }

    pub(super) fn release_pointer_capture(&mut self, id: WindowId) -> Result<bool, AppRunError> {
        self.revoke_input(id, InputRevocation::new(Reason::CaptureLost, true))
    }

    /// The event-loop borrow fences callbacks. Detach every token before sending
    /// the first edge, including the DOM capture shared with deferred listeners.
    pub(super) fn revoke_input(
        &mut self,
        id: WindowId,
        plan: InputRevocation,
    ) -> Result<bool, AppRunError> {
        self.revoke_endpoint(id, plan, None)
    }
    fn revoke_endpoint(
        &mut self,
        id: WindowId,
        plan: InputRevocation,
        retired: Option<crate::SurfaceBindingGen>,
    ) -> Result<bool, AppRunError> {
        let input = self.window_input_state(id);
        let ime = plan.cancel_composition
            && (input.native_ime.is_some() || input.lifecycle.composition().is_some());
        if plan.cancel_composition {
            input.native_ime = None;
            input.direct_commit_armed = false;
        }
        if plan.clear_held_controls && plan.reason != Reason::CaptureLost {
            input.keyboards = Default::default();
        }
        let mouse = input.lifecycle.revoke_tokens(plan).is_some();
        if plan.release_pointer {
            input.mouse = None;
            #[cfg(target_arch = "wasm32")]
            input.browser_capture.set(None);
        }
        let touches = if plan.release_touches {
            std::mem::take(&mut input.touches)
        } else {
            BTreeMap::new()
        };
        let cancelled = mouse || !touches.is_empty();
        if mouse {
            self.submit_mouse_capture_lost(id)?;
        }
        for touch in touches.into_values() {
            self.submit_input(id, touch.edge(TouchPhase::Cancelled))?;
        }
        if ime {
            self.submit_input(id, InputEdgeKind::Ime(ImeEventKind::Disabled))?;
        }
        if plan.clear_held_controls
            && matches!(plan.reason, Reason::ZeroExtent | Reason::SurfaceDetached)
        {
            let mut edge = window_input(
                id,
                InputEdgeKind::Window(nara_input::InputWindowEvent::SurfaceRetired),
            );
            // Correlate this revocation with the retired native binding only. Unstamped
            // shutdown and zero-extent edges still revoke the entire endpoint.
            if let Some(binding) = retired {
                edge = edge.with_correlation(nara_input::InputCorrelationId(binding.get()));
            }
            self.submit_input_edge(edge)?;
        }
        self.window_input_state(id)
            .lifecycle
            .finish_revocation(plan);
        if plan.release_pointer {
            self.release_cursor_grab(id)?;
        }
        if plan.invalidate_candidate
            && let Some(controls) = self.window_controls.as_mut().filter(|c| c.id == id)
        {
            controls.invalidate_ime_area();
        }
        Ok(cancelled)
    }

    #[cfg(any(test, target_os = "windows", target_arch = "wasm32"))]
    pub(super) fn cancel_mouse_capture(
        &mut self,
        id: WindowId,
        token: PointerCaptureToken,
    ) -> Result<bool, AppRunError> {
        if self
            .input_windows
            .get(&id)
            .and_then(|input| input.lifecycle.capture())
            != Some(token)
        {
            return Ok(false);
        }
        self.revoke_input(id, InputRevocation::new(Reason::CaptureLost, true))
    }

    fn submit_mouse_capture_lost(&mut self, id: WindowId) -> Result<(), AppRunError> {
        self.submit_input(
            id,
            InputEdgeKind::PointerCaptureLost {
                pointer: InputPointerId::PRIMARY,
            },
        )?;
        Ok(())
    }

    pub(super) fn sync_ime_client(
        &mut self,
        id: WindowId,
        client: WindowImeClient,
    ) -> Result<bool, AppRunError> {
        if self.window_input_state(id).lifecycle.ime_client() == client {
            return Ok(false);
        }
        self.invalidate_ime_composition(id)?;
        self.window_input_state(id).lifecycle.set_ime_client(client);
        Ok(true)
    }

    pub(super) fn invalidate_ime_composition(&mut self, id: WindowId) -> Result<(), AppRunError> {
        self.revoke_input(id, InputRevocation::new(Reason::ImeClientChanged, false))?;
        Ok(())
    }

    pub(super) fn apply_tagged_ime(
        &mut self,
        id: WindowId,
        token: ImeCompositionToken,
        kind: ImeEventKind,
    ) -> Result<(), AppRunError> {
        self.sync_surface_input()?;
        if !self.accepts_device_input(id) || !self.accepts_native_ime(id) {
            return Ok(());
        }
        let lifecycle = &mut self.window_input_state(id).lifecycle;
        let accepted = match kind {
            ImeEventKind::Enabled => lifecycle.begin_composition(token),
            ImeEventKind::Preedit { .. } => lifecycle.accepts_preedit(token),
            ImeEventKind::Commit(_) | ImeEventKind::Disabled => lifecycle.commit_composition(token),
        };
        if accepted {
            self.submit_input(id, InputEdgeKind::Ime(kind))?;
        }
        Ok(())
    }

    fn apply_winit_ime(&mut self, id: WindowId, event: Ime) -> Result<(), AppRunError> {
        self.sync_surface_input()?;
        if event == Ime::Disabled {
            return self.invalidate_ime_composition(id);
        }
        if !self.accepts_device_input(id) || !self.accepts_native_ime(id) {
            return Ok(());
        }
        let input = self.window_input_state(id);
        if event == Ime::Enabled {
            input.native_ime = input.lifecycle.ime_focus();
            input.direct_commit_armed = true;
            self.submit_input(id, InputEdgeKind::Ime(ImeEventKind::Enabled))?;
            return Ok(());
        }
        let Some(focus) = input
            .native_ime
            .filter(|focus| Some(*focus) == input.lifecycle.ime_focus())
        else {
            return Ok(());
        };
        let kind = match event {
            Ime::Preedit(text, cursor) => ImeEventKind::Preedit { text, cursor },
            Ime::Commit(text) => ImeEventKind::Commit(text),
            Ime::Enabled | Ime::Disabled => return Ok(()),
        };
        let token = input.lifecycle.composition().or_else(|| {
            if matches!(&kind, ImeEventKind::Preedit { .. }) || input.direct_commit_armed {
                let token = focus.next_composition()?;
                input.lifecycle.begin_composition(token).then_some(token)
            } else {
                None
            }
        });
        if let Some(token) = token {
            if matches!(&kind, ImeEventKind::Commit(_)) {
                input.direct_commit_armed = false;
            }
            self.apply_tagged_ime(id, token, kind)?;
        }
        Ok(())
    }

    #[cfg(target_os = "windows")]
    pub(super) fn check_win32_capture(&mut self) -> Result<(), AppRunError> {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetCapture;

        let captured = unsafe { GetCapture() };
        let lost: Vec<_> = self
            .platform_windows
            .iter()
            .filter_map(|(&id, native)| {
                let input = self.input_windows.get(&id)?;
                let token = input.lifecycle.capture()?;
                let RawWindowHandle::Win32(handle) = native.window_handle().ok()?.as_raw() else {
                    return None;
                };
                (handle.hwnd.get() != captured as isize).then_some((id, token))
            })
            .collect();
        for (id, token) in lost {
            if self.cancel_mouse_capture(id, token)? {
                self.release_cursor_grab(id)?;
            }
        }
        Ok(())
    }

    pub(super) fn accepts_device_input(&self, window_id: WindowId) -> bool {
        self.input_installed() && self.accepts_focused_input(window_id)
    }

    #[cfg(any(test, target_arch = "wasm32"))]
    pub(super) fn apply_tagged_text(
        &mut self,
        id: WindowId,
        focus: ImeFocusToken,
        text: &str,
        paired_key: Option<KeyCode>,
    ) -> Result<(), AppRunError> {
        self.sync_surface_input()?;
        if self.accepts_native_ime(id)
            && self
                .input_windows
                .get(&id)
                .and_then(|input| input.lifecycle.ime_focus())
                == Some(focus)
        {
            self.apply_text_input(id, ElementState::Pressed, Some(text), false, paired_key)?;
        }
        Ok(())
    }

    pub(super) fn apply_text_input(
        &mut self,
        window_id: WindowId,
        state: ElementState,
        text: Option<&str>,
        is_synthetic: bool,
        paired_key: Option<KeyCode>,
    ) -> Result<(), AppRunError> {
        if !self.accepts_device_input(window_id) || is_synthetic || state != ElementState::Pressed {
            return Ok(());
        }
        let Some(text) = text.filter(|text| !text.is_empty()) else {
            return Ok(());
        };
        let mut edge = window_input(window_id, InputEdgeKind::Text(text.to_owned()));
        if let Some(key) = paired_key {
            edge = edge.with_keyboard_context(KeyboardContext::TextFromPress(key));
        }
        self.submit_input_edge(edge)?;
        Ok(())
    }

    pub(super) fn apply_native_device_event(
        &mut self,
        window_id: WindowId,
        event: WinitWindowEvent,
    ) -> Result<(), AppRunError> {
        self.sync_surface_input()?;
        if let WinitWindowEvent::Touch(touch) = event {
            return self.apply_touch(window_id, touch);
        }
        if !self.accepts_device_input(window_id) {
            return Ok(());
        }
        let scale = self
            .platform_windows
            .get(&window_id)
            .map_or(1.0, |window| window.scale_factor());
        let kind = match event {
            WinitWindowEvent::Ime(ime) => return self.apply_winit_ime(window_id, ime),
            WinitWindowEvent::MouseWheel { delta, phase, .. } => {
                let (delta, unit) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (Vec2::new(x, y), MouseWheelUnit::Lines),
                    MouseScrollDelta::PixelDelta(position) => {
                        (logical_position(position, scale), MouseWheelUnit::Pixels)
                    }
                };
                if !delta.is_finite() {
                    return Ok(());
                }
                InputEdgeKind::Wheel {
                    pointer: InputPointerId::PRIMARY,
                    delta,
                    unit,
                    phase: touch_phase(phase),
                    position: None,
                }
            }
            _ => return Ok(()),
        };
        self.submit_input(window_id, kind)?;
        Ok(())
    }

    // Native touch events are delivered in contact order. Queued completions use
    // apply_touch_sample with the token captured at the source.
    fn apply_touch(&mut self, id: WindowId, touch: Touch) -> Result<(), AppRunError> {
        let token = self
            .input_windows
            .get(&id)
            .and_then(|input| input.touches.get(&(touch.device_id, touch.id)))
            .map(|contact| contact.token);
        self.apply_touch_sample(id, token, touch)
    }

    fn apply_touch_sample(
        &mut self,
        id: WindowId,
        token: Option<TouchCaptureToken>,
        touch: Touch,
    ) -> Result<(), AppRunError> {
        if !self.accepts_device_input(id) {
            return Ok(());
        }
        let scale = self
            .platform_windows
            .get(&id)
            .map_or(1.0, |window| window.scale_factor());
        let phase = touch_phase(touch.phase);
        let position = logical_position(touch.location, scale);
        let force = touch.force.map(|force| force.normalized() as f32);
        let valid_force = force.is_none_or(f32::is_finite);
        let entry = self
            .window_input_state(id)
            .touches
            .entry((touch.device_id, touch.id));
        let edge = match (phase, token, entry) {
            (TouchPhase::Started, None, Entry::Vacant(entry)) => {
                if !position.is_finite() || !valid_force {
                    return Ok(());
                }
                let Some(token) = TouchCaptureToken::allocate(id, touch.id) else {
                    return Ok(());
                };
                entry
                    .insert(CapturedTouch {
                        token,
                        position,
                        force,
                    })
                    .edge(phase)
            }
            (TouchPhase::Moved, Some(token), Entry::Occupied(mut entry))
                if entry.get().token == token =>
            {
                if !position.is_finite() || !valid_force {
                    return Ok(());
                }
                let contact = entry.get_mut();
                contact.position = position;
                contact.force = force;
                contact.edge(phase)
            }
            (
                TouchPhase::Ended | TouchPhase::Cancelled,
                Some(token),
                Entry::Occupied(mut entry),
            ) if entry.get().token == token => {
                // Terminal touch phases must always release capture, even if OS/stylus
                // reports non-finite coordinates or normalized force (e.g. 0-altitude pencil).
                let contact = entry.get_mut();
                if position.is_finite() {
                    contact.position = position;
                }
                contact.force = force.filter(|value| value.is_finite());
                let edge = contact.edge(phase);
                entry.remove();
                edge
            }
            _ => return Ok(()),
        };
        self.submit_input(id, edge)?;
        Ok(())
    }
}

pub(super) fn logical_position(position: winit::dpi::PhysicalPosition<f64>, scale: f64) -> Vec2 {
    let scale = crate::sanitize_scale_factor(scale);
    Vec2::new((position.x / scale) as f32, (position.y / scale) as f32)
}

const fn touch_phase(phase: WinitTouchPhase) -> TouchPhase {
    match phase {
        WinitTouchPhase::Started => TouchPhase::Started,
        WinitTouchPhase::Moved => TouchPhase::Moved,
        WinitTouchPhase::Ended => TouchPhase::Ended,
        WinitTouchPhase::Cancelled => TouchPhase::Cancelled,
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "../../tests/unit/winit/input_events.rs"]
mod tests;

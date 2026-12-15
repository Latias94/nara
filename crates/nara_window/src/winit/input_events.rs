use nara_core::Vec2;
use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use crate::{
    ImeCompositionToken, ImeFocusToken, PointerCaptureToken, TouchCaptureToken, WindowImeClient,
    WindowInputLifecycle,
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

pub(super) struct WindowInput {
    pub(super) lifecycle: WindowInputLifecycle,
    mouse: Option<CapturedMouse>,
    touches: BTreeMap<(DeviceId, u64), CapturedTouch>,
    native_ime: Option<ImeFocusToken>,
    direct_commit_armed: bool,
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
                mouse: None,
                touches: BTreeMap::new(),
                native_ime: None,
                direct_commit_armed: false,
                surface,
                #[cfg(target_arch = "wasm32")]
                browser_capture: Default::default(),
            }
        })
    }

    pub(super) fn sync_surface_input(&mut self) -> Result<(), AppRunError> {
        let mut invalidated = Vec::new();
        for (&id, input) in &mut self.input_windows {
            let current = self
                .backend_windows
                .surface_lifecycle(id)
                .map(|state| (state.stamp, state.state));
            if current != input.surface {
                let binding = |surface: Option<(WindowSurfaceStamp, WindowSurfaceState)>| {
                    surface.map(|(stamp, _)| stamp.binding)
                };
                let detached = binding(current) != binding(input.surface)
                    && current.is_none_or(|(_, state)| {
                        matches!(
                            state,
                            WindowSurfaceState::SurfaceDetached | WindowSurfaceState::Closing
                        )
                    });
                input.surface = current;
                invalidated.push((id, detached));
            }
        }
        for (id, detached) in invalidated {
            self.cancel_pointer_capture(id)?;
            if detached && !self.backend_windows.is_surface_target_active(id) {
                self.invalidate_ime_composition(id)?;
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
        self.release_cursor_grab(id)?;
        let input = self.window_input_state(id);
        let mouse_cancelled = input
            .lifecycle
            .capture()
            .is_some_and(|token| input.release_mouse(token));
        let touches = std::mem::take(&mut input.touches);
        if mouse_cancelled {
            self.submit_mouse_capture_lost(id)?;
        }
        let cancelled = mouse_cancelled || !touches.is_empty();
        for touch in touches.into_values() {
            self.submit_input(id, touch.edge(TouchPhase::Cancelled))?;
        }
        Ok(cancelled)
    }

    #[cfg(any(test, target_os = "windows", target_arch = "wasm32"))]
    pub(super) fn cancel_mouse_capture(
        &mut self,
        id: WindowId,
        token: PointerCaptureToken,
    ) -> Result<bool, AppRunError> {
        if !self
            .input_windows
            .get_mut(&id)
            .is_some_and(|input| input.release_mouse(token))
        {
            return Ok(false);
        }
        self.submit_mouse_capture_lost(id)?;
        Ok(true)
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
        let input = self.window_input_state(id);
        let enabled = input.native_ime.take().is_some() || input.lifecycle.composition().is_some();
        input.direct_commit_armed = false;
        input.lifecycle.invalidate_composition();
        if enabled {
            self.submit_input(id, InputEdgeKind::Ime(ImeEventKind::Disabled))?;
        }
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
        if !self.accepts_native_ime(id) {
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
        let position = logical_position(touch.location, scale);
        let force = touch.force.map(|force| force.normalized() as f32);
        let phase = touch_phase(touch.phase);
        let entry = self
            .window_input_state(id)
            .touches
            .entry((touch.device_id, touch.id));
        let edge = match (phase, token, entry) {
            (TouchPhase::Started, None, Entry::Vacant(entry)) => {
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
            (_, Some(token), Entry::Occupied(mut entry))
                if phase != TouchPhase::Started && entry.get().token == token =>
            {
                let contact = entry.get_mut();
                contact.position = position;
                contact.force = force;
                let edge = contact.edge(phase);
                if phase != TouchPhase::Moved {
                    entry.remove();
                }
                edge
            }
            _ => return Ok(()),
        };
        self.submit_input(id, edge)?;
        Ok(())
    }
}

pub(super) fn logical_position(position: winit::dpi::PhysicalPosition<f64>, scale: f64) -> Vec2 {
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

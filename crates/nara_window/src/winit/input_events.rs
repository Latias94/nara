use nara_core::Vec2;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::{
    ImeCompositionToken, ImeFocusToken, PointerCaptureToken, TouchCaptureToken, WindowImeClient,
    WindowInputLifecycle,
    backend::{WindowSurfaceStamp, WindowSurfaceState},
};
use nara_input::{
    ImeEventKind, InputEdgeKind, InputPointerId, KeyCode, KeyboardContext, MouseWheelUnit,
    TouchPhase,
};
use winit::event::{DeviceId, ElementState, Ime, MouseScrollDelta, TouchPhase as WinitTouchPhase};

use super::{
    AppRunError, MouseButton, WindowId, WinitApp, WinitWindowEvent, button_phase, window_input,
};

pub(super) struct WindowInput {
    pub(super) lifecycle: WindowInputLifecycle,
    mouse: Option<CapturedMouse>,
    cancelled_buttons: HashMap<(DeviceId, MouseButton), usize>,
    touches: BTreeMap<u64, CapturedTouch>,
    cancelled_touches: HashMap<(DeviceId, u64), usize>,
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
}

struct CapturedTouch {
    token: TouchCaptureToken,
    device: DeviceId,
    position: Vec2,
    force: Option<f32>,
}

fn discard_cancelled_release<K: std::hash::Hash + Eq>(
    cancelled: &mut HashMap<K, usize>,
    key: K,
) -> bool {
    let std::collections::hash_map::Entry::Occupied(mut release) = cancelled.entry(key) else {
        return false;
    };
    *release.get_mut() -= 1;
    if *release.get() == 0 {
        release.remove();
    }
    true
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
                cancelled_buttons: HashMap::new(),
                touches: BTreeMap::new(),
                cancelled_touches: HashMap::new(),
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
        if state == ElementState::Released
            && discard_cancelled_release(
                &mut self.window_input_state(id).cancelled_buttons,
                (device, button),
            )
        {
            return Ok(());
        }
        if !self.accepts_device_input(id) {
            return Ok(());
        }
        let input = self.window_input_state(id);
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
        let input = self.window_input_state(id);
        if input.lifecycle.capture() != Some(token) {
            return Ok(());
        }
        let Some(mouse) = input.mouse.as_mut() else {
            return Ok(());
        };
        if !mouse.buttons.remove(&button) {
            return Ok(());
        }
        if mouse.buttons.is_empty() {
            input.lifecycle.release_capture(token);
            input.mouse = None;
            #[cfg(target_arch = "wasm32")]
            input.browser_capture.set(None);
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
        let mouse_cancelled = input.lifecycle.capture_lost().is_some();
        if let Some(mouse) = input.mouse.take() {
            for button in mouse.buttons {
                *input
                    .cancelled_buttons
                    .entry((mouse.device, button))
                    .or_default() += 1;
            }
        }
        let touches = std::mem::take(&mut input.touches);
        for touch in touches.values() {
            input.lifecycle.release_touch(touch.token);
            *input
                .cancelled_touches
                .entry((touch.device, touch.token.touch_id))
                .or_default() += 1;
        }
        #[cfg(target_arch = "wasm32")]
        input.browser_capture.set(None);
        if mouse_cancelled {
            self.submit_mouse_capture_lost(id)?;
        }
        let cancelled = mouse_cancelled || !touches.is_empty();
        for touch in touches.into_values() {
            self.submit_input(
                id,
                InputEdgeKind::Touch {
                    id: touch.token.touch_id,
                    phase: TouchPhase::Cancelled,
                    position: touch.position,
                    force: touch.force,
                },
            )?;
        }
        Ok(cancelled)
    }

    #[cfg(any(test, target_arch = "wasm32"))]
    pub(super) fn cancel_pointer_lock_capture(
        &mut self,
        id: WindowId,
        token: PointerCaptureToken,
    ) -> Result<(), AppRunError> {
        let input = self.window_input_state(id);
        if input.lifecycle.release_capture(token) {
            // The browser can deliver this button's next release outside the canvas.
            // A fresh press can start a new capture as soon as it arrives.
            input.mouse = None;
            #[cfg(target_arch = "wasm32")]
            input.browser_capture.set(None);
            self.submit_mouse_capture_lost(id)?;
        }
        Ok(())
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
                input.lifecycle.capture()?;
                let RawWindowHandle::Win32(handle) = native.window_handle().ok()?.as_raw() else {
                    return None;
                };
                (handle.hwnd.get() != captured as isize).then_some(id)
            })
            .collect();
        for id in lost {
            self.cancel_pointer_capture(id)?;
        }
        Ok(())
    }

    pub(super) fn accepts_device_input(&self, window_id: WindowId) -> bool {
        self.input_installed() && self.accepts_focused_input(window_id)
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

    fn apply_touch(&mut self, id: WindowId, touch: winit::event::Touch) -> Result<(), AppRunError> {
        let phase = touch_phase(touch.phase);
        let ending = matches!(phase, TouchPhase::Ended | TouchPhase::Cancelled);
        let key = (touch.device_id, touch.id);
        let input = self.window_input_state(id);
        if ending && discard_cancelled_release(&mut input.cancelled_touches, key) {
            return Ok(());
        }
        if !self.accepts_device_input(id) {
            return Ok(());
        }
        let scale = self
            .platform_windows
            .get(&id)
            .map_or(1.0, |window| window.scale_factor());
        let position = logical_position(touch.location, scale);
        let force = touch.force.map(|force| force.normalized() as f32);
        let input = self.window_input_state(id);
        if phase == TouchPhase::Started {
            let Some(token) = input.lifecycle.begin_touch(touch.id) else {
                return Ok(());
            };
            input.touches.insert(
                touch.id,
                CapturedTouch {
                    token,
                    device: touch.device_id,
                    position,
                    force,
                },
            );
        } else {
            let Some(contact) = input.touches.get_mut(&touch.id).filter(|contact| {
                contact.device == touch.device_id && input.lifecycle.accepts_touch(contact.token)
            }) else {
                return Ok(());
            };
            if ending {
                input.lifecycle.release_touch(contact.token);
                input.touches.remove(&touch.id);
            } else {
                if input.cancelled_touches.contains_key(&key) {
                    return Ok(());
                }
                contact.position = position;
                contact.force = force;
            }
        }
        self.submit_input(
            id,
            InputEdgeKind::Touch {
                id: touch.id,
                phase,
                position,
                force,
            },
        )?;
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
mod tests;

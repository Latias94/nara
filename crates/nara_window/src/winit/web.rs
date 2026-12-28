//! Browser canvas ownership and Winit's nonblocking animation loop.

mod input;

use std::{cell::Cell, mem, rc::Rc};

use js_sys::{Function, Reflect};
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{Document, Element, HtmlCanvasElement};
use winit::{
    application::ApplicationHandler,
    event_loop::ControlFlow,
    platform::web::{EventLoopExtWebSys, WindowAttributesExtWebSys, WindowExtWebSys},
    window::{CursorGrabMode as WinitCursorGrabMode, WindowAttributes},
};

use super::{
    ActiveEventLoop, AppRunError, DEFAULT_NATIVE_RETIREMENT_BUDGET, EventLoopProxy, Instant,
    RuntimeInstance, SessionWakeId, WindowId, WinitApp, WinitControlFlow, WinitDeviceEvent,
    WinitDeviceId, WinitPresentationDriver, WinitRunner, WinitShutdownState, WinitUserEvent,
    WinitWindow, WinitWindowEvent, WinitWindowId, build_event_loop, configured_window_target,
};
use crate::{CursorGrabMode, ImeFocusToken, PointerCaptureToken, WindowImeRect};
use input::WebInputBridge;

pub(super) use input::WebInput;

const DEFAULT_CANVAS_ID: &str = "nara-canvas";

impl WinitRunner {
    /// Gives Winit ownership of the runtime on the browser's main thread and returns immediately.
    /// The event loop drives frames on animation redraws and reports runtime errors through
    /// `globalThis.__nara_on_error` when the hook is present.
    pub fn spawn_with_presentation(
        self,
        runtime: RuntimeInstance,
        driver: Box<dyn WinitPresentationDriver>,
    ) -> Result<(), AppRunError> {
        let result = self.spawn_web(runtime, driver);
        if let Err(error) = &result {
            report_web_error(&error.to_string());
        }
        result
    }

    fn spawn_web(
        self,
        runtime: RuntimeInstance,
        driver: Box<dyn WinitPresentationDriver>,
    ) -> Result<(), AppRunError> {
        configured_window_target(&runtime)?;
        let mut app = WinitApp::new(
            runtime,
            driver,
            self.control_flow,
            DEFAULT_NATIVE_RETIREMENT_BUDGET,
        );
        if let Some(error) = app.primary_failure.take() {
            return Err(error);
        }
        app.initial_visibility = self.initial_visibility;
        app.web_canvas = Some(WebCanvas::mount(self.initial_visibility)?);
        let event_loop = build_event_loop()?;
        app.bind_event_proxy(event_loop.create_proxy(), SessionWakeId(1));
        event_loop.set_control_flow(ControlFlow::Wait);
        event_loop.spawn_app(app);
        Ok(())
    }
}

pub(super) struct WebCanvas {
    window: web_sys::Window,
    document: Document,
    element: HtmlCanvasElement,
    safe_area_probe: Option<Element>,
    created: bool,
    previous_tab_index: Option<String>,
    previous_touch_action: String,
    previous_visibility: Option<String>,
    input: Option<WebInputBridge>,
    redraw_pending: bool,
    redraw_due: bool,
}

impl WebCanvas {
    fn mount(visible: bool) -> Result<Self, AppRunError> {
        let window = web_sys::window()
            .ok_or_else(|| AppRunError::runner("Winit requires the browser's window"))?;
        let document = window
            .document()
            .ok_or_else(|| AppRunError::runner("browser document is unavailable"))?;
        let body = document
            .body()
            .ok_or_else(|| AppRunError::runner("browser document body is unavailable"))?;
        let id = canvas_id();
        let existing = document.get_element_by_id(&id);
        let (element, created) = if let Some(canvas) = existing
            .as_ref()
            .and_then(|element| element.dyn_ref::<HtmlCanvasElement>())
        {
            (canvas.clone(), false)
        } else {
            let canvas = document
                .create_element("canvas")
                .and_then(|element| element.dyn_into::<HtmlCanvasElement>().map_err(Into::into))
                .map_err(|_| AppRunError::runner("could not create the browser canvas"))?;
            if existing.is_none() {
                canvas.set_id(&id);
            }
            canvas
                .style()
                .set_css_text("display: block; width: 100%; height: 100vh;");
            (canvas, true)
        };

        let style = element.style();
        let previous_tab_index = element.get_attribute("tabindex");
        let previous_touch_action = style.get_property_value("touch-action").unwrap_or_default();
        let previous_visibility =
            (!visible).then(|| style.get_property_value("visibility").unwrap_or_default());
        let safe_area_probe=document.create_element("div").ok().filter(|probe| {
            probe.set_attribute("style","position:fixed;visibility:hidden;pointer-events:none;inset:0;padding:env(safe-area-inset-top,0px) env(safe-area-inset-right,0px) env(safe-area-inset-bottom,0px) env(safe-area-inset-left,0px)").is_ok() && body.append_child(probe).is_ok()
        });
        let canvas = Self {
            safe_area_probe,
            window,
            document,
            element,
            created,
            previous_tab_index,
            previous_touch_action,
            previous_visibility,
            input: None,
            redraw_pending: false,
            redraw_due: false,
        };

        // Let Winit receive touch motion and cancellation without browser panning/zooming.
        style
            .set_property("touch-action", "none")
            .map_err(|_| AppRunError::runner("could not set browser canvas touch action"))?;
        if !visible {
            style
                .set_property("visibility", "hidden")
                .map_err(|_| AppRunError::runner("could not hide the browser canvas"))?;
        }
        if canvas.created {
            body.append_child(&canvas.element)
                .map_err(|_| AppRunError::runner("could not mount the browser canvas"))?;
        }
        Ok(canvas)
    }

    pub(super) fn window_attributes(&self, attributes: WindowAttributes) -> WindowAttributes {
        // Winit's inner-size attribute writes inline CSS. Leave sizing to the host layout and
        // let Winit's ResizeObserver report physical extents including device pixel ratio.
        attributes
            .with_canvas(Some(self.element.clone()))
            .with_focusable(true)
    }

    pub(super) fn applied_cursor_grab(&self) -> CursorGrabMode {
        if self.document.pointer_lock_element().as_ref() == Some(self.element.as_ref()) {
            CursorGrabMode::Locked
        } else {
            CursorGrabMode::None
        }
    }

    pub(super) fn try_set_cursor_grab(&self, mode: WinitCursorGrabMode) -> bool {
        self.input
            .as_ref()
            .map_or(mode == WinitCursorGrabMode::None, |input| {
                input.try_set_cursor_grab(mode)
            })
    }

    fn attach_input(
        &mut self,
        native: &WinitWindow,
        window_id: WindowId,
        proxy: EventLoopProxy<WinitUserEvent>,
        capture: Rc<Cell<Option<PointerCaptureToken>>>,
    ) -> Result<bool, AppRunError> {
        let canvas = native
            .canvas()
            .ok_or_else(|| AppRunError::runner("Winit did not expose its browser canvas"))?;
        // Winit owns this canvas through its main-thread dispatcher. Its raw WebCanvas handle
        // stays valid with the original Winit window held by the surface provider.
        let input = WebInputBridge::new(
            &self.window,
            &self.document,
            &canvas,
            window_id,
            proxy,
            capture,
        )?;
        let focused = input.is_focused();
        self.input = Some(input);
        Ok(focused)
    }

    pub(super) fn sync_ime(
        &self,
        focus: Option<ImeFocusToken>,
        area: Option<WindowImeRect>,
        geometry_changed: bool,
    ) -> Result<(), AppRunError> {
        if let Some(input) = &self.input {
            input.sync_ime(focus, area, geometry_changed)?;
        }
        Ok(())
    }
}

impl Drop for WebCanvas {
    fn drop(&mut self) {
        drop(self.input.take());
        if let Some(probe) = self.safe_area_probe.take() {
            probe.remove();
        }
        if self.created {
            self.element.remove();
            return;
        }
        if self.element.get_attribute("tabindex").as_deref() == Some("0") {
            if let Some(index) = &self.previous_tab_index {
                let _ = self.element.set_attribute("tabindex", index);
            } else {
                let _ = self.element.remove_attribute("tabindex");
            }
        }
        self.restore_style("touch-action", "none", &self.previous_touch_action);
        if let Some(visibility) = &self.previous_visibility {
            self.restore_style("visibility", "hidden", visibility);
        }
    }
}

impl WebCanvas {
    fn restore_style(&self, name: &str, applied: &str, original: &str) {
        let style = self.element.style();
        if style
            .get_property_value(name)
            .is_ok_and(|value| value == applied)
        {
            let _ = style.set_property(name, original);
        }
    }
}

impl WinitApp {
    pub(super) fn attach_web_input(
        &mut self,
        id: WindowId,
        native: &WinitWindow,
    ) -> Result<(), AppRunError> {
        let proxy = self
            .event_proxy
            .clone()
            .ok_or_else(|| AppRunError::runner("browser event proxy is unavailable"))?;
        let capture = Rc::clone(&self.window_input_state(id).browser_capture);
        let focused = self
            .web_canvas
            .as_mut()
            .ok_or_else(|| AppRunError::runner("browser canvas is unavailable"))?
            .attach_input(native, id, proxy, capture)?;
        self.apply_focus_driver_event(id, focused)?;
        // Before the first ResizeObserver callback Winit reports a zero-sized canvas. Keep the
        // game's configured desktop dimensions from configuring WebGPU during that interval.
        self.handle_mapped_window_event(id, WinitWindowEvent::Resized(native.inner_size()))?;
        self.refresh_web_viewport(id)
    }

    pub(super) fn retire_web_window(&mut self, id: WindowId) {
        drop(self.web_canvas.take());
        if let Err(error) = self.sync_cursor_grab_feedback() {
            self.record_primary_failure(error);
        }
        // There is no OS-window destruction to wait for in a browser. Winit tears down its
        // canvas listeners on loop exit, after we release the surface, provider and DOM bridge.
        if let Err(error) = self.backend_windows.mark_native_destroyed(id) {
            self.record_native_retirement_failure(AppRunError::runner(error.to_string()));
        }
    }

    fn request_web_redraw(&mut self) {
        if let Some(canvas) = self.web_canvas.as_mut()
            && !canvas.redraw_pending
            && (self.frame_requested || self.control_flow == WinitControlFlow::Poll)
        {
            for window in self.platform_windows.values() {
                window.request_redraw();
            }
            canvas.redraw_pending = true;
        }
    }

    fn sync_web_focus(&mut self, id: WindowId) -> Result<(), AppRunError> {
        if let Some(input) = self
            .web_canvas
            .as_ref()
            .and_then(|canvas| canvas.input.as_ref())
        {
            let focused = input.is_focused();
            if self.is_window_focused(id) != focused {
                self.apply_focus_driver_event(id, focused)?;
            }
        }
        Ok(())
    }

    fn handle_web_window_event(
        &mut self,
        id: WindowId,
        event: WinitWindowEvent,
    ) -> Result<(), AppRunError> {
        if !self.is_window_focused(id)
            && matches!(
                &event,
                WinitWindowEvent::MouseInput { .. }
                    | WinitWindowEvent::Touch(_)
                    | WinitWindowEvent::KeyboardInput { .. }
            )
        {
            // Focusing the canvas can synchronously dispatch its first input event before
            // the focus listener's proxy notification arrives.
            self.sync_web_focus(id)?;
        }
        if matches!(&event, WinitWindowEvent::RedrawRequested)
            && let Some(canvas) = self.web_canvas.as_mut()
        {
            canvas.redraw_pending = false;
            canvas.redraw_due = true;
        }
        let geometry = matches!(
            event,
            WinitWindowEvent::Resized(_) | WinitWindowEvent::ScaleFactorChanged { .. }
        );
        self.handle_mapped_window_event(id, event)?;
        if geometry {
            self.refresh_web_viewport(id)?;
        }
        Ok(())
    }

    fn web_visibility(&mut self, event: crate::PlatformLifecycleEvent) -> Result<(), AppRunError> {
        self.with_driver_scope(|scope| {
            scope.with_world_mut(|world| crate::push_platform_lifecycle_event(world, event))
        })
    }
    fn web_suspend(&mut self) -> Result<(), AppRunError> {
        if !self.native_resumed {
            return Ok(());
        }
        self.web_visibility(crate::PlatformLifecycleEvent::EnteringBackground)?;
        self.update_suspended_input()?;
        if self.is_healthy_live() {
            self.maintain_transition(Instant::now());
        }
        if let Some(canvas) = self.web_canvas.as_mut() {
            canvas.redraw_pending = false;
            canvas.redraw_due = false;
        }
        Ok(())
    }

    fn refresh_web_viewport(&mut self, id: WindowId) -> Result<(), AppRunError> {
        use crate::{KeyboardOcclusionMode, WindowLogicalRect, WindowSafeAreaInsets};
        let Some(canvas) = &self.web_canvas else {
            return Ok(());
        };
        let Some(mut metrics) = self.backend_windows.viewport_metrics(id) else {
            return Ok(());
        };
        let previous_insets = metrics.resolution.safe_area_insets;
        let rect = canvas.element.get_bounding_client_rect();
        let screen = metrics.screen_rect();
        let visual = canvas.window.visual_viewport();
        let [x, y, width, height] = if let Some(v) = &visual {
            [v.offset_left(), v.offset_top(), v.width(), v.height()]
        } else {
            let Some(root) = canvas.document.document_element() else {
                return Ok(());
            };
            [
                0.,
                0.,
                f64::from(root.client_width()),
                f64::from(root.client_height()),
            ]
        };
        let sx = screen.width() / rect.width();
        let sy = screen.height() / rect.height();
        metrics.visible_rect = if rect.width() > 0. && rect.height() > 0. {
            WindowLogicalRect::new(
                [(x - rect.left()) * sx, (y - rect.top()) * sy],
                [
                    (x + width - rect.left()) * sx,
                    (y + height - rect.top()) * sy,
                ],
            )
            .map_err(|e| AppRunError::runner(e.to_string()))?
            .intersect(screen)
        } else {
            WindowLogicalRect::default()
        };
        if let Some(probe) = &canvas.safe_area_probe
            && let Ok(Some(style)) = canvas.window.get_computed_style(probe)
            && sx.is_finite()
            && sy.is_finite()
        {
            let padding = |name: &str| {
                style
                    .get_property_value(name)
                    .ok()
                    .and_then(|s| s.strip_suffix("px")?.parse::<f64>().ok())
                    .unwrap_or_default()
            };
            let bounds = probe.get_bounding_client_rect();
            let scale = metrics.resolution.scale_factor;
            let px = |n: f64, factor: f64| (n.max(0.) * factor * scale) as f32;
            if let Some(insets) = WindowSafeAreaInsets::new(
                px(bounds.left() + padding("padding-left") - rect.left(), sx),
                px(bounds.top() + padding("padding-top") - rect.top(), sy),
                px(rect.right() - bounds.right() + padding("padding-right"), sx),
                px(
                    rect.bottom() - bounds.bottom() + padding("padding-bottom"),
                    sy,
                ),
            ) {
                metrics.resolution.safe_area_insets = insets;
            }
        }
        metrics.keyboard_mode = if metrics.visible_rect != screen {
            KeyboardOcclusionMode::Resized
        } else {
            KeyboardOcclusionMode::Unknown
        };
        metrics.ime_occlusion = None;
        if self
            .backend_windows
            .update_viewport(id, metrics)
            .map_err(|e| AppRunError::runner(e.to_string()))?
        {
            self.with_driver_scope(|scope| {
                scope.with_world_mut(|w| crate::sync_window_lifecycle(w, id))
            })?;
            if metrics.resolution.safe_area_insets != previous_insets {
                self.publish_window_resize(id, metrics.resolution)?;
            }
            self.sync_surface_input()?;
            self.sync_window_ime()?;
            self.request_frame();
        }
        Ok(())
    }

    fn service_web_boundary(&mut self, now: Instant) {
        if self.shutdown.is_started() {
            self.poll_native_shutdown_once(now);
        } else if !self.is_healthy_live() {
            self.begin_shutdown_transition(now);
        } else if self.native_resumed {
            let redraw = self
                .web_canvas
                .as_mut()
                .is_some_and(|canvas| mem::take(&mut canvas.redraw_due));
            if redraw {
                let delta = now.saturating_duration_since(self.last_frame);
                self.last_frame = now;
                self.run_frame_transition(delta);
            } else {
                self.maintain_transition(now);
            }
        }
    }
}

impl ApplicationHandler<WinitUserEvent> for WinitApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.shutdown.is_started() {
            return;
        }
        self.set_native_resumed(true);
        self.request_frame();
        if let Err(error) = self.create_primary_window(event_loop) {
            self.record_primary_failure(error);
            return;
        }
        if self
            .web_canvas
            .as_ref()
            .is_some_and(|c| c.document.visibility_state() == web_sys::VisibilityState::Hidden)
        {
            if let Err(error) = self.web_suspend() {
                self.record_primary_failure(error);
            }
            return;
        }
        if let Some(id) = self.platform_windows.keys().next().copied()
            && let Err(error) = self
                .sync_web_focus(id)
                .and_then(|()| self.sync_cursor_grab_feedback())
        {
            self.record_primary_failure(error);
        }
    }

    fn suspended(&mut self, _event_loop: &ActiveEventLoop) {
        if let Err(error) = self.web_suspend() {
            self.record_primary_failure(error);
        }
    }

    fn window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        native_id: WinitWindowId,
        event: WinitWindowEvent,
    ) {
        let Some(id) = self.nara_windows_by_winit.get(&native_id).copied() else {
            return;
        };
        let result = match event {
            WinitWindowEvent::Destroyed => self
                .handle_destroyed_window(native_id, Instant::now())
                .map(|_| ()),
            // The DOM bridge treats the canvas and its IME editor as one focus endpoint.
            WinitWindowEvent::Focused(_) => Ok(()),
            event if self.is_healthy_live() && self.native_resumed => {
                self.handle_web_window_event(id, event)
            }
            _ => Ok(()),
        };
        if let Err(error) = result {
            self.record_primary_failure(error);
        }
    }

    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        device_id: WinitDeviceId,
        event: WinitDeviceEvent,
    ) {
        if matches!(event, WinitDeviceEvent::Removed)
            && let Err(error) = self.disconnect_device(device_id)
        {
            self.record_primary_failure(error);
            return;
        }
        if let WinitDeviceEvent::MouseMotion { delta: (dx, dy) } = event
            && let Err(error) = self.handle_device_mouse_motion(dx, dy)
        {
            self.record_primary_failure(error);
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: WinitUserEvent) {
        match event {
            WinitUserEvent::MaintenanceWake(id) => {
                self.handle_maintenance_wake(id);
            }
            WinitUserEvent::WebInput(id, WebInput::Activity(active))
                if self.is_healthy_live() && self.platform_windows.contains_key(&id) =>
            {
                let result = if active {
                    self.web_visibility(crate::PlatformLifecycleEvent::EnteringForeground)
                        .and_then(|()| self.set_activity(true))
                        .and_then(|()| self.sync_web_focus(id))
                        .and_then(|()| self.refresh_web_viewport(id))
                        .and_then(|()| self.sync_window_ime())
                } else {
                    self.web_suspend()
                };
                if let Err(error) = result {
                    self.record_primary_failure(error);
                }
            }
            WinitUserEvent::WebInput(id, input)
                if self.native_resumed
                    && self.is_healthy_live()
                    && self.platform_windows.contains_key(&id) =>
            {
                if let Err(error) = self.apply_web_input(id, input) {
                    self.record_primary_failure(error);
                }
            }
            WinitUserEvent::WebInput(..) => (),
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        if !mem::replace(&mut self.web_initialized, true) {
            // Winit installs page listeners after dispatching its first synchronous boundary.
            // Let spawn_app return before asking it to tear the loop down on startup failure.
            let initial_flow = if self.is_healthy_live() {
                self.request_web_redraw();
                ControlFlow::Wait
            } else {
                ControlFlow::WaitUntil(now)
            };
            event_loop.set_control_flow(initial_flow);
            return;
        }
        self.service_web_boundary(now);
        if self.shutdown == WinitShutdownState::Complete || self.retirement_drive_incomplete(now) {
            if let Some(error) = self.failure() {
                report_web_error(&error.to_string());
            }
            event_loop.exit();
        } else if self.shutdown.is_started() {
            event_loop.set_control_flow(ControlFlow::WaitUntil(self.retirement_wake(now)));
        } else if self.native_resumed {
            // Winit web Poll uses task scheduling. Its redraw requests are paced by the browser's
            // animation frame callback, while maintenance wakes can still run independently.
            self.request_web_redraw();
            event_loop.set_control_flow(
                self.presentation_next_wake
                    .map_or(ControlFlow::Wait, ControlFlow::WaitUntil),
            );
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        if !self.shutdown.is_started() {
            // On page unload there is only a synchronous callback. Fence new input and give the
            // runtime and presentation one close boundary before the browser discards the page.
            self.begin_shutdown_transition(Instant::now());
        }
    }
}

fn canvas_id() -> String {
    Reflect::get(&js_sys::global(), &JsValue::from_str("__nara_boot"))
        .and_then(|boot| Reflect::get(&boot, &JsValue::from_str("canvasId")))
        .ok()
        .and_then(|id| id.as_string())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| DEFAULT_CANVAS_ID.to_owned())
}

/// Reports a fatal startup or runtime error to the host page, if it installed an error hook.
pub fn report_web_error(message: &str) {
    let global = js_sys::global();
    if let Ok(value) = Reflect::get(&global, &JsValue::from_str("__nara_on_error"))
        && let Some(hook) = value.dyn_ref::<Function>()
    {
        let _ = hook.call1(&global, &JsValue::from_str(message));
    }
}

fn is_active_element(document: &Document, element: &Element) -> bool {
    document.active_element().as_ref() == Some(element)
}

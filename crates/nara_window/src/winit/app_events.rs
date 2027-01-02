mod window_events;

#[cfg(any(target_os = "ios", target_os = "android"))]
use crate::WindowResolution;
use std::sync::Arc;

use bevy_platform::time::Instant;
use nara_app::{AppRunError, RuntimeDriverScope, RuntimeInstance, RuntimeState};
use nara_ecs::{Entity, Messages};
use nara_input::{
    ButtonTransitionPhase, InputEdge, InputEdgeKind, InputPointerId, InputSeatId, InputWindowEvent,
    InputWindowId, KeyCode, KeyboardContext,
};
#[cfg(not(target_arch = "wasm32"))]
use winit::{
    application::ApplicationHandler, event::DeviceEvent as WinitDeviceEvent,
    window::WindowId as WinitWindowId,
};
use winit::{
    event::{
        DeviceId as WinitDeviceId, ElementState, RawKeyEvent, WindowEvent as WinitWindowEvent,
    },
    event_loop::ActiveEventLoop,
};

use crate::{
    Window, WindowEvent, WindowId, WindowResizeSync,
    backend::{WindowHandleProvider, WindowTargetError},
    push_window_driver_event,
};

#[cfg(all(test, target_os = "windows"))]
use super::native_tests;
use super::{
    WinitApp, WinitShutdownState, convert_physical_key,
    window_controls::{self, NativeWindowControls},
    with_runtime_driver_scope,
};
#[cfg(not(target_arch = "wasm32"))]
use super::{WinitUserEvent, event_loop::apply_event_loop_directive, window_mode};

pub(super) enum KeyEventDisposition {
    Suppressed,
    Deliver { paired_key: Option<KeyCode> },
}

impl WinitApp {
    pub(super) fn platform_window_has_focus(&self, id: WindowId) -> Option<bool> {
        #[cfg(target_arch = "wasm32")]
        {
            self.platform_windows
                .contains_key(&id)
                .then(|| {
                    self.web_canvas
                        .as_ref()
                        .and_then(super::web::WebCanvas::is_focused)
                })
                .flatten()
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            #[cfg(test)]
            if let Some(&focused) = self.test_platform_focus.get(&id) {
                return Some(focused);
            }
            self.platform_windows.get(&id).map(|w| w.has_focus())
        }
    }

    pub(super) fn submit_input(
        &mut self,
        window_id: WindowId,
        kind: InputEdgeKind,
    ) -> Result<bool, AppRunError> {
        self.submit_input_edge(window_input(window_id, kind))
    }

    pub(super) fn submit_input_edge(&mut self, edge: InputEdge) -> Result<bool, AppRunError> {
        if !self.input_installed() {
            return Ok(false);
        }
        self.with_driver_scope(|scope| Ok::<_, std::convert::Infallible>(write_input(scope, edge)))
    }

    pub(super) fn set_native_resumed(&mut self, resumed: bool) {
        #[cfg(not(target_arch = "wasm32"))]
        if !resumed && self.native_resumed {
            if let Err(error) = self.suspend_native(Instant::now()) {
                self.record_primary_failure(error);
            }
            return;
        }
        if let Err(error) = self.set_activity(resumed) {
            self.record_primary_failure(error);
        }
    }

    pub(super) fn set_activity(&mut self, resumed: bool) -> Result<(), AppRunError> {
        use crate::PlatformLifecycleEvent as Activity;
        if self.shutdown.is_started() || self.native_resumed == resumed {
            return Ok(());
        }
        #[cfg(not(target_arch = "wasm32"))]
        if resumed {
            self.surface_authority
                .resume_surfaces()
                .map_err(window_target_registration_error)?;
        }
        self.native_resumed = resumed;
        let now = Instant::now();
        if resumed {
            self.last_frame = now;
            if let Some(at) = self.suspended_at.take() {
                self.runtime
                    .resume_simulation(now.saturating_duration_since(at))
                    .map_err(|e| AppRunError::runner(e.to_string()))?;
            }
        } else {
            self.suspended_at = Some(now);
            self.runtime
                .suspend_simulation()
                .map_err(|e| AppRunError::runner(e.to_string()))?;
            let mut ids = self.owned_window_ids.clone();
            ids.extend(self.input_windows.keys().copied());
            for id in &ids {
                self.revoke_input(
                    *id,
                    crate::InputRevocation::new(
                        crate::InputRevocationReason::ApplicationSuspend,
                        false,
                    ),
                )?;
            }
            self.submit_input(
                ids.first().copied().unwrap_or(WindowId::PRIMARY),
                InputEdgeKind::Window(InputWindowEvent::ApplicationSuspended),
            )?;
        }
        for &id in &self.owned_window_ids {
            #[cfg(target_arch = "wasm32")]
            self.backend_windows.set_surface_available(id, resumed);
            #[cfg(not(target_arch = "wasm32"))]
            if let Some(host) = self
                .runtime
                .world()
                .get_non_send::<crate::accessibility::Host>()
            {
                host.0.resumed(id, resumed);
            }
        }
        if resumed {
            let focus: Vec<_> = self
                .input_windows
                .keys()
                .copied()
                .filter_map(|id| {
                    let focused = self.platform_window_has_focus(id)?;
                    let needs_reconcile = self.is_window_focused(id) != focused
                        || self
                            .input_windows
                            .get(&id)
                            .is_some_and(|input| input.published_focused != Some(focused));
                    needs_reconcile.then_some((id, focused))
                })
                .collect();
            for (id, focused) in focus {
                self.update_window_focus(id, focused)?;
            }
        }
        if self
            .runtime
            .world()
            .contains_resource::<crate::PlatformServiceState>()
        {
            self.with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    crate::push_platform_lifecycle_event(
                        world,
                        if resumed {
                            Activity::Resumed
                        } else {
                            Activity::Suspended
                        },
                    )
                })
            })?;
        }
        self.paused_frame_complete = false;
        self.frame_requested = resumed;
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn suspend_native(&mut self, now: Instant) -> Result<(), AppRunError> {
        if !self.native_resumed && self.backend_windows.verify_suspended().is_ok() {
            return Ok(());
        }
        self.surface_authority
            .suspend_surfaces(self.runtime.world().get_resource());
        let input = self.update_suspended_input();
        self.native_resumed = false;
        self.frame_requested = false;
        self.presentation_next_wake = None;
        let result = self
            .presentation
            .suspend(&mut self.runtime, &self.backend_windows, now);
        let audit = self.backend_windows.verify_suspended().map_err(|error| {
            // A driver that returned with outstanding owners cannot be reused.
            // Its RAII fallback must finish before we return control to the OS.
            self.presentation = Box::new(super::event_loop::NoPresentationDriver);
            let status = if self.backend_windows.verify_suspended().is_ok() {
                "released on driver drop"
            } else {
                "still outstanding after driver drop"
            };
            AppRunError::runner(format!("suspend retirement failed ({status}): {error}"))
        });
        [input, result, audit]
            .into_iter()
            .filter_map(Result::err)
            .reduce(AppRunError::runner_teardown)
            .map_or(Ok(()), Err)
    }

    pub(super) fn update_suspended_input(&mut self) -> Result<(), AppRunError> {
        self.set_activity(false)?;
        self.sync_surface_input()?;
        self.sync_window_ime()
    }

    pub(super) fn create_primary_window(
        &mut self,
        event_loop: &ActiveEventLoop,
    ) -> Result<(), AppRunError> {
        if self.shutdown.is_started() || !self.platform_windows.is_empty() {
            return Ok(());
        }

        let (entity, window) = configured_window_target(&self.runtime)?;
        let window_id = window.id;
        if self.backend_windows.is_registered(window_id) {
            return Err(window_target_registration_error(
                WindowTargetError::DuplicateWindow { window_id },
            ));
        }
        let attributes = window_controls::window_attributes(window, self.initial_visibility);
        #[cfg(not(target_arch = "wasm32"))]
        let (attributes, deferred_fullscreen) = {
            let fullscreen = window_mode::initial_fullscreen(window, event_loop.primary_monitor())?;
            let (initial, deferred) = if self.initial_visibility {
                (fullscreen, None)
            } else {
                (None, fullscreen)
            };
            (attributes.with_fullscreen(initial), deferred)
        };
        #[cfg(target_arch = "wasm32")]
        let (attributes, deferred_fullscreen) = (
            self.web_canvas
                .as_ref()
                .ok_or_else(|| AppRunError::runner("browser canvas is missing"))?
                .window_attributes(attributes),
            None,
        );

        let platform_window = event_loop.create_window(attributes).map_err(|error| {
            AppRunError::runner(format!("failed to create native window: {error}"))
        })?;
        let platform_window = Arc::new(platform_window);
        // Retain every created native target even if a subsequent registration or input operation
        // fails. Its mapping survives until the actual Destroyed callback on this pump.
        self.nara_windows_by_winit
            .insert(platform_window.id(), window_id);
        self.platform_windows
            .insert(window_id, platform_window.clone());
        self.window_controls = Some(NativeWindowControls::new(
            window,
            entity,
            deferred_fullscreen,
            crate::sanitize_scale_factor(platform_window.scale_factor()),
        ));
        let resize_sync = WindowResizeSync::new(window);
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        let initial_resolution = window.resolution;
        #[cfg(any(target_os = "ios", target_os = "android"))]
        let initial_resolution = {
            let size = platform_window.outer_size();
            let resolution = WindowResolution::new(size.width, size.height)
                .with_scale_factor(crate::sanitize_scale_factor(platform_window.scale_factor()));
            self.mobile_geometry(window_id, resolution, None)
        };
        self.backend_windows
            .insert_with_resolution(
                window_id,
                WindowHandleProvider::new(platform_window.clone()),
                initial_resolution,
            )
            .map_err(window_target_registration_error)?;
        self.owned_window_ids.insert(window_id);
        self.with_driver_scope(|scope| {
            scope.with_world_mut(|world| world.insert_resource(resize_sync));
            push_window_driver_event(scope, WindowEvent::Created { window_id })
        })?;
        self.refresh_monitors(window_id)?;
        #[cfg(target_arch = "wasm32")]
        self.attach_web_input(window_id, &platform_window)?;
        #[cfg(not(target_arch = "wasm32"))]
        {
            if let Some(host) = self
                .runtime
                .world()
                .get_non_send::<crate::accessibility::Host>()
            {
                let weak = Arc::downgrade(&platform_window);
                self.accessibility_windows.insert(window_id);
                host.0.created(
                    window_id,
                    platform_window.as_ref(),
                    Box::new(move || {
                        if let Some(window) = weak.upgrade() {
                            window.request_redraw();
                        }
                    }),
                );
                host.0.resumed(window_id, self.native_resumed);
            }
            self.apply_focus_driver_event(window_id, platform_window.has_focus())?;
            #[cfg(any(target_os = "ios", target_os = "android"))]
            self.publish_resize_from(window_id, initial_resolution, None)?;
            #[cfg(not(any(target_os = "ios", target_os = "android")))]
            self.handle_mapped_window_event(
                window_id,
                WinitWindowEvent::Resized(platform_window.inner_size()),
            )?;
        }

        self.sync_window_controls()
    }

    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) fn apply_physical_keyboard_driver_event(
        &mut self,
        event: RawKeyEvent,
        repeat: bool,
    ) -> Result<bool, AppRunError> {
        self.apply_keyboard_event_with_origin(WindowId::PRIMARY, event, repeat, false, false)
            .map(|accepted| accepted.is_some())
    }

    pub(super) fn apply_window_keyboard_event(
        &mut self,
        window_id: WindowId,
        device_id: Option<WinitDeviceId>,
        event: RawKeyEvent,
        repeat: bool,
        is_synthetic: bool,
        alt_graph: bool,
    ) -> Result<KeyEventDisposition, AppRunError> {
        if !self.shutdown.is_started()
            && event.physical_key
                == winit::keyboard::PhysicalKey::Code(winit::keyboard::KeyCode::Escape)
            && event.state == ElementState::Pressed
            && !is_synthetic
            && !repeat
            && self.accepts_focused_input(window_id)
        {
            self.release_pointer_capture(window_id)?;
        }
        if !self.shutdown.is_started()
            && !is_synthetic
            && !(repeat && event.state == ElementState::Pressed)
            && self.accepts_focused_input(window_id)
            && let Some(key) = convert_physical_key(event.physical_key)
            && !self
                .window_input_state(window_id)
                .key_transition(device_id, key, event.state)
        {
            return Ok(KeyEventDisposition::Suppressed);
        }
        let paired_key = self.apply_keyboard_event_with_origin(
            window_id,
            event,
            repeat,
            is_synthetic,
            alt_graph,
        )?;
        Ok(KeyEventDisposition::Deliver { paired_key })
    }

    pub(super) fn apply_keyboard_event_with_origin(
        &mut self,
        window_id: WindowId,
        event: RawKeyEvent,
        repeat: bool,
        is_synthetic: bool,
        alt_graph: bool,
    ) -> Result<Option<KeyCode>, AppRunError> {
        if self.shutdown.is_started()
            || !self.accepts_focused_input(window_id)
            || is_synthetic
            || (repeat && event.state == ElementState::Pressed)
        {
            return Ok(None);
        }
        let Some(key) = convert_physical_key(event.physical_key) else {
            return Ok(None);
        };
        // Keyboard-only windows also need a baseline for loss and resize detection.
        self.window_input_state(window_id);
        let mut edge = window_input(
            window_id,
            InputEdgeKind::Key {
                key,
                phase: button_phase(event.state),
            },
        );
        if alt_graph {
            edge = edge.with_keyboard_context(KeyboardContext::AltGraph);
        }
        Ok(self.submit_input_edge(edge)?.then_some(key))
    }

    pub(super) fn apply_focus_driver_event(
        &mut self,
        window_id: WindowId,
        focused: bool,
    ) -> Result<(), AppRunError> {
        if focused {
            let previous: Vec<_> = self
                .input_windows
                .iter()
                .filter_map(|(&id, input)| {
                    (id != window_id && input.lifecycle.is_focused()).then_some(id)
                })
                .collect();
            for id in previous {
                self.update_window_focus(id, false)?;
            }
        }
        self.update_window_focus(window_id, focused)?;
        self.sync_window_ime()
    }

    fn update_window_focus(
        &mut self,
        window_id: WindowId,
        focused: bool,
    ) -> Result<(), AppRunError> {
        if !focused {
            self.revoke_input(
                window_id,
                crate::InputRevocation::new(crate::InputRevocationReason::WindowBlur, false),
            )?;
        }
        let input = self.window_input_state(window_id);
        input.lifecycle.set_focused(focused);
        input.published_focused = Some(focused);
        if !focused || !self.window_close_pending(window_id) {
            self.submit_input(
                window_id,
                InputEdgeKind::Window(InputWindowEvent::Focused(focused)),
            )?;
        }
        self.with_driver_scope(|scope| {
            push_window_driver_event(scope, WindowEvent::Focused { window_id, focused })
        })
    }

    pub(crate) fn handle_device_mouse_motion(
        &mut self,
        dx: f64,
        dy: f64,
    ) -> Result<(), AppRunError> {
        if !self.is_healthy_live() || !self.native_resumed {
            return Ok(());
        }
        let delta = nara_core::Vec2::new(dx as f32, dy as f32);
        if !delta.is_finite() || delta == nara_core::Vec2::ZERO {
            return Ok(());
        }
        let Some(window_id) = self
            .owned_window_ids
            .iter()
            .copied()
            .find(|&id| self.accepts_device_input(id))
        else {
            return Ok(());
        };
        self.frame_requested |= self.accepts_frame_requests();
        self.submit_input(
            window_id,
            InputEdgeKind::MouseMotion {
                pointer: InputPointerId::PRIMARY,
                delta,
            },
        )?;
        Ok(())
    }

    pub(super) fn input_installed(&self) -> bool {
        self.runtime
            .world()
            .contains_resource::<Messages<InputEdge>>()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn deliver_memory_warning(&mut self, at: Instant) -> Result<(), AppRunError> {
        if self.is_healthy_live() {
            self.with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    crate::platform_services::native_memory_warning(world, at)
                })
            })?;
        }
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn fail(&mut self, event_loop: &ActiveEventLoop, error: AppRunError) {
        self.record_primary_failure(error);
        self.begin_shutdown(event_loop);
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn begin_shutdown(&mut self, event_loop: &ActiveEventLoop) {
        let directive = self.begin_shutdown_transition(Instant::now());
        apply_event_loop_directive(event_loop, directive, self.os_owned);
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl ApplicationHandler<WinitUserEvent> for WinitApp {
    fn new_events(&mut self, event_loop: &ActiveEventLoop, _cause: winit::event::StartCause) {
        // A reused physical loop may already be resumed and will not emit another Resumed.
        // Attach the logical App inside the current native callback without fabricating one.
        if self.native_resumed
            && let Err(error) = self.create_primary_window(event_loop)
        {
            self.fail(event_loop, error);
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.shutdown.is_started() {
            return;
        }
        self.set_native_resumed(true);
        if self.primary_failure.is_some() {
            self.begin_shutdown(event_loop);
            return;
        }
        let result = if let Some(window_id) = self.platform_windows.keys().next().copied() {
            self.refresh_monitors(window_id)
        } else {
            self.create_primary_window(event_loop)
        };
        if let Err(error) = result.and_then(|()| self.sync_window_ime()) {
            self.fail(event_loop, error);
        }
    }

    fn memory_warning(&mut self, event_loop: &ActiveEventLoop) {
        if let Err(error) = self.deliver_memory_warning(Instant::now()) {
            self.fail(event_loop, error);
        }
    }

    fn suspended(&mut self, event_loop: &ActiveEventLoop) {
        if let Err(error) = self.suspend_native(Instant::now()) {
            self.fail(event_loop, error);
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WinitWindowId,
        event: WinitWindowEvent,
    ) {
        if let Err(error) = self.handle_window_event(event_loop, window_id, event) {
            self.fail(event_loop, error);
        }
    }

    fn device_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        device_id: WinitDeviceId,
        event: WinitDeviceEvent,
    ) {
        #[cfg(target_os = "windows")]
        if let WinitDeviceEvent::Key(raw) = &event
            && let Some(key) = convert_physical_key(raw.physical_key)
            && let Err(error) = self.raw_keyboard(device_id, key, raw.state)
        {
            self.fail(event_loop, error);
            return;
        }
        if matches!(event, WinitDeviceEvent::Removed)
            && let Err(error) = self.disconnect_device(device_id)
        {
            self.fail(event_loop, error);
            return;
        }
        if let WinitDeviceEvent::MouseMotion { delta: (dx, dy) } = event
            && let Err(error) = self.handle_device_mouse_motion(dx, dy)
        {
            self.fail(event_loop, error);
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: WinitUserEvent) {
        match event {
            WinitUserEvent::MaintenanceWake(wake_id) => {
                self.handle_maintenance_wake(wake_id);
            }
            #[cfg(all(test, target_os = "windows"))]
            WinitUserEvent::NativeTest(event) => {
                native_tests::handle_event(self, _event_loop, event)
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // Android Winit consumes ContentRectChanged without a WindowEvent. Sample
        // at the native boundary even in Wait mode, publishing only changed geometry.
        #[cfg(any(target_os = "android", target_os = "ios"))]
        if self.native_resumed
            && self.is_healthy_live()
            && let Some(id) = self.window_controls.as_ref().map(|controls| controls.id)
            && let Some(native) = self.platform_windows.get(&id)
            && let Err(error) = self.handle_window_resize(id, native.outer_size())
        {
            self.fail(event_loop, error);
            return;
        }
        let directive = self.about_to_wait_transition(Instant::now());
        apply_event_loop_directive(event_loop, directive, self.os_owned);
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        if self.os_owned {
            self.finish_os_shutdown();
        }
    }
}

pub(super) fn window_target_registration_error(error: WindowTargetError) -> AppRunError {
    AppRunError::runner(format!("could not register native window target: {error}"))
}

pub(super) fn window_event_requests_frame(event: &WinitWindowEvent) -> bool {
    matches!(
        event,
        WinitWindowEvent::CloseRequested
            | WinitWindowEvent::Resized(_)
            | WinitWindowEvent::Occluded(_)
            | WinitWindowEvent::Focused(_)
            | WinitWindowEvent::ScaleFactorChanged { .. }
            | WinitWindowEvent::RedrawRequested
            | WinitWindowEvent::KeyboardInput { .. }
            | WinitWindowEvent::Ime(_)
            | WinitWindowEvent::MouseInput { .. }
            | WinitWindowEvent::MouseWheel { .. }
            | WinitWindowEvent::Touch(_)
            | WinitWindowEvent::CursorMoved { .. }
            | WinitWindowEvent::CursorLeft { .. }
    )
}

pub(super) fn should_process_window_event_during_shutdown(
    shutdown: WinitShutdownState,
    event: &WinitWindowEvent,
) -> bool {
    !shutdown.is_started() || matches!(event, WinitWindowEvent::Destroyed)
}

pub(super) fn button_phase(state: ElementState) -> ButtonTransitionPhase {
    match state {
        ElementState::Pressed => ButtonTransitionPhase::Pressed,
        ElementState::Released => ButtonTransitionPhase::Released,
    }
}

pub(super) fn window_input(window: WindowId, kind: InputEdgeKind) -> InputEdge {
    InputEdge::new(InputWindowId::new(window.get()), InputSeatId::PRIMARY, kind)
}

fn write_input(scope: &mut RuntimeDriverScope<'_>, edge: InputEdge) -> bool {
    scope.with_world_mut(|world| world.write_message(edge).is_some())
}

pub(super) fn retire_runtime_input(
    runtime: &mut RuntimeInstance,
    owned_window_ids: &[WindowId],
) -> Result<(), AppRunError> {
    if runtime.state() != RuntimeState::Stopped
        && runtime.world().contains_resource::<Messages<InputEdge>>()
    {
        with_runtime_driver_scope(runtime, |scope| {
            for window_id in owned_window_ids.iter().copied() {
                write_input(
                    scope,
                    window_input(
                        window_id,
                        InputEdgeKind::Window(InputWindowEvent::SurfaceRetired),
                    ),
                );
            }
            Ok::<_, std::convert::Infallible>(())
        })?;
    }
    Ok(())
}

pub(super) fn configured_window_target(
    runtime: &RuntimeInstance,
) -> Result<(Entity, &Window), AppRunError> {
    let mut windows = runtime
        .world()
        .iter_entities()
        .filter_map(|entity| entity.get::<Window>().map(|window| (entity.id(), window)));
    let Some(window) = windows.next() else {
        return Err(AppRunError::runner(
            "managed runtime has no configured window target",
        ));
    };
    if windows.next().is_some() {
        return Err(AppRunError::runner(
            "managed runtime has more than one configured window target",
        ));
    }
    Ok(window)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
pub(super) fn configured_primary_window(runtime: &RuntimeInstance) -> Result<Window, AppRunError> {
    configured_window_target(runtime).map(|(_, window)| window.clone())
}

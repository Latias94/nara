//! Map platform callbacks to window state, logical input and file-drop messages.

#[cfg(not(target_arch = "wasm32"))]
use super::{ActiveEventLoop, Instant, WinitWindowId, apply_event_loop_directive};
use super::{should_process_window_event_during_shutdown, window_event_requests_frame};
use crate::winit::{WinitApp, convert_mouse_button, convert_physical_key, input_events};
use crate::{
    FileDropEvent, Window, WindowEvent, WindowId, WindowResizeSync, WindowResolution,
    push_window_driver_event, sanitize_scale_factor,
};
use nara_app::{AppRunError, RuntimeState, RuntimeWorldAccessError};
use nara_ecs::Messages;
use nara_input::{InputEdgeKind, InputPointerId, InputWindowEvent};
use winit::{
    dpi::PhysicalSize,
    event::{ElementState, RawKeyEvent, WindowEvent as WinitWindowEvent},
    keyboard::{Key, NamedKey},
};

impl WinitApp {
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn handle_window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        winit_window_id: WinitWindowId,
        event: WinitWindowEvent,
    ) -> Result<(), AppRunError> {
        if self.nara_windows_by_winit.contains_key(&winit_window_id) {
            self.paused_frame_complete = false;
        }
        if matches!(&event, WinitWindowEvent::Destroyed) {
            let directive = self.handle_destroyed_window(winit_window_id, Instant::now())?;
            apply_event_loop_directive(event_loop, directive, self.os_owned);
            return Ok(());
        }
        let Some(window_id) = self.nara_windows_by_winit.get(&winit_window_id).copied() else {
            return Ok(());
        };
        self.handle_mapped_window_event(window_id, event)
    }

    pub(in crate::winit) fn handle_mapped_window_event(
        &mut self,
        window_id: WindowId,
        event: WinitWindowEvent,
    ) -> Result<(), AppRunError> {
        if !should_process_window_event_during_shutdown(self.shutdown, &event) {
            return Ok(());
        }
        let accepts_frames = self.accepts_frame_requests();
        if !accepts_frames && matches!(&event, WinitWindowEvent::RedrawRequested) {
            return Ok(());
        }
        self.frame_requested |= accepts_frames
            && (window_event_requests_frame(&event)
                || self.runtime.state() == RuntimeState::Paused);
        let ime_geometry_changed = matches!(
            &event,
            WinitWindowEvent::Moved(_)
                | WinitWindowEvent::Resized(_)
                | WinitWindowEvent::ScaleFactorChanged { .. }
                | WinitWindowEvent::Ime(winit::event::Ime::Enabled)
        );
        match event {
            WinitWindowEvent::CloseRequested => {
                self.cancel_pointer_capture(window_id)?;
                self.invalidate_ime_composition(window_id)?;
                if let Some(controls) = self.window_controls.as_mut()
                    && controls.id == window_id
                {
                    controls.close_pending = true;
                    self.sync_window_ime()?;
                }
                self.submit_input(
                    window_id,
                    InputEdgeKind::Window(InputWindowEvent::CloseRequested),
                )?;
                self.with_driver_scope(|scope| {
                    push_window_driver_event(scope, WindowEvent::CloseRequested { window_id })
                })?;
            }
            WinitWindowEvent::Resized(size) => {
                self.handle_window_resize(window_id, size)?;
            }
            WinitWindowEvent::Moved(_) => self.refresh_monitors(window_id)?,
            WinitWindowEvent::Focused(focused) => {
                self.apply_focus_driver_event(window_id, focused)?;
            }
            WinitWindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                let scale_factor = sanitize_scale_factor(scale_factor);
                let previous = self.backend_windows.surface_lifecycle(window_id);
                self.with_driver_scope(|scope| {
                    push_window_driver_event(
                        scope,
                        WindowEvent::ScaleFactorChanged {
                            window_id,
                            scale_factor,
                        },
                    )
                })?;
                self.sync_surface_input()?;
                if previous.is_none_or(|state| state.resolution.scale_factor != scale_factor) {
                    self.submit_input(
                        window_id,
                        InputEdgeKind::Window(InputWindowEvent::ScaleFactorChanged {
                            scale_factor,
                        }),
                    )?;
                }
                self.refresh_monitors(window_id)?;
            }
            WinitWindowEvent::HoveredFile(path) => {
                self.publish_file_drop(FileDropEvent::Hovered {
                    window: window_id,
                    path,
                })?;
            }
            WinitWindowEvent::DroppedFile(path) => {
                self.publish_file_drop(FileDropEvent::Dropped {
                    window: window_id,
                    path,
                })?;
            }
            WinitWindowEvent::HoveredFileCancelled => {
                self.publish_file_drop(FileDropEvent::Cancelled { window: window_id })?;
            }
            WinitWindowEvent::Occluded(occluded) => {
                self.with_driver_scope(|scope| {
                    push_window_driver_event(
                        scope,
                        WindowEvent::Occluded {
                            window_id,
                            occluded,
                        },
                    )
                })?;
                self.sync_surface_input()?;
                self.sync_window_ime()?;
            }
            WinitWindowEvent::RedrawRequested => {
                self.with_driver_scope(|scope| {
                    push_window_driver_event(scope, WindowEvent::RedrawRequested { window_id })
                })?;
            }
            WinitWindowEvent::KeyboardInput {
                device_id,
                event,
                is_synthetic,
                ..
            } => {
                if event.physical_key
                    == winit::keyboard::PhysicalKey::Code(winit::keyboard::KeyCode::Escape)
                    && event.state == ElementState::Pressed
                    && !is_synthetic
                {
                    self.cancel_pointer_capture(window_id)?;
                }
                if !is_synthetic
                    && !event.repeat
                    && self.accepts_focused_input(window_id)
                    && let Some(key) = convert_physical_key(event.physical_key)
                    && !self.window_input_state(window_id).key_transition(
                        device_id,
                        key,
                        event.state,
                    )
                {
                    return Ok(());
                }
                let paired_key = self.apply_keyboard_event_with_origin(
                    window_id,
                    RawKeyEvent {
                        physical_key: event.physical_key,
                        state: event.state,
                    },
                    event.repeat,
                    is_synthetic,
                    event.logical_key == Key::Named(NamedKey::AltGraph),
                )?;
                self.apply_text_input(
                    window_id,
                    event.state,
                    event.text.as_deref(),
                    is_synthetic,
                    paired_key,
                )?;
            }
            event @ (WinitWindowEvent::Ime(_)
            | WinitWindowEvent::MouseWheel { .. }
            | WinitWindowEvent::Touch(_)) => {
                self.apply_native_device_event(window_id, event)?;
            }
            WinitWindowEvent::MouseInput {
                state,
                button,
                device_id,
            } => {
                self.apply_mouse_button(window_id, device_id, convert_mouse_button(button), state)?;
            }
            WinitWindowEvent::CursorMoved { position, .. } => {
                let scale_factor = self
                    .platform_windows
                    .get(&window_id)
                    .map_or(1.0, |window| window.scale_factor());
                let position = input_events::logical_position(position, scale_factor);
                if !position.is_finite() {
                    return Ok(());
                }
                self.submit_input(
                    window_id,
                    InputEdgeKind::PointerMoved {
                        pointer: InputPointerId::PRIMARY,
                        position,
                    },
                )?;
            }
            WinitWindowEvent::CursorEntered { .. } => {
                self.window_input_state(window_id).note_cursor_entered();
            }
            WinitWindowEvent::CursorLeft { .. } => {
                let input = self.window_input_state(window_id);
                if input.lifecycle.capture().is_none() {
                    self.submit_input(
                        window_id,
                        InputEdgeKind::PointerLeft {
                            pointer: InputPointerId::PRIMARY,
                        },
                    )?;
                } else {
                    input.note_cursor_left();
                }
            }
            _ => {}
        }

        if ime_geometry_changed
            && let Some(controls) = self.window_controls.as_mut()
            && controls.id == window_id
        {
            controls.invalidate_ime_area();
            self.sync_window_ime()?;
        }
        Ok(())
    }

    #[cfg(any(target_os = "android", target_os = "ios"))]
    pub(in crate::winit) fn mobile_geometry(
        &mut self,
        id: WindowId,
        resolution: WindowResolution,
        requested: Option<crate::WindowSafeAreaInsets>,
    ) -> WindowResolution {
        let Some(controls) = self
            .window_controls
            .as_mut()
            .filter(|controls| controls.id == id)
        else {
            return resolution;
        };
        if let Some(padding) = requested {
            controls.padding = padding;
        }
        let system = &mut controls.last_system_safe_area;
        if let Some(window) = self.platform_windows.get(&id) {
            #[cfg(target_os = "android")]
            {
                use winit::platform::android::WindowExtAndroid;
                let rect = window.content_rect();
                system.android(resolution, [rect.left, rect.top, rect.right, rect.bottom]);
            }
            #[cfg(target_os = "ios")]
            if let (Ok(outer), Ok(inner)) = (window.outer_position(), window.inner_position()) {
                system.ios(
                    resolution.physical_extent(),
                    outer.into(),
                    window.inner_size().into(),
                    inner.into(),
                );
            }
        }
        system.apply(resolution, controls.padding)
    }

    pub(in crate::winit) fn handle_window_resize(
        &mut self,
        window_id: WindowId,
        size: PhysicalSize<u32>,
    ) -> Result<WindowResolution, AppRunError> {
        let scale_factor = self
            .platform_windows
            .get(&window_id)
            .map_or(1.0, |window| window.scale_factor());
        #[cfg(target_os = "ios")]
        let size = self
            .platform_windows
            .get(&window_id)
            .map_or(size, |window| window.outer_size());
        let resolution = WindowResolution::new(size.width, size.height)
            .with_scale_factor(crate::sanitize_scale_factor(scale_factor));
        let world = self.runtime.world();
        let window = match self.window_controls.as_ref().filter(|c| c.id == window_id) {
            Some(controls) => controls.window(world).map(|(_, window)| window),
            None => world
                .iter_entities()
                .filter_map(|entity| entity.get::<Window>())
                .find(|window| window.id == window_id),
        };
        let requested = window.and_then(|window| {
            world
                .get_resource::<WindowResizeSync>()?
                .requested_insets(window)
        });
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let insets = requested
            .or_else(|| {
                self.backend_windows
                    .surface_lifecycle(window_id)
                    .map(|state| state.resolution.safe_area_insets)
            })
            .or_else(|| window.map(|window| window.resolution.safe_area_insets))
            .filter(|insets| insets.is_valid())
            .unwrap_or_default();
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let resolution = resolution.with_safe_area_insets(insets);
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let resolution = self.mobile_geometry(window_id, resolution, requested);
        #[cfg(any(target_os = "android", target_os = "ios"))]
        if self
            .backend_windows
            .surface_lifecycle(window_id)
            .is_some_and(|s| s.resolution == resolution)
        {
            return Ok(resolution);
        }
        self.publish_window_resize(window_id, resolution)?;
        Ok(resolution)
    }

    pub(in crate::winit) fn publish_window_resize(
        &mut self,
        window_id: WindowId,
        resolution: WindowResolution,
    ) -> Result<(), AppRunError> {
        let previous = self
            .backend_windows
            .surface_lifecycle(window_id)
            .map(|state| state.resolution);
        self.publish_resize_from(window_id, resolution, previous)
    }

    pub(super) fn publish_resize_from(
        &mut self,
        window_id: WindowId,
        resolution: WindowResolution,
        previous: Option<WindowResolution>,
    ) -> Result<(), AppRunError> {
        let resolution =
            resolution.with_scale_factor(crate::sanitize_scale_factor(resolution.scale_factor));
        let logical_size = nara_core::Vec2::new(
            (f64::from(resolution.physical_width) / resolution.scale_factor) as f32,
            (f64::from(resolution.physical_height) / resolution.scale_factor) as f32,
        );
        self.with_driver_scope(|scope| {
            push_window_driver_event(
                scope,
                WindowEvent::Resized {
                    window_id,
                    resolution,
                },
            )
        })?;
        #[cfg(not(target_arch = "wasm32"))]
        if !resolution.is_zero_sized() && previous.is_some_and(|size| size.is_zero_sized()) {
            self.with_driver_scope(|scope| {
                push_window_driver_event(
                    scope,
                    WindowEvent::Occluded {
                        window_id,
                        occluded: false,
                    },
                )
            })?;
        }
        self.sync_surface_input()?;
        if previous != Some(resolution) && logical_size.is_finite() {
            self.submit_input(
                window_id,
                InputEdgeKind::Window(InputWindowEvent::Resized { logical_size }),
            )?;
        }
        Ok(())
    }

    fn publish_file_drop(&mut self, event: FileDropEvent) -> Result<(), AppRunError> {
        if !self.is_healthy_live() || !self.native_resumed {
            return Ok(());
        }
        self.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                let mut messages = world.get_resource_mut::<Messages<FileDropEvent>>().ok_or(
                    RuntimeWorldAccessError::MissingResource {
                        type_name: std::any::type_name::<Messages<FileDropEvent>>(),
                    },
                )?;
                messages.write(event);
                Ok::<_, RuntimeWorldAccessError>(())
            })
        })
    }
}

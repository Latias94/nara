use nara_ecs::{Entity, World};
use nara_input::{InputCapture, InputWindowId};
use winit::{
    dpi::{LogicalPosition, LogicalSize, PhysicalSize},
    window::{CursorGrabMode as WinitCursorGrabMode, CursorIcon as WinitCursorIcon, Fullscreen},
};

use crate::{
    CursorGrabMode, CursorIcon, CursorOptions, Window, WindowCursorHint, WindowId, WindowImeClient,
    WindowImeRect, WindowImeState, WindowMode,
    backend::{PresentedWindowIme, WindowPresentationRequirement},
};

use super::{AppRunError, WinitApp, WinitWindow, window_mode};

/// Control state for the session's original target. Native ownership stays with the runner.
pub(super) struct NativeWindowControls {
    pub(super) id: WindowId,
    entity: Entity,
    pub(super) close_pending: bool,
    requested_mode: WindowMode,
    pending_mode: Option<ModeRequest>,
    cursor: CursorOptions,
    requested_grab: CursorGrabMode,
    applied_grab: CursorGrabMode,
    ime_allowed: Option<bool>,
    ime_area: Option<WindowImeRect>,
}

enum ModeRequest {
    Startup(Fullscreen),
    Live(PhysicalSize<u32>),
}

impl NativeWindowControls {
    pub(super) fn new(
        id: WindowId,
        entity: Entity,
        requested_mode: WindowMode,
        deferred_fullscreen: Option<Fullscreen>,
    ) -> Self {
        Self {
            id,
            entity,
            close_pending: false,
            requested_mode,
            pending_mode: deferred_fullscreen.map(ModeRequest::Startup),
            cursor: CursorOptions::default(),
            requested_grab: CursorGrabMode::None,
            applied_grab: CursorGrabMode::None,
            ime_allowed: None,
            ime_area: None,
        }
    }

    pub(super) fn invalidate_ime_area(&mut self) {
        self.ime_area = None;
    }

    fn window<'w>(&self, world: &'w World) -> Option<(Entity, &'w Window)> {
        if let Some(window) = world.get::<Window>(self.entity)
            && window.id == self.id
        {
            return Some((self.entity, window));
        }
        // The runtime can replace its ECS representation while the native target stays alive.
        world.iter_entities().find_map(|entity| {
            entity
                .get::<Window>()
                .filter(|window| window.id == self.id)
                .map(|window| (entity.id(), window))
        })
    }

    fn apply_ime(
        &mut self,
        native: &WinitWindow,
        allowed: bool,
        area: Option<WindowImeRect>,
    ) -> bool {
        let disabled = self.ime_allowed == Some(true) && !allowed;
        if self.ime_allowed != Some(allowed) {
            self.ime_allowed = Some(allowed);
            native.set_ime_allowed(allowed);
            #[cfg(target_os = "windows")]
            if !allowed {
                cancel_and_detach_win32_ime(native);
            }
        }
        let area = area.filter(|_| allowed);
        if self.ime_area != area {
            self.ime_area = area.filter(|area| valid_ime_area(*area, native.scale_factor()));
            if let Some(area) = self.ime_area {
                let [x, y] = area.position;
                let [width, height] = area.size;
                native.set_ime_cursor_area(
                    LogicalPosition::new(x, y),
                    LogicalSize::new(width, height),
                );
            }
        }
        disabled
    }
}

impl WinitApp {
    pub(super) fn sync_window_controls(&mut self) -> Result<(), AppRunError> {
        if !self.is_healthy_live() || !self.native_resumed {
            return Ok(());
        }
        let Some(id) = self.window_controls.as_ref().map(|controls| controls.id) else {
            return Ok(());
        };
        let focused = self.is_window_focused(id);
        let Some(controls) = self.window_controls.as_mut() else {
            return Ok(());
        };
        let Some(native) = self.platform_windows.get(&controls.id) else {
            return Ok(());
        };
        if !self.backend_windows.is_surface_target_active(controls.id) {
            return self.sync_window_ime();
        }

        let world = self.runtime.world();
        let target = controls.window(world);
        if let Some((entity, window)) = target {
            controls.entity = entity;
            if window.mode != controls.requested_mode {
                controls.requested_mode = window.mode;
                controls.pending_mode = Some(ModeRequest::Live(PhysicalSize::new(
                    window.resolution.physical_width,
                    window.resolution.physical_height,
                )));
            }
        }
        // A minimized Win32 window cannot update its fullscreen styles. Restoration wakes
        // the runner through the native resize or focus event.
        if self.initial_visibility
            && let Some(request) = controls
                .pending_mode
                .take_if(|_| native.is_minimized() != Some(true))
        {
            let fullscreen = match request {
                ModeRequest::Startup(fullscreen) => Some(fullscreen),
                ModeRequest::Live(extent) => {
                    window_mode::runtime_fullscreen(controls.requested_mode, extent, native)
                }
            };
            window_mode::apply_fullscreen(native, fullscreen);
            controls.invalidate_ime_area();
        }

        let cursor = target.map_or_else(CursorOptions::default, |(entity, _)| {
            cursor_options(world, entity)
        });
        let allow_grab = focused && !controls.close_pending;
        let effective_grab = if allow_grab {
            cursor.grab_mode
        } else {
            CursorGrabMode::None
        };
        if cursor.icon != controls.cursor.icon {
            native.set_cursor(native_cursor(cursor.icon));
        }
        if cursor.visible != controls.cursor.visible {
            native.set_cursor_visible(cursor.visible);
        }
        if effective_grab != controls.requested_grab {
            controls.applied_grab = apply_cursor_grab(native, effective_grab);
            controls.requested_grab = effective_grab;
        }
        controls.cursor = cursor;
        self.sync_window_ime()
    }

    pub(super) fn sync_window_ime(&mut self) -> Result<(), AppRunError> {
        if !self.is_healthy_live() {
            return Ok(());
        }
        let Some(controls) = self.window_controls.as_ref() else {
            return Ok(());
        };
        let id = controls.id;
        let Some(native) = self.platform_windows.get(&id).cloned() else {
            return Ok(());
        };
        let world = self.runtime.world();
        let (intent, client, area) =
            controls
                .window(world)
                .map_or_else(Default::default, |(entity, _)| {
                    let intent = world
                        .get::<WindowImeState>(entity)
                        .copied()
                        .unwrap_or_default();
                    let client = world
                        .get::<WindowImeClient>(entity)
                        .copied()
                        .unwrap_or_default();
                    let area = if world.contains_resource::<WindowPresentationRequirement>() {
                        world
                            .get::<PresentedWindowIme>(entity)
                            .filter(|ime| {
                                ime.client == client
                                    && self.backend_windows.current_presentation(id)
                                        == Some(ime.stamp)
                            })
                            .and_then(|ime| ime.intent.candidate_rect)
                    } else {
                        intent.candidate_rect
                    };
                    (intent, client, area)
                });
        let allowed = intent.enabled
            && self.native_resumed
            && self.is_window_focused(id)
            && !controls.close_pending
            && !world
                .get_resource::<InputCapture>()
                .is_some_and(|capture| capture.blocks_ime(InputWindowId::new(id.get())))
            && self.backend_windows.is_surface_target_active(id);
        let client_changed = self.sync_ime_client(id, client)?;
        let controls = self
            .window_controls
            .as_mut()
            .expect("window controls were present");
        #[cfg(target_arch = "wasm32")]
        let previous_area = controls.ime_area;
        if client_changed && allowed && controls.ime_allowed == Some(true) {
            controls.apply_ime(&native, false, None);
        }
        let disabled = controls.apply_ime(&native, allowed, area.filter(|_| allowed));
        #[cfg(target_arch = "wasm32")]
        let area = controls.ime_area;
        if disabled {
            self.invalidate_ime_composition(id)?;
        }
        #[cfg(target_arch = "wasm32")]
        {
            let focus = allowed
                .then(|| self.window_input_state(id).lifecycle.ime_focus())
                .flatten();
            if let Some(canvas) = self.web_canvas.as_ref() {
                canvas.sync_ime(focus, area, previous_area != area)?;
            }
        }
        Ok(())
    }

    pub(super) fn release_cursor_grab(&mut self, id: WindowId) {
        if let Some(controls) = self.window_controls.as_mut()
            && controls.id == id
            && (controls.applied_grab != CursorGrabMode::None
                || controls.requested_grab != CursorGrabMode::None)
        {
            if let Some(native) = self.platform_windows.get(&id) {
                let _ = native.set_cursor_grab(WinitCursorGrabMode::None);
            }
            controls.applied_grab = CursorGrabMode::None;
            controls.requested_grab = CursorGrabMode::None;
        }
    }

    pub(super) fn retire_window_controls(&mut self) {
        if let Some(controls) = self.window_controls.as_mut()
            && let Some(native) = self.platform_windows.get(&controls.id)
        {
            controls.pending_mode = None;
            controls.apply_ime(native, false, None);
            if controls.applied_grab != CursorGrabMode::None {
                let _ = native.set_cursor_grab(WinitCursorGrabMode::None);
                controls.applied_grab = CursorGrabMode::None;
                controls.requested_grab = CursorGrabMode::None;
            }
            if !controls.cursor.visible {
                native.set_cursor_visible(true);
            }
        }
    }

    pub(super) fn accepts_native_ime(&self, id: WindowId) -> bool {
        self.window_controls
            .as_ref()
            .is_none_or(|controls| controls.id != id || controls.ime_allowed == Some(true))
    }

    pub(super) fn accepts_focused_input(&self, id: WindowId) -> bool {
        self.is_window_focused(id) && !self.window_close_pending(id)
    }

    pub(super) fn window_close_pending(&self, id: WindowId) -> bool {
        self.window_controls
            .as_ref()
            .is_some_and(|controls| controls.id == id && controls.close_pending)
    }
}

#[cfg(target_os = "windows")]
fn cancel_and_detach_win32_ime(native: &WinitWindow) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::{
        Foundation::HWND,
        UI::{
            Input::{
                Ime::{
                    CPS_CANCEL, ImmAssociateContextEx, ImmGetContext, ImmNotifyIME,
                    ImmReleaseContext, NI_COMPOSITIONSTR,
                },
                KeyboardAndMouse::GetFocus,
            },
            WindowsAndMessaging::{GetSystemMetrics, SM_IMMENABLED},
        },
    };

    let Ok(handle) = native.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return;
    };
    let hwnd = handle.hwnd.get() as HWND;
    // Winit disables IME events and disassociates child windows via IACE_CHILDREN. The top-level
    // HWND needs its own disassociation. Cancel only while this HWND owns the thread's focus.
    // SAFETY: This runs on the native session thread while the original HWND is live. Release the
    // acquired context before detaching it.
    unsafe {
        if GetSystemMetrics(SM_IMMENABLED) == 0 {
            return;
        }
        if GetFocus() == hwnd {
            let context = ImmGetContext(hwnd);
            if !context.is_null() {
                ImmNotifyIME(context, NI_COMPOSITIONSTR, CPS_CANCEL, 0);
                ImmReleaseContext(hwnd, context);
            }
        }
        ImmAssociateContextEx(hwnd, std::ptr::null_mut(), 0);
    }
}

fn apply_cursor_grab(native: &WinitWindow, mode: CursorGrabMode) -> CursorGrabMode {
    match mode {
        CursorGrabMode::None => {
            let _ = native.set_cursor_grab(WinitCursorGrabMode::None);
            CursorGrabMode::None
        }
        CursorGrabMode::Confined => {
            if native
                .set_cursor_grab(WinitCursorGrabMode::Confined)
                .is_ok()
            {
                CursorGrabMode::Confined
            } else if native.set_cursor_grab(WinitCursorGrabMode::Locked).is_ok() {
                CursorGrabMode::Locked
            } else {
                CursorGrabMode::None
            }
        }
        CursorGrabMode::Locked => {
            if native.set_cursor_grab(WinitCursorGrabMode::Locked).is_ok() {
                CursorGrabMode::Locked
            } else if native
                .set_cursor_grab(WinitCursorGrabMode::Confined)
                .is_ok()
            {
                CursorGrabMode::Confined
            } else {
                CursorGrabMode::None
            }
        }
    }
}

fn cursor_options(world: &World, entity: Entity) -> CursorOptions {
    let mut cursor = world
        .get::<CursorOptions>(entity)
        .copied()
        .unwrap_or_default();
    cursor.icon = match world.get::<WindowCursorHint>(entity) {
        Some(WindowCursorHint::Override(icon)) => *icon,
        Some(WindowCursorHint::Fallback(icon)) if cursor.icon == CursorIcon::Default => *icon,
        _ => cursor.icon,
    };
    cursor
}

fn native_cursor(icon: CursorIcon) -> WinitCursorIcon {
    match icon {
        CursorIcon::Default => WinitCursorIcon::Default,
        CursorIcon::Pointer => WinitCursorIcon::Pointer,
        CursorIcon::Text => WinitCursorIcon::Text,
        CursorIcon::Grab => WinitCursorIcon::Grab,
        CursorIcon::Grabbing => WinitCursorIcon::Grabbing,
        CursorIcon::EwResize => WinitCursorIcon::EwResize,
        CursorIcon::NsResize => WinitCursorIcon::NsResize,
        CursorIcon::ContextMenu => WinitCursorIcon::ContextMenu,
        CursorIcon::Help => WinitCursorIcon::Help,
        CursorIcon::Progress => WinitCursorIcon::Progress,
        CursorIcon::Wait => WinitCursorIcon::Wait,
        CursorIcon::Cell => WinitCursorIcon::Cell,
        CursorIcon::Crosshair => WinitCursorIcon::Crosshair,
        CursorIcon::VerticalText => WinitCursorIcon::VerticalText,
        CursorIcon::Alias => WinitCursorIcon::Alias,
        CursorIcon::Copy => WinitCursorIcon::Copy,
        CursorIcon::Move => WinitCursorIcon::Move,
        CursorIcon::NoDrop => WinitCursorIcon::NoDrop,
        CursorIcon::NotAllowed => WinitCursorIcon::NotAllowed,
        CursorIcon::EResize => WinitCursorIcon::EResize,
        CursorIcon::NResize => WinitCursorIcon::NResize,
        CursorIcon::NeResize => WinitCursorIcon::NeResize,
        CursorIcon::NwResize => WinitCursorIcon::NwResize,
        CursorIcon::SResize => WinitCursorIcon::SResize,
        CursorIcon::SeResize => WinitCursorIcon::SeResize,
        CursorIcon::SwResize => WinitCursorIcon::SwResize,
        CursorIcon::WResize => WinitCursorIcon::WResize,
        CursorIcon::NeswResize => WinitCursorIcon::NeswResize,
        CursorIcon::NwseResize => WinitCursorIcon::NwseResize,
        CursorIcon::ColResize => WinitCursorIcon::ColResize,
        CursorIcon::RowResize => WinitCursorIcon::RowResize,
        CursorIcon::AllScroll => WinitCursorIcon::AllScroll,
        CursorIcon::ZoomIn => WinitCursorIcon::ZoomIn,
        CursorIcon::ZoomOut => WinitCursorIcon::ZoomOut,
    }
}

fn valid_ime_area(area: WindowImeRect, scale_factor: f64) -> bool {
    // The Win32 backend adds the rounded physical origin and extent as signed integers.
    let minimum = f64::from(i32::MIN);
    let maximum = f64::from(i32::MAX);
    area.position
        .into_iter()
        .zip(area.size)
        .all(|(origin, size)| {
            let origin = (f64::from(origin) * scale_factor).round();
            let extent = (f64::from(size) * scale_factor).round();
            size >= 0.0
                && (minimum..=maximum).contains(&origin)
                && (0.0..=maximum).contains(&extent)
                && origin + extent <= maximum
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_cursor_maps_standard_shapes_to_winit_equivalents() {
        for (icon, expected) in [
            (CursorIcon::Move, WinitCursorIcon::Move),
            (CursorIcon::NotAllowed, WinitCursorIcon::NotAllowed),
            (CursorIcon::Crosshair, WinitCursorIcon::Crosshair),
            (CursorIcon::NeswResize, WinitCursorIcon::NeswResize),
            (CursorIcon::NwseResize, WinitCursorIcon::NwseResize),
            (CursorIcon::ColResize, WinitCursorIcon::ColResize),
            (CursorIcon::RowResize, WinitCursorIcon::RowResize),
            (CursorIcon::Wait, WinitCursorIcon::Wait),
        ] {
            assert_eq!(
                native_cursor(icon),
                expected,
                "unexpected Winit cursor for {icon:?}"
            );
        }
    }

    #[test]
    fn cursor_hints_layer_over_game_shape_and_keep_game_visibility() {
        let mut world = World::new();
        let cursor = CursorOptions {
            icon: CursorIcon::Grab,
            visible: false,
            grab_mode: CursorGrabMode::Locked,
        };
        let entity = world.spawn((Window::default(), cursor)).id();
        assert_eq!(cursor_options(&world, entity), cursor);

        let fallback = WindowCursorHint::Fallback(CursorIcon::NeswResize);
        world.entity_mut(entity).insert(fallback);
        assert_eq!(cursor_options(&world, entity), cursor);

        let override_icon = CursorIcon::ZoomOut;
        world
            .entity_mut(entity)
            .insert(WindowCursorHint::Override(override_icon));
        assert_eq!(
            cursor_options(&world, entity),
            CursorOptions {
                icon: override_icon,
                ..cursor
            }
        );
        let next = CursorOptions {
            icon: CursorIcon::Grabbing,
            visible: true,
            grab_mode: CursorGrabMode::None,
        };
        world.entity_mut(entity).insert(next);
        assert_eq!(
            cursor_options(&world, entity),
            CursorOptions {
                icon: override_icon,
                ..next
            }
        );
        assert_eq!(world.get::<CursorOptions>(entity), Some(&next));

        world.entity_mut(entity).insert(WindowCursorHint::Inherit);
        assert_eq!(cursor_options(&world, entity), next);

        let default = world.spawn((Window::default(), fallback)).id();
        assert_eq!(cursor_options(&world, default).icon, CursorIcon::NeswResize);
        assert_eq!(
            world.get::<CursorOptions>(default),
            Some(&CursorOptions::default())
        );
    }

    #[test]
    fn candidate_area_requires_finite_geometry_and_representable_physical_bounds() {
        assert!(valid_ime_area(
            WindowImeRect::new([-0.5, 40.0], [0.0, 18.0]),
            1.25,
        ));
        for area in [
            WindowImeRect::new([f32::NAN, 0.0], [1.0, 2.0]),
            WindowImeRect::new([0.0, 0.0], [1.0, f32::INFINITY]),
            WindowImeRect::new([0.0, 0.0], [-0.01, 2.0]),
            WindowImeRect::new([1.0e9, 0.0], [1.0e9, 2.0]),
        ] {
            assert!(!valid_ime_area(area, 1.25), "unexpected area: {area:?}");
        }
    }
}

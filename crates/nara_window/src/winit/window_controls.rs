use nara_ecs::{Entity, World};
use nara_input::{InputCapture, InputWindowId};
use winit::{
    dpi::{LogicalPosition, LogicalSize, PhysicalSize},
    window::{
        CursorGrabMode as WinitCursorGrabMode, CursorIcon as WinitCursorIcon, Fullscreen,
        WindowAttributes, WindowLevel as WinitWindowLevel,
    },
};

use crate::{
    AppliedCursorGrab, CursorGrabMode, CursorIcon, CursorOptions, Window, WindowCursorHint,
    WindowId, WindowImeClient, WindowImeRect, WindowImeState, WindowLevel, WindowMode,
    WindowResizeSync,
    backend::{PresentedWindowIme, WindowPresentationRequirement},
};

use super::{
    AppRunError, RuntimeState, RuntimeWorldAccessError, WinitApp, WinitWindow, window_mode,
    with_runtime_driver_scope,
};

#[cfg(all(test, not(target_arch = "wasm32")))]
mod cursor_grab_tests;

/// Control state for the session's original target. Native ownership stays with the runner.
pub(super) struct NativeWindowControls {
    pub(super) id: WindowId,
    entity: Entity,
    pub(super) close_pending: bool,
    requested_mode: WindowMode,
    pending_mode: Option<ModeRequest>,
    properties: AppliedWindowProperties,
    cursor: CursorOptions,
    requested_grab: CursorGrabMode,
    accepted_grab: CursorGrabMode,
    release_pending: bool,
    ime_allowed: Option<bool>,
    ime_area: Option<WindowImeRect>,
}

enum ModeRequest {
    Startup(Fullscreen),
    Live(PhysicalSize<u32>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ClientResizeTarget {
    Windowed,
    AwaitingWindowed,
    Fullscreen,
}

impl NativeWindowControls {
    pub(super) fn new(
        window: &Window,
        entity: Entity,
        deferred_fullscreen: Option<Fullscreen>,
        scale_factor: f64,
    ) -> Self {
        Self {
            id: window.id,
            entity,
            close_pending: false,
            requested_mode: window.mode,
            pending_mode: deferred_fullscreen.map(ModeRequest::Startup),
            properties: AppliedWindowProperties::new(window, scale_factor),
            cursor: CursorOptions::default(),
            requested_grab: CursorGrabMode::None,
            accepted_grab: CursorGrabMode::None,
            release_pending: false,
            ime_allowed: None,
            ime_area: None,
        }
    }

    pub(super) fn invalidate_ime_area(&mut self) {
        self.ime_area = None;
    }

    fn sync_cursor_grab(
        &mut self,
        requested: CursorGrabMode,
        mut try_set: impl FnMut(WinitCursorGrabMode) -> bool,
    ) {
        if self.release_pending {
            if !try_set(WinitCursorGrabMode::None) {
                return;
            }
            self.accepted_grab = CursorGrabMode::None;
            self.release_pending = false;
        }
        if self.requested_grab != requested {
            (self.accepted_grab, self.release_pending) =
                apply_cursor_grab(requested, self.accepted_grab, try_set);
            self.requested_grab = requested;
        }
    }

    fn release_cursor_grab(&mut self, try_set: impl FnMut(WinitCursorGrabMode) -> bool) {
        if self.release_pending
            || self.accepted_grab != CursorGrabMode::None
            || self.requested_grab != CursorGrabMode::None
        {
            (self.accepted_grab, self.release_pending) =
                apply_cursor_grab(CursorGrabMode::None, self.accepted_grab, try_set);
            self.requested_grab = CursorGrabMode::None;
        }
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
            self.sync_cursor_grab_feedback()?;
            return self.sync_window_ime();
        }

        let world = self.runtime.world();
        let target = controls.window(world);
        if let Some((_, window)) = target
            && !controls.close_pending
        {
            controls
                .properties
                .sync(window, |change| change.apply(native));
            if window.mode != controls.requested_mode {
                controls.requested_mode = window.mode;
                controls.pending_mode = Some(ModeRequest::Live(PhysicalSize::from(
                    window.resolution.physical_extent(),
                )));
            } else if window.mode == WindowMode::Fullscreen
                && let Some(ModeRequest::Live(extent)) = &mut controls.pending_mode
                && let Some(request) = world
                    .get_resource::<WindowResizeSync>()
                    .and_then(|sync| sync.requested_extent(window))
            {
                *extent = PhysicalSize::from(request);
            }
        }
        // A minimized Win32 window cannot update its fullscreen styles. Restoration wakes
        // the runner through the native resize or focus event.
        if !controls.close_pending
            && self.initial_visibility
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
        #[cfg(not(target_arch = "wasm32"))]
        let try_set = |mode| native.set_cursor_grab(mode).is_ok();
        #[cfg(target_arch = "wasm32")]
        let try_set = |mode| {
            self.web_canvas
                .as_ref()
                .is_some_and(|canvas| canvas.try_set_cursor_grab(mode))
        };
        controls.sync_cursor_grab(effective_grab, try_set);
        controls.cursor = cursor;
        if let Some((entity, window)) = target
            && !controls.close_pending
        {
            let resize_target = match window.mode {
                WindowMode::Windowed
                    if controls.pending_mode.is_some() || native.fullscreen().is_some() =>
                {
                    ClientResizeTarget::AwaitingWindowed
                }
                WindowMode::Windowed => ClientResizeTarget::Windowed,
                WindowMode::BorderlessFullscreen | WindowMode::Fullscreen => {
                    ClientResizeTarget::Fullscreen
                }
            };
            controls.properties.sync_size_limits(
                window,
                resize_target,
                native.scale_factor(),
                |change| change.apply(native),
            );
            let native = native.clone();
            self.sync_window_size(id, entity, resize_target, |size| {
                request_window_size(&native, size)
            })?;
        }
        self.sync_cursor_grab_feedback()?;
        self.sync_window_ime()
    }

    pub(super) fn sync_window_size(
        &mut self,
        id: WindowId,
        entity: Entity,
        target: ClientResizeTarget,
        request_inner_size: impl FnOnce(PhysicalSize<u32>) -> Option<PhysicalSize<u32>>,
    ) -> Result<(), AppRunError> {
        let world = self.runtime.world();
        let Some(window) = world.get::<Window>(entity) else {
            return Ok(());
        };
        let Some(sync) = world.get_resource::<WindowResizeSync>() else {
            return Ok(());
        };
        let new_extent = sync.requested_extent(window);
        let extent = if target == ClientResizeTarget::AwaitingWindowed {
            new_extent
        } else {
            new_extent.or(sync.deferred_extent())
        };
        let reported = self
            .backend_windows
            .surface_lifecycle(id)
            .ok_or_else(|| AppRunError::runner("native window target is no longer registered"))?
            .resolution;
        let reported_size = PhysicalSize::from(reported.physical_extent());
        let nonzero = extent.filter(|&(width, height)| width != 0 && height != 0);
        let request = nonzero
            .filter(|_| target == ClientResizeTarget::Windowed)
            .map(|extent| WindowSizeLimits::from(window).constrain(PhysicalSize::from(extent)))
            .filter(|size| *size != reported_size);
        let insets = sync
            .requested_insets(window)
            .unwrap_or(reported.safe_area_insets);
        // Some backends return the applied size immediately and never emit a resize event.
        let resized = request
            .and_then(request_inner_size)
            .filter(|size| *size != reported_size);
        let actual = if let Some(size) = resized {
            self.handle_window_resize(id, size)?
        } else if reported.safe_area_insets != insets {
            let actual = reported.with_safe_area_insets(insets);
            self.publish_window_resize(id, actual)?;
            actual
        } else {
            reported
        };
        if actual != reported {
            if let Some(controls) = self.window_controls.as_mut() {
                controls.invalidate_ime_area();
            }
            self.request_frame();
        }
        if extent.is_none() && actual == reported {
            return Ok(());
        }
        let deferred = nonzero.filter(|_| target == ClientResizeTarget::AwaitingWindowed);

        // Keep client geometry OS-owned while waiting for a fullscreen exit or an asynchronous
        // resize. Only a new reported geometry needs to wake the event loop for another frame.
        with_runtime_driver_scope(&mut self.runtime, |scope| {
            scope.with_world_mut(|world| {
                world
                    .get_resource_mut::<WindowResizeSync>()
                    .ok_or(RuntimeWorldAccessError::MissingResource {
                        type_name: std::any::type_name::<WindowResizeSync>(),
                    })?
                    .finish_request(actual, deferred);
                if let Some(mut window) = world.get_mut::<Window>(entity)
                    && window.resolution != actual
                {
                    window.resolution = actual;
                }
                Ok::<_, RuntimeWorldAccessError>(())
            })
        })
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

    pub(super) fn sync_cursor_grab_feedback(&mut self) -> Result<bool, AppRunError> {
        #[cfg(not(target_arch = "wasm32"))]
        let mode = self
            .window_controls
            .as_ref()
            .map_or(CursorGrabMode::None, |controls| controls.accepted_grab);
        #[cfg(target_arch = "wasm32")]
        let mode = self.web_canvas.as_ref().map_or(
            CursorGrabMode::None,
            super::web::WebCanvas::applied_cursor_grab,
        );
        let changed = self.publish_cursor_grab(mode)?;
        if changed && self.native_resumed && self.is_healthy_live() {
            self.request_frame();
        }
        Ok(changed)
    }

    fn publish_cursor_grab(&mut self, mode: CursorGrabMode) -> Result<bool, AppRunError> {
        let Some(controls) = self.window_controls.as_mut() else {
            return Ok(false);
        };
        if self.runtime.state() == RuntimeState::Stopped {
            return Ok(false);
        }
        let world = self.runtime.world();
        let target = controls.window(world).map(|(entity, _)| entity);
        let previous = (target != Some(controls.entity)
            && world
                .get::<AppliedCursorGrab>(controls.entity)
                .is_some_and(|grab| grab.mode() != CursorGrabMode::None))
        .then_some(controls.entity);
        let applied = AppliedCursorGrab(mode);
        let update =
            target.filter(|&entity| world.get::<AppliedCursorGrab>(entity) != Some(&applied));
        let changed = previous.is_some() || update.is_some();
        if changed {
            with_runtime_driver_scope(&mut self.runtime, |scope| {
                scope.with_world_mut(|world| {
                    if let Some(entity) = previous {
                        world
                            .entity_mut(entity)
                            .insert(AppliedCursorGrab::default());
                    }
                    if let Some(entity) = update {
                        world.entity_mut(entity).insert(applied);
                    }
                });
                Ok::<_, std::convert::Infallible>(())
            })?;
        }
        if let Some(entity) = target {
            controls.entity = entity;
        }
        Ok(changed)
    }

    pub(super) fn release_cursor_grab(&mut self, id: WindowId) -> Result<(), AppRunError> {
        if let Some(controls) = self.window_controls.as_mut()
            && controls.id == id
        {
            #[cfg(not(target_arch = "wasm32"))]
            let try_set = |mode| {
                self.platform_windows
                    .get(&id)
                    .is_none_or(|native| native.set_cursor_grab(mode).is_ok())
            };
            #[cfg(target_arch = "wasm32")]
            let try_set = |mode| {
                self.web_canvas
                    .as_ref()
                    .is_none_or(|canvas| canvas.try_set_cursor_grab(mode))
            };
            controls.release_cursor_grab(try_set);
            self.sync_cursor_grab_feedback()?;
        }
        Ok(())
    }

    pub(super) fn retire_window_controls(&mut self) -> Result<(), AppRunError> {
        let Some(controls) = self.window_controls.as_mut() else {
            return Ok(());
        };
        let Some(native) = self.platform_windows.get(&controls.id) else {
            return self.publish_cursor_grab(CursorGrabMode::None).map(|_| ());
        };
        controls.pending_mode = None;
        controls.apply_ime(native, false, None);
        #[cfg(not(target_arch = "wasm32"))]
        let try_set = |mode| native.set_cursor_grab(mode).is_ok();
        #[cfg(target_arch = "wasm32")]
        let try_set = |mode| {
            self.web_canvas
                .as_ref()
                .is_none_or(|canvas| canvas.try_set_cursor_grab(mode))
        };
        controls.release_cursor_grab(try_set);
        if !controls.cursor.visible {
            native.set_cursor_visible(true);
        }
        self.sync_cursor_grab_feedback().map(|_| ())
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

pub(super) fn window_attributes(window: &Window, visible: bool) -> WindowAttributes {
    let mut attributes = WinitWindow::default_attributes()
        .with_title(window.title.clone())
        .with_resizable(window.resizable)
        .with_decorations(window.decorations)
        .with_transparent(window.transparent)
        .with_window_level(native_window_level(window.window_level))
        .with_visible(visible)
        .with_active(visible);
    let limits = WindowSizeLimits::from(window);
    attributes.min_inner_size = limits.min.map(Into::into);
    attributes.max_inner_size = limits.max.map(Into::into);
    attributes
}

fn native_window_level(level: WindowLevel) -> WinitWindowLevel {
    match level {
        WindowLevel::Normal => WinitWindowLevel::Normal,
        WindowLevel::AlwaysOnTop => WinitWindowLevel::AlwaysOnTop,
        WindowLevel::AlwaysOnBottom => WinitWindowLevel::AlwaysOnBottom,
    }
}

struct AppliedWindowProperties {
    title: String,
    resizable: bool,
    decorations: bool,
    level: WinitWindowLevel,
    size_limits: WindowSizeLimits,
    size_limit_scale: f64,
    refresh_size_limits: bool,
}

impl AppliedWindowProperties {
    fn new(window: &Window, scale_factor: f64) -> Self {
        Self {
            title: window.title.clone(),
            resizable: window.resizable,
            decorations: window.decorations,
            level: native_window_level(window.window_level),
            size_limits: WindowSizeLimits::from(window),
            size_limit_scale: scale_factor,
            refresh_size_limits: false,
        }
    }

    fn sync<'a>(&mut self, window: &'a Window, mut apply: impl FnMut(WindowPropertyChange<'a>)) {
        if self.title != window.title {
            self.title.clone_from(&window.title);
            apply(WindowPropertyChange::Title(&window.title));
        }
        if let Some(resizable) = changed(&mut self.resizable, window.resizable) {
            self.refresh_size_limits |= resizable;
            apply(WindowPropertyChange::Resizable(resizable));
        }
        for change in [
            changed(&mut self.decorations, window.decorations)
                .map(WindowPropertyChange::Decorations),
            changed(&mut self.level, native_window_level(window.window_level))
                .map(WindowPropertyChange::Level),
        ]
        .into_iter()
        .flatten()
        {
            apply(change);
        }
    }

    fn sync_size_limits<'a>(
        &mut self,
        window: &'a Window,
        target: ClientResizeTarget,
        scale_factor: f64,
        mut apply: impl FnMut(WindowPropertyChange<'a>),
    ) {
        // Setting a size limit can itself resize the client area on macOS and Windows.
        if target != ClientResizeTarget::Windowed {
            return;
        }
        let limits = WindowSizeLimits::from(window);
        // Some backends replace size hints while interactive resizing is disabled.
        let refresh = std::mem::take(&mut self.refresh_size_limits);
        let scale_changed = self.size_limit_scale != scale_factor;
        let min_changed = self.size_limits.min != limits.min
            || refresh
            || (scale_changed && limits.min.is_some());
        let mut max_changed = self.size_limits.max != limits.max
            || refresh
            || (scale_changed && limits.max.is_some());
        if min_changed
            && max_changed
            && limits_cross(
                limits.min,
                scale_factor,
                self.size_limits.max,
                self.size_limit_scale,
            )
        {
            // A backend can enforce each setter immediately. Raise the cap before the floor.
            if limits_cross(
                self.size_limits.min,
                self.size_limit_scale,
                limits.max,
                scale_factor,
            ) {
                // The width and height ranges cross in opposite directions.
                apply(WindowPropertyChange::MaxInnerSize(None));
            } else {
                apply(WindowPropertyChange::MaxInnerSize(limits.max));
                max_changed = false;
            }
        }
        if min_changed {
            apply(WindowPropertyChange::MinInnerSize(limits.min));
        }
        if max_changed {
            apply(WindowPropertyChange::MaxInnerSize(limits.max));
        }
        self.size_limits = limits;
        self.size_limit_scale = scale_factor;
    }
}

fn limits_cross(
    min: Option<PhysicalSize<u32>>,
    min_scale: f64,
    max: Option<PhysicalSize<u32>>,
    max_scale: f64,
) -> bool {
    min.zip(max).is_some_and(|(min, max)| {
        let logical_min = min.to_logical::<f64>(min_scale);
        let logical_max = max.to_logical::<f64>(max_scale);
        min.width > max.width
            || min.height > max.height
            || logical_min.width > logical_max.width
            || logical_min.height > logical_max.height
    })
}

struct WindowSizeLimits {
    min: Option<PhysicalSize<u32>>,
    max: Option<PhysicalSize<u32>>,
}

impl From<&Window> for WindowSizeLimits {
    fn from(window: &Window) -> Self {
        let min = window.min_inner_size.map(PhysicalSize::from);
        let (min_width, min_height) = window.min_inner_size.unwrap_or_default();
        // An inverted range is invalid on Wayland. A minimum takes precedence on that axis.
        let max = window.max_inner_size.map(|(width, height)| {
            PhysicalSize::new(width.max(min_width).max(1), height.max(min_height).max(1))
        });
        Self { min, max }
    }
}

impl WindowSizeLimits {
    fn constrain(&self, size: PhysicalSize<u32>) -> PhysicalSize<u32> {
        let min = self.min.unwrap_or_default();
        let max = self.max.unwrap_or(PhysicalSize::new(u32::MAX, u32::MAX));
        PhysicalSize::new(
            size.width.clamp(min.width, max.width),
            size.height.clamp(min.height, max.height),
        )
    }
}

fn changed<T: Copy + PartialEq>(applied: &mut T, desired: T) -> Option<T> {
    if *applied == desired {
        return None;
    }
    *applied = desired;
    Some(desired)
}

#[derive(Debug, PartialEq, Eq)]
enum WindowPropertyChange<'a> {
    Title(&'a str),
    Resizable(bool),
    Decorations(bool),
    Level(WinitWindowLevel),
    MinInnerSize(Option<PhysicalSize<u32>>),
    MaxInnerSize(Option<PhysicalSize<u32>>),
}

impl WindowPropertyChange<'_> {
    fn apply(self, native: &WinitWindow) {
        match self {
            Self::Title(title) => native.set_title(title),
            Self::Resizable(resizable) => native.set_resizable(resizable),
            Self::Decorations(decorations) => native.set_decorations(decorations),
            Self::Level(level) => native.set_window_level(level),
            Self::MinInnerSize(size) => native.set_min_inner_size(size),
            Self::MaxInnerSize(size) => native.set_max_inner_size(size),
        }
    }
}

fn request_window_size(native: &WinitWindow, size: PhysicalSize<u32>) -> Option<PhysicalSize<u32>> {
    #[cfg(unix)]
    {
        use raw_window_handle::{HasDisplayHandle, RawDisplayHandle};

        if native
            .display_handle()
            .is_ok_and(|handle| matches!(handle.as_raw(), RawDisplayHandle::Wayland(_)))
        {
            let size = size.to_logical::<u32>(native.scale_factor());
            // Wayland's decoration frame requires nonzero logical dimensions.
            if size.width == 0 || size.height == 0 {
                return Some(native.inner_size());
            }
        }
    }
    native.request_inner_size(size)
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

fn apply_cursor_grab(
    mode: CursorGrabMode,
    previous: CursorGrabMode,
    mut try_set: impl FnMut(WinitCursorGrabMode) -> bool,
) -> (CursorGrabMode, bool) {
    let candidates: &[(CursorGrabMode, WinitCursorGrabMode)] = match mode {
        CursorGrabMode::None => &[],
        CursorGrabMode::Confined => &[
            (CursorGrabMode::Confined, WinitCursorGrabMode::Confined),
            (CursorGrabMode::Locked, WinitCursorGrabMode::Locked),
        ],
        CursorGrabMode::Locked => &[
            (CursorGrabMode::Locked, WinitCursorGrabMode::Locked),
            (CursorGrabMode::Confined, WinitCursorGrabMode::Confined),
        ],
    };
    if let Some(mode) = candidates
        .iter()
        .find_map(|&(mode, native)| try_set(native).then_some(mode))
    {
        return (mode, false);
    }
    // Winit backends can leave the previous grab active when changing modes fails.
    if mode == CursorGrabMode::None || previous != CursorGrabMode::None {
        if try_set(WinitCursorGrabMode::None) {
            (CursorGrabMode::None, false)
        } else {
            (previous, true)
        }
    } else {
        (previous, false)
    }
}

fn cursor_options(world: &World, entity: Entity) -> CursorOptions {
    let mut cursor = world
        .get::<CursorOptions>(entity)
        .copied()
        .unwrap_or_default();
    match world.get::<WindowCursorHint>(entity) {
        Some(WindowCursorHint::Override(icon)) => cursor.icon = *icon,
        Some(WindowCursorHint::Fallback(icon)) if cursor.icon == CursorIcon::Default => {
            cursor.icon = *icon;
        }
        Some(WindowCursorHint::Hide) => cursor.visible = false,
        _ => {}
    }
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
    fn initial_attributes_apply_desktop_properties_and_physical_limits() {
        let defaults = window_attributes(&Window::default(), true);
        assert!(defaults.decorations);
        assert!(defaults.resizable);
        assert!(!defaults.transparent);
        assert_eq!(defaults.window_level, WinitWindowLevel::Normal);
        assert_eq!(defaults.min_inner_size, None);
        assert_eq!(defaults.max_inner_size, None);

        let window = Window::default()
            .with_resizable(false)
            .with_decorations(false)
            .with_transparent(true)
            .with_window_level(WindowLevel::AlwaysOnBottom)
            .with_min_inner_size((320, 180))
            .with_max_inner_size((1600, 900));
        let attributes = window_attributes(&window, false);
        assert_eq!(attributes.title, window.title);
        assert!(!attributes.resizable);
        assert!(!attributes.decorations);
        assert!(attributes.transparent);
        assert!(!attributes.visible);
        assert!(!attributes.active);
        assert_eq!(attributes.window_level, WinitWindowLevel::AlwaysOnBottom);
        assert_eq!(
            attributes.min_inner_size,
            Some(PhysicalSize::new(320, 180).into())
        );
        assert_eq!(
            attributes.max_inner_size,
            Some(PhysicalSize::new(1600, 900).into())
        );
    }

    #[test]
    fn property_sync_emits_only_changed_values_and_can_clear_size_limits() {
        use WindowPropertyChange::*;

        let initial = Window::default();
        let mut applied = AppliedWindowProperties::new(&initial, 1.0);
        applied.sync(&initial, |_| {
            panic!("startup properties were already applied")
        });
        applied.sync_size_limits(&initial, ClientResizeTarget::Windowed, 1.0, |_| {
            panic!("startup limits were already applied")
        });

        let changed = Window {
            title: "updated".into(),
            ..initial
                .with_resizable(false)
                .with_decorations(false)
                .with_window_level(WindowLevel::AlwaysOnTop)
                .with_min_inner_size((480, 270))
                .with_max_inner_size((1920, 1080))
        };
        let mut changes = Vec::new();
        applied.sync(&changed, |change| changes.push(change));
        applied.sync_size_limits(&changed, ClientResizeTarget::Windowed, 1.0, |change| {
            changes.push(change)
        });
        assert_eq!(
            changes,
            [
                Title("updated"),
                Resizable(false),
                Decorations(false),
                Level(WinitWindowLevel::AlwaysOnTop),
                MinInnerSize(Some(PhysicalSize::new(480, 270))),
                MaxInnerSize(Some(PhysicalSize::new(1920, 1080))),
            ],
        );
        applied.sync(&changed, |_| {
            panic!("unchanged properties should stay applied")
        });
        applied.sync_size_limits(&changed, ClientResizeTarget::Windowed, 1.0, |_| {
            panic!("unchanged limits should stay applied")
        });

        let cleared = changed
            .with_window_level(WindowLevel::Normal)
            .with_min_inner_size(None)
            .with_max_inner_size(None);
        let mut changes = Vec::new();
        applied.sync(&cleared, |change| changes.push(change));
        applied.sync_size_limits(&cleared, ClientResizeTarget::Windowed, 1.0, |change| {
            changes.push(change)
        });
        assert_eq!(
            changes,
            [
                Level(WinitWindowLevel::Normal),
                MinInnerSize(None),
                MaxInnerSize(None)
            ]
        );
    }

    #[test]
    fn live_limits_cannot_resize_a_fullscreen_client_and_are_applied_after_exit() {
        use ClientResizeTarget::*;
        use WindowPropertyChange::*;

        let initial = Window::default().with_resizable(false);
        let mut applied = AppliedWindowProperties::new(&initial, 1.0);
        let window = initial
            .with_resizable(true)
            .with_min_inner_size((640, 480))
            .with_max_inner_size((600, 900));
        let mut changes = Vec::new();
        applied.sync(&window, |change| changes.push(change));
        for target in [Fullscreen, AwaitingWindowed] {
            applied.sync_size_limits(&window, target, 1.0, |_| {
                panic!("a size limit can resize the fullscreen client")
            });
        }
        applied.sync_size_limits(&window, Windowed, 1.0, |change| changes.push(change));
        assert_eq!(
            changes,
            [
                Resizable(true),
                MinInnerSize(Some(PhysicalSize::new(640, 480))),
                MaxInnerSize(Some(PhysicalSize::new(640, 900)))
            ],
        );
    }

    #[test]
    fn changing_disjoint_size_limits_keeps_each_intermediate_range_valid() {
        use WindowPropertyChange::{MaxInnerSize, MinInnerSize};

        let low = Window::default()
            .with_min_inner_size((300, 250))
            .with_max_inner_size((400, 350));
        let high = low
            .clone()
            .with_min_inner_size((600, 450))
            .with_max_inner_size((800, 650));
        let crossed = high
            .clone()
            .with_min_inner_size((900, 250))
            .with_max_inner_size((1000, 350));
        let mut applied = AppliedWindowProperties::new(&low, 1.0);
        for (window, expected) in [
            (
                &high,
                vec![
                    MaxInnerSize(Some(PhysicalSize::new(800, 650))),
                    MinInnerSize(Some(PhysicalSize::new(600, 450))),
                ],
            ),
            (
                &crossed,
                vec![
                    MaxInnerSize(None),
                    MinInnerSize(Some(PhysicalSize::new(900, 250))),
                    MaxInnerSize(Some(PhysicalSize::new(1000, 350))),
                ],
            ),
            (
                &low,
                vec![
                    MinInnerSize(Some(PhysicalSize::new(300, 250))),
                    MaxInnerSize(Some(PhysicalSize::new(400, 350))),
                ],
            ),
        ] {
            let mut changes = Vec::new();
            applied.sync_size_limits(window, ClientResizeTarget::Windowed, 1.0, |change| {
                changes.push(change)
            });
            assert_eq!(changes, expected);
        }
    }

    #[test]
    fn scale_change_reapplies_physical_limits_once_when_windowed() {
        use ClientResizeTarget::*;
        use WindowPropertyChange::{MaxInnerSize, MinInnerSize};

        let window = Window::default()
            .with_min_inner_size((480, 270))
            .with_max_inner_size((640, 480));
        let mut applied = AppliedWindowProperties::new(&window, 1.0);
        for target in [Fullscreen, AwaitingWindowed] {
            applied.sync_size_limits(&window, target, 2.0, |_| {
                panic!("DPI must not trigger setters during the fullscreen transition")
            });
        }
        let min = MinInnerSize(Some(PhysicalSize::new(480, 270)));
        let max = MaxInnerSize(Some(PhysicalSize::new(640, 480)));
        let mut changes = Vec::new();
        applied.sync_size_limits(&window, Windowed, 2.0, |change| changes.push(change));
        assert_eq!(changes, [min, max]);
        applied.sync_size_limits(&window, Windowed, 2.0, |_| {
            panic!("the window already has limits for this scale")
        });

        let mut changes = Vec::new();
        applied.sync_size_limits(&window, Windowed, 1.0, |change| changes.push(change));
        assert_eq!(
            changes,
            [
                MaxInnerSize(Some(PhysicalSize::new(640, 480))),
                MinInnerSize(Some(PhysicalSize::new(480, 270))),
            ],
        );
    }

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

        world.entity_mut(entity).insert(WindowCursorHint::Hide);
        assert_eq!(
            cursor_options(&world, entity),
            CursorOptions {
                visible: false,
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

        let locked = CursorOptions::locked_hidden();
        let configured = world
            .spawn((Window::default().with_cursor(locked), fallback))
            .id();
        assert_eq!(
            cursor_options(&world, configured),
            CursorOptions {
                icon: CursorIcon::NeswResize,
                ..locked
            },
        );
        world
            .entity_mut(configured)
            .insert(CursorOptions::default());
        assert_eq!(
            cursor_options(&world, configured),
            CursorOptions {
                icon: CursorIcon::NeswResize,
                ..CursorOptions::default()
            },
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

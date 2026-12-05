//! Backend-independent window data and events.
//!
//! The `runtime` feature enables App/ECS integration and native handle ownership.
//! The `winit` feature adds the desktop or browser event loop on supported targets.

use std::collections::{BTreeMap, btree_map::Values};

#[cfg(feature = "runtime")]
use nara_ecs::{Component, Resource};

#[cfg(feature = "runtime")]
pub mod backend;
mod input_lifecycle;
pub use input_lifecycle::{
    ImeCompositionToken, ImeFocusToken, PointerCaptureToken, TouchCaptureToken, WindowImeClient,
    WindowInputLifecycle,
};
#[cfg(feature = "runtime")]
mod runtime;

#[cfg(all(
    feature = "winit",
    any(
        all(target_arch = "wasm32", target_os = "unknown"),
        target_os = "windows",
        target_os = "macos",
        target_os = "linux",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    )
))]
pub mod winit;

#[cfg(all(feature = "winit", target_arch = "wasm32", target_os = "unknown"))]
pub use winit::report_web_error;

#[cfg(feature = "runtime")]
pub use runtime::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct WindowId(u64);

impl Default for WindowId {
    fn default() -> Self {
        Self::PRIMARY
    }
}

impl WindowId {
    pub const PRIMARY: Self = Self(1);

    #[must_use]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct WindowSafeAreaInsets {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl Default for WindowSafeAreaInsets {
    fn default() -> Self {
        Self {
            left: 0.0,
            top: 0.0,
            right: 0.0,
            bottom: 0.0,
        }
    }
}

impl WindowSafeAreaInsets {
    #[must_use]
    pub fn new(left: f32, top: f32, right: f32, bottom: f32) -> Option<Self> {
        [left, top, right, bottom]
            .into_iter()
            .all(|value| value.is_finite() && value >= 0.0)
            .then_some(Self {
                left,
                top,
                right,
                bottom,
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct WindowResolution {
    pub physical_width: u32,
    pub physical_height: u32,
    pub scale_factor: f64,
    pub safe_area_insets: WindowSafeAreaInsets,
}

impl Default for WindowResolution {
    fn default() -> Self {
        Self {
            physical_width: 1280,
            physical_height: 720,
            scale_factor: 1.0,
            safe_area_insets: WindowSafeAreaInsets::default(),
        }
    }
}

impl WindowResolution {
    #[must_use]
    pub fn new(physical_width: u32, physical_height: u32) -> Self {
        Self {
            physical_width,
            physical_height,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn with_scale_factor(mut self, scale_factor: f64) -> Self {
        self.scale_factor = scale_factor;
        self
    }

    #[must_use]
    pub fn with_safe_area_insets(mut self, safe_area_insets: WindowSafeAreaInsets) -> Self {
        self.safe_area_insets = safe_area_insets;
        self
    }

    #[must_use]
    pub const fn is_zero_sized(&self) -> bool {
        self.physical_width == 0 || self.physical_height == 0
    }
}

/// Requested native window mode at startup and during a desktop session.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum WindowMode {
    /// A normal window. Startup uses the configured physical client extent.
    #[default]
    Windowed,
    /// Covers a monitor without changing its video mode. Startup prefers the primary monitor;
    /// live requests let the windowing system choose the monitor for the current window.
    BorderlessFullscreen,
    /// Exclusive fullscreen at the requested physical extent.
    ///
    /// The desktop adapter chooses the matching video mode with the highest refresh rate, then
    /// the highest bit depth. Startup requires a matching mode on the primary monitor. A live
    /// request prefers the current monitor and uses borderless fullscreen when exclusive mode
    /// is unavailable. The component retains the requested mode.
    Fullscreen,
}

/// Standard CSS cursor shape for a window's client area.
///
/// The desktop backend and platform cursor theme determine its appearance.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum CursorIcon {
    #[default]
    Default,
    Pointer,
    Text,
    Grab,
    Grabbing,
    EwResize,
    NsResize,
    ContextMenu,
    Help,
    Progress,
    Wait,
    Cell,
    Crosshair,
    VerticalText,
    Alias,
    Copy,
    Move,
    NoDrop,
    NotAllowed,
    EResize,
    NResize,
    NeResize,
    NwResize,
    SResize,
    SeResize,
    SwResize,
    WResize,
    NeswResize,
    NwseResize,
    ColResize,
    RowResize,
    AllScroll,
    ZoomIn,
    ZoomOut,
}

/// Pointer confinement or lock mode requested for a window.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum CursorGrabMode {
    /// Cursor moves freely across the desktop.
    #[default]
    None,
    /// Cursor stays confined inside the window client area.
    Confined,
    /// Cursor is locked in place so raw relative mouse deltas (`MouseMotion`) can turn infinitely.
    Locked,
}

/// Game-owned pointer appearance and grab mode for a window. The default cursor is visible and unlocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "runtime", derive(Component))]
pub struct CursorOptions {
    pub icon: CursorIcon,
    pub visible: bool,
    pub grab_mode: CursorGrabMode,
}

impl Default for CursorOptions {
    fn default() -> Self {
        Self {
            icon: CursorIcon::Default,
            visible: true,
            grab_mode: CursorGrabMode::None,
        }
    }
}

impl CursorOptions {
    /// Returns cursor options that lock and hide the OS pointer (ideal for 3D mouse look).
    #[must_use]
    pub const fn locked_hidden() -> Self {
        Self {
            icon: CursorIcon::Default,
            visible: false,
            grab_mode: CursorGrabMode::Locked,
        }
    }

    #[must_use]
    pub const fn with_visible(mut self, visible: bool) -> Self {
        self.visible = visible;
        self
    }

    #[must_use]
    pub const fn with_grab_mode(mut self, grab_mode: CursorGrabMode) -> Self {
        self.grab_mode = grab_mode;
        self
    }
}

/// A transient cursor shape requested by the presented UI. Visibility follows [`CursorOptions`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "runtime", derive(Component))]
pub enum WindowCursorHint {
    /// Use the shape requested by the game.
    #[default]
    Inherit,
    /// Use this shape when the game requests [`CursorIcon::Default`].
    Fallback(CursorIcon),
    /// Use this shape regardless of the shape requested by the game.
    Override(CursorIcon),
}

/// An IME candidate exclusion area in logical pixels, relative to the client area's top left.
/// Coordinates must be finite and the size must be nonnegative.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowImeRect {
    pub position: [f32; 2],
    pub size: [f32; 2],
}

impl WindowImeRect {
    #[must_use]
    pub const fn new(position: [f32; 2], size: [f32; 2]) -> Self {
        Self { position, size }
    }
}

/// Per-window text editing intent. The desktop adapter applies it while the window is focused
/// and input capture allows composition.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "runtime", derive(Component))]
pub struct WindowImeState {
    /// Whether the application currently expects text composition. Defaults to `false`.
    pub enabled: bool,
    /// The latest candidate area. `None` requests no position update.
    pub candidate_rect: Option<WindowImeRect>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum PresentMode {
    #[default]
    AutoVsync,
    AutoNoVsync,
    Fifo,
    Immediate,
    Mailbox,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "runtime", derive(Component))]
#[cfg_attr(
    feature = "runtime",
    require(CursorOptions, WindowCursorHint, WindowImeState, WindowImeClient)
)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Window {
    pub id: WindowId,
    pub title: String,
    pub resolution: WindowResolution,
    pub mode: WindowMode,
    pub present_mode: PresentMode,
    pub resizable: bool,
    pub focused: bool,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            id: WindowId::PRIMARY,
            title: "nara".to_owned(),
            resolution: WindowResolution::default(),
            mode: WindowMode::default(),
            present_mode: PresentMode::default(),
            resizable: true,
            focused: true,
        }
    }
}

impl Window {
    #[must_use]
    pub fn new(title: impl Into<String>, resolution: WindowResolution) -> Self {
        Self {
            title: title.into(),
            resolution,
            ..Self::default()
        }
    }

    #[must_use]
    pub fn with_id(mut self, id: WindowId) -> Self {
        self.id = id;
        self
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "runtime", derive(Component))]
pub struct PrimaryWindow;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "runtime", derive(Resource))]
pub struct PrimaryWindowId(pub WindowId);

impl Default for PrimaryWindowId {
    fn default() -> Self {
        Self(WindowId::PRIMARY)
    }
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum WindowEvent {
    Occluded {
        window_id: WindowId,
        occluded: bool,
    },
    Created {
        window_id: WindowId,
    },
    CloseRequested {
        window_id: WindowId,
    },
    Closed {
        window_id: WindowId,
    },
    Resized {
        window_id: WindowId,
        resolution: WindowResolution,
    },
    Focused {
        window_id: WindowId,
        focused: bool,
    },
    ScaleFactorChanged {
        window_id: WindowId,
        scale_factor: f64,
    },
    RedrawRequested {
        window_id: WindowId,
    },
}

impl WindowEvent {
    #[must_use]
    pub const fn window_id(&self) -> WindowId {
        match self {
            Self::Occluded { window_id, .. }
            | Self::Created { window_id }
            | Self::CloseRequested { window_id }
            | Self::Closed { window_id }
            | Self::Resized { window_id, .. }
            | Self::Focused { window_id, .. }
            | Self::ScaleFactorChanged { window_id, .. }
            | Self::RedrawRequested { window_id } => *window_id,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
#[cfg_attr(feature = "runtime", derive(Resource))]
pub struct WindowEvents {
    events: Vec<WindowEvent>,
}

impl WindowEvents {
    pub fn push(&mut self, event: WindowEvent) {
        self.events.push(event);
    }

    #[cfg(feature = "runtime")]
    fn clear(&mut self) {
        self.events.clear();
    }

    #[must_use]
    pub fn as_slice(&self) -> &[WindowEvent] {
        &self.events
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowCloseRequest {
    window_id: WindowId,
    canceled: bool,
}

impl WindowCloseRequest {
    #[must_use]
    pub const fn window_id(&self) -> WindowId {
        self.window_id
    }

    #[must_use]
    pub const fn is_canceled(&self) -> bool {
        self.canceled
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "runtime", derive(Resource))]
pub struct WindowCloseRequests {
    requests: BTreeMap<WindowId, WindowCloseRequest>,
}

impl WindowCloseRequests {
    pub fn request(&mut self, window_id: WindowId) {
        self.requests.insert(
            window_id,
            WindowCloseRequest {
                window_id,
                canceled: false,
            },
        );
    }

    pub fn cancel(&mut self, window_id: WindowId) {
        if let Some(request) = self.requests.get_mut(&window_id) {
            request.canceled = true;
        }
    }

    #[must_use]
    pub fn is_requested(&self, window_id: WindowId) -> bool {
        self.requests.contains_key(&window_id)
    }

    #[must_use]
    pub fn is_canceled(&self, window_id: WindowId) -> bool {
        self.requests
            .get(&window_id)
            .is_some_and(WindowCloseRequest::is_canceled)
    }

    #[must_use]
    pub fn has_uncancelled(&self) -> bool {
        self.requests.values().any(|request| !request.is_canceled())
    }

    pub fn iter(&self) -> Values<'_, WindowId, WindowCloseRequest> {
        self.requests.values()
    }

    #[cfg(feature = "runtime")]
    fn clear(&mut self) {
        self.requests.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_window_has_non_zero_resolution() {
        let window = Window::default();

        assert_eq!(window.id, WindowId::PRIMARY);
        assert_eq!(window.title, "nara");
        assert!(!window.resolution.is_zero_sized());
    }

    #[test]
    fn zero_sized_resolution_is_detected() {
        assert!(WindowResolution::new(0, 720).is_zero_sized());
        assert!(WindowResolution::new(1280, 0).is_zero_sized());
        assert!(!WindowResolution::new(1280, 720).is_zero_sized());
    }

    #[cfg(feature = "runtime")]
    #[test]
    fn windows_install_independent_cursor_and_ime_components() {
        let mut world = nara_ecs::World::new();
        let primary = world.spawn(Window::default()).id();
        let cursor = CursorOptions {
            icon: CursorIcon::Text,
            visible: false,
            grab_mode: CursorGrabMode::Locked,
        };
        let hint = WindowCursorHint::Fallback(CursorIcon::ColResize);
        let ime = WindowImeState {
            enabled: true,
            candidate_rect: Some(WindowImeRect::new([12.0, 24.0], [1.0, 18.0])),
        };
        let secondary = world
            .spawn((
                Window::default().with_id(WindowId::new(2)),
                cursor,
                hint,
                ime,
            ))
            .id();

        assert_eq!(
            world.get::<CursorOptions>(primary),
            Some(&CursorOptions::default())
        );
        assert_eq!(
            world.get::<WindowCursorHint>(primary),
            Some(&WindowCursorHint::Inherit)
        );
        assert_eq!(
            world.get::<WindowImeState>(primary),
            Some(&WindowImeState::default())
        );
        assert_eq!(world.get::<CursorOptions>(secondary), Some(&cursor));
        assert_eq!(world.get::<WindowCursorHint>(secondary), Some(&hint));
        assert_eq!(world.get::<WindowImeState>(secondary), Some(&ime));
    }
}

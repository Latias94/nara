//! Backend-independent window data and events.
//!
//! The `runtime` feature enables App/ECS integration and native handle ownership.
//! The `winit` feature adds the desktop or browser event loop on supported targets.

use std::{
    collections::{BTreeMap, btree_map::Values},
    path::PathBuf,
};

#[cfg(feature = "runtime")]
use nara_ecs::{
    Component, Message, Resource,
    bevy_ecs::{lifecycle::HookContext, world::DeferredWorld},
};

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
        let insets = Self {
            left,
            top,
            right,
            bottom,
        };
        insets.is_valid().then_some(insets)
    }

    pub(crate) fn is_valid(self) -> bool {
        [self.left, self.top, self.right, self.bottom]
            .into_iter()
            .all(|value| value.is_finite() && value >= 0.0)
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

    #[cfg(feature = "runtime")]
    const fn physical_extent(&self) -> (u32, u32) {
        (self.physical_width, self.physical_height)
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

/// Requested stacking level. The windowing system decides whether to honor it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum WindowLevel {
    #[default]
    Normal,
    AlwaysOnTop,
    AlwaysOnBottom,
}

/// Standard CSS cursor shape for a window's client area.
///
/// The desktop backend and platform cursor theme determine its appearance.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[repr(u8)]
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

/// Pointer confinement or lock mode for a window.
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
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CursorOptions {
    pub icon: CursorIcon,
    pub visible: bool,
    /// The requested mode. Read [`AppliedCursorGrab`] for backend feedback.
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

/// Cursor grab feedback on the same entity as [`Window`]. Defaults to [`CursorGrabMode::None`].
///
/// On desktop this reflects the mode accepted by Winit, including platform fallbacks. On the web,
/// the browser reports a lock once the window's canvas owns the document's pointer lock.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "runtime", derive(Component))]
#[cfg_attr(feature = "runtime", component(immutable))]
pub struct AppliedCursorGrab(CursorGrabMode);

impl AppliedCursorGrab {
    #[must_use]
    pub const fn mode(self) -> CursorGrabMode {
        self.0
    }
}

/// A transient cursor intent requested by the presented UI. [`CursorOptions`] controls the base
/// shape, visibility, and grab mode. The UI can hide a visible cursor while interaction lasts.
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
    /// Hides the cursor without changing the application's grab mode or base visibility.
    Hide,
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
#[cfg_attr(feature = "runtime", component(on_add = initialize_cursor_options))]
#[cfg_attr(
    feature = "runtime",
    require(
        CursorOptions,
        AppliedCursorGrab,
        WindowCursorHint,
        WindowImeState,
        WindowImeClient
    )
)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Window {
    pub id: WindowId,
    pub title: String,
    /// The client geometry reported by the windowing system. On Winit, setting a nonzero
    /// physical extent requests a client resize within the windowed size limits. A request
    /// made while returning to windowed mode can take effect after the fullscreen exit.
    /// Fullscreen extent follows the display mode.
    pub resolution: WindowResolution,
    pub mode: WindowMode,
    pub present_mode: PresentMode,
    pub resizable: bool,
    pub focused: bool,
    #[cfg_attr(feature = "serde", serde(default = "default_decorations"))]
    pub decorations: bool,
    /// Transparency hint used when creating the native window.
    #[cfg_attr(feature = "serde", serde(default))]
    pub transparent: bool,
    #[cfg_attr(feature = "serde", serde(default))]
    pub window_level: WindowLevel,
    /// Minimum client width and height in physical pixels.
    #[cfg_attr(feature = "serde", serde(default))]
    pub min_inner_size: Option<(u32, u32)>,
    /// Maximum client width and height in physical pixels. On Winit, a limit that is below
    /// the corresponding minimum is raised to that minimum.
    #[cfg_attr(feature = "serde", serde(default))]
    pub max_inner_size: Option<(u32, u32)>,
    /// Seeds the default [`CursorOptions`] component when this window is added to the world.
    #[cfg_attr(feature = "serde", serde(default))]
    pub initial_cursor: CursorOptions,
}

const fn default_decorations() -> bool {
    true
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
            decorations: default_decorations(),
            transparent: false,
            window_level: WindowLevel::Normal,
            min_inner_size: None,
            max_inner_size: None,
            initial_cursor: CursorOptions::default(),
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

    #[must_use]
    pub fn with_resizable(mut self, resizable: bool) -> Self {
        self.resizable = resizable;
        self
    }

    #[must_use]
    pub fn with_decorations(mut self, decorations: bool) -> Self {
        self.decorations = decorations;
        self
    }

    #[must_use]
    pub fn with_transparent(mut self, transparent: bool) -> Self {
        self.transparent = transparent;
        self
    }

    #[must_use]
    pub fn with_window_level(mut self, window_level: WindowLevel) -> Self {
        self.window_level = window_level;
        self
    }

    #[must_use]
    pub fn with_min_inner_size(mut self, size: impl Into<Option<(u32, u32)>>) -> Self {
        self.min_inner_size = size.into();
        self
    }

    #[must_use]
    pub fn with_max_inner_size(mut self, size: impl Into<Option<(u32, u32)>>) -> Self {
        self.max_inner_size = size.into();
        self
    }

    #[must_use]
    pub fn with_mode(mut self, mode: WindowMode) -> Self {
        self.mode = mode;
        self
    }

    /// Seeds default cursor options when the window is first added. An existing non-default
    /// component takes precedence. Edit [`CursorOptions`] for live changes.
    #[must_use]
    pub fn with_cursor(mut self, cursor: CursorOptions) -> Self {
        self.initial_cursor = cursor;
        self
    }
}

#[cfg(feature = "runtime")]
fn initialize_cursor_options(mut world: DeferredWorld<'_>, context: HookContext) {
    let Some(initial) = world
        .get::<Window>(context.entity)
        .map(|window| window.initial_cursor)
    else {
        return;
    };
    if initial != CursorOptions::default()
        && let Some(mut cursor) = world.get_mut::<CursorOptions>(context.entity)
        && *cursor == CursorOptions::default()
    {
        *cursor = initial;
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

/// Display characteristics reported by the windowing system.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct MonitorInfo {
    pub name: Option<String>,
    pub physical_width: u32,
    pub physical_height: u32,
    pub refresh_rate_millihertz: Option<u32>,
    pub scale_factor: f64,
    pub is_primary: bool,
}

/// Last reported monitor snapshot. A headless or browser host can leave it empty.
#[derive(Debug, Default, Clone, PartialEq)]
#[cfg_attr(feature = "runtime", derive(Resource))]
pub struct Monitors {
    available: Vec<MonitorInfo>,
    current: BTreeMap<WindowId, usize>,
}

impl Monitors {
    #[must_use]
    pub fn as_slice(&self) -> &[MonitorInfo] {
        &self.available
    }

    #[must_use]
    pub fn primary(&self) -> Option<&MonitorInfo> {
        self.available.iter().find(|monitor| monitor.is_primary)
    }

    #[must_use]
    pub fn current(&self, window: WindowId) -> Option<&MonitorInfo> {
        self.current
            .get(&window)
            .and_then(|&index| self.available.get(index))
    }
}

/// An OS file drag or drop targeting a window. Each hovered or dropped file has its own message.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "runtime", derive(Message))]
pub enum FileDropEvent {
    Hovered { window: WindowId, path: PathBuf },
    Dropped { window: WindowId, path: PathBuf },
    Cancelled { window: WindowId },
}

impl FileDropEvent {
    #[must_use]
    pub const fn window_id(&self) -> WindowId {
        match self {
            Self::Hovered { window, .. }
            | Self::Dropped { window, .. }
            | Self::Cancelled { window } => *window,
        }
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

/// Platform observations available immediately after the driver publishes them.
/// `WindowPlugin` clears this snapshot at the end of the ordinary frame (`Last`).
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
        assert!(window.resizable);
        assert!(window.decorations);
        assert!(!window.transparent);
        assert_eq!(window.window_level, WindowLevel::Normal);
        assert_eq!(window.min_inner_size, None);
        assert_eq!(window.max_inner_size, None);
        assert_eq!(window.initial_cursor, CursorOptions::default());
    }

    #[test]
    fn window_builders_preserve_existing_constructor_data() {
        let resolution = WindowResolution::new(960, 540).with_scale_factor(1.5);
        let cursor = CursorOptions::locked_hidden();
        let window = Window::new("configured", resolution)
            .with_id(WindowId::new(7))
            .with_resizable(false)
            .with_decorations(false)
            .with_transparent(true)
            .with_window_level(WindowLevel::AlwaysOnBottom)
            .with_min_inner_size((320, 180))
            .with_max_inner_size(Some((1920, 1080)))
            .with_mode(WindowMode::BorderlessFullscreen)
            .with_cursor(cursor);

        assert_eq!(window.id, WindowId::new(7));
        assert_eq!(window.title, "configured");
        assert_eq!(window.resolution, resolution);
        assert!(!window.resizable);
        assert!(!window.decorations);
        assert!(window.transparent);
        assert_eq!(window.window_level, WindowLevel::AlwaysOnBottom);
        assert_eq!(window.min_inner_size, Some((320, 180)));
        assert_eq!(window.max_inner_size, Some((1920, 1080)));
        assert_eq!(window.mode, WindowMode::BorderlessFullscreen);
        assert_eq!(window.initial_cursor, cursor);

        let window = window.with_min_inner_size(None).with_max_inner_size(None);
        assert_eq!(window.min_inner_size, None);
        assert_eq!(window.max_inner_size, None);
    }

    #[test]
    fn monitor_snapshot_distinguishes_current_and_primary_monitors() {
        let window = WindowId::new(2);
        let primary = MonitorInfo {
            name: Some("Display".into()),
            physical_width: 2560,
            physical_height: 1440,
            refresh_rate_millihertz: Some(144_000),
            scale_factor: 1.25,
            is_primary: true,
        };
        let secondary = MonitorInfo {
            name: None,
            refresh_rate_millihertz: None,
            scale_factor: 2.0,
            is_primary: false,
            ..primary.clone()
        };
        let monitors = Monitors {
            available: vec![secondary.clone(), primary.clone()],
            current: BTreeMap::from([(window, 0)]),
        };

        assert_eq!(monitors.primary(), Some(&primary));
        assert_eq!(monitors.current(window), Some(&secondary));
        assert_eq!(monitors.current(WindowId::PRIMARY), None);
        assert_eq!(monitors.as_slice(), &[secondary, primary]);
        assert_eq!(Monitors::default().primary(), None);
        assert!(Monitors::default().as_slice().is_empty());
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

    #[cfg(feature = "runtime")]
    #[test]
    fn cursor_builder_seeds_the_component_and_allows_live_overrides() {
        let mut world = nara_ecs::World::new();
        let initial = CursorOptions::locked_hidden();
        let configured = Window::default().with_cursor(initial);
        let window = world.spawn(configured.clone()).id();
        assert_eq!(world.get::<CursorOptions>(window), Some(&initial));

        world.entity_mut(window).insert(CursorOptions::default());
        assert_eq!(
            world.get::<CursorOptions>(window),
            Some(&CursorOptions::default())
        );

        let explicit = CursorOptions {
            icon: CursorIcon::Text,
            ..CursorOptions::default()
        };
        let override_window = world.spawn((configured, explicit)).id();
        assert_eq!(world.get::<CursorOptions>(override_window), Some(&explicit));
    }
}

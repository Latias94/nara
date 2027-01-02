//! Winit runners for native windows and browser canvases.
//!
//! On iOS the OS owns the main loop. Native callers can also select
//! `WinitSession::run_app` on a fresh Android or desktop loop. This consumes the
//! physical loop. Android callers pass `WinitEventLoop::new(app)` from `android_main`.
//!
//! NativeActivity uses the android-native-activity feature. GameActivity applications
//! enable winit/android-game-activity on the same Winit dependency in their Android
//! entry crate and enable nara_window/winit. Select one activity per Android binary.
//!
//! On the web, `WinitRunner::spawn_with_presentation` starts the browser event loop.
//! On desktop, a process owner can move one `WinitEventLoop` through sequential native
//! sessions. Only `WinitSession::into_retired` releases it, after Runtime, presentation,
//! providers and native windows have all retired. An incomplete session retains the pump.
//!
//! Logical retirement leaves the physical loop running. In pinned Winit 0.30.13, Windows resets
//! its runner after `PumpStatus::Exit`, but X11/Wayland pumping does not clear the exit flag.
//! Normal handoff therefore does not request native exit or depend on platform-specific reset.
//! A new session first drains pending events without a Runtime or windows, then creates its own
//! window inside a real native callback on the already resumed loop. Actual suspend/resume
//! callbacks remain synchronous; no lifecycle event or Runtime generation is fabricated.
//!
//! Window callbacks require the current session's native-window mapping. Draining before new
//! native creation also prevents buffered events from acquiring meaning through reused native
//! window identifiers. Session wake tickets are allocated by this physical pump and never reused:
//! even a late old proxy wake cannot drain another session's mailbox or request a frame.

mod app_events;
mod event_loop;
#[cfg(any(test, target_arch = "wasm32"))]
mod ime_geometry;
mod input_events;
mod keyboard;
mod maintenance_wake;
mod monitors;
#[cfg(all(test, target_os = "windows"))]
#[path = "../../tests/unit/winit/native_tests/mod.rs"]
mod native_tests;
#[cfg(any(test, target_arch = "wasm32"))]
mod pointer_lock;
#[cfg(any(test, target_os = "android", target_os = "ios"))]
mod safe_area;
#[cfg(not(target_arch = "wasm32"))]
mod session;
mod shutdown;
#[cfg(all(
    feature = "supervised-play",
    any(
        target_os = "windows",
        target_os = "macos",
        target_os = "linux",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    )
))]
pub mod supervised;
#[cfg(target_arch = "wasm32")]
mod web;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub use web::report_web_error;
mod window_controls;
mod window_mode;

pub use keyboard::{
    UnsupportedKeyboardBinding, convert_key_code, convert_physical_key,
    validate_action_map_keyboard,
};
pub use maintenance_wake::WinitMaintenanceWake;
#[cfg(target_os = "android")]
pub use winit::platform::android::activity::AndroidApp;

use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
    time::Duration,
};

#[cfg(all(test, not(target_arch = "wasm32")))]
use crate::{
    Window, WindowEvent, WindowResolution,
    backend::{WindowHandleProvider, WindowPresentationRequirement},
};
use crate::{WindowId, backend::BackendWindowHandles};
use bevy_platform::time::Instant;
use nara_app::{
    AppExit, AppRunError, RuntimeControl, RuntimeControlRequestResult, RuntimeDriveError,
    RuntimeDriverScope, RuntimeFault, RuntimeFrameKind, RuntimeInstance, RuntimeScopeError,
    RuntimeState, RuntimeWorldAccessError,
};
#[cfg(all(test, not(target_arch = "wasm32")))]
use nara_app::{
    RuntimeControlRejection, RuntimeControlStatus, RuntimeControlTicket, RuntimeTimeContinuation,
    RuntimeTimeContinuationError, RuntimeTimeContinuationRejection,
};
#[cfg(all(test, not(target_arch = "wasm32")))]
use nara_ecs::{Entity, Messages};
use nara_input::{InputEdgeKind, InputWindowEvent, MouseButton};
#[cfg(all(test, not(target_arch = "wasm32")))]
use nara_input::{InputSeatId, KeyCode};
#[cfg(target_arch = "wasm32")]
use winit::event::{DeviceEvent as WinitDeviceEvent, DeviceId as WinitDeviceId};
#[cfg(any(all(test, target_os = "windows"), target_arch = "wasm32"))]
use winit::event_loop::ActiveEventLoop;
#[cfg(not(target_arch = "wasm32"))]
use winit::event_loop::EventLoop;
#[cfg(all(test, target_os = "windows"))]
use winit::{
    application::ApplicationHandler,
    event_loop::ControlFlow,
    platform::pump_events::{EventLoopExtPumpEvents, PumpStatus},
};
#[cfg(all(test, not(target_arch = "wasm32")))]
use winit::{
    dpi::PhysicalSize,
    event::{ElementState, RawKeyEvent},
    keyboard::{KeyCode as WinitKeyCode, PhysicalKey},
};
use winit::{
    event::{MouseButton as WinitMouseButton, WindowEvent as WinitWindowEvent},
    event_loop::EventLoopProxy,
    window::{Window as WinitWindow, WindowId as WinitWindowId},
};

#[cfg(any(test, target_arch = "wasm32"))]
use app_events::configured_window_target;
#[cfg(all(test, target_os = "windows"))]
use app_events::window_event_requests_frame;
use app_events::{button_phase, window_input};
#[cfg(all(test, not(target_arch = "wasm32")))]
use app_events::{configured_primary_window, should_process_window_event_during_shutdown};
#[cfg(target_arch = "wasm32")]
use event_loop::build_event_loop;
#[cfg(all(test, not(target_arch = "wasm32")))]
use event_loop::{NoPresentationDriver, bounded_pump_timeout};
use maintenance_wake::MaintenanceWakeState;
use window_controls::NativeWindowControls;

/// Presentation integration supplied by the Winit runner.
///
/// The driver retains outstanding render work through shutdown and retires the original native
/// surfaces even if the runtime has already stopped.
pub trait WinitPresentationDriver {
    /// Installs the session wake used to service presentation callbacks at the owner boundary.
    fn set_maintenance_wake(&mut self, _wake: WinitMaintenanceWake) {}

    fn maintain(
        &mut self,
        runtime: &mut RuntimeInstance,
        handles: &BackendWindowHandles,
        now: Instant,
    ) -> Result<WinitPresentationProgress, AppRunError>;

    /// Synchronously reclaim all outstanding drawables and release all surface owners,
    /// even on failure. The runner audits the original authority before returning to Winit.
    /// Drivers without native surfaces have nothing to retire.
    #[cfg(not(target_arch = "wasm32"))]
    fn suspend(
        &mut self,
        _runtime: &mut RuntimeInstance,
        _handles: &BackendWindowHandles,
        _now: Instant,
    ) -> Result<(), AppRunError> {
        Ok(())
    }

    /// Returns `true` after graphics work and native surfaces have retired.
    fn retire(
        &mut self,
        runtime: &mut RuntimeInstance,
        handles: &BackendWindowHandles,
        window_ids: &[WindowId],
        now: Instant,
    ) -> Result<bool, AppRunError>;
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WinitPresentationProgress {
    pub exit: Option<AppExit>,
    pub next_wake: Option<Instant>,
}

impl WinitPresentationProgress {
    /// Merge the reducer's absolute deadline with callback-driven presenter work.
    /// The host supplies the same origin it uses for LifecycleEnvelope::observed_ms.
    pub fn include_recovery(&mut self, lifecycle: &crate::LifecycleStateMachine, origin: Instant) {
        if let Some(wake) = lifecycle
            .next_wake()
            .and_then(|ms| origin.checked_add(Duration::from_millis(ms)))
        {
            self.next_wake = Some(self.next_wake.map_or(wake, |prior| prior.min(wake)));
        }
    }
}

const DEFAULT_NATIVE_RETIREMENT_BUDGET: Duration = Duration::from_secs(5);
const RUNTIME_CLOSE_POLL_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventLoopDirective {
    None,
    Poll,
    Wait,
    WaitUntil(Instant),
    Exit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WinitShutdownState {
    Running,
    Retiring,
    Complete,
}

#[derive(Debug)]
enum WinitUserEvent {
    MaintenanceWake(SessionWakeId),
    #[cfg(target_arch = "wasm32")]
    WebInput(WindowId, web::WebInput),
    #[cfg(all(test, target_os = "windows"))]
    NativeTest(native_tests::NativeTestEvent),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SessionWakeId(u64);

impl WinitShutdownState {
    const fn is_started(self) -> bool {
        !matches!(self, Self::Running)
    }
}

/// One move-only, thread-bound physical Winit event pump.
///
/// Create it on the main thread and keep it on that thread. Like Winit's native loop, this owner
/// is neither `Send` nor `Sync`. Creating a second loop in the same process is unsupported by
/// Winit, including after the first has been dropped. Move the retired owner into
/// [`WinitRunner::run_on`] to run another logical App instead.
///
/// No native loop, event proxy or raw handle is exposed through this API.
#[must_use = "retain the physical event loop to run subsequent native sessions"]
#[cfg(not(target_arch = "wasm32"))]
pub struct WinitEventLoop {
    event_loop: EventLoop<WinitUserEvent>,
    #[cfg(not(target_os = "ios"))]
    resumed: bool,
    #[cfg(not(target_os = "ios"))]
    needs_drain: bool,
    #[cfg(not(target_os = "ios"))]
    handoff_deadline: Option<Instant>,
    #[cfg(not(target_os = "ios"))]
    handoff_warnings: Vec<Instant>,
    next_wake_id: u64,
}

/// Winit event-loop runner configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WinitRunner {
    pub control_flow: WinitControlFlow,
    initial_visibility: bool,
}

/// Progress of the original native session, including retained incomplete cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(not(target_arch = "wasm32"))]
pub enum WinitRunProgress {
    Running,
    Retiring,
    Retired,
    Incomplete,
}

/// A thread-bound native aggregate retaining the original event pump and target authority.
///
/// On pump-capable platforms `poll` services one native pump without closing a live application. [`Self::execute`]
/// blocks until retirement or incomplete cleanup, and explicitly retries an incomplete close.
/// Dropping an unfinished session makes one best-effort close attempt and releases its owners.
#[must_use = "an incomplete native session must retain and retire its owners"]
#[cfg(not(target_arch = "wasm32"))]
pub struct WinitSession {
    app: Option<WinitApp>,
    event_loop: Option<WinitEventLoop>,
    executed: bool,
}

/// Terminal result and stopped Runtime, available only after all native owners have retired.
#[derive(Debug)]
#[cfg(not(target_arch = "wasm32"))]
pub struct WinitRetiredSession {
    pub runtime: RuntimeInstance,
    pub result: Result<AppExit, AppRunError>,
    /// The original physical pump, released only after full retirement.
    ///
    /// OS-owned runs consume the loop. Construction failure also leaves this empty.
    pub event_loop: Option<WinitEventLoop>,
}

/// Event-loop scheduling mode exposed without leaking winit types into nara APIs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WinitControlFlow {
    /// Drive Runtime frames continuously at desktop service boundaries or browser redraws.
    Poll,
    /// Drive frames for native window/input demand; service presentation wakes without a frame.
    Wait,
}

struct WinitApp {
    runtime: RuntimeInstance,
    presentation: Box<dyn WinitPresentationDriver>,
    nara_windows_by_winit: HashMap<WinitWindowId, WindowId>,
    platform_windows: HashMap<WindowId, Arc<WinitWindow>>,
    owned_window_ids: BTreeSet<WindowId>,
    suspended_at: Option<Instant>,
    last_frame: Instant,
    frame_requested: bool,
    paused_frame_complete: bool,
    #[cfg(all(
        feature = "supervised-play",
        not(any(target_os = "ios", target_os = "android", target_arch = "wasm32"))
    ))]
    bridge: supervised::BridgeState,
    initial_visibility: bool,
    window_controls: Option<NativeWindowControls>,
    #[cfg(target_arch = "wasm32")]
    web_canvas: Option<web::WebCanvas>,
    #[cfg(target_arch = "wasm32")]
    web_initialized: bool,
    exit: AppExit,
    primary_failure: Option<AppRunError>,
    presentation_failure: Option<AppRunError>,
    runtime_close_failure: Option<AppRunError>,
    native_retirement_failure: Option<AppRunError>,
    #[cfg(not(target_arch = "wasm32"))]
    surface_authority: crate::backend::NativeSurfaceAuthority,
    backend_windows: BackendWindowHandles,
    shutdown: WinitShutdownState,
    control_flow: WinitControlFlow,
    native_retirement_budget: Duration,
    retirement_deadline: Option<Instant>,
    #[cfg(not(target_arch = "wasm32"))]
    cleanup_incomplete: bool,
    presentation_next_wake: Option<Instant>,
    presentation_retired: bool,
    providers_released: bool,
    destroy_on_release: bool,
    #[cfg(not(target_arch = "wasm32"))]
    boundary_serviced: bool,
    runtime_close_incomplete_observed: bool,
    #[cfg(not(target_arch = "wasm32"))]
    os_owned: bool,
    #[cfg(not(target_arch = "wasm32"))]
    retirement_grace: bool,
    accessibility_windows: BTreeSet<WindowId>,
    native_resumed: bool,
    input_windows: HashMap<WindowId, input_events::WindowInput>,
    #[cfg(all(test, not(target_arch = "wasm32")))]
    test_platform_focus: HashMap<WindowId, bool>,
    event_proxy: Option<EventLoopProxy<WinitUserEvent>>,
    session_wake_id: Option<SessionWakeId>,
    maintenance_wake: Option<Arc<MaintenanceWakeState>>,
}

impl WinitApp {
    fn new(
        runtime: RuntimeInstance,
        presentation: Box<dyn WinitPresentationDriver>,
        control_flow: WinitControlFlow,
        native_retirement_budget: Duration,
    ) -> Self {
        let (backend_windows, primary_failure) =
            match runtime.world().get_resource::<BackendWindowHandles>() {
                Some(handles) => (handles.clone(), None),
                // No native target exists at construction. This private empty authority cannot
                // replace a registered authority or establish presentation retirement.
                None => (
                    BackendWindowHandles::default(),
                    Some(AppRunError::runner("backend window authority is missing")),
                ),
            };
        Self {
            runtime,
            presentation,
            nara_windows_by_winit: HashMap::new(),
            platform_windows: HashMap::new(),
            owned_window_ids: BTreeSet::new(),
            suspended_at: None,
            last_frame: Instant::now(),
            frame_requested: true,
            paused_frame_complete: false,
            #[cfg(all(
                feature = "supervised-play",
                not(any(target_os = "ios", target_os = "android", target_arch = "wasm32"))
            ))]
            bridge: supervised::BridgeState::default(),
            initial_visibility: true,
            window_controls: None,
            #[cfg(target_arch = "wasm32")]
            web_canvas: None,
            #[cfg(target_arch = "wasm32")]
            web_initialized: false,
            exit: AppExit::Success,
            primary_failure,
            presentation_failure: None,
            runtime_close_failure: None,
            native_retirement_failure: None,
            #[cfg(not(target_arch = "wasm32"))]
            surface_authority: crate::backend::NativeSurfaceAuthority::for_runner(
                backend_windows.clone(),
            ),
            backend_windows,
            shutdown: WinitShutdownState::Running,
            control_flow,
            native_retirement_budget,
            retirement_deadline: None,
            #[cfg(not(target_arch = "wasm32"))]
            cleanup_incomplete: false,
            presentation_next_wake: None,
            presentation_retired: false,
            providers_released: false,
            destroy_on_release: cfg!(any(target_os = "android", target_os = "ios")),
            #[cfg(not(target_arch = "wasm32"))]
            boundary_serviced: false,
            runtime_close_incomplete_observed: false,
            #[cfg(not(target_arch = "wasm32"))]
            os_owned: false,
            #[cfg(not(target_arch = "wasm32"))]
            retirement_grace: false,
            accessibility_windows: BTreeSet::new(),
            native_resumed: false,
            input_windows: HashMap::new(),
            #[cfg(all(test, not(target_arch = "wasm32")))]
            test_platform_focus: HashMap::new(),
            event_proxy: None,
            session_wake_id: None,
            maintenance_wake: None,
        }
    }

    fn with_driver_scope<R: Copy, E>(
        &mut self,
        operation: impl FnOnce(&mut RuntimeDriverScope<'_>) -> Result<R, E>,
    ) -> Result<R, AppRunError> {
        self.paused_frame_complete = false;
        self.frame_requested = self.accepts_frame_requests();
        with_runtime_driver_scope(&mut self.runtime, operation)
    }

    fn is_healthy_live(&self) -> bool {
        self.shutdown == WinitShutdownState::Running
            && self.primary_failure.is_none()
            && self.presentation_failure.is_none()
            && self.runtime_close_failure.is_none()
            && self.native_retirement_failure.is_none()
            && self.runtime.fault().is_none()
            && matches!(
                self.runtime.state(),
                RuntimeState::Running | RuntimeState::Paused
            )
    }

    fn accepts_frame_requests(&self) -> bool {
        cfg!(target_arch = "wasm32") || self.native_resumed
    }

    fn request_frame(&mut self) {
        self.paused_frame_complete = false;
        self.frame_requested = self.accepts_frame_requests();
        #[cfg(not(target_arch = "wasm32"))]
        if self.frame_requested {
            for window in self.platform_windows.values() {
                window.request_redraw();
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn service_boundary_transition(&mut self, now: Instant) -> EventLoopDirective {
        if self.shutdown.is_started() {
            return self.poll_native_shutdown_once(now);
        }
        if !self.native_resumed {
            return EventLoopDirective::Wait;
        }
        #[cfg(target_os = "windows")]
        if let Err(error) = self.check_win32_capture() {
            self.record_primary_failure(error);
            return self.begin_shutdown_transition(now);
        }
        if self.control_flow == WinitControlFlow::Wait && !self.frame_requested {
            return self.maintain_transition(now);
        }
        let delta = now.saturating_duration_since(self.last_frame);
        self.last_frame = now;
        self.run_frame_transition(delta)
    }

    fn run_frame_transition(&mut self, delta: Duration) -> EventLoopDirective {
        self.frame_requested = false;
        self.paused_frame_complete = false;
        #[cfg(all(
            feature = "supervised-play",
            not(any(target_os = "ios", target_os = "android", target_arch = "wasm32"))
        ))]
        let before_tick = self.bridge_fixed_tick();
        if let Err(error) = self.sync_surface_input() {
            self.record_primary_failure(error);
            return self.begin_shutdown_transition(Instant::now());
        }
        let outcome = self.runtime.drive_elapsed(delta);
        #[cfg(all(
            feature = "supervised-play",
            not(any(target_os = "ios", target_os = "android", target_arch = "wasm32"))
        ))]
        {
            self.sync_bridge_control();
            if outcome
                .as_ref()
                .is_ok_and(|outcome| outcome.frame().is_some())
            {
                self.bridge.phase = if self.bridge_fixed_tick() != before_tick {
                    supervised::LiveSamplePhase::PostFixed
                } else {
                    supervised::LiveSamplePhase::PreFixed
                };
            }
        }
        if let Ok(outcome) = &outcome
            && self.is_healthy_live()
            && self.runtime.state() == RuntimeState::Paused
            && outcome.frame().is_some_and(|frame| frame.exit.is_none())
        {
            match outcome.frame_kind() {
                Some(RuntimeFrameKind::FullFrame) => self.paused_frame_complete = true,
                Some(RuntimeFrameKind::ExactFixedTick) => self.request_frame(),
                None => {}
            }
        }
        let now = Instant::now();
        // Return original presentation/UI facts before interpreting success, failure or exit.
        let presentation_shutdown = self.maintain_presentation(now);
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                self.record_primary_failure(runtime_drive_error(error));
                return self.begin_shutdown_transition(now);
            }
        };

        if presentation_shutdown {
            return self.begin_shutdown_transition(now);
        }

        if let Some(exit) = outcome.frame().and_then(|frame| frame.exit) {
            self.exit = exit;
            return self.begin_shutdown_transition(now);
        }

        if matches!(
            outcome.state(),
            RuntimeState::Stopping | RuntimeState::CloseIncomplete | RuntimeState::Stopped
        ) {
            return self.begin_shutdown_transition(now);
        }

        if let Some(fault) = self.runtime.fault() {
            self.record_primary_failure(runtime_fault_error(fault));
            return self.begin_shutdown_transition(now);
        }

        if outcome.frame_kind() == Some(RuntimeFrameKind::FullFrame)
            && let Err(error) = self.finish_canceled_close()
        {
            self.record_primary_failure(error);
            return self.begin_shutdown_transition(now);
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.control_flow == WinitControlFlow::Poll {
            for window in self.platform_windows.values() {
                window.request_redraw();
            }
        }
        self.finish_running_transition(now)
    }

    fn maintain_transition(&mut self, now: Instant) -> EventLoopDirective {
        if !self.accepts_frame_requests() {
            return EventLoopDirective::Wait;
        }
        let shutdown_requested = self.maintain_presentation(now);
        if self.runtime.state() == RuntimeState::Faulted
            && let Some(fault) = self.runtime.fault()
        {
            self.record_primary_failure(runtime_fault_error(fault));
        }
        if shutdown_requested
            || !matches!(
                self.runtime.state(),
                RuntimeState::Running | RuntimeState::Paused
            )
        {
            self.begin_shutdown_transition(now)
        } else {
            self.finish_running_transition(now)
        }
    }

    fn finish_running_transition(&mut self, now: Instant) -> EventLoopDirective {
        // Apply controls after presentation. Reported geometry takes effect in the next App
        // frame, and presentation may have published a new IME area.
        if let Err(error) = self
            .sync_surface_input()
            .and_then(|()| self.sync_window_controls())
        {
            self.record_primary_failure(error);
            return self.begin_shutdown_transition(now);
        }
        self.running_directive()
    }

    fn finish_canceled_close(&mut self) -> Result<(), AppRunError> {
        if let Some(controls) = self.window_controls.as_mut()
            && std::mem::take(&mut controls.close_pending)
        {
            // CloseRequested fences projected input. A full frame that stays live has canceled
            // the request, so reopening that input endpoint does not require an OS focus change.
            let id = controls.id;
            if self.is_window_focused(id) {
                self.submit_input(id, InputEdgeKind::Window(InputWindowEvent::Focused(true)))?;
            }
        }
        Ok(())
    }

    fn maintain_presentation(&mut self, now: Instant) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.boundary_serviced = true;
            if !self.native_resumed
                && matches!(
                    self.runtime.state(),
                    RuntimeState::Running | RuntimeState::Paused
                )
            {
                return false;
            }
        }
        self.maintain_targets(now)
    }

    fn maintain_targets(&mut self, now: Instant) -> bool {
        if let Some(machine) = self
            .runtime
            .world()
            .get_resource::<crate::LifecycleStateMachine>()
        {
            machine.advance_clock(now);
        }
        #[cfg(all(
            feature = "supervised-play",
            not(any(target_os = "ios", target_os = "android", target_arch = "wasm32"))
        ))]
        let before = self
            .owned_window_ids
            .iter()
            .map(|&id| (id, self.backend_windows.current_presentation(id)))
            .collect::<Vec<_>>();
        match self
            .presentation
            .maintain(&mut self.runtime, &self.backend_windows, now)
        {
            Ok(mut progress) => {
                if let Some(machine) = self
                    .runtime
                    .world()
                    .get_resource::<crate::LifecycleStateMachine>()
                {
                    progress.include_recovery(machine, machine.clock_origin().unwrap_or(now));
                }
                #[cfg(all(
                    feature = "supervised-play",
                    not(any(target_os = "ios", target_os = "android", target_arch = "wasm32"))
                ))]
                {
                    let mut presented = false;
                    let mut new_presentation = false;
                    for (id, previous) in before {
                        let current = self.backend_windows.current_presentation(id);
                        presented |= current.is_some();
                        new_presentation |= current.is_some() && current != previous;
                    }
                    if new_presentation {
                        self.bridge.phase = supervised::LiveSamplePhase::PostPresent;
                    } else if !presented
                        && self.bridge.phase == supervised::LiveSamplePhase::PostPresent
                    {
                        self.bridge.phase = supervised::LiveSamplePhase::PreFixed;
                    }
                }
                self.presentation_next_wake = progress.next_wake;
                if let Some(exit) = progress.exit {
                    self.exit = exit;
                    return true;
                }
                false
            }
            Err(error) => {
                self.presentation_failure.get_or_insert(error);
                true
            }
        }
    }

    fn running_directive(&self) -> EventLoopDirective {
        if self.frame_requested {
            return EventLoopDirective::Poll;
        }
        match (self.control_flow, self.presentation_next_wake) {
            (WinitControlFlow::Poll, _) => EventLoopDirective::Poll,
            (WinitControlFlow::Wait, Some(wake)) => EventLoopDirective::WaitUntil(wake),
            (WinitControlFlow::Wait, None) => EventLoopDirective::Wait,
        }
    }

    fn bind_event_proxy(&mut self, proxy: EventLoopProxy<WinitUserEvent>, wake_id: SessionWakeId) {
        self.event_proxy = Some(proxy);
        self.session_wake_id = Some(wake_id);
        self.maintenance_wake = Some(Arc::new(MaintenanceWakeState::default()));
        if let Some(wake) = self.maintenance_wake() {
            self.presentation.set_maintenance_wake(wake);
        }
    }

    fn maintenance_wake(&self) -> Option<WinitMaintenanceWake> {
        if !self.is_healthy_live() {
            return None;
        }
        let state = self
            .maintenance_wake
            .as_ref()
            .filter(|state| state.is_live())?;
        Some(WinitMaintenanceWake::new(
            self.event_proxy.as_ref()?.clone(),
            self.session_wake_id?,
            state.clone(),
        ))
    }

    fn handle_maintenance_wake(&mut self, wake_id: SessionWakeId) -> bool {
        if !self.is_healthy_live() || self.session_wake_id != Some(wake_id) {
            return false;
        }
        self.maintenance_wake
            .as_ref()
            .is_some_and(|state| state.acknowledge())
    }

    fn revoke_maintenance_wake(&self) {
        if let Some(state) = self.maintenance_wake.as_ref() {
            state.revoke();
        }
    }

    fn request_runtime_control(&mut self, control: RuntimeControl) -> RuntimeControlRequestResult {
        #[cfg(all(
            feature = "supervised-play",
            not(any(target_os = "ios", target_os = "android", target_arch = "wasm32"))
        ))]
        self.sync_bridge_control();
        let result = self.runtime.request_control(control);
        #[cfg(all(
            feature = "supervised-play",
            not(any(target_os = "ios", target_os = "android", target_arch = "wasm32"))
        ))]
        if let RuntimeControlRequestResult::Accepted(ticket) = result
            && control != RuntimeControl::RetryClose
        {
            self.bridge.control_ticket = Some(ticket);
        }
        result
    }
}

// This convenience is limited to copyable driver facts. Owned extraction and retirement above
// reconcile their outputs explicitly before returning a post-operation fault.
fn with_runtime_driver_scope<R: Copy, E>(
    runtime: &mut RuntimeInstance,
    operation: impl FnOnce(&mut RuntimeDriverScope<'_>) -> Result<R, E>,
) -> Result<R, AppRunError> {
    let outcome = runtime
        .with_driver_scope(operation)
        .map_err(runtime_scope_error)?;
    let output = outcome
        .output
        .map_err(|_| AppRunError::runner("runtime driver operation failed"))?;
    if let Some(fault) = outcome.post_operation_fault {
        return Err(runtime_fault_error(&fault));
    }
    Ok(output)
}

fn runtime_drive_error(error: RuntimeDriveError) -> AppRunError {
    runtime_fault_error(error.fault())
}

fn runtime_scope_error(error: RuntimeScopeError) -> AppRunError {
    match error {
        RuntimeScopeError::Unavailable { .. } => {
            AppRunError::runner("runtime driver scope is unavailable")
        }
        RuntimeScopeError::Faulted { fault } => runtime_fault_error(&fault),
    }
}

fn runtime_fault_error(fault: &RuntimeFault) -> AppRunError {
    AppRunError::managed_runtime_fault(fault)
}

#[must_use]
pub fn convert_mouse_button(button: WinitMouseButton) -> MouseButton {
    match button {
        WinitMouseButton::Left => MouseButton::Left,
        WinitMouseButton::Right => MouseButton::Right,
        WinitMouseButton::Middle => MouseButton::Middle,
        WinitMouseButton::Back => MouseButton::Other(4),
        WinitMouseButton::Forward => MouseButton::Other(5),
        WinitMouseButton::Other(button) => MouseButton::Other(button),
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "../../tests/unit/winit/session/mod.rs"]
mod tests;

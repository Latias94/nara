//! Winit runners for desktop windows and browser canvases.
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

mod input_events;
mod keyboard;
mod maintenance_wake;
mod monitors;
#[cfg(all(test, target_os = "windows"))]
mod native_tests;
#[cfg(all(feature = "supervised-play", any(unix, windows)))]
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

use maintenance_wake::MaintenanceWakeState;
use window_controls::NativeWindowControls;

use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
    time::Duration,
};

#[cfg(not(target_arch = "wasm32"))]
use crate::backend::WindowPresentationRequirement;
use crate::{
    FileDropEvent, Window, WindowEvent, WindowId, WindowResizeSync, WindowResolution,
    backend::{BackendWindowHandles, WindowHandleProvider, WindowTargetPhase},
    push_window_driver_event,
};
use bevy_platform::time::Instant;
use nara_app::{
    AppExit, AppRunError, RuntimeControl, RuntimeControlRequestResult, RuntimeDriveError,
    RuntimeDriverScope, RuntimeFault, RuntimeFrameKind, RuntimeInstance, RuntimeScopeError,
    RuntimeState, RuntimeWorldAccessError,
};
#[cfg(not(target_arch = "wasm32"))]
use nara_app::{
    RuntimeControlRejection, RuntimeControlStatus, RuntimeControlTicket, RuntimeScopeOutcome,
    RuntimeTimeContinuation, RuntimeTimeContinuationError, RuntimeTimeContinuationRejection,
};
use nara_ecs::{Entity, bevy_ecs::message::Messages};
use nara_input::{
    ButtonTransitionPhase, InputEdge, InputEdgeKind, InputPointerId, InputSeatId, InputWindowEvent,
    InputWindowId, KeyCode, KeyboardContext, MouseButton,
};
#[cfg(all(test, not(target_arch = "wasm32")))]
use winit::keyboard::{KeyCode as WinitKeyCode, PhysicalKey};
#[cfg(not(target_arch = "wasm32"))]
use winit::{
    application::ApplicationHandler,
    event_loop::ControlFlow,
    platform::pump_events::{EventLoopExtPumpEvents, PumpStatus},
};
use winit::{
    dpi::PhysicalSize,
    event::{
        DeviceEvent as WinitDeviceEvent, DeviceId as WinitDeviceId, ElementState,
        MouseButton as WinitMouseButton, RawKeyEvent, WindowEvent as WinitWindowEvent,
    },
    event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy},
    keyboard::{Key, NamedKey},
    window::{Window as WinitWindow, WindowId as WinitWindowId},
};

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

fn build_event_loop() -> Result<EventLoop<WinitUserEvent>, AppRunError> {
    EventLoop::<WinitUserEvent>::with_user_event()
        .build()
        .map_err(|error| AppRunError::runner(format!("failed to create winit event loop: {error}")))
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
    resumed: bool,
    needs_drain: bool,
    handoff_deadline: Option<Instant>,
    next_wake_id: u64,
}

#[cfg(not(target_arch = "wasm32"))]
impl WinitEventLoop {
    /// Creates the process's physical event loop on its native main thread.
    ///
    /// # Panics
    ///
    /// Winit requires the main thread and may panic if called from another thread.
    pub fn new() -> Result<Self, AppRunError> {
        build_event_loop().map(Self::from_native)
    }

    fn from_native(event_loop: EventLoop<WinitUserEvent>) -> Self {
        Self {
            event_loop,
            resumed: false,
            needs_drain: false,
            handoff_deadline: None,
            next_wake_id: 1,
        }
    }

    fn bind(&mut self, app: &mut WinitApp) -> Result<(), AppRunError> {
        let next = self
            .next_wake_id
            .checked_add(1)
            .ok_or_else(|| AppRunError::runner("winit session wake identity exhausted"))?;
        app.bind_event_proxy(
            self.event_loop.create_proxy(),
            SessionWakeId(self.next_wake_id),
        );
        self.next_wake_id = next;
        self.event_loop
            .set_control_flow(app.control_flow.into_winit());
        Ok(())
    }

    #[cfg(any(
        target_os = "windows",
        target_os = "macos",
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    fn prepare_handoff(
        &mut self,
        budget: Duration,
        session_wake_id: Option<SessionWakeId>,
    ) -> Result<bool, AppRunError> {
        if !self.needs_drain {
            return Ok(true);
        }
        let now = Instant::now();
        let deadline = *self
            .handoff_deadline
            .get_or_insert_with(|| now.checked_add(budget).unwrap_or(now));
        let mut drain = WinitHandoffDrain {
            resumed: &mut self.resumed,
            received_event: false,
            session_wake_id,
            maintenance_wake: None,
        };
        let status = self
            .event_loop
            .pump_app_events(Some(Duration::ZERO), &mut drain);
        let received_event = drain.received_event;
        let maintenance_wake = drain.maintenance_wake;
        if let PumpStatus::Exit(code) = status {
            self.resumed = false;
            return Err(AppRunError::runner(format!(
                "winit event pump exited during session handoff (code {code})"
            )));
        }
        if let Some(wake_id) = maintenance_wake {
            self.event_loop
                .create_proxy()
                .send_event(WinitUserEvent::MaintenanceWake(wake_id))
                .map_err(|_| AppRunError::runner("winit maintenance wake delivery refused"))?;
        }
        if !received_event {
            self.needs_drain = false;
            self.handoff_deadline = None;
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Err(AppRunError::runner("winit session handoff budget expired"));
        }
        Ok(false)
    }

    #[cfg(any(
        target_os = "windows",
        target_os = "macos",
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    fn pump(&mut self, timeout: Option<Duration>, app: &mut WinitApp) -> PumpStatus {
        let status = self.event_loop.pump_app_events(timeout, app);
        self.resumed = !matches!(&status, PumpStatus::Exit(_)) && app.native_resumed;
        status
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl std::fmt::Debug for WinitEventLoop {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WinitEventLoop")
            .finish_non_exhaustive()
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct WinitHandoffDrain<'a> {
    resumed: &'a mut bool,
    received_event: bool,
    session_wake_id: Option<SessionWakeId>,
    maintenance_wake: Option<SessionWakeId>,
}

#[cfg(not(target_arch = "wasm32"))]
impl ApplicationHandler<WinitUserEvent> for WinitHandoffDrain<'_> {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {
        *self.resumed = true;
    }

    fn suspended(&mut self, _event_loop: &ActiveEventLoop) {
        *self.resumed = false;
    }

    fn window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _window_id: WinitWindowId,
        _event: WinitWindowEvent,
    ) {
        self.received_event = true;
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: WinitUserEvent) {
        match event {
            WinitUserEvent::MaintenanceWake(wake_id) if self.session_wake_id == Some(wake_id) => {
                self.maintenance_wake = Some(wake_id);
            }
            _ => self.received_event = true,
        }
    }
}

/// Winit event-loop runner configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WinitRunner {
    pub control_flow: WinitControlFlow,
    initial_visibility: bool,
}

impl WinitRunner {
    #[must_use]
    pub fn new(control_flow: WinitControlFlow) -> Self {
        Self {
            control_flow,
            initial_visibility: true,
        }
    }

    /// Controls initial visibility and focus on desktop windows or a browser canvas.
    #[must_use]
    pub fn with_initial_visibility(mut self, visible: bool) -> Self {
        self.initial_visibility = visible;
        self
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl WinitRunner {
    /// Runs an explicit platform-only session with no presentation owner.
    ///
    /// A Runtime declaring a presentation requirement needs concrete presentation assembly
    /// instead. An incomplete return retains all owners and must be driven again with `execute`.
    pub fn run(self, runtime: RuntimeInstance) -> WinitSession {
        self.run_platform_only(None, runtime)
    }

    /// Runs a platform-only session on an explicitly owned physical event loop.
    ///
    /// The supplied owner is retained even if initial validation fails before native use. It is
    /// returned only by [`WinitSession::into_retired`], together with the stopped Runtime.
    pub fn run_on(self, event_loop: WinitEventLoop, runtime: RuntimeInstance) -> WinitSession {
        self.run_platform_only(Some(event_loop), runtime)
    }

    fn run_platform_only(
        self,
        event_loop: Option<WinitEventLoop>,
        runtime: RuntimeInstance,
    ) -> WinitSession {
        let expects_presentation = runtime
            .world()
            .contains_resource::<WindowPresentationRequirement>();
        let mut app = WinitApp::new(
            runtime,
            Box::new(NoPresentationDriver),
            self.control_flow,
            DEFAULT_NATIVE_RETIREMENT_BUDGET,
        );
        app.initial_visibility = self.initial_visibility;
        if expects_presentation {
            app.record_primary_failure(AppRunError::runner(
                "platform-only Winit run cannot own an expected presentation backend",
            ));
        }
        let mut session = WinitSession::start(app, event_loop);
        session.execute();
        session
    }

    /// Runs the original native session with its presentation driver until exit or retirement.
    pub fn run_with_presentation_on(
        self,
        runtime: RuntimeInstance,
        driver: Box<dyn WinitPresentationDriver>,
        native_retirement_budget: Duration,
        event_loop: Option<WinitEventLoop>,
    ) -> WinitSession {
        let mut session =
            self.start_with_presentation_on(runtime, driver, native_retirement_budget, event_loop);
        session.execute();
        session
    }

    /// Prepares a session that the caller can poll or run with its presentation driver.
    pub fn start_with_presentation_on(
        self,
        runtime: RuntimeInstance,
        driver: Box<dyn WinitPresentationDriver>,
        native_retirement_budget: Duration,
        event_loop: Option<WinitEventLoop>,
    ) -> WinitSession {
        let mut app = WinitApp::new(runtime, driver, self.control_flow, native_retirement_budget);
        app.initial_visibility = self.initial_visibility;
        WinitSession::start(app, event_loop)
    }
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
/// [`Self::poll`] services one native pump without closing a live application. [`Self::execute`]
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
    /// `None` means no pump was supplied and native loop construction was skipped or failed.
    pub event_loop: Option<WinitEventLoop>,
}

#[cfg(not(target_arch = "wasm32"))]
impl std::fmt::Debug for WinitSession {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WinitSession")
            .field("runtime", &self.app.as_ref().map(|app| &app.runtime))
            .field("retired", &self.is_retired())
            .field("retains_event_loop", &self.event_loop.is_some())
            .finish_non_exhaustive()
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl WinitSession {
    fn start(mut app: WinitApp, mut event_loop: Option<WinitEventLoop>) -> Self {
        if event_loop.is_none() && app.primary_failure.is_none() {
            match WinitEventLoop::new() {
                Ok(created) => event_loop = Some(created),
                Err(error) => {
                    app.record_primary_failure(error);
                }
            }
        }
        if app.primary_failure.is_none()
            && let Some(event_loop) = event_loop.as_mut()
            && let Err(error) = event_loop.bind(&mut app)
        {
            app.record_primary_failure(error);
        }
        Self {
            app: Some(app),
            event_loop,
            executed: false,
        }
    }

    #[must_use]
    pub fn runtime(&self) -> &RuntimeInstance {
        // The extraction slot is emptied only while consuming a retired session.
        &self
            .app
            .as_ref()
            .expect("live session owns its Runtime")
            .runtime
    }

    #[cfg(all(feature = "supervised-play", any(unix, windows)))]
    fn bridge_phase(&self) -> supervised::LiveSamplePhase {
        self.app
            .as_ref()
            .map_or(supervised::LiveSamplePhase::PreFixed, |app| {
                app.bridge_phase
            })
    }

    #[cfg(all(feature = "supervised-play", any(unix, windows)))]
    fn bridge_control(&mut self) -> (u64, bool) {
        let app = self.app.as_mut().expect("live session owns its Runtime");
        app.sync_bridge_control();
        (app.bridge_control_gen, app.bridge_control_ticket.is_some())
    }

    #[cfg(all(feature = "supervised-play", any(unix, windows)))]
    fn with_bridge_scope<R>(
        &mut self,
        operation: impl FnOnce(&mut RuntimeDriverScope<'_>) -> R,
    ) -> Result<RuntimeScopeOutcome<R>, RuntimeScopeError> {
        let app = self.app.as_mut().expect("live session owns its Runtime");
        if app.shutdown.is_started() {
            return Err(RuntimeScopeError::Unavailable {
                state: app.runtime.state(),
            });
        }
        app.runtime.with_driver_scope(operation)
    }

    #[cfg(all(feature = "supervised-play", any(unix, windows)))]
    fn bridge_world_changed(&mut self) {
        self.app
            .as_mut()
            .expect("live session owns its Runtime")
            .request_frame();
    }

    #[must_use]
    pub fn is_retired(&self) -> bool {
        self.app
            .as_ref()
            .is_none_or(|app| app.shutdown == WinitShutdownState::Complete)
    }

    /// Returns the cadence selected for the original native session.
    #[must_use]
    pub fn control_flow(&self) -> WinitControlFlow {
        self.app
            .as_ref()
            .expect("live session owns its Runtime")
            .control_flow
    }

    /// Returns a maintenance-only hint for this healthy, bound native session.
    ///
    /// Clones wake the original physical pump without requesting an App frame or changing
    /// elapsed time or paused capture eligibility. Shutdown revokes every clone, and a later
    /// session on the same pump cannot acquire an old hint. No operation result is conveyed.
    #[must_use]
    pub fn maintenance_wake(&self) -> Option<WinitMaintenanceWake> {
        self.app.as_ref()?.maintenance_wake()
    }

    /// Changes native frame cadence without changing Runtime pause or elapsed time.
    ///
    /// Wait preserves pending demand and presentation maintenance, but does not wake for
    /// arbitrary task completion or infer changes in the World. The caller must retain Poll
    /// when its workload needs continuous App stages or real-time rendering. Returning to Poll
    /// requests original frame work. A repeated selection leaves current demand unchanged.
    ///
    /// Returns an error after fault or once original retirement has started.
    pub fn set_control_flow(&mut self, control_flow: WinitControlFlow) -> Result<(), AppRunError> {
        let app = self.app.as_mut().expect("live session owns its Runtime");
        if !app.is_healthy_live() {
            return Err(AppRunError::runner("native frame cadence is unavailable"));
        }
        if app.control_flow != control_flow {
            app.control_flow = control_flow;
            if control_flow == WinitControlFlow::Poll {
                app.request_frame();
            }
        }
        Ok(())
    }

    /// Requests managed control while the original session is healthy and accepting input.
    pub fn request_control(&mut self, control: RuntimeControl) -> RuntimeControlRequestResult {
        let app = self.app.as_mut().expect("live session owns its Runtime");
        if !app.is_healthy_live() {
            return RuntimeControlRequestResult::Rejected(RuntimeControlRejection::InvalidState {
                state: app.runtime.state(),
                control,
            });
        }
        let result = app.request_runtime_control(control);
        if matches!(result, RuntimeControlRequestResult::Accepted(_)) {
            app.request_frame();
            if control == RuntimeControl::Stop {
                app.exit = AppExit::Requested;
                app.begin_shutdown_transition(Instant::now());
            }
        }
        result
    }

    #[must_use]
    pub fn control_status(&self, ticket: RuntimeControlTicket) -> Option<RuntimeControlStatus> {
        self.runtime().control_status(ticket)
    }

    /// Requests a full paused frame without advancing fixed simulation.
    pub fn request_paused_maintenance(&mut self) -> Result<(), AppRunError> {
        let Some(app) = self.app.as_mut() else {
            return Err(AppRunError::runner(
                "native paused maintenance is unavailable",
            ));
        };
        if !app.is_healthy_live() || app.runtime.state() != RuntimeState::Paused {
            return Err(AppRunError::runner(
                "native paused maintenance requires a live paused runtime",
            ));
        }
        app.request_frame();
        Ok(())
    }

    /// Fences new input and begins shutdown of the original Runtime and native owners.
    ///
    /// An incomplete cleanup budget is retained until an explicit [`Self::execute`] retry.
    pub fn request_close(&mut self) {
        if let Some(app) = self.app.as_mut()
            && app.shutdown == WinitShutdownState::Running
        {
            app.exit = AppExit::Requested;
            app.begin_shutdown_transition(Instant::now());
        }
    }

    /// Reports a healthy full paused App frame after the most recent input or control.
    ///
    /// An exact fixed tick alone does not complete the later paused App stages.
    #[must_use]
    pub fn paused_frame_complete(&self) -> bool {
        self.app.as_ref().is_some_and(|app| {
            app.paused_frame_complete
                && app.is_healthy_live()
                && app.runtime.state() == RuntimeState::Paused
        })
    }

    /// Captures scheduling phase after the original session completes healthy paused maintenance.
    pub fn capture_time_continuation(
        &self,
    ) -> Result<RuntimeTimeContinuation, RuntimeTimeContinuationError> {
        self.check_time_continuation_boundary()?;
        self.runtime().capture_time_continuation()
    }

    /// Initializes scheduling phase through the original Runtime's time owner.
    ///
    /// Successful initialization, including application before a fault, requires another original
    /// paused maintenance frame. Refusal before application preserves the prior frame eligibility.
    pub fn restore_time_continuation(
        &mut self,
        value: RuntimeTimeContinuation,
    ) -> Result<(), RuntimeTimeContinuationError> {
        self.check_time_continuation_boundary()?;
        let app = self.app.as_mut().expect("live session owns its Runtime");
        let result = app.runtime.restore_time_continuation(value);
        if result.is_ok() || result.as_ref().is_err_and(|error| error.applied()) {
            app.request_frame();
        }
        result
    }

    fn check_time_continuation_boundary(&self) -> Result<(), RuntimeTimeContinuationError> {
        let app = self.app.as_ref().expect("live session owns its Runtime");
        let state = app.runtime.state();
        if !app.is_healthy_live() || state != RuntimeState::Paused {
            return Err(RuntimeTimeContinuationRejection::Unavailable { state }.into());
        }
        if !self.paused_frame_complete() {
            return Err(RuntimeTimeContinuationRejection::IncompletePausedFrame.into());
        }
        Ok(())
    }

    /// Applies a game-owned command and schedules an App frame on the original window.
    pub fn apply_command<C: nara_ecs::bevy_ecs::system::Command>(
        &mut self,
        command: C,
    ) -> Result<RuntimeScopeOutcome<C::Out>, RuntimeScopeError> {
        let app = self.app.as_mut().expect("live session owns its Runtime");
        if app.shutdown.is_started() {
            return Err(RuntimeScopeError::Unavailable {
                state: app.runtime.state(),
            });
        }
        let result = app.runtime.apply_command(command);
        if result.is_ok() {
            app.paused_frame_complete = false;
            app.request_frame();
        }
        result
    }

    /// Runs a live adapter operation and requests the next App frame.
    pub fn with_driver_scope<R>(
        &mut self,
        operation: impl FnOnce(&mut RuntimeDriverScope<'_>) -> R,
    ) -> Result<RuntimeScopeOutcome<R>, RuntimeScopeError> {
        let app = self.app.as_mut().expect("live session owns its Runtime");
        app.paused_frame_complete = false;
        if app.shutdown.is_started() {
            return Err(RuntimeScopeError::Unavailable {
                state: app.runtime.state(),
            });
        }
        app.request_frame();
        app.runtime.with_driver_scope(operation)
    }

    /// Shows the original live native window after an initially hidden launch.
    ///
    /// # Errors
    ///
    /// Returns an error before native creation, after close, or when the original target is no
    /// longer live. This never creates a replacement window or handle registry.
    pub fn reveal(&mut self) -> Result<(), AppRunError> {
        let app = self.app.as_mut().expect("live session owns its Runtime");
        if !app.is_healthy_live()
            || app.platform_windows.is_empty()
            || app.platform_windows.keys().any(|window_id| {
                !app.owned_window_ids.contains(window_id)
                    || !app
                        .backend_windows
                        .snapshot(*window_id)
                        .is_ok_and(|snapshot| snapshot.phase == WindowTargetPhase::Active)
            })
        {
            return Err(AppRunError::runner(
                "original native window is unavailable for reveal",
            ));
        }
        if !app.initial_visibility {
            app.initial_visibility = true;
            app.sync_window_controls()?;
        }
        for window in app.platform_windows.values() {
            window.set_visible(true);
        }
        app.request_frame();
        Ok(())
    }

    /// Services at most one native pump and its Runtime/presentation maintenance boundary.
    ///
    /// `max_wait` bounds native waiting, not time spent in callbacks, drivers or App execution.
    /// Repeated polls preserve a live session and never renew an incomplete cleanup budget.
    pub fn poll(&mut self, max_wait: Duration) -> WinitRunProgress {
        self.poll_native(Some(max_wait))
    }

    /// Blocks on the original session, or explicitly retries its retained incomplete cleanup.
    pub fn execute(&mut self) -> WinitRunProgress {
        if let Some(app) = self.app.as_mut()
            && app.shutdown != WinitShutdownState::Complete
            && (app.cleanup_incomplete || app.retirement_drive_incomplete(Instant::now()))
        {
            app.cleanup_incomplete = false;
            app.prepare_retirement_retry(Instant::now());
        }
        loop {
            match self.poll_native(None) {
                WinitRunProgress::Running | WinitRunProgress::Retiring => {}
                terminal => return terminal,
            }
        }
    }

    fn poll_native(&mut self, max_wait: Option<Duration>) -> WinitRunProgress {
        self.poll_with(|app, event_loop, first_native_pump| {
            Self::pump_native_once(app, event_loop, first_native_pump, max_wait)
        })
    }

    fn poll_with(
        &mut self,
        pump: impl FnOnce(&mut WinitApp, Option<&mut WinitEventLoop>, bool) -> bool,
    ) -> WinitRunProgress {
        let Some(app) = self.app.as_mut() else {
            return WinitRunProgress::Retired;
        };
        if app.shutdown == WinitShutdownState::Complete {
            return WinitRunProgress::Retired;
        }
        if app.cleanup_incomplete {
            return WinitRunProgress::Incomplete;
        }
        if !app.shutdown.is_started() && !app.is_healthy_live() {
            if let Some(fault) = app.runtime.fault() {
                app.record_primary_failure(runtime_fault_error(fault));
            }
            app.begin_shutdown_transition(Instant::now());
        }
        if let Err(error) = app.sync_window_ime() {
            app.record_primary_failure(error);
            app.begin_shutdown_transition(Instant::now());
        }
        let first_native_pump = !std::mem::replace(&mut self.executed, true);
        let pump_exited = pump(app, self.event_loop.as_mut(), first_native_pump);
        if app.shutdown == WinitShutdownState::Complete {
            WinitRunProgress::Retired
        } else if pump_exited || app.retirement_drive_incomplete(Instant::now()) {
            app.cleanup_incomplete = true;
            WinitRunProgress::Incomplete
        } else if app.shutdown.is_started() {
            WinitRunProgress::Retiring
        } else {
            WinitRunProgress::Running
        }
    }

    fn pump_native_once(
        app: &mut WinitApp,
        event_loop: Option<&mut WinitEventLoop>,
        first_native_pump: bool,
        max_wait: Option<Duration>,
    ) -> bool {
        if let Some(event_loop) = event_loop.filter(|_| app.event_proxy.is_some()) {
            #[cfg(any(
                target_os = "windows",
                target_os = "macos",
                target_os = "linux",
                target_os = "android",
                target_os = "freebsd",
                target_os = "dragonfly",
                target_os = "netbsd",
                target_os = "openbsd"
            ))]
            {
                if !app.shutdown.is_started() && event_loop.needs_drain {
                    if let Err(error) = event_loop
                        .prepare_handoff(app.native_retirement_budget, app.session_wake_id)
                    {
                        app.record_primary_failure(error);
                        app.begin_shutdown_transition(Instant::now());
                    }
                    return false;
                }
                let timeout =
                    app.prepare_native_pump(event_loop.resumed, first_native_pump, max_wait);
                let status = event_loop.pump(timeout, app);
                if !app.boundary_serviced {
                    let now = Instant::now();
                    let directive = if app.shutdown.is_started() {
                        app.poll_native_shutdown_once(now)
                    } else {
                        app.maintain_transition(now)
                    };
                    match directive {
                        EventLoopDirective::Poll => {
                            event_loop.event_loop.set_control_flow(ControlFlow::Poll)
                        }
                        EventLoopDirective::Wait => {
                            event_loop.event_loop.set_control_flow(ControlFlow::Wait)
                        }
                        EventLoopDirective::WaitUntil(wake) => event_loop
                            .event_loop
                            .set_control_flow(ControlFlow::WaitUntil(wake)),
                        EventLoopDirective::None | EventLoopDirective::Exit => {}
                    }
                }
                if let PumpStatus::Exit(code) = status
                    && app.shutdown != WinitShutdownState::Complete
                {
                    app.record_primary_failure(AppRunError::runner(format!(
                        "winit event pump exited before controlled retirement (code {code})"
                    )));
                    app.begin_shutdown_transition(Instant::now());
                    return true;
                }
            }
            #[cfg(not(any(
                target_os = "windows",
                target_os = "macos",
                target_os = "linux",
                target_os = "android",
                target_os = "freebsd",
                target_os = "dragonfly",
                target_os = "netbsd",
                target_os = "openbsd"
            )))]
            {
                let _ = (event_loop, first_native_pump, max_wait);
                app.record_primary_failure(AppRunError::runner(
                    "retained Winit event pumping is unavailable on this platform",
                ));
                app.begin_shutdown_transition(Instant::now());
            }
        } else {
            app.begin_shutdown_transition(Instant::now());
            app.poll_native_shutdown_once(Instant::now());
            if app.shutdown != WinitShutdownState::Complete
                && !app.retirement_drive_incomplete(Instant::now())
            {
                let timeout = bounded_pump_timeout(app.pump_timeout(Instant::now()), max_wait)
                    .unwrap_or(RUNTIME_CLOSE_POLL_INTERVAL);
                if !timeout.is_zero() {
                    std::thread::sleep(timeout);
                }
            }
        }
        false
    }

    /// Extracts the final result without exposing an unfinished Runtime/native aggregate.
    /// An unfinished session is returned as an error so the caller can drive retirement again.
    pub fn into_retired(mut self) -> Result<WinitRetiredSession, Box<Self>> {
        if !self.is_retired() {
            return Err(Box::new(self));
        }
        let Some(app) = self.app.take() else {
            return Err(Box::new(self));
        };
        let result = app.failure().map_or(Ok(app.exit), Err);
        let mut event_loop = self.event_loop.take();
        if let Some(event_loop) = event_loop.as_mut() {
            event_loop.needs_drain = true;
            event_loop.handoff_deadline = None;
        }
        Ok(WinitRetiredSession {
            runtime: app.runtime,
            result,
            event_loop,
        })
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for WinitSession {
    fn drop(&mut self) {
        if let Some(app) = self.app.as_ref() {
            app.revoke_maintenance_wake();
        }
        if self.is_retired() || std::thread::panicking() {
            return;
        }
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if let Some(app) = self.app.as_mut() {
                app.begin_shutdown_transition(Instant::now());
            }
            self.execute()
        }));
    }
}

/// An explicit platform-only control, never selected by inspecting missing render resources.
#[cfg(not(target_arch = "wasm32"))]
struct NoPresentationDriver;

#[cfg(not(target_arch = "wasm32"))]
impl WinitPresentationDriver for NoPresentationDriver {
    fn maintain(
        &mut self,
        _runtime: &mut RuntimeInstance,
        _handles: &BackendWindowHandles,
        _now: Instant,
    ) -> Result<WinitPresentationProgress, AppRunError> {
        Ok(WinitPresentationProgress::default())
    }

    fn retire(
        &mut self,
        _runtime: &mut RuntimeInstance,
        _handles: &BackendWindowHandles,
        _window_ids: &[WindowId],
        _now: Instant,
    ) -> Result<bool, AppRunError> {
        Ok(true)
    }
}

impl Default for WinitRunner {
    fn default() -> Self {
        Self::new(WinitControlFlow::Poll)
    }
}

/// Event-loop scheduling mode exposed without leaking winit types into nara APIs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WinitControlFlow {
    /// Drive Runtime frames continuously at desktop service boundaries or browser redraws.
    Poll,
    /// Drive frames for native window/input demand; service presentation wakes without a frame.
    Wait,
}

#[cfg(not(target_arch = "wasm32"))]
impl WinitControlFlow {
    fn into_winit(self) -> ControlFlow {
        match self {
            Self::Poll => ControlFlow::Poll,
            Self::Wait => ControlFlow::Wait,
        }
    }
}

struct WinitApp {
    runtime: RuntimeInstance,
    presentation: Box<dyn WinitPresentationDriver>,
    nara_windows_by_winit: HashMap<WinitWindowId, WindowId>,
    platform_windows: HashMap<WindowId, Arc<WinitWindow>>,
    owned_window_ids: BTreeSet<WindowId>,
    last_frame: Instant,
    frame_requested: bool,
    paused_frame_complete: bool,
    #[cfg(all(feature = "supervised-play", any(unix, windows)))]
    bridge_phase: supervised::LiveSamplePhase,
    #[cfg(all(feature = "supervised-play", any(unix, windows)))]
    bridge_control_gen: u64,
    #[cfg(all(feature = "supervised-play", any(unix, windows)))]
    bridge_control_ticket: Option<RuntimeControlTicket>,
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
    #[cfg(not(target_arch = "wasm32"))]
    boundary_serviced: bool,
    runtime_close_incomplete_observed: bool,
    native_resumed: bool,
    input_windows: HashMap<WindowId, input_events::WindowInput>,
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
            last_frame: Instant::now(),
            frame_requested: true,
            paused_frame_complete: false,
            #[cfg(all(feature = "supervised-play", any(unix, windows)))]
            bridge_phase: supervised::LiveSamplePhase::PreFixed,
            #[cfg(all(feature = "supervised-play", any(unix, windows)))]
            bridge_control_gen: 0,
            #[cfg(all(feature = "supervised-play", any(unix, windows)))]
            bridge_control_ticket: None,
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
            #[cfg(not(target_arch = "wasm32"))]
            boundary_serviced: false,
            runtime_close_incomplete_observed: false,
            native_resumed: false,
            input_windows: HashMap::new(),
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

    fn submit_input(
        &mut self,
        window_id: WindowId,
        kind: InputEdgeKind,
    ) -> Result<bool, AppRunError> {
        self.submit_input_edge(window_input(window_id, kind))
    }

    fn submit_input_edge(&mut self, edge: InputEdge) -> Result<bool, AppRunError> {
        if !self.input_installed() {
            return Ok(false);
        }
        self.with_driver_scope(|scope| Ok::<_, std::convert::Infallible>(write_input(scope, edge)))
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

    #[cfg(not(target_arch = "wasm32"))]
    fn set_native_resumed(&mut self, resumed: bool) {
        self.native_resumed = resumed;
        for &id in &self.owned_window_ids {
            self.backend_windows.set_surface_available(id, resumed);
        }
        self.paused_frame_complete = false;
        self.frame_requested = resumed && !self.shutdown.is_started();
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

    fn create_primary_window(&mut self, event_loop: &ActiveEventLoop) -> Result<(), AppRunError> {
        if self.shutdown.is_started() || !self.platform_windows.is_empty() {
            return Ok(());
        }

        let (entity, window) = configured_window_target(&self.runtime)?;
        let window_id = window.id;
        if self.backend_windows.is_registered(window_id) {
            return Err(AppRunError::runner(
                "native window target is already registered",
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
            let attributes = attributes
                .with_inner_size(PhysicalSize::new(
                    window.resolution.physical_width,
                    window.resolution.physical_height,
                ))
                .with_fullscreen(initial);
            (attributes, deferred)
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
        self.backend_windows
            .insert_with_resolution(
                window_id,
                WindowHandleProvider::new(platform_window.clone()),
                window.resolution,
            )
            .map_err(|_| AppRunError::runner("native window target is already registered"))?;
        self.owned_window_ids.insert(window_id);
        self.window_controls = Some(NativeWindowControls::new(
            window,
            entity,
            deferred_fullscreen,
        ));
        let resize_sync = WindowResizeSync::new(window);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let focused = platform_window.has_focus();
            self.window_input_state(window_id)
                .lifecycle
                .set_focused(focused);
            if self.input_installed() {
                self.submit_input(
                    window_id,
                    InputEdgeKind::Window(InputWindowEvent::Focused(focused)),
                )?;
            }
        }
        self.with_driver_scope(|scope| {
            scope.with_world_mut(|world| world.insert_resource(resize_sync));
            push_window_driver_event(scope, WindowEvent::Created { window_id })
        })?;
        self.refresh_monitors(window_id)?;
        #[cfg(target_arch = "wasm32")]
        self.attach_web_input(window_id, &platform_window)?;
        #[cfg(not(target_arch = "wasm32"))]
        self.handle_mapped_window_event(
            window_id,
            WinitWindowEvent::Resized(platform_window.inner_size()),
        )?;

        self.sync_window_controls()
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
        #[cfg(all(feature = "supervised-play", any(unix, windows)))]
        let before_tick = self.bridge_fixed_tick();
        let outcome = self.runtime.drive_elapsed(delta);
        #[cfg(all(feature = "supervised-play", any(unix, windows)))]
        {
            self.sync_bridge_control();
            if outcome
                .as_ref()
                .is_ok_and(|outcome| outcome.frame().is_some())
            {
                self.bridge_phase = if self.bridge_fixed_tick() != before_tick {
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
        #[cfg(all(feature = "supervised-play", any(unix, windows)))]
        let before = self
            .owned_window_ids
            .iter()
            .map(|&id| (id, self.backend_windows.current_presentation(id)))
            .collect::<Vec<_>>();
        match self
            .presentation
            .maintain(&mut self.runtime, &self.backend_windows, now)
        {
            Ok(progress) => {
                #[cfg(all(feature = "supervised-play", any(unix, windows)))]
                {
                    let mut presented = false;
                    let mut new_presentation = false;
                    for (id, previous) in before {
                        let current = self.backend_windows.current_presentation(id);
                        presented |= current.is_some();
                        new_presentation |= current.is_some() && current != previous;
                    }
                    if new_presentation {
                        self.bridge_phase = supervised::LiveSamplePhase::PostPresent;
                    } else if !presented
                        && self.bridge_phase == supervised::LiveSamplePhase::PostPresent
                    {
                        self.bridge_phase = supervised::LiveSamplePhase::PreFixed;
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

    #[cfg(not(target_arch = "wasm32"))]
    fn handle_window_event(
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
            apply_event_loop_directive(event_loop, directive);
            return Ok(());
        }
        let Some(window_id) = self.nara_windows_by_winit.get(&winit_window_id).copied() else {
            return Ok(());
        };
        self.handle_mapped_window_event(window_id, event)
    }

    fn handle_mapped_window_event(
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
                self.submit_input(
                    window_id,
                    InputEdgeKind::PointerMoved {
                        pointer: InputPointerId::PRIMARY,
                        position: input_events::logical_position(position, scale_factor),
                    },
                )?;
            }
            WinitWindowEvent::CursorLeft { .. }
                if self
                    .window_input_state(window_id)
                    .lifecycle
                    .capture()
                    .is_none() =>
            {
                self.submit_input(
                    window_id,
                    InputEdgeKind::PointerLeft {
                        pointer: InputPointerId::PRIMARY,
                    },
                )?;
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

    fn handle_window_resize(
        &mut self,
        window_id: WindowId,
        size: PhysicalSize<u32>,
    ) -> Result<WindowResolution, AppRunError> {
        let scale_factor = self
            .platform_windows
            .get(&window_id)
            .map_or(1.0, |window| window.scale_factor());
        let resolution =
            WindowResolution::new(size.width, size.height).with_scale_factor(scale_factor);
        let resolution = self
            .runtime
            .world()
            .iter_entities()
            .filter_map(|entity| entity.get::<Window>())
            .find(|window| window.id == window_id)
            .map_or(resolution, |window| {
                resolution.with_safe_area_insets(window.resolution.safe_area_insets)
            });
        let logical_size = nara_core::Vec2::new(
            size.width as f32 / scale_factor as f32,
            size.height as f32 / scale_factor as f32,
        );
        let previous = self.backend_windows.surface_lifecycle(window_id);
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
        if !resolution.is_zero_sized()
            && previous.is_some_and(|state| state.resolution.is_zero_sized())
        {
            self.backend_windows.set_occluded(window_id, false);
        }
        self.sync_surface_input()?;
        if previous.is_none_or(|state| state.resolution != resolution) {
            self.submit_input(
                window_id,
                InputEdgeKind::Window(InputWindowEvent::Resized { logical_size }),
            )?;
        }
        Ok(resolution)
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

    #[cfg(all(test, not(target_arch = "wasm32")))]
    fn apply_physical_keyboard_driver_event(
        &mut self,
        event: RawKeyEvent,
        repeat: bool,
    ) -> Result<bool, AppRunError> {
        self.apply_keyboard_event_with_origin(WindowId::PRIMARY, event, repeat, false, false)
            .map(|accepted| accepted.is_some())
    }

    fn apply_keyboard_event_with_origin(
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

    fn apply_focus_driver_event(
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
            self.cancel_pointer_capture(window_id)?;
            self.invalidate_ime_composition(window_id)?;
            self.release_cursor_grab(window_id);
        }
        self.window_input_state(window_id)
            .lifecycle
            .set_focused(focused);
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

    pub(super) fn handle_device_mouse_motion(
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

    fn input_installed(&self) -> bool {
        self.runtime
            .world()
            .contains_resource::<Messages<InputEdge>>()
    }

    fn handle_destroyed_window(
        &mut self,
        winit_window_id: WinitWindowId,
        now: Instant,
    ) -> Result<EventLoopDirective, AppRunError> {
        let Some(window_id) = self.nara_windows_by_winit.get(&winit_window_id).copied() else {
            return Ok(EventLoopDirective::None);
        };
        let registered = self.owned_window_ids.contains(&window_id);
        let externally_destroyed = if registered {
            self.backend_windows
                .snapshot(window_id)
                .map_err(|_| AppRunError::runner("native window target is not registered"))?
                .phase
                != WindowTargetPhase::ProviderReleased
        } else {
            true
        };
        if registered {
            self.backend_windows
                .mark_native_destroyed(window_id)
                .map_err(|_| AppRunError::runner("native window target is not registered"))?;
        }
        if externally_destroyed {
            let error =
                AppRunError::runner("native window was destroyed before controlled retirement");
            if self.shutdown.is_started() {
                self.record_native_retirement_failure(error);
            } else {
                self.record_primary_failure(error);
            }
        }
        if externally_destroyed && !self.shutdown.is_started() {
            if let Err(error) = self.submit_input(
                window_id,
                InputEdgeKind::Window(InputWindowEvent::SurfaceRetired),
            ) {
                self.record_primary_failure(error);
            }
            if let Err(error) = self.with_driver_scope(|scope| {
                push_window_driver_event(scope, WindowEvent::Closed { window_id })
            }) {
                self.record_primary_failure(error);
            }
        }
        self.platform_windows.remove(&window_id);
        self.nara_windows_by_winit.remove(&winit_window_id);
        if self
            .window_controls
            .as_ref()
            .is_some_and(|controls| controls.id == window_id)
        {
            self.window_controls = None;
        }

        if self.shutdown.is_started() {
            Ok(self.poll_native_shutdown_transition(now))
        } else {
            Ok(self.begin_shutdown_transition(now))
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn fail(&mut self, event_loop: &ActiveEventLoop, error: AppRunError) {
        self.record_primary_failure(error);
        self.begin_shutdown(event_loop);
    }

    fn record_primary_failure(&mut self, error: AppRunError) {
        self.revoke_maintenance_wake();
        self.paused_frame_complete = false;
        self.primary_failure.get_or_insert(error);
    }

    fn record_runtime_close_failure(&mut self, error: AppRunError) {
        self.runtime_close_failure.get_or_insert(error);
    }

    fn record_native_retirement_failure(&mut self, error: AppRunError) {
        self.native_retirement_failure.get_or_insert(error);
    }

    fn failure(&self) -> Option<AppRunError> {
        let terminal_close_failure = self
            .runtime_close_result()
            .err()
            .filter(|error| self.runtime_close_failure.as_ref() != Some(error));
        [
            self.primary_failure.clone(),
            self.presentation_failure.clone(),
            self.runtime_close_failure.clone(),
            terminal_close_failure,
            self.native_retirement_failure.clone(),
        ]
        .into_iter()
        .flatten()
        .reduce(AppRunError::runner_teardown)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn begin_shutdown(&mut self, event_loop: &ActiveEventLoop) {
        let directive = self.begin_shutdown_transition(Instant::now());
        apply_event_loop_directive(event_loop, directive);
    }

    fn begin_shutdown_transition(&mut self, now: Instant) -> EventLoopDirective {
        self.revoke_maintenance_wake();
        self.paused_frame_complete = false;
        if let Some(fault) = self.runtime.fault() {
            self.record_primary_failure(runtime_fault_error(fault));
        }
        match self.shutdown {
            WinitShutdownState::Complete => return EventLoopDirective::Exit,
            WinitShutdownState::Retiring => return self.poll_native_shutdown_transition(now),
            WinitShutdownState::Running => {
                self.shutdown = WinitShutdownState::Retiring;
                self.retire_window_controls();
                self.presentation_next_wake = None;
                self.retirement_deadline = Some(
                    now.checked_add(self.native_retirement_budget)
                        .unwrap_or(now),
                );
                let window_ids = self.owned_window_ids.iter().copied().collect::<Vec<_>>();
                self.input_windows.clear();
                if self
                    .backend_windows
                    .request_retirements(&window_ids)
                    .is_err()
                {
                    self.record_native_retirement_failure(AppRunError::runner(
                        "owned native window target is not registered",
                    ));
                }
                if let Err(error) = retire_runtime_input(&mut self.runtime, &window_ids) {
                    self.record_primary_failure(error);
                }
                if let Err(error) = self.begin_runtime_close() {
                    self.record_runtime_close_failure(error);
                }
            }
        }
        self.poll_native_shutdown_once(now)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn prepare_retirement_retry(&mut self, now: Instant) {
        if self.shutdown == WinitShutdownState::Running {
            self.begin_shutdown_transition(now);
        }
        self.retirement_deadline = Some(
            now.checked_add(self.native_retirement_budget)
                .unwrap_or(now),
        );
        if self.runtime.state() == RuntimeState::CloseIncomplete {
            match self.runtime.request_control(RuntimeControl::RetryClose) {
                RuntimeControlRequestResult::Accepted(_) => {
                    self.runtime_close_incomplete_observed = false;
                }
                RuntimeControlRequestResult::Rejected(_) => self.record_runtime_close_failure(
                    AppRunError::runner("managed runtime rejected explicit close retry"),
                ),
            }
        }
    }

    fn poll_native_shutdown_once(&mut self, now: Instant) -> EventLoopDirective {
        if self.shutdown == WinitShutdownState::Complete {
            return EventLoopDirective::Exit;
        }
        if self.shutdown == WinitShutdownState::Running {
            return EventLoopDirective::None;
        }
        if let Err(error) = self.poll_runtime_close(now) {
            self.record_runtime_close_failure(error);
        }
        if !self.presentation_retired {
            let window_ids = self.owned_window_ids.iter().copied().collect::<Vec<_>>();
            match self.presentation.retire(
                &mut self.runtime,
                &self.backend_windows,
                &window_ids,
                now,
            ) {
                Ok(retired) => self.presentation_retired = retired,
                Err(error) => self.record_native_retirement_failure(error),
            }
        }
        if self.presentation_retired && !self.providers_released {
            self.release_native_providers();
        }
        self.poll_native_shutdown_transition(now)
    }

    fn release_native_providers(&mut self) {
        let mut released = true;
        for window_id in self.owned_window_ids.iter().copied().collect::<Vec<_>>() {
            if self.backend_windows.release_provider(window_id).is_ok() {
                // On Windows the last Arc Drop posts a destruction message. The Winit mapping
                // deliberately survives this point until that message has actually been pumped.
                self.platform_windows.remove(&window_id);
                #[cfg(target_arch = "wasm32")]
                self.retire_web_window(window_id);
            } else {
                released = false;
                self.record_native_retirement_failure(AppRunError::runner(
                    "presentation driver acknowledged retirement before surface owner release",
                ));
            }
        }
        // A native creation followed by registration refusal still belongs to this session, but
        // must never retire or acknowledge another adapter's registry entry.
        self.platform_windows
            .retain(|window_id, _| self.owned_window_ids.contains(window_id));
        self.providers_released = released;
        #[cfg(target_arch = "wasm32")]
        self.nara_windows_by_winit
            .retain(|_, id| self.platform_windows.contains_key(id));
    }

    fn poll_native_shutdown_transition(&mut self, now: Instant) -> EventLoopDirective {
        if self.shutdown == WinitShutdownState::Complete {
            return EventLoopDirective::Exit;
        }
        if self.shutdown == WinitShutdownState::Running {
            return EventLoopDirective::None;
        }
        let native_destroyed = self
            .backend_windows
            .all_native_destroyed(self.owned_window_ids.iter().copied());
        match native_destroyed {
            Ok(true)
                if self.nara_windows_by_winit.is_empty()
                    && self.presentation_retired
                    && self.providers_released
                    && self.runtime.state() == RuntimeState::Stopped =>
            {
                if let Err(error) = self.runtime_close_result() {
                    self.record_runtime_close_failure(error);
                }
                self.shutdown = WinitShutdownState::Complete;
                return EventLoopDirective::Exit;
            }
            Err(_) => self.record_native_retirement_failure(AppRunError::runner(
                "native window target disappeared during shutdown",
            )),
            Ok(_) => {}
        }
        EventLoopDirective::WaitUntil(self.retirement_wake(now))
    }

    fn retirement_wake(&self, now: Instant) -> Instant {
        let mut wake = now.checked_add(RUNTIME_CLOSE_POLL_INTERVAL).unwrap_or(now);
        if let Some(deadline) = self.retirement_deadline {
            wake = wake.min(deadline);
        }
        if let Some(presentation_wake) = self.presentation_next_wake {
            wake = wake.min(presentation_wake);
        }
        wake
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn prepare_native_pump(
        &mut self,
        resumed: bool,
        first_native_pump: bool,
        max_wait: Option<Duration>,
    ) -> Option<Duration> {
        // Draining a reused loop can consume the first poll. Request a frame when the
        // new session attaches to the resumed loop so its first native pump can run.
        if self.native_resumed != resumed {
            self.set_native_resumed(resumed);
        }
        self.boundary_serviced = false;
        if first_native_pump {
            Some(Duration::ZERO)
        } else {
            bounded_pump_timeout(self.pump_timeout(Instant::now()), max_wait)
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn pump_timeout(&self, now: Instant) -> Option<Duration> {
        if self.shutdown.is_started() {
            Some(self.retirement_wake(now).saturating_duration_since(now))
        } else if !self.native_resumed {
            None
        } else if self.frame_requested {
            Some(Duration::ZERO)
        } else {
            match (self.control_flow, self.presentation_next_wake) {
                (WinitControlFlow::Poll, _) => Some(Duration::ZERO),
                (WinitControlFlow::Wait, Some(wake)) => Some(wake.saturating_duration_since(now)),
                (WinitControlFlow::Wait, None) => None,
            }
        }
    }

    fn retirement_drive_incomplete(&mut self, now: Instant) -> bool {
        if self.shutdown != WinitShutdownState::Retiring {
            return false;
        }
        let expired = self
            .retirement_deadline
            .is_some_and(|deadline| now >= deadline);
        if expired {
            self.record_native_retirement_failure(AppRunError::runner(
                "native session retirement budget expired",
            ));
        }
        let close_incomplete = self.runtime.state() == RuntimeState::CloseIncomplete;
        if close_incomplete {
            self.record_runtime_close_incomplete();
        }
        expired || close_incomplete
    }

    fn begin_runtime_close(&mut self) -> Result<(), AppRunError> {
        if self.runtime.state() == RuntimeState::CloseIncomplete {
            self.record_runtime_close_incomplete();
            return Ok(());
        }
        if self.runtime.state() == RuntimeState::Stopping {
            return Ok(());
        }
        match self.request_runtime_control(RuntimeControl::Stop) {
            RuntimeControlRequestResult::Accepted(_) => Ok(()),
            RuntimeControlRequestResult::Rejected(_)
                if self.runtime.state() == RuntimeState::Stopped =>
            {
                self.runtime_close_result()
            }
            RuntimeControlRequestResult::Rejected(_) => Err(AppRunError::runner(
                "managed runtime rejected platform shutdown",
            )),
        }
    }

    fn poll_runtime_close(&mut self, now: Instant) -> Result<(), AppRunError> {
        if matches!(
            self.runtime.state(),
            RuntimeState::Stopping
                | RuntimeState::Running
                | RuntimeState::Paused
                | RuntimeState::Faulted
                | RuntimeState::CloseIncomplete
        ) {
            // CloseIncomplete is driven only after an explicit RetryClose request. Without that
            // request it remains observational; maintenance still runs through the local driver.
            if self.runtime.state() != RuntimeState::CloseIncomplete
                || !self.runtime_close_incomplete_observed
            {
                let outcome = self.runtime.drive(Duration::ZERO);
                #[cfg(all(feature = "supervised-play", any(unix, windows)))]
                self.sync_bridge_control();
                self.maintain_presentation(Instant::now());
                outcome.map_err(runtime_drive_error)?;
            } else {
                self.maintain_presentation(now);
            }
        } else {
            self.maintain_presentation(now);
        }
        if self.runtime.state() == RuntimeState::CloseIncomplete {
            self.record_runtime_close_incomplete();
            return Ok(());
        }
        match self.runtime.state() {
            RuntimeState::Stopped => self.runtime_close_result(),
            RuntimeState::Stopping => Ok(()),
            _ => Err(AppRunError::runner(
                "managed runtime did not enter platform shutdown",
            )),
        }
    }

    fn request_runtime_control(&mut self, control: RuntimeControl) -> RuntimeControlRequestResult {
        #[cfg(all(feature = "supervised-play", any(unix, windows)))]
        self.sync_bridge_control();
        let result = self.runtime.request_control(control);
        #[cfg(all(feature = "supervised-play", any(unix, windows)))]
        if let RuntimeControlRequestResult::Accepted(ticket) = result
            && control != RuntimeControl::RetryClose
        {
            self.bridge_control_ticket = Some(ticket);
        }
        result
    }

    #[cfg(all(feature = "supervised-play", any(unix, windows)))]
    fn bridge_fixed_tick(&self) -> u64 {
        self.runtime
            .world()
            .get_resource::<nara_app::FixedTime>()
            .map_or(0, nara_app::FixedTime::tick)
    }

    #[cfg(all(feature = "supervised-play", any(unix, windows)))]
    fn sync_bridge_control(&mut self) {
        if let Some(ticket) = self.bridge_control_ticket {
            match self.runtime.control_status(ticket) {
                Some(RuntimeControlStatus::Pending) => {}
                Some(RuntimeControlStatus::Applied) => {
                    self.bridge_control_gen += 1;
                    self.bridge_control_ticket = None;
                }
                _ => self.bridge_control_ticket = None,
            }
        }
    }

    fn runtime_close_result(&self) -> Result<(), AppRunError> {
        if self.runtime.close_evidence().has_terminal_failure() {
            Err(AppRunError::runner("managed runtime close failed"))
        } else {
            Ok(())
        }
    }

    fn record_runtime_close_incomplete(&mut self) {
        if self.runtime_close_incomplete_observed {
            return;
        }
        self.runtime_close_incomplete_observed = true;
        self.record_runtime_close_failure(AppRunError::runner(
            "managed runtime close is incomplete",
        ));
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn apply_event_loop_directive(event_loop: &ActiveEventLoop, directive: EventLoopDirective) {
    match directive {
        EventLoopDirective::None => {}
        EventLoopDirective::Poll => event_loop.set_control_flow(ControlFlow::Poll),
        EventLoopDirective::Wait => event_loop.set_control_flow(ControlFlow::Wait),
        EventLoopDirective::WaitUntil(deadline) => {
            event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
        }
        // The aggregate, rather than a native exit flag, ends a logical session. Keeping the
        // physical pump alive also works on X11/Wayland, whose pump exit flag is not reset.
        EventLoopDirective::Exit => event_loop.set_control_flow(ControlFlow::Poll),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn bounded_pump_timeout(timeout: Option<Duration>, max_wait: Option<Duration>) -> Option<Duration> {
    match (timeout, max_wait) {
        (Some(timeout), Some(max_wait)) => Some(timeout.min(max_wait)),
        (timeout, None) => timeout,
        (None, max_wait) => max_wait,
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
        self.set_native_resumed(true);
        let result = if let Some(window_id) = self.platform_windows.keys().next().copied() {
            self.refresh_monitors(window_id)
        } else {
            self.create_primary_window(event_loop)
        };
        if let Err(error) = result.and_then(|()| self.sync_window_ime()) {
            self.fail(event_loop, error);
        }
    }

    fn suspended(&mut self, event_loop: &ActiveEventLoop) {
        for &id in &self.owned_window_ids {
            self.backend_windows.set_surface_available(id, false);
        }
        let presentation_failed = self.maintain_presentation(Instant::now());
        self.set_native_resumed(false);
        if presentation_failed {
            self.begin_shutdown(event_loop);
        } else if let Err(error) = self
            .sync_surface_input()
            .and_then(|()| self.sync_window_ime())
        {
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
        _device_id: WinitDeviceId,
        event: WinitDeviceEvent,
    ) {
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
        let directive = self.service_boundary_transition(Instant::now());
        apply_event_loop_directive(event_loop, directive);
    }
}

fn window_event_requests_frame(event: &WinitWindowEvent) -> bool {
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

fn should_process_window_event_during_shutdown(
    shutdown: WinitShutdownState,
    event: &WinitWindowEvent,
) -> bool {
    !shutdown.is_started() || matches!(event, WinitWindowEvent::Destroyed)
}

fn button_phase(state: ElementState) -> ButtonTransitionPhase {
    match state {
        ElementState::Pressed => ButtonTransitionPhase::Pressed,
        ElementState::Released => ButtonTransitionPhase::Released,
    }
}

fn window_input(window: WindowId, kind: InputEdgeKind) -> InputEdge {
    InputEdge::new(InputWindowId::new(window.get()), InputSeatId::PRIMARY, kind)
}

fn write_input(scope: &mut RuntimeDriverScope<'_>, edge: InputEdge) -> bool {
    scope.with_world_mut(|world| world.write_message(edge).is_some())
}

fn retire_runtime_input(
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

fn configured_window_target(runtime: &RuntimeInstance) -> Result<(Entity, &Window), AppRunError> {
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
fn configured_primary_window(runtime: &RuntimeInstance) -> Result<Window, AppRunError> {
    configured_window_target(runtime).map(|(_, window)| window.clone())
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
mod tests;

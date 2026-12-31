#[cfg(not(target_arch = "wasm32"))]
use bevy_platform::time::Instant;
use nara_app::AppRunError;
#[cfg(not(target_arch = "wasm32"))]
use nara_app::RuntimeInstance;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;
use winit::event_loop::EventLoop;
#[cfg(not(target_arch = "wasm32"))]
use winit::event_loop::{ActiveEventLoop, ControlFlow};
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
use winit::{
    application::ApplicationHandler,
    event::WindowEvent as WinitWindowEvent,
    platform::pump_events::{EventLoopExtPumpEvents, PumpStatus},
    window::WindowId as WinitWindowId,
};

#[cfg(not(target_arch = "wasm32"))]
use crate::{
    WindowId,
    backend::{BackendWindowHandles, WindowPresentationRequirement},
};

#[cfg(not(target_arch = "wasm32"))]
use super::{
    DEFAULT_NATIVE_RETIREMENT_BUDGET, EventLoopDirective, SessionWakeId, WinitApp, WinitEventLoop,
    WinitPresentationDriver, WinitPresentationProgress, WinitSession,
};
use super::{WinitControlFlow, WinitRunner, WinitUserEvent};

#[cfg(not(target_os = "android"))]
pub(super) fn build_event_loop() -> Result<EventLoop<WinitUserEvent>, AppRunError> {
    EventLoop::<WinitUserEvent>::with_user_event()
        .build()
        .map_err(|error| AppRunError::runner(format!("failed to create winit event loop: {error}")))
}

#[cfg(not(target_arch = "wasm32"))]
impl WinitEventLoop {
    /// Creates the process's physical event loop on its native main thread.
    ///
    /// # Panics
    ///
    /// Winit requires the main thread and may panic if called from another thread.
    #[cfg(not(target_os = "android"))]
    pub fn new() -> Result<Self, AppRunError> {
        build_event_loop().map(Self::from_native)
    }

    /// Binds the activity supplied by android_main before Winit can access the native window.
    #[cfg(target_os = "android")]
    pub fn new(app: super::AndroidApp) -> Result<Self, AppRunError> {
        use winit::platform::android::EventLoopBuilderExtAndroid;
        EventLoop::<WinitUserEvent>::with_user_event()
            .with_android_app(app)
            .build()
            .map(Self::from_native)
            .map_err(|error| {
                AppRunError::runner(format!("failed to create Android event loop: {error}"))
            })
    }

    pub(super) fn from_native(event_loop: EventLoop<WinitUserEvent>) -> Self {
        Self {
            event_loop,
            #[cfg(not(target_os = "ios"))]
            resumed: false,
            #[cfg(not(target_os = "ios"))]
            needs_drain: false,
            #[cfg(not(target_os = "ios"))]
            handoff_deadline: None,
            #[cfg(not(target_os = "ios"))]
            handoff_warnings: Vec::new(),
            next_wake_id: 1,
        }
    }

    #[cfg(not(target_os = "ios"))]
    pub(super) fn frames_active(&self) -> bool {
        #[cfg(target_os = "android")]
        return self.event_loop.android_frames_active();
        #[cfg(not(target_os = "android"))]
        true
    }

    #[cfg(not(target_os = "ios"))]
    pub(super) fn activity_destroyed(&self) -> bool {
        #[cfg(target_os = "android")]
        return self.event_loop.android_destroyed();
        #[cfg(not(target_os = "android"))]
        false
    }

    pub(super) fn bind(&mut self, app: &mut WinitApp) -> Result<(), AppRunError> {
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
    pub(super) fn prepare_handoff(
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
        let mut drain = WinitHandoffDrain::new(
            &mut self.resumed,
            &mut self.handoff_warnings,
            session_wake_id,
        );
        let status = self
            .event_loop
            .pump_app_events(Some(Duration::ZERO), &mut drain);
        let received_event = drain.received_event;
        let maintenance_wake = drain.maintenance_wake;
        if let PumpStatus::Exit(code) = status {
            self.resumed = false;
            if code == 0 && self.activity_destroyed() {
                return Ok(false);
            }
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
    pub(super) fn pump(&mut self, timeout: Option<Duration>, app: &mut WinitApp) -> PumpStatus {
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
pub(super) struct WinitHandoffDrain<'a> {
    resumed: &'a mut bool,
    warnings: &'a mut Vec<Instant>,
    received_event: bool,
    session_wake_id: Option<SessionWakeId>,
    maintenance_wake: Option<SessionWakeId>,
}

#[cfg(not(any(target_arch = "wasm32", target_os = "ios")))]
impl<'a> WinitHandoffDrain<'a> {
    pub(super) fn new(
        resumed: &'a mut bool,
        warnings: &'a mut Vec<Instant>,
        session_wake_id: Option<SessionWakeId>,
    ) -> Self {
        Self {
            resumed,
            warnings,
            received_event: false,
            session_wake_id,
            maintenance_wake: None,
        }
    }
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
impl ApplicationHandler<WinitUserEvent> for WinitHandoffDrain<'_> {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {
        *self.resumed = true;
    }

    fn memory_warning(&mut self, _event_loop: &ActiveEventLoop) {
        self.warnings.push(Instant::now());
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

/// An explicit platform-only control, never selected by inspecting missing render resources.
#[cfg(not(target_arch = "wasm32"))]
pub(super) struct NoPresentationDriver;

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

#[cfg(not(target_arch = "wasm32"))]
impl WinitControlFlow {
    fn into_winit(self) -> ControlFlow {
        match self {
            Self::Poll => ControlFlow::Poll,
            Self::Wait => ControlFlow::Wait,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn apply_event_loop_directive(
    event_loop: &ActiveEventLoop,
    directive: EventLoopDirective,
    os_owned: bool,
) {
    match directive {
        EventLoopDirective::None => {}
        EventLoopDirective::Poll => event_loop.set_control_flow(ControlFlow::Poll),
        EventLoopDirective::Wait => event_loop.set_control_flow(ControlFlow::Wait),
        EventLoopDirective::WaitUntil(deadline) => {
            event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
        }
        // UIKit owns process termination and ignores exit requests. Park after cleanup.
        EventLoopDirective::Exit if os_owned => {
            #[cfg(target_os = "ios")]
            event_loop.set_control_flow(ControlFlow::Wait);
            #[cfg(not(target_os = "ios"))]
            event_loop.exit();
        }
        // The aggregate, rather than a native exit flag, ends a logical session. Keeping the
        // physical pump alive also works on X11/Wayland, whose pump exit flag is not reset.
        EventLoopDirective::Exit => event_loop.set_control_flow(ControlFlow::Poll),
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn bounded_pump_timeout(
    timeout: Option<Duration>,
    max_wait: Option<Duration>,
) -> Option<Duration> {
    match (timeout, max_wait) {
        (Some(timeout), Some(max_wait)) => Some(timeout.min(max_wait)),
        (timeout, None) => timeout,
        (None, max_wait) => max_wait,
    }
}

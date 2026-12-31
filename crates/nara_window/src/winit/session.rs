use std::time::Duration;

use bevy_platform::time::Instant;
use nara_app::{
    AppExit, AppRunError, RuntimeControl, RuntimeControlRejection, RuntimeControlRequestResult,
    RuntimeControlStatus, RuntimeControlTicket, RuntimeDriverScope, RuntimeInstance,
    RuntimeScopeError, RuntimeScopeOutcome, RuntimeState, RuntimeTimeContinuation,
    RuntimeTimeContinuationError, RuntimeTimeContinuationRejection,
};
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
use winit::{event_loop::ControlFlow, platform::pump_events::PumpStatus};

#[cfg(not(target_os = "ios"))]
use super::EventLoopDirective;
use crate::backend::WindowTargetPhase;

use super::{
    RUNTIME_CLOSE_POLL_INTERVAL, WinitApp, WinitControlFlow, WinitEventLoop, WinitMaintenanceWake,
    WinitRetiredSession, WinitRunProgress, WinitSession, WinitShutdownState,
    event_loop::bounded_pump_timeout, runtime_fault_error,
};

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
    pub(super) fn start(mut app: WinitApp, mut event_loop: Option<WinitEventLoop>) -> Self {
        if event_loop.is_none() && app.primary_failure.is_none() {
            #[cfg(target_os = "android")]
            app.record_primary_failure(AppRunError::runner(
                "Android requires WinitEventLoop::new(app) from android_main",
            ));
            #[cfg(not(target_os = "android"))]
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

    pub fn rollback_admission(&self) -> nara_app::RollbackAdmission {
        self.runtime().rollback_admission()
    }

    pub fn capture_fixed_timeline(
        &self,
    ) -> Result<nara_app::FixedTimelineSnapshot, nara_app::FixedCheckpointError> {
        self.runtime().capture_fixed_timeline()
    }

    pub fn restore_fixed_timeline(
        &mut self,
        snapshot: &nara_app::FixedTimelineSnapshot,
    ) -> Result<(), nara_app::FixedCheckpointError> {
        self.app
            .as_mut()
            .expect("live session owns its Runtime")
            .runtime
            .restore_fixed_timeline(snapshot)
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
    pub fn apply_command<C: nara_ecs::Command>(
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
    #[cfg(not(target_os = "ios"))]
    pub fn poll(&mut self, max_wait: Duration) -> WinitRunProgress {
        self.poll_native(Some(max_wait))
    }

    /// Transfers a fresh loop to the OS. On iOS UIKit normally never returns.
    /// Retained sessions must keep using their original pump through retirement.
    pub fn run_app(&mut self) -> WinitRunProgress {
        if self.executed || self.app.as_ref().is_none_or(|app| !app.is_healthy_live()) {
            return self.drive_to_completion();
        }
        #[cfg(not(target_os = "ios"))]
        if self
            .event_loop
            .as_ref()
            .is_some_and(|owner| owner.needs_drain)
        {
            return self.drive_to_completion();
        }
        let Some(owner) = self.event_loop.take() else {
            return self.drive_to_completion();
        };
        self.run_owned_with(|app| owner.event_loop.run_app(app))
    }

    pub(super) fn run_owned_with(
        &mut self,
        run: impl FnOnce(&mut WinitApp) -> Result<(), winit::error::EventLoopError>,
    ) -> WinitRunProgress {
        self.poll_with(move |app, _, _| {
            if !app.shutdown.is_started() {
                app.os_owned = true;
                if let Err(error) = run(app) {
                    app.record_primary_failure(AppRunError::runner(format!(
                        "winit run_app failed: {error}"
                    )));
                }
                if !app.shutdown.is_started() {
                    app.record_primary_failure(AppRunError::runner(
                        "winit exited before controlled retirement",
                    ));
                }
                // Some platforms can return an error without calling exiting.
                if !app.cleanup_incomplete {
                    app.finish_os_shutdown();
                }
            }
            false
        });
        self.drive_to_completion()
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
        #[cfg(target_os = "ios")]
        return self.run_app();
        #[cfg(not(target_os = "ios"))]
        self.drive_to_completion()
    }

    fn drive_to_completion(&mut self) -> WinitRunProgress {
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

    pub(super) fn poll_with(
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
        #[cfg(target_os = "ios")]
        let _ = (event_loop, first_native_pump);
        #[cfg(not(target_os = "ios"))]
        if let Some(event_loop) = event_loop.filter(|_| app.event_proxy.is_some()) {
            if !app.shutdown.is_started() && event_loop.needs_drain {
                if let Err(error) =
                    event_loop.prepare_handoff(app.native_retirement_budget, app.session_wake_id)
                {
                    app.record_primary_failure(error);
                    app.begin_shutdown_transition(Instant::now());
                }
                if event_loop.activity_destroyed() {
                    return app.handle_pump_exit(0, true);
                }
                return false;
            }
            let timeout = app.prepare_native_pump(
                event_loop.resumed,
                first_native_pump,
                max_wait,
                event_loop.frames_active(),
            );
            if let Err(error) = app.replay_memory_warnings(&mut event_loop.handoff_warnings) {
                app.record_primary_failure(error);
                app.begin_shutdown_transition(Instant::now());
                return false;
            }
            let status = event_loop.pump(timeout, app);
            if let PumpStatus::Exit(code) = status {
                return app.handle_pump_exit(code, event_loop.activity_destroyed());
            }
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
            return false;
        }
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
        #[cfg(not(target_os = "ios"))]
        if self
            .event_loop
            .as_ref()
            .is_some_and(WinitEventLoop::activity_destroyed)
        {
            self.event_loop = None;
        }
        #[cfg(not(target_os = "ios"))]
        if let Some(event_loop) = self.event_loop.as_mut() {
            event_loop.needs_drain = true;
            event_loop.handoff_deadline = None;
        }
        Ok(WinitRetiredSession {
            runtime: app.runtime,
            result,
            event_loop: self.event_loop.take(),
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

impl WinitApp {
    #[cfg(not(target_os = "ios"))]
    pub(super) fn replay_memory_warnings(
        &mut self,
        warnings: &mut Vec<Instant>,
    ) -> Result<(), AppRunError> {
        for at in warnings.drain(..) {
            self.deliver_memory_warning(at)?;
        }
        Ok(())
    }

    #[cfg(any(test, not(target_os = "ios")))]
    pub(super) fn handle_pump_exit(&mut self, code: i32, activity_destroyed: bool) -> bool {
        if code != 0 || (!activity_destroyed && self.shutdown != WinitShutdownState::Complete) {
            self.record_primary_failure(AppRunError::runner(format!(
                "winit event pump exited before controlled retirement (code {code})"
            )));
        }
        if activity_destroyed {
            // No further callback can service asynchronous retirement on a destroyed Activity.
            self.event_proxy = None;
            self.destroy_on_release = true;
            self.finish_os_shutdown();
        } else {
            self.begin_shutdown_transition(Instant::now());
        }
        self.shutdown != WinitShutdownState::Complete
    }

    #[cfg(any(test, not(target_os = "ios")))]
    pub(super) fn prepare_native_pump(
        &mut self,
        resumed: bool,
        first_native_pump: bool,
        max_wait: Option<Duration>,
        frames_active: bool,
    ) -> Option<Duration> {
        // Draining a reused loop can consume the first poll. Request a frame when the
        // new session attaches to the resumed loop so its first native pump can run.
        if self.native_resumed != resumed {
            self.set_native_resumed(resumed);
        }
        self.boundary_serviced = false;
        // The Android window can outlive onPause. Only a caller's explicit bound or
        // retirement work may wake a parked Activity, never frame demand or Poll.
        if !frames_active && !self.shutdown.is_started() {
            max_wait
        } else if first_native_pump {
            Some(Duration::ZERO)
        } else {
            bounded_pump_timeout(self.pump_timeout(Instant::now()), max_wait)
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn pump_timeout(&self, now: Instant) -> Option<Duration> {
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
}

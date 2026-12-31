use std::time::Duration;

use bevy_platform::time::Instant;
use nara_app::{AppRunError, RuntimeControl, RuntimeControlRequestResult, RuntimeState};
use nara_input::{InputEdgeKind, InputWindowEvent};
use winit::window::WindowId as WinitWindowId;

use crate::{WindowEvent, backend::WindowTargetPhase, push_window_driver_event};

use super::{
    EventLoopDirective, RUNTIME_CLOSE_POLL_INTERVAL, WinitApp, WinitShutdownState,
    app_events::retire_runtime_input, runtime_drive_error, runtime_fault_error,
};

impl WinitApp {
    pub(super) fn handle_destroyed_window(
        &mut self,
        winit_window_id: WinitWindowId,
        now: Instant,
    ) -> Result<EventLoopDirective, AppRunError> {
        let Some(window_id) = self.nara_windows_by_winit.get(&winit_window_id).copied() else {
            return Ok(EventLoopDirective::None);
        };
        self.close_accessibility(window_id);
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
            if let Err(error) = self.retire_window_controls() {
                self.record_primary_failure(error);
            }
            self.window_controls = None;
        }

        if self.shutdown.is_started() {
            Ok(self.poll_native_shutdown_transition(now))
        } else {
            Ok(self.begin_shutdown_transition(now))
        }
    }

    pub(super) fn record_primary_failure(&mut self, error: AppRunError) {
        self.revoke_maintenance_wake();
        self.paused_frame_complete = false;
        self.primary_failure.get_or_insert(error);
    }

    fn record_runtime_close_failure(&mut self, error: AppRunError) {
        self.runtime_close_failure.get_or_insert(error);
    }

    pub(super) fn record_native_retirement_failure(&mut self, error: AppRunError) {
        self.native_retirement_failure.get_or_insert(error);
    }

    pub(super) fn failure(&self) -> Option<AppRunError> {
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

    pub(super) fn begin_shutdown_transition(&mut self, now: Instant) -> EventLoopDirective {
        self.revoke_maintenance_wake();
        self.paused_frame_complete = false;
        if let Some(fault) = self.runtime.fault() {
            self.record_primary_failure(runtime_fault_error(fault));
        }
        match self.shutdown {
            WinitShutdownState::Complete => return EventLoopDirective::Exit,
            WinitShutdownState::Retiring => return self.poll_native_shutdown_transition(now),
            WinitShutdownState::Running => {
                if self.is_healthy_live() {
                    for id in self.input_windows.keys().copied().collect::<Vec<_>>() {
                        if let Err(error) = self.revoke_input(
                            id,
                            crate::InputRevocation::new(
                                crate::InputRevocationReason::WindowClosing,
                                false,
                            ),
                        ) {
                            self.record_primary_failure(error);
                        }
                    }
                }
                if self.is_healthy_live()
                    && self
                        .runtime
                        .world()
                        .contains_resource::<nara_app::PlatformLifecycleBridge>()
                    && let Err(error) = self.with_driver_scope(|scope| {
                        scope.with_world_mut(|world| {
                            world
                                .resource_mut::<nara_app::PlatformLifecycleBridge>()
                                .push_platform_now(nara_app::PlatformLifecycleKind::Closing)
                        })
                    })
                {
                    self.record_primary_failure(error);
                }
                if let Some(machine) = self
                    .runtime
                    .world()
                    .get_resource::<crate::LifecycleStateMachine>()
                {
                    for &window in &self.owned_window_ids {
                        if let Some(state) = machine.window(window).filter(|w| !w.closing) {
                            let _ = machine.record(crate::LifecycleEvent::WindowCloseCommitted {
                                window,
                                generation: state.generation,
                            });
                        }
                    }
                    let _ = machine.record(crate::LifecycleEvent::Close);
                }
                self.shutdown = WinitShutdownState::Retiring;
                if let Err(error) = self.retire_window_controls() {
                    self.record_primary_failure(error);
                }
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
    pub(super) fn prepare_retirement_retry(&mut self, now: Instant) {
        if self.shutdown == WinitShutdownState::Running {
            self.begin_shutdown_transition(now);
        }
        self.retirement_deadline = Some(
            now.checked_add(self.native_retirement_budget)
                .unwrap_or(now),
        );
        self.retry_runtime_close();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn retry_runtime_close(&mut self) {
        if self.runtime.state() == RuntimeState::CloseIncomplete
            && self.runtime_close_incomplete_observed
        {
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

    /// A consumed loop has no external caller to retry an incomplete drive. Keep
    /// polling the original owners, with one bounded grace period for late events.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn about_to_wait_transition(&mut self, now: Instant) -> EventLoopDirective {
        if self.os_owned && self.cleanup_incomplete {
            return EventLoopDirective::Exit;
        }
        let directive = self.service_boundary_transition(now);
        if !self.os_owned || !self.retirement_drive_incomplete(now) {
            return directive;
        }
        if self.retirement_deadline.is_some_and(|end| now >= end) {
            if self.retirement_grace {
                self.cleanup_incomplete = true;
                // UIKit parks on Exit and may never send another callback.
                self.finish_os_shutdown();
                return EventLoopDirective::Exit;
            }
            self.retirement_grace = true;
            let grace = self.native_retirement_budget.clamp(
                RUNTIME_CLOSE_POLL_INTERVAL * 2,
                super::DEFAULT_NATIVE_RETIREMENT_BUDGET,
            );
            self.retirement_deadline = now.checked_add(grace);
        }
        self.retry_runtime_close();
        EventLoopDirective::WaitUntil(self.retirement_wake(now))
    }

    /// UIKit may deliver Destroyed and exiting back-to-back. No subsequent
    /// about_to_wait is guaranteed, so drive close and presentation here.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn finish_os_shutdown(&mut self) {
        if self.shutdown == WinitShutdownState::Complete {
            return;
        }
        let start = Instant::now();
        let limit = start
            + self
                .native_retirement_budget
                .min(super::DEFAULT_NATIVE_RETIREMENT_BUDGET);
        self.begin_shutdown_transition(start);
        while self.shutdown == WinitShutdownState::Retiring {
            self.retry_runtime_close();
            self.poll_native_shutdown_once(Instant::now());
            if self.shutdown == WinitShutdownState::Complete {
                self.cleanup_incomplete = false;
                return;
            }
            let remaining = limit.saturating_duration_since(Instant::now());
            if remaining.is_zero() || self.cleanup_incomplete {
                self.record_native_retirement_failure(AppRunError::runner(
                    "OS exit before retirement completed",
                ));
                self.cleanup_incomplete = true;
                if !self.presentation_retired
                    && let Err(error) = self.suspend_native(Instant::now())
                {
                    self.record_native_retirement_failure(error);
                }
                return;
            }
            std::thread::sleep(remaining.min(RUNTIME_CLOSE_POLL_INTERVAL));
        }
    }

    pub(super) fn poll_native_shutdown_once(&mut self, now: Instant) -> EventLoopDirective {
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

    pub(super) fn close_accessibility(&mut self, window_id: crate::WindowId) {
        if self.accessibility_windows.remove(&window_id)
            && let Some(host) = self
                .runtime
                .world()
                .get_non_send::<crate::accessibility::Host>()
        {
            host.0.closed(window_id);
        }
    }

    fn release_native_providers(&mut self) {
        let mut released = true;
        for window_id in self.owned_window_ids.iter().copied().collect::<Vec<_>>() {
            if self.backend_windows.release_provider(window_id).is_ok() {
                // On Windows the last Arc Drop posts a destruction message. The Winit mapping
                // deliberately survives this point until that message has actually been pumped.
                self.platform_windows.remove(&window_id);
                // Mobile Winit windows have no per-window Destroyed event on Drop.
                // At this point the surface and the final provider have both retired.
                #[cfg(any(target_os = "android", target_os = "ios"))]
                {
                    self.close_accessibility(window_id);
                    if let Err(error) = self.backend_windows.mark_native_destroyed(window_id) {
                        self.record_native_retirement_failure(AppRunError::runner(
                            error.to_string(),
                        ));
                    }
                }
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
        #[cfg(any(target_arch = "wasm32", target_os = "ios", target_os = "android"))]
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
                if let Some(machine) = self
                    .runtime
                    .world()
                    .get_resource::<crate::LifecycleStateMachine>()
                {
                    let _ = machine.record(crate::LifecycleEvent::RetirementFinished);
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

    pub(super) fn retirement_wake(&self, now: Instant) -> Instant {
        let mut wake = now.checked_add(RUNTIME_CLOSE_POLL_INTERVAL).unwrap_or(now);
        if let Some(deadline) = self.retirement_deadline {
            wake = wake.min(deadline);
        }
        if let Some(presentation_wake) = self.presentation_next_wake.filter(|&at| at > now) {
            wake = wake.min(presentation_wake);
        }
        wake
    }

    pub(super) fn retirement_drive_incomplete(&mut self, now: Instant) -> bool {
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
                #[cfg(all(
                    feature = "supervised-play",
                    not(any(target_os = "ios", target_os = "android", target_arch = "wasm32"))
                ))]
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

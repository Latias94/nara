//! Drive the window lifecycle, suspend admission and retire the GPU and surfaces.

use super::*;

impl DesktopPresentationDriver {
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    pub(super) fn retirement_pending(&mut self) -> Result<bool, AppRunError> {
        use std::sync::mpsc::TryRecvError;

        let Some(receiver) = &self.surface_retirement.0 else {
            return Ok(false);
        };
        let failed = match receiver.try_recv() {
            Err(TryRecvError::Empty) => return Ok(true),
            Err(TryRecvError::Disconnected) => true,
            Ok(panicked) => panicked,
        };
        self.surface_retirement.0 = None;
        if failed {
            return Err(desktop_error("GPU surface retirement failed"));
        }
        Ok(false)
    }
}

impl WinitPresentationDriver for DesktopPresentationDriver {
    fn set_maintenance_wake(&mut self, wake: WinitMaintenanceWake) {
        self.wake = Some(wake);
    }

    fn maintain(
        &mut self,
        runtime: &mut RuntimeInstance,
        handles: &BackendWindowHandles,
        now: Instant,
    ) -> Result<WinitPresentationProgress, AppRunError> {
        if matches!(
            self.device.state(),
            DeviceLifecycleState::Retiring(_) | DeviceLifecycleState::Closed
        ) || runtime.state() == RuntimeState::Stopped
        {
            return Ok(WinitPresentationProgress::default());
        }
        let generation = runtime.generation();
        let resume = runtime.resume_simulation_report().resume_serial;
        let active = !matches!(
            runtime.simulation_availability(),
            nara_app::SimulationAvailability::Closing | nara_app::SimulationAvailability::Suspended
        );
        let outcome = runtime
            .with_driver_scope(|scope| {
                let live = matches!(scope.state(), RuntimeState::Running | RuntimeState::Paused);
                scope.with_world_mut(|world| {
                    let result = (|| {
                        #[cfg(not(target_family = "wasm"))]
                        if let Err(error) = self.flush_and_sync(world, handles) {
                            if self
                                .renderer
                                .as_ref()
                                .is_some_and(|r| r.context().is_lost())
                            {
                                self.recover_device(world, handles)?;
                            } else {
                                return Err(error);
                            }
                        }
                        let resumed = self.resume_serial != resume;
                        if let Some(renderer) = &mut self.renderer {
                            crate::sync_host_pressure(
                                renderer,
                                world,
                                !active,
                                &mut self.resume_serial,
                                resume,
                            );
                        }
                        if !active || resumed {
                            self.transition.history.interrupt();
                            self.feedback.suspend();
                            if let Some(mut state) =
                                world.get_resource_mut::<feedback::Resolution>()
                            {
                                state.reset_timing();
                            }
                        }
                        let before = self.transition.history.stats;
                        self.transition.history.tick(
                            now,
                            active
                                && self
                                    .renderer
                                    .as_ref()
                                    .is_some_and(|r| !r.context().is_lost()),
                        );
                        if before != self.transition.history.stats {
                            world.insert_resource(self.transition.history.stats);
                            if before.breaker != self.transition.history.stats.breaker
                                && let Some(r) = &self.renderer
                            {
                                crate::install_render_config(world, r.context());
                            }
                        }
                        let machine = world.get_resource_or_init::<Lifecycle>();
                        machine.advance_clock(now);
                        if live
                            && active
                            && machine.application() == nara_window::ApplicationPhase::Starting
                        {
                            machine
                                .record(Event::ApplicationResumed)
                                .map_err(desktop_error)?;
                        }
                        if let Some(renderer) = &self.renderer
                            && machine.gpu().phase == Phase::Invalidated
                        {
                            machine
                                .record(Event::DeviceAvailable {
                                    epoch: renderer.context().epoch().nonzero(),
                                })
                                .map_err(desktop_error)?;
                        }
                        let mut progress = if live && active {
                            self.maintain_frame(world, handles, generation, now)
                        } else {
                            self.sync_surfaces(world, handles)
                                .map(|_| WinitPresentationProgress::default())
                        };
                        if live
                            && self.renderer.as_ref().is_some_and(|renderer| {
                                renderer.context().is_lost()
                                    || world.resource::<Lifecycle>().gpu().phase
                                        == Phase::WaitingForRetirement
                            })
                        {
                            progress = self
                                .recover_device(world, handles)
                                .map(|()| Default::default());
                        }
                        // Both synchronous startup and asynchronous web completions can
                        // exhaust the final ticket without leaving another wake deadline.
                        if live && active && progress.is_ok() {
                            let primary = world
                                .get_resource::<nara_window::PrimaryWindowId>()
                                .map_or(WindowId::PRIMARY, |p| p.0);
                            if let Err(error) =
                                check_recovery(world.resource::<Lifecycle>(), primary)
                            {
                                progress = Err(error);
                            }
                        }
                        if let Ok(progress) = &mut progress
                            && live
                            && active
                        {
                            let machine = world.resource::<Lifecycle>();
                            progress
                                .include_recovery(machine, machine.clock_origin().unwrap_or(now));
                        }
                        if !live || !active || progress.is_err() {
                            self.detach_display(world, handles);
                        } else if let Some(renderer) = &mut self.renderer {
                            renderer.passes_mut().sync_window_input(world);
                        }
                        progress
                    })();
                    self.sync_health(world, live && active && result.is_ok());
                    result
                })
            })
            .map_err(|error| {
                error
                    .fault()
                    .map_or_else(|| desktop_error(&error), AppRunError::managed_runtime_fault)
            })?;
        match (outcome.output, outcome.post_operation_fault) {
            (progress, None) => progress,
            (Ok(_), Some(fault)) => Err(AppRunError::managed_runtime_fault(&fault)),
            (Err(error), Some(fault)) => Err(AppRunError::runner_teardown(
                error,
                AppRunError::managed_runtime_fault(&fault),
            )),
        }
    }

    #[cfg(not(target_family = "wasm"))]
    fn suspend(
        &mut self,
        runtime: &mut RuntimeInstance,
        handles: &BackendWindowHandles,
        now: Instant,
    ) -> Result<(), AppRunError> {
        // Admission is already closed. Finish the original extraction while its World
        // is available, discarding every drawable even on a successful submission.
        let resume = runtime.resume_simulation_report().resume_serial;
        self.feedback.suspend();
        self.transition.history.tick(now, false);
        let worker = self.shutdown_worker(runtime, handles, false);
        let cleanup = if runtime.state() == RuntimeState::Stopped {
            Ok(())
        } else {
            runtime
                .with_driver_scope(|scope| {
                    scope.with_world_mut(|world| {
                        if let Some(renderer) = self.renderer.as_mut() {
                            crate::sync_host_pressure(
                                renderer,
                                world,
                                true,
                                &mut self.resume_serial,
                                resume,
                            );
                        }
                        self.detach_display(world, handles);
                        if let Some(mut state) = world.get_resource_mut::<feedback::Resolution>() {
                            state.reset_timing();
                        }
                        if let Some(machine) = world.get_resource::<Lifecycle>() {
                            machine.advance_clock(now);
                            if self.renderer.as_ref().is_some_and(|r| {
                                r.context().is_lost()
                                    || machine.gpu().phase == Phase::WaitingForRetirement
                            }) {
                                return self.recover_device(world, handles);
                            }
                        }
                        Ok(())
                    })
                })
                .map_err(desktop_error)
                .and_then(|outcome| {
                    outcome.output?;
                    outcome.post_operation_fault.map_or(Ok(()), |fault| {
                        Err(AppRunError::managed_runtime_fault(&fault))
                    })
                })
        };
        let mut result = match (worker, cleanup) {
            (Err(first), Err(second)) => Err(AppRunError::runner_teardown(first, second)),
            (worker, cleanup) => worker.and(cleanup),
        };
        self.last_frame = None;
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        if let Some(receiver) = self.surface_retirement.0.take()
            && !matches!(receiver.recv(), Ok(false))
        {
            result = result.and(Err(desktop_error("GPU surface retirement failed")));
        }
        for slot in self.surfaces.values_mut() {
            if let Some(surface) = slot.surface.take() {
                result = result.and(surface.release().map_err(desktop_error));
            }
            *slot = SurfaceSlot {
                blocked: true,
                ..Default::default()
            };
        }
        self.prune_closed_surfaces(runtime.world(), handles);
        if let Some(machine) = runtime.world().get_resource::<Lifecycle>()
            && self.renderer.is_none()
            && machine.gpu().phase == Phase::WaitingForRetirement
        {
            result = result.and(
                machine
                    .graphics_retired(self.surfaces.keys().copied())
                    .map_err(desktop_error),
            );
        }
        result
    }

    fn retire(
        &mut self,
        runtime: &mut RuntimeInstance,
        handles: &BackendWindowHandles,
        _window_ids: &[WindowId],
        _now: Instant,
    ) -> Result<bool, AppRunError> {
        #[cfg(not(target_family = "wasm"))]
        if let Err(error) = self.shutdown_worker(runtime, handles, true) {
            self.retirement_error.get_or_insert(error);
        }
        // World access can fail independently of GPU teardown. Preserve the first
        // failure across surface and GPU polls until all resources are released.
        if runtime.state() != RuntimeState::Stopped {
            let withdrawn = runtime
                .with_driver_scope(|scope| {
                    scope.with_world_mut(|world| self.detach_display(world, handles))
                })
                .map_err(desktop_error)
                .and_then(|outcome| {
                    outcome.post_operation_fault.map_or(Ok(()), |fault| {
                        Err(AppRunError::managed_runtime_fault(&fault))
                    })
                });
            if let Err(error) = withdrawn {
                self.retirement_error.get_or_insert(error);
            }
        }
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        match self.retirement_pending() {
            Ok(true) => return Ok(false),
            Ok(false) => {}
            Err(error) => {
                self.retirement_error.get_or_insert(error);
            }
        }
        #[cfg(target_arch = "wasm32")]
        self.web.cancel_device_request();
        if let Some(renderer) = &mut self.renderer {
            let epoch = renderer.context().epoch();
            self.device.retire(epoch);
            match renderer.poll_gpu() {
                Ok(_) if renderer.context().callbacks().has_pending_work() => return Ok(false),
                Ok(_) => {}
                Err(WgpuRenderError::GpuBoundaryBusy) => return Ok(false),
                Err(error) if crate::device::is_device_lost(&error, renderer.context()) => {}
                Err(error) => {
                    self.retirement_error
                        .get_or_insert_with(|| desktop_error(error));
                }
            }
            #[cfg(not(target_family = "wasm"))]
            self.transition.flush();
            match renderer.context().retire() {
                Ok(()) => {}
                Err(WgpuRenderError::GpuBoundaryBusy) => return Ok(false),
                Err(error) => {
                    return Err(self
                        .retirement_error
                        .take()
                        .unwrap_or_else(|| desktop_error(error)));
                }
            }
        }
        for slot in std::mem::take(&mut self.surfaces).into_values() {
            if let Some(surface) = slot.surface
                && let Err(error) = surface.release()
            {
                self.retirement_error
                    .get_or_insert_with(|| desktop_error(error));
            }
        }
        self.renderer = None;
        self.feedback = Default::default();
        self.transition = Default::default();
        self.device.close();
        self.retirement_error.take().map_or(Ok(true), Err)
    }
}

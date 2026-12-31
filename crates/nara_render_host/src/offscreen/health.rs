//! Device loss, pressure, and diagnostics for the headless host.

use super::*;

impl OffscreenRunner {
    pub(super) fn observe_device_loss(&mut self) -> Result<(), OffscreenRunnerError> {
        if self.renderer.context().is_lost() {
            self.record_device_loss(std::time::Instant::now())?;
        }
        Ok(())
    }
    pub(super) fn record_device_loss(
        &mut self,
        now: std::time::Instant,
    ) -> Result<(), OffscreenRunnerError> {
        let epoch = self.renderer.context().epoch().nonzero();
        let before = self.gpu_recovery();
        self.transition.history.lose(epoch.get(), now);
        if before != self.gpu_recovery() {
            let outcome = self.runtime.with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    world.insert_resource(self.transition.history.stats);
                    #[cfg(any(
                        feature = "render-diagnostics",
                        all(
                            feature = "dev-runtime",
                            any(windows, target_os = "linux", target_os = "macos")
                        )
                    ))]
                    crate::recovery::publish_health(world, None);
                })
            })?;
            if let Some(fault) = outcome.post_operation_fault {
                return Err(nara_app::RuntimeScopeError::Faulted { fault }.into());
            }
        }
        if let Some(machine) = self
            .runtime
            .world()
            .get_resource::<nara_window::LifecycleStateMachine>()
            && machine.gpu().phase == nara_window::RecoveryPhase::Available
        {
            machine.record(nara_window::LifecycleEvent::DeviceLost { epoch })?;
        }
        Ok(())
    }
    pub(super) fn refresh_window(&mut self) -> Result<(), OffscreenRunnerError> {
        self.observe_device_loss()?;
        if let Some(backing) = &mut self.window {
            backing.refresh(&mut self.runtime, &mut self.renderer)?;
        }
        self.sync_pressure();
        #[cfg(any(
            feature = "render-diagnostics",
            all(
                feature = "dev-runtime",
                any(windows, target_os = "linux", target_os = "macos")
            )
        ))]
        self.sync_health()?;
        Ok(())
    }

    #[cfg(any(
        feature = "render-diagnostics",
        all(
            feature = "dev-runtime",
            any(windows, target_os = "linux", target_os = "macos")
        )
    ))]
    pub(super) fn live_pressure(&self) -> Option<nara_render_core::gpu::RenderMemoryPressure> {
        let ctx = self.renderer.context();
        let epoch = ctx.epoch().nonzero();
        let lifecycle = self
            .runtime
            .world()
            .get_resource::<nara_window::LifecycleStateMachine>();
        (self.pressure_epoch == Some(epoch.get())
            && self.transition.history.is_live(epoch.get())
            && !ctx.is_lost()
            && lifecycle.is_none_or(|m| m.snapshot(None).gpu_epoch == Some(epoch)))
        .then(|| {
            nara_render_core::gpu::RenderMemoryPressure(self.renderer.effective_memory_pressure())
        })
    }

    #[cfg(any(
        feature = "render-diagnostics",
        all(
            feature = "dev-runtime",
            any(windows, target_os = "linux", target_os = "macos")
        )
    ))]
    pub(super) fn sync_health(&mut self) -> Result<(), OffscreenRunnerError> {
        let effective = self.live_pressure();
        let outcome = self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                crate::recovery::publish_health(world, effective);
            })
        })?;
        if let Some(fault) = outcome.post_operation_fault {
            return Err(nara_app::RuntimeScopeError::Faulted { fault }.into());
        }
        Ok(())
    }

    pub(super) fn sync_pressure(&mut self) {
        let suspended = matches!(
            self.runtime.simulation_availability(),
            nara_app::SimulationAvailability::Suspended
        );
        let resume = self.runtime.resume_simulation_report().resume_serial;
        if suspended || resume != self.resume_serial {
            self.transition.history.interrupt();
        }
        crate::sync_host_pressure(
            &mut self.renderer,
            self.runtime.world(),
            suspended,
            &mut self.resume_serial,
            resume,
        );
    }

    pub(super) fn adopt_pending_passes(&mut self) -> Result<(), OffscreenRunnerError> {
        let renderer = &mut self.renderer;
        let outcome = self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                let result = renderer.adopt_passes(world);
                if result.is_err() {
                    world.remove_non_send::<RenderPassRegistry>();
                }
                result
            })
        })?;
        if let Some(fault) = outcome.post_operation_fault {
            return Err(nara_app::RuntimeScopeError::Faulted { fault }.into());
        }
        Ok(outcome.output?)
    }

    #[cfg(feature = "render-diagnostics")]
    pub(super) fn publish_diagnostics(
        &mut self,
        output: &RenderFrameOutput,
        primary: Option<&RenderFramePacket>,
    ) -> Result<(), OffscreenRunnerError> {
        let outcome = self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                if let Some(mut diagnostics) = world.get_resource_mut::<RenderDiagnostics>() {
                    let auxiliary_frames = output
                        .images
                        .iter()
                        .filter(|(packet, _)| Some(packet.image()) != self.primary)
                        .filter_map(|(packet, _)| {
                            output
                                .report
                                .presented_packet(RenderFrameTarget::Image(*packet))
                        });
                    for frame in auxiliary_frames.chain(primary) {
                        diagnostics.presented(&self.renderer, frame, &output.report);
                    }
                }
            });
        })?;
        if let Some(fault) = outcome.post_operation_fault {
            return Err(nara_app::RuntimeScopeError::Faulted { fault }.into());
        }
        Ok(())
    }
}

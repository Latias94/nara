//! Health snapshots, redraw scheduling and retry deadlines.

use super::*;

impl DesktopPresentationDriver {
    pub(super) fn sync_health(&self, world: &mut World, active: bool) {
        if world.get_resource::<crate::GpuRecoveryStats>() != Some(&self.transition.history.stats) {
            world.insert_resource(self.transition.history.stats);
        }
        #[cfg(not(target_family = "wasm"))]
        let worker_in_flight = self.pending.is_some();
        #[cfg(target_family = "wasm")]
        let worker_in_flight = false;
        let installed = world
            .get_resource::<Lifecycle>()
            .and_then(|m| m.snapshot(None).gpu_epoch)
            .is_some_and(|epoch| self.transition.history.is_live(epoch.get()));
        let live = active
            && installed
            && (worker_in_flight
                || (self
                    .renderer
                    .as_ref()
                    .is_some_and(|r| !r.context().is_lost())
                    && world
                        .get_resource::<DesktopPresentation>()
                        .is_some_and(|p| p.latest.is_some())));
        if live {
            self.feedback.publish(world, worker_in_flight);
        } else {
            world.remove_resource::<DesktopGpuHealth>();
        }
        #[cfg(any(
            feature = "render-diagnostics",
            all(
                feature = "dev-runtime",
                any(windows, target_os = "linux", target_os = "macos")
            )
        ))]
        {
            let effective = if !live {
                None
            } else if worker_in_flight {
                self.worker_pressure
            } else {
                self.renderer.as_ref().map(|renderer| {
                    nara_render_core::gpu::RenderMemoryPressure(
                        renderer.effective_memory_pressure(),
                    )
                })
            };
            crate::recovery::publish_health(world, effective);
        }
    }

    pub(super) fn maintain_frame(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
        generation: RuntimeGeneration,
        now: Instant,
    ) -> Result<WinitPresentationProgress, AppRunError> {
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        if self.retirement_pending()? {
            // SurfaceRetirement wakes the event loop once the entire cohort has dropped.
            return Ok(Default::default());
        }
        let mut redraw_targets = self.sync_surfaces(world, handles)?;
        let machine = world.resource::<Lifecycle>();
        if machine.gpu().phase == Phase::WaitingForRetirement && self.renderer.is_none() {
            machine
                .graphics_retired(self.surfaces.keys().copied())
                .map_err(desktop_error)?;
        }
        if let Some(fault) = self.transition.history.stats.fault {
            return Err(desktop_error(fault));
        }
        if machine.application() != nara_window::ApplicationPhase::Active {
            return Ok(Default::default());
        }
        #[cfg(target_arch = "wasm32")]
        if let Some(reply) = self.web.take_device()
            && self.device.pending_request() == Some(reply.epoch)
        {
            self.finish_device_request(world, reply.result, reply.ticket)?;
            self.last_frame = None;
        }
        let machine = world.resource::<Lifecycle>();
        if machine.gpu().phase == Phase::Backoff
            && machine
                .dispatch_due(machine.gpu().scheduled)
                .map_err(desktop_error)?
                .is_some()
        {
            self.ensure_renderer(world, new_instance(), None)?;
            self.last_frame = None;
        }
        let machine = world.resource::<Lifecycle>();
        if !matches!(machine.gpu().phase, Phase::Available | Phase::Invalidated) {
            return Ok(Default::default());
        }
        for &id in self.surfaces.keys() {
            if let Some(window) = machine.window(id)
                && machine
                    .dispatch_due(window.recovery.scheduled)
                    .map_err(desktop_error)?
                    .is_some()
            {
                redraw_targets.insert(RenderTarget::Window(id));
            }
        }
        let mut gpu_freed = false;
        if let Some(renderer) = &mut self.renderer {
            let (redraw_all, targets) = renderer.context().callbacks().take_redraws();
            if redraw_all {
                self.last_frame = None;
            }
            redraw_targets.extend(targets);
            let before_serial = renderer.context().callbacks().completed_serial();
            match renderer.poll_gpu() {
                Ok(_) | Err(WgpuRenderError::GpuBoundaryBusy) => {}
                Err(error) if crate::device::is_device_lost(&error, renderer.context()) => {
                    self.recover_device(world, handles)?;
                    return Ok(Default::default());
                }
                Err(error) => return Err(desktop_error(error)),
            }
            let callbacks = renderer.context().callbacks();
            self.publication.settle(world);
            gpu_freed = self.feedback.poll(world, renderer)
                || callbacks.completed_serial() != before_serial
                || !callbacks.has_pending_work();
            if self
                .first_frame
                .observe(None, GpuSubmission::status, &self.startup)
            {
                self.last_frame = None;
            }
            #[cfg(feature = "render-diagnostics")]
            if let Some(mut diagnostics) = world.get_resource_mut::<RenderDiagnostics>() {
                diagnostics.collect_timings(renderer);
            }
        }
        if gpu_freed {
            self.wake_gpu_busy_retries(&mut redraw_targets);
        }
        #[cfg(target_arch = "wasm32")]
        if self.web.is_device_pending() {
            return Ok(WinitPresentationProgress::default());
        }
        if let Some(index) = world
            .get_resource::<FrameExecutionStart>()
            .map(|start| start.frame())
            && (self.last_frame != Some(index)
                || self.next_retry().is_some_and(|deadline| now >= deadline)
                || !redraw_targets.is_empty())
        {
            let drawn = self.draw_frame(world, handles, generation, index, now, &redraw_targets);
            if let Some(renderer) = &self.renderer {
                renderer.publish_telemetry(world);
            }
            self.last_frame = drawn?.then_some(index);
        } else if let Some(renderer) = &self.renderer {
            renderer.publish_telemetry(world);
        }
        // An overdue but temporarily ineligible target must not hide a sibling timer.
        let next_wake = self.retry_deadlines().filter(|at| *at > now).min();
        #[cfg(not(target_arch = "wasm32"))]
        let next_wake = if self.pending.is_some()
            || self
                .renderer
                .as_ref()
                .is_some_and(|renderer| renderer.context().callbacks().has_pending_work())
        {
            let poll = now + GPU_POLL_INTERVAL;
            Some(next_wake.map_or(poll, |retry| retry.min(poll)))
        } else {
            next_wake
        };
        Ok(WinitPresentationProgress {
            next_wake,
            ..Default::default()
        })
    }

    pub(super) fn wake_gpu_busy_retries(&mut self, redraw_targets: &mut HashSet<RenderTarget>) {
        for (&id, slot) in &mut self.surfaces {
            if slot
                .retry
                .is_some_and(|retry| retry.kind == RetryKind::GpuBusy)
            {
                slot.retry = None;
                redraw_targets.insert(RenderTarget::Window(id));
            }
        }
        let mut ready_images = Vec::new();
        self.image_retries.retain(|&id, retry| {
            if retry.kind == RetryKind::GpuBusy {
                ready_images.push(id);
                false
            } else {
                true
            }
        });
        for id in ready_images {
            redraw_targets.insert(RenderTarget::Image(id));
        }
    }

    pub(super) fn next_retry(&self) -> Option<Instant> {
        self.retry_deadlines().min()
    }

    pub(super) fn retry_deadlines(&self) -> impl Iterator<Item = Instant> + '_ {
        self.surfaces
            .values()
            .filter(|slot| !slot.blocked)
            .filter_map(|slot| slot.retry.map(|retry| retry.at))
            .chain(self.image_retries.values().map(|retry| retry.at))
    }

    pub(super) fn defer_frame(
        &mut self,
        eligible: &BTreeMap<WindowId, WindowSurfaceStamp>,
        images: &HashSet<Handle<RenderImage2d>>,
        image_packets: &HashMap<Handle<RenderImage2d>, (RenderImagePacket, Option<u64>)>,
        at: Instant,
    ) {
        for (&id, &stamp) in eligible {
            if let Some(slot) = self.surfaces.get_mut(&id) {
                slot.retry = SurfaceRetry::after_gpu_busy(stamp, at);
            }
        }
        if let Some(at) = at.checked_add(SURFACE_RETRY_INTERVAL) {
            for &id in images {
                let (packet, registration) = image_packets[&id];
                self.image_retries.insert(
                    id,
                    ImageRetry {
                        packet,
                        registration,
                        kind: RetryKind::GpuBusy,
                        at,
                    },
                );
            }
        }
    }
}

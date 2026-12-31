//! Transfer renderer ownership and reconcile the final reply before retirement.

use super::*;

impl DesktopPresentationDriver {
    pub(super) fn dispatch_frame(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
        now: Instant,
        mut state: DrawState,
    ) -> Result<bool, AppRunError> {
        let worker = match &mut self.worker {
            Some(worker) => worker,
            slot => {
                slot.insert(crate::pipelined::PipelinedRenderWorker::new().map_err(desktop_error)?)
            }
        };
        let renderer = self
            .renderer
            .as_mut()
            .ok_or_else(|| desktop_error(WgpuRenderError::DeviceUnavailable))?;
        let context = renderer.context().clone();
        let mut errors = Vec::new();
        let submission = renderer.extract_desktop_frame(
            world,
            &state.frame,
            &state.configured,
            &state.images,
            None,
            |needed| {
                state.acquire_called = true;
                let mut acquired = Vec::new();
                for &id in needed {
                    let (Some(slot), Some(packet), Some(&stamp)) = (
                        self.surfaces.get_mut(&id),
                        state.frame.packet(RenderTarget::Window(id)),
                        state.eligible.get(&id),
                    ) else {
                        state.invalidated.push(id);
                        continue;
                    };
                    let Some(surface) = slot.surface.take() else {
                        state.invalidated.push(id);
                        continue;
                    };
                    let extent = packet.target().extent();
                    match drawable::Drawable::acquire(
                        surface,
                        context.clone(),
                        stamp,
                        state.index,
                        extent,
                    ) {
                        Ok(drawable) => acquired.push((id, extent, drawable)),
                        Err(unavailable) => {
                            use drawable::Unavailable;
                            let (surface, reason) = *unavailable;
                            slot.surface = Some(surface);
                            match reason {
                                Unavailable::Skipped => state.invalidated.push(id),
                                Unavailable::Detached => state.detached.push(id),
                                Unavailable::Error(SurfaceError::Gpu(
                                    WgpuRenderError::GpuBoundaryBusy,
                                )) => {
                                    slot.retry = SurfaceRetry::after_gpu_busy(stamp, now);
                                }
                                Unavailable::Error(SurfaceError::Gpu(error)) => {
                                    for (window, _, drawable) in acquired {
                                        self.surfaces.entry(window).or_default().surface =
                                            Some(drawable.finish(false).surface);
                                    }
                                    return Err(desktop_error(error));
                                }
                                Unavailable::Error(error) => {
                                    errors.push(error);
                                    state.detached.push(id);
                                }
                            }
                        }
                    }
                }
                Ok::<_, AppRunError>(acquired)
            },
        )?;
        for error in errors {
            record_surface_error(world, &error);
        }
        let Some(Ok(job)) = submission.output else {
            for (window, _, drawable) in submission.acquired {
                self.surfaces.entry(window).or_default().surface =
                    Some(drawable.finish(false).surface);
            }
            return self.finish_draw(
                world,
                handles,
                state,
                submission.output.and_then(Result::err).map(Err),
                Vec::new(),
                0,
            );
        };
        let renderer = self
            .renderer
            .take()
            .ok_or_else(|| desktop_error(WgpuRenderError::DeviceUnavailable))?;
        #[cfg(any(
            feature = "render-diagnostics",
            all(
                feature = "dev-runtime",
                any(windows, target_os = "linux", target_os = "macos")
            )
        ))]
        {
            self.worker_pressure = Some(nara_render_core::gpu::RenderMemoryPressure(
                renderer.effective_memory_pressure(),
            ));
        }
        let previous = worker
            .submit_with_present(renderer, job, move |_, _| submission.acquired)
            .map_err(desktop_error)?;
        debug_assert!(previous.is_none());
        self.pending = Some(state);
        #[cfg(feature = "gpu-resource-stats")]
        crate::pipelined::publish_dispatch(world);
        Ok(true)
    }

    pub fn in_flight_depth(&self) -> u32 {
        self.worker
            .as_ref()
            .map_or(0, crate::pipelined::PipelinedRenderWorker::in_flight_depth)
    }

    pub fn worker_thread_id(&self) -> Option<std::thread::ThreadId> {
        self.worker
            .as_ref()
            .map(crate::pipelined::PipelinedRenderWorker::worker_thread_id)
    }

    /// Drain presentation before inspecting a pick, capturing, or changing surface ownership.
    pub fn flush_and_sync(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
    ) -> Result<(), AppRunError> {
        let Some(worker) = &mut self.worker else {
            return Ok(());
        };
        let Some(reply) = worker.flush_and_sync().map_err(desktop_error)? else {
            return Ok(());
        };
        let result = self.finish_reply(world, handles, reply, true);
        self.sync_health(world, result.is_ok());
        result
    }

    fn finish_reply(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
        mut reply: crate::pipelined::CompletedPipelinedFrame<SurfaceReplies>,
        allow_present: bool,
    ) -> Result<(), AppRunError> {
        let state = self
            .pending
            .take()
            .ok_or_else(|| desktop_error("missing pending presentation"))?;
        let mut wait = 0;
        let mut outcomes = Vec::new();
        let renderer = self.renderer.insert(reply.renderer);
        if let Ok(output) = &reply.output {
            self.feedback.submitted(&output.report.ticket);
        }
        if let Ok(output) = &mut reply.output
            && let Err(error) = renderer.finish_pipelined_output(world, output)
        {
            reply.output = Err(error);
        }
        for (id, extent, drawable) in reply.presentation {
            let mode = drawable.mode;
            let permit = drawable.permit;
            let done = drawable.finish(
                allow_present
                    && should_present(&reply.output, &state.frame, id)
                    && handles.is_surface_target_active(permit.surface().window),
            );
            debug_assert_eq!(id, done.surface.window);
            self.surfaces.entry(id).or_default().surface = Some(done.surface);
            wait += done.wait;
            outcomes.push((id, extent, (mode, permit, done.result)));
        }
        if !allow_present && let Err(error) = reply.output {
            return Err(desktop_error(error));
        }
        if !self.finish_draw(world, handles, state, Some(reply.output), outcomes, wait)? {
            self.last_frame = None;
        }
        Ok(())
    }

    /// Join independently of World access. If the scope is closed, dropping the
    /// unread reply discards its views, frames and surfaces before returning.
    pub(super) fn shutdown_worker(
        &mut self,
        runtime: &mut RuntimeInstance,
        handles: &BackendWindowHandles,
    ) -> Result<(), AppRunError> {
        let reply = self
            .worker
            .take()
            .map(|worker| worker.shutdown())
            .transpose()
            .map(Option::flatten);
        let result = match reply {
            Err(error) => Err(desktop_error(error)),
            Ok(None) => Ok(()),
            Ok(Some(reply)) if runtime.state() == RuntimeState::Stopped => {
                reply.output.map(drop).map_err(desktop_error)
            }
            Ok(Some(reply)) => runtime
                .with_driver_scope(|scope| {
                    scope.with_world_mut(|world| self.finish_reply(world, handles, reply, false))
                })
                .map_err(desktop_error)
                .and_then(|outcome| {
                    outcome.output?;
                    outcome.post_operation_fault.map_or(Ok(()), |fault| {
                        Err(AppRunError::managed_runtime_fault(&fault))
                    })
                }),
        };
        self.pending = None;
        result
    }

    pub fn set_threading_mode(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
        mode: nara_render_settings::RenderThreadingMode,
    ) -> Result<(), AppRunError> {
        self.flush_and_sync(world, handles)?;
        world.insert_resource(nara_render_settings::RenderThreadingConfig::new(mode));
        Ok(())
    }
}

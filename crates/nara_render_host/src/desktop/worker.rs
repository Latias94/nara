//! Transfer renderer ownership and reconcile the final reply before retirement.

use super::*;

#[derive(Clone, Copy)]
enum ReplyDisposition {
    Present,
    Suspend,
    Retire,
}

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
                        #[cfg(feature = "gpu-resource-stats")]
                        &mut state.present_wait_ns,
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
                                            Some(drawable.discard());
                                    }
                                    return Err(error);
                                }
                                Unavailable::Error(error) => {
                                    errors.push(error);
                                    state.detached.push(id);
                                }
                            }
                        }
                    }
                }
                Ok(acquired)
            },
        );
        let submission = match submission {
            Ok(submission) => submission,
            Err(error) if crate::device::is_device_lost(&error, &context) => {
                return self.recover_draw(world, handles, &state.frame);
            }
            Err(error) => return Err(desktop_error(error)),
        };
        for error in errors {
            record_surface_error(world, &error);
        }
        let Some(Ok(job)) = submission.output else {
            for (window, _, drawable) in submission.acquired {
                self.surfaces.entry(window).or_default().surface = Some(drawable.discard());
            }
            return self.finish_draw(
                world,
                handles,
                state,
                submission.output.and_then(Result::err).map(Err),
                Vec::new(),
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
        self.pending = Some(state);
        // The desktop host drains before extracting, so an immediate reply is
        // a rejected submission. Restore the renderer and discard its drawables.
        if let Some(reply) = previous {
            self.renderer = Some(reply.renderer);
            self.finish_reply(
                world,
                handles,
                reply.output,
                reply.presentation,
                ReplyDisposition::Suspend,
            )?;
            return Ok(false);
        }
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
        self.renderer = Some(reply.renderer);
        let result = self.finish_reply(
            world,
            handles,
            reply.output,
            reply.presentation,
            ReplyDisposition::Present,
        );
        self.sync_health(world, result.is_ok());
        result
    }

    fn finish_reply(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
        mut output: Result<nara_render_core::gpu::RenderFrameOutput, WgpuRenderError>,
        presentation: SurfaceReplies,
        disposition: ReplyDisposition,
    ) -> Result<(), AppRunError> {
        let allow_present = matches!(disposition, ReplyDisposition::Present);
        let state = self
            .pending
            .take()
            .ok_or_else(|| desktop_error("missing pending presentation"))?;
        #[cfg(feature = "gpu-resource-stats")]
        let mut state = state;
        let mut outcomes = Vec::new();
        let renderer = self
            .renderer
            .as_mut()
            .ok_or_else(|| desktop_error(WgpuRenderError::DeviceUnavailable))?;
        if let Ok(output) = &output {
            self.feedback.submitted(&output.report.ticket);
        }
        if let Ok(frame) = &mut output
            && let Err(error) = renderer.finish_pipelined_output(world, frame)
        {
            output = Err(error);
        }
        for (id, extent, drawable) in presentation {
            let mode = drawable.mode;
            let permit = drawable.permit;
            let done = drawable.finish(
                allow_present
                    && should_present(&output, &state.frame, id)
                    && handles.is_surface_target_active(permit.surface().window),
                #[cfg(feature = "gpu-resource-stats")]
                &mut state.present_wait_ns,
            );
            debug_assert_eq!(id, done.surface.window);
            self.surfaces.entry(id).or_default().surface = Some(done.surface);
            outcomes.push((id, extent, (mode, permit, done.result)));
        }
        if !allow_present && let Err(error) = output {
            if crate::device::is_device_lost(&error, renderer.context()) {
                match disposition {
                    ReplyDisposition::Retire => {
                        if let Some(packet) = state.frame.packets().first() {
                            packet.finish_submission(world, false);
                        }
                        self.last_frame = None;
                        return Ok(());
                    }
                    ReplyDisposition::Suspend => {
                        self.recover_draw(world, handles, &state.frame)?;
                        self.last_frame = None;
                        return Ok(());
                    }
                    ReplyDisposition::Present => unreachable!(),
                }
            }
            if let Some(packet) = state.frame.packets().first() {
                packet.finish_submission(world, false);
            }
            return Err(desktop_error(error));
        }
        if !self.finish_draw(world, handles, state, Some(output), outcomes)? {
            self.last_frame = None;
        }
        Ok(())
    }

    /// Reclaim the renderer before attempting ECS publication. If the scope is
    /// closed, dropping the drawables discards their images and permits.
    pub(super) fn shutdown_worker(
        &mut self,
        runtime: &mut RuntimeInstance,
        handles: &BackendWindowHandles,
        retiring: bool,
    ) -> Result<(), AppRunError> {
        let reply = self
            .worker
            .take()
            .map(|worker| worker.shutdown())
            .transpose()
            .map(Option::flatten);
        let disposition = if retiring {
            ReplyDisposition::Retire
        } else {
            ReplyDisposition::Suspend
        };
        let result = match reply {
            Err(error) => Err(desktop_error(error)),
            Ok(None) => Ok(()),
            Ok(Some(reply)) => {
                self.renderer = Some(reply.renderer);
                if runtime.state() == RuntimeState::Stopped {
                    let context = self
                        .renderer
                        .as_ref()
                        .expect("renderer restored before inspecting reply")
                        .context();
                    match reply.output {
                        Ok(_) => Ok(()),
                        Err(error)
                            if retiring && crate::device::is_device_lost(&error, context) =>
                        {
                            Ok(())
                        }
                        Err(error) => Err(desktop_error(error)),
                    }
                } else {
                    runtime
                        .with_driver_scope(|scope| {
                            scope.with_world_mut(|world| {
                                self.finish_reply(
                                    world,
                                    handles,
                                    reply.output,
                                    reply.presentation,
                                    disposition,
                                )
                            })
                        })
                        .map_err(desktop_error)
                        .and_then(|outcome| {
                            outcome.output?;
                            outcome.post_operation_fault.map_or(Ok(()), |fault| {
                                Err(AppRunError::managed_runtime_fault(&fault))
                            })
                        })
                }
            }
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

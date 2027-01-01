//! Commit presentation receipts, image publications and IME state after submission.

use super::*;

pub(super) fn should_present(
    output: &Result<nara_render_core::gpu::RenderFrameOutput, WgpuRenderError>,
    frame: &RenderFrame,
    id: WindowId,
) -> bool {
    output.as_ref().is_ok_and(|out| {
        frame
            .packet(RenderTarget::Window(id))
            .is_some_and(|packet| out.report.awaiting_presentation(packet.target()))
    })
}

impl DesktopPresentationDriver {
    pub(super) fn recover_draw(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
        frame: &RenderFrame,
    ) -> Result<bool, AppRunError> {
        if let Some(packet) = frame.packets().first() {
            packet.finish_submission(world, false);
        }
        self.recover_device(world, handles)?;
        Ok(false)
    }

    pub(super) fn finish_draw(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
        state: DrawState,
        rendered: Option<Result<nara_render_core::gpu::RenderFrameOutput, WgpuRenderError>>,
        acquired: PresentationOutcomes,
    ) -> Result<bool, AppRunError> {
        let DrawState {
            frame,
            index,
            eligible,
            mut images,
            image_packets,
            configured,
            mut invalidated,
            detached,
            mut busy,
            acquire_called,
            present_wait_ns,
        } = state;
        let packets: BTreeMap<_, _> = frame
            .packets()
            .iter()
            .filter_map(|p| match p.target() {
                RenderFrameTarget::Window(w) => Some((w.id, (w, p))),
                _ => None,
            })
            .collect();
        let mut image_retry_kind = RetryKind::Surface;
        let now = Instant::now();
        let renderer = self
            .renderer
            .as_mut()
            .ok_or_else(|| desktop_error(WgpuRenderError::DeviceUnavailable))?;
        #[cfg(not(feature = "gpu-resource-stats"))]
        let _ = present_wait_ns;
        // A synchronous failure can precede the backend's device-lost callback.
        // All acquired images have already been presented or discarded here.
        let lost =
            |error: &WgpuRenderError| crate::device::is_device_lost(error, renderer.context());
        if rendered
            .as_ref()
            .is_some_and(|result| result.as_ref().is_err_and(lost))
            || acquired
                .iter()
                .any(|(_, _, (_, _, result))| result.as_ref().is_err_and(lost))
        {
            drop(rendered);
            return self.recover_draw(world, handles, &frame);
        }
        let mut retry_first_frame = false;
        let mut first_error = None;
        let mut failed_hooks = Vec::new();
        let mut presented = Vec::new();
        match (rendered, acquired) {
            (Some(Ok(mut output)), acquired) => {
                self.feedback.submitted(&output.report.ticket);
                let deferred = &output.report.needs_fresh_extraction;
                images.retain(|image| !deferred.contains(&RenderTarget::Image(*image)));
                for (packet, _) in &output.images {
                    images.remove(&packet.image());
                    self.image_retries.remove(&packet.image());
                }
                for (id, extent, acquired) in acquired {
                    let Some(stamp) = output.report.presentation_stamp(packets[&id].1.target())
                    else {
                        if deferred.contains(&RenderTarget::Window(id)) {
                            invalidated.push(id);
                        } else {
                            busy.push(id);
                            image_retry_kind = RetryKind::GpuBusy;
                        }
                        continue;
                    };
                    let (mode, permit, result) = acquired;
                    match result {
                        Ok(Some(stamp)) => {
                            #[cfg(all(feature = "timestamp-support", not(target_family = "wasm")))]
                            if let Some(stats) = &mut self.stats {
                                stats.pacing.present(
                                    world,
                                    id,
                                    stamp.surface.binding.get(),
                                    mode,
                                    Instant::now(),
                                );
                            }
                            presented.push((id, extent, mode, stamp, permit));
                        }
                        outcome => {
                            renderer.passes_mut().discard_window_submission(id, stamp);
                            match outcome {
                                Ok(_) => invalidated.push(id),
                                Err(WgpuRenderError::GpuBoundaryBusy) => busy.push(id),
                                Err(error) => {
                                    invalidated.push(id);
                                    first_error.get_or_insert_with(|| desktop_error(error));
                                }
                            }
                        }
                    }
                }
                let healthy = match renderer.check_errors() {
                    Ok(()) => true,
                    Err(error) if crate::device::is_device_lost(&error, renderer.context()) => {
                        drop(output);
                        return self.recover_draw(world, handles, &frame);
                    }
                    Err(error) => {
                        first_error.get_or_insert_with(|| desktop_error(error));
                        false
                    }
                };
                #[cfg(all(feature = "timestamp-support", not(target_family = "wasm")))]
                if let Some(stats) = &mut self.stats {
                    stats.record(renderer, presented.len());
                }
                #[cfg(feature = "gpu-resource-stats")]
                {
                    renderer.publish_submission(world, &output.report, false);
                    nara_app::with_telemetry!(
                        {
                            if let Some(key) = output.report.frame_key
                                && let Some(mut t) =
                                    world.get_resource_mut::<nara_app::RuntimeTelemetry>()
                            {
                                t.presented(
                                    key,
                                    present_wait_ns,
                                    (!presented.is_empty()).then(Instant::now),
                                );
                            }
                        },
                        {
                            let _ = present_wait_ns;
                        }
                    );
                }
                let mut successes = Vec::new();
                let mut published = false;
                for (id, extent, present_mode, stamp, permit) in presented {
                    let (_, input) = packets[&id];
                    let Some(packet) = output.report.presented_packet(input.target()) else {
                        continue;
                    };
                    if !healthy
                        || !handles
                            .confirm_lifecycle(world.resource::<Lifecycle>(), permit, stamp)
                            .unwrap_or_else(|error| {
                                first_error.get_or_insert_with(|| desktop_error(error));
                                false
                            })
                    {
                        renderer
                            .passes_mut()
                            .discard_window_submission(id, packet.presentation_stamp());
                        invalidated.push(id);
                        continue;
                    }
                    if let Err(error) =
                        renderer.present_window(world, &mut output.report, input.target())
                    {
                        world.resource::<Lifecycle>().withdraw_presentation(stamp);
                        self.publication.submitted.remove(&RenderTarget::Window(id));
                        if crate::device::is_device_lost(&error, renderer.context()) {
                            drop(output);
                            return self.recover_draw(world, handles, &frame);
                        }
                        failed_hooks.push(id);
                        first_error.get_or_insert_with(|| desktop_error(error));
                        continue;
                    }
                    let packet = output
                        .report
                        .presented_packet(input.target())
                        .expect("committed window");
                    if output.report.world_instances(input.target()) > 0
                        && !output
                            .report
                            .needs_fresh_extraction
                            .contains(&RenderTarget::Window(id))
                    {
                        self.feedback
                            .presented(world, &output.report.ticket, packet, id, extent);
                    }
                    publish_ime(world, handles, stamp);
                    publish_managed_world_frame(
                        world,
                        packet,
                        Some(WorldInputMapping2d::identity()),
                        handles,
                        stamp,
                    );
                    #[cfg(feature = "render-diagnostics")]
                    if let Some(mut diagnostics) = world.get_resource_mut::<RenderDiagnostics>() {
                        diagnostics.presented(renderer, packet, &output.report);
                    }
                    let frame = DesktopPresentedFrame {
                        window: id,
                        frame_index: index,
                        surface_generation: stamp.surface.binding.get(),
                        presentation: stamp,
                        extent,
                        present_mode,
                        direct_surface: packet.world_canvas().is_none(),
                        world_instances: output.report.world_instances(packet.target()),
                        work: output.report.work,
                    };
                    let mut observation = world.get_resource_or_init::<DesktopPresentation>();
                    observation.set_error(self.pending_registration_error.take());
                    observation.latest = Some(frame);
                    observation.windows.insert(id, frame);
                    successes.push(RenderTarget::Window(id));
                    published = true;
                }
                successes.extend(output.images.iter().filter_map(|(image, _)| {
                    output
                        .report
                        .presented_packet(RenderFrameTarget::Image(*image))
                        .map(|_| RenderTarget::Image(image.image()))
                }));
                for &id in invalidated.iter().chain(&detached) {
                    self.publication.submitted.remove(&RenderTarget::Window(id));
                }
                self.publication
                    .submitted
                    .retain(|target| !output.report.needs_fresh_extraction.contains(target));
                self.publication.observe(
                    world,
                    output.report.ticket.ticket().epoch,
                    frame.packets(),
                    successes,
                );
                if published {
                    retry_first_frame = self.first_frame.observe(
                        Some(&output.report.ticket),
                        GpuSubmission::status,
                        &self.startup,
                    );
                }
            }
            (
                Some(Err(WgpuRenderError::TargetsBusy | WgpuRenderError::GpuBoundaryBusy)),
                acquired,
            ) => {
                image_retry_kind = RetryKind::GpuBusy;
                if acquire_called {
                    for (id, _, _) in acquired {
                        busy.push(id);
                    }
                } else {
                    busy.extend(configured.iter().map(|&(id, _, _)| id));
                }
            }
            (Some(Err(error @ WgpuRenderError::Device(_))), _) => {
                return Err(desktop_error(error));
            }
            (Some(Err(error)), _) => {
                images.clear();
                if let Some(packet) = frame.packets().first() {
                    packet.finish_submission(world, false);
                }
                record_wgpu_error(world, &error);
            }
            (None, _) => {}
        }
        #[cfg(not(target_arch = "wasm32"))]
        let image_retry_interval = match image_retry_kind {
            RetryKind::GpuBusy => GPU_POLL_INTERVAL,
            RetryKind::Surface => SURFACE_RETRY_INTERVAL,
        };
        #[cfg(target_arch = "wasm32")]
        let image_retry_interval = SURFACE_RETRY_INTERVAL;
        if let Some(at) = now.checked_add(image_retry_interval) {
            for id in images {
                let (packet, registration) = image_packets[&id];
                self.image_retries.insert(
                    id,
                    ImageRetry {
                        packet,
                        registration,
                        kind: image_retry_kind,
                        at,
                    },
                );
            }
        }
        if retry_first_frame {
            busy.extend(eligible.keys().copied());
        }
        for id in busy {
            if let Some(slot) = self.surfaces.get_mut(&id) {
                slot.retry = SurfaceRetry::after_gpu_busy(eligible[&id], now);
            }
        }
        for id in failed_hooks {
            self.clear_receipt(world, handles, id);
        }
        for id in invalidated {
            self.clear_display(world, handles, id);
        }
        for id in detached {
            surface_lost(world.resource::<Lifecycle>(), id)?;
            self.clear_display(world, handles, id);
            if let Some(slot) = self.surfaces.get_mut(&id) {
                slot.retry = None;
                if let Some(surface) = slot.surface.take() {
                    surface.release().map_err(desktop_error)?;
                }
            }
            surface_retired(world.resource::<Lifecycle>(), id)?;
        }
        first_error.map_or(Ok(!retry_first_frame), Err)
    }
}

pub(super) fn publish_ime(
    world: &mut World,
    handles: &BackendWindowHandles,
    stamp: WindowPresentationStamp,
) {
    if handles.current_presentation(stamp.surface.window) != Some(stamp) {
        return;
    }
    let target = world
        .query::<(
            nara_ecs::Entity,
            &Window,
            &nara_window::WindowImeState,
            &nara_window::WindowImeClient,
        )>()
        .iter(world)
        .find_map(|(entity, window, intent, client)| {
            (window.id == stamp.surface.window).then_some((entity, *intent, *client))
        });
    if let Some((entity, intent, client)) = target {
        world.entity_mut(entity).insert(PresentedWindowIme {
            stamp,
            intent,
            client,
        });
    }
}

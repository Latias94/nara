//! Capture and submit eligible targets through the synchronous or pipelined path.

use super::*;

impl DesktopPresentationDriver {
    pub(super) fn draw_frame(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
        generation: RuntimeGeneration,
        index: u64,
        now: Instant,
        redraw_targets: &HashSet<RenderTarget>,
    ) -> Result<bool, AppRunError> {
        self.adopt_late_passes(world);
        let windows = self.windows.get_or_insert_with(|| world.query());
        let passes = self
            .renderer
            .as_ref()
            .map(Renderer::passes)
            .or(self.transition.passes())
            .or_else(|| world.get_non_send::<RenderPassRegistry>());
        let Some(frame) =
            capture_desktop_frame(world, generation, index, windows.iter(world), passes)
                .map_err(desktop_error)?
        else {
            self.detach_display(world, handles);
            return Ok(true);
        };
        let packets: BTreeMap<_, _> = frame
            .packets()
            .iter()
            .filter_map(|packet| match packet.target() {
                RenderFrameTarget::Window(window) => Some((window.id, (window, packet))),
                RenderFrameTarget::Image(_) => None,
            })
            .collect();
        let no_packet: Vec<_> = self
            .surfaces
            .keys()
            .filter(|id| frame.packet(RenderTarget::Window(**id)).is_none())
            .copied()
            .collect();
        for id in no_packet {
            self.clear_display(world, handles, id);
            if let Some(slot) = self.surfaces.get_mut(&id) {
                slot.retry = None;
            }
        }
        let new_frame = self.last_frame != Some(index);
        let image_packets: HashMap<_, _> = frame
            .packets()
            .iter()
            .filter_map(|packet| {
                let RenderFrameTarget::Image(image) = packet.target() else {
                    return None;
                };
                let registration = packet.image_registration();
                if registration.is_some_and(|registration| !registration.is_live()) {
                    return None;
                }
                Some((
                    image.image(),
                    (
                        image,
                        registration.map(|registration| registration.generation()),
                    ),
                ))
            })
            .collect();
        self.image_retries
            .retain(|id, retry| image_packets.get(id) == Some(&(retry.packet, retry.registration)));
        let mut images: HashSet<_> = image_packets
            .keys()
            .copied()
            .filter(|id| {
                self.image_retries.get(id).map_or_else(
                    || new_frame || redraw_targets.contains(&RenderTarget::Image(*id)),
                    |retry| now >= retry.at,
                )
            })
            .collect();
        let mut changed = redraw_targets.clone();
        if !new_frame && !images.is_empty() {
            changed.extend(images.iter().copied().map(RenderTarget::Image));
            let resolved = if let Some(renderer) = &mut self.renderer {
                match renderer.redraw_packets(world, &frame) {
                    Ok(packets) => packets,
                    Err(error) if crate::device::is_device_lost(&error, renderer.context()) => {
                        return self.recover_draw(world, handles, &frame);
                    }
                    Err(error) => {
                        record_wgpu_error(world, &error);
                        None
                    }
                }
            } else {
                None
            };
            propagate_image_redraws(resolved.as_deref().unwrap_or(frame.packets()), &mut changed);
            images.extend(image_packets.keys().copied().filter(|id| {
                changed.contains(&RenderTarget::Image(*id))
                    && self
                        .image_retries
                        .get(id)
                        .is_none_or(|retry| now >= retry.at)
            }));
        }
        let instance = self
            .renderer
            .as_ref()
            .map(|renderer| renderer.context().instance().clone());
        let instance = instance.unwrap_or_else(new_instance);
        let eligible = self.eligible_surfaces(
            world,
            handles,
            &instance,
            now,
            packets.iter().map(|(&id, &(target, _))| {
                (
                    target,
                    new_frame || changed.contains(&RenderTarget::Window(id)),
                )
            }),
        )?;
        // Due retries join healthy work. Each failed acquisition has its own backoff.
        if eligible.is_empty() && images.is_empty() {
            return Ok(true);
        }
        #[cfg(target_arch = "wasm32")]
        let had_renderer = self.renderer.is_some();
        if !self.ensure_renderer(world, instance, eligible.keys().next().copied())? {
            return Ok(false);
        }
        #[cfg(target_arch = "wasm32")]
        if !had_renderer && self.first_frame.starting() {
            self.defer_frame(&eligible, &images, &image_packets, Instant::now());
            return Ok(false);
        }
        let pacing = feedback::pacing(world);
        if self.feedback.full(pacing.effective_limit()) {
            self.defer_frame(&eligible, &images, &image_packets, now);
            return Ok(false);
        }
        self.image_retries.retain(|id, _| !images.contains(id));
        let starting = self.first_frame.starting();
        let warming = starting
            && self
                .renderer
                .as_ref()
                .is_some_and(|renderer| renderer.passes().has_startup_prewarm());
        self.feedback.extract(world, &frame, new_frame && !warming);
        let slice_start = warming.then(Instant::now);
        let mut expired =
            || slice_start.is_some_and(|start| start.elapsed() >= Duration::from_millis(40));
        let prewarm_budget = warming.then_some(nara_render_core::gpu::PrewarmBudget {
            max_steps: 16,
            expired: &mut expired,
        });
        let renderer = self
            .renderer
            .as_mut()
            .ok_or_else(|| desktop_error("GPU epoch was not installed"))?;
        let context = renderer.context().clone();
        // Browser WebGPU's `getCurrentTexture()` allocates a cleared backbuffer for the current
        // animation frame even if dropped without drawing. Never acquire a canvas texture while
        // the previous GPU submission is still in flight.
        #[cfg(target_arch = "wasm32")]
        if context.callbacks().has_pending_work() {
            self.defer_frame(&eligible, &images, &image_packets, now);
            return Ok(false);
        }
        let mut invalidated = Vec::new();
        let mut detached = Vec::new();
        let mut reconfigured = false;
        let mut busy = Vec::new();
        let mut configured = Vec::new();
        for &id in eligible.keys() {
            let (target, packet) = packets[&id];
            let Some(slot) = self.surfaces.get_mut(&id) else {
                continue;
            };
            let Some(surface) = &mut slot.surface else {
                continue;
            };
            if !world.resource::<Lifecycle>().can_acquire(id) {
                continue;
            }
            let extent = packet.target().extent();
            match surface.configure(&context, extent, target.present_mode, pacing) {
                Ok(changed) => {
                    reconfigured |= changed;
                    if let Some(format) = surface.configured_format() {
                        configured.push((id, extent, format));
                    } else {
                        invalidated.push(id);
                    }
                }
                Err(SurfaceError::Gpu(WgpuRenderError::GpuBoundaryBusy)) => busy.push(id),
                Err(SurfaceError::Gpu(error))
                    if crate::device::is_device_lost(&error, &context) =>
                {
                    return self.recover_draw(world, handles, &frame);
                }
                Err(SurfaceError::Gpu(error)) => return Err(desktop_error(error)),
                Err(error) => {
                    record_surface_error(world, &error);
                    detached.push(id);
                }
            }
        }
        #[cfg(not(target_family = "wasm"))]
        let capture = world
            .get_resource::<crate::ExternalCaptureController>()
            .and_then(|controller| controller.begin_frame(context.device()));
        #[cfg(not(target_family = "wasm"))]
        let sync_requested = world
            .remove_resource::<crate::pipelined::SyncRenderBarrier>()
            .is_some()
            || capture.is_some();
        #[cfg(target_family = "wasm")]
        let sync_requested = false;
        #[cfg(not(target_family = "wasm"))]
        if !sync_requested
            && (!configured.is_empty() || !images.is_empty())
            && !reconfigured
            && !starting
            && detached.is_empty()
            && invalidated.is_empty()
            && world
                .get_resource::<nara_render_settings::RenderThreadingConfig>()
                .is_some_and(|c| c.mode == nara_render_settings::RenderThreadingMode::Pipelined)
            && renderer.passes().supports_pipelined_execution()
        {
            return self.dispatch_frame(
                world,
                handles,
                now,
                DrawState {
                    frame,
                    index,
                    eligible,
                    images,
                    image_packets,
                    configured,
                    invalidated,
                    detached,
                    busy,
                    acquire_called: false,
                    present_wait_ns: 0,
                },
            );
        }
        #[cfg(feature = "gpu-resource-stats")]
        let mut present_wait_ns = 0u64;
        #[cfg(not(feature = "gpu-resource-stats"))]
        let present_wait_ns = 0u64;
        let mut acquire_called = false;
        let mut acquire_errors = Vec::new();

        let (mut rendered, acquired, prewarm) = if configured.is_empty() && images.is_empty() {
            (None, Vec::new(), None)
        } else {
            let surfaces = &mut self.surfaces;
            let submission = renderer.render_desktop_frame(
                world,
                &frame,
                &configured,
                &images,
                prewarm_budget,
                |owner, needed| {
                    if starting {
                        self.startup.enter(StartupPhase::FirstFrame);
                    }
                    acquire_called = true;
                    let mut acquired = Vec::with_capacity(needed.len());
                    for (&id, slot) in surfaces {
                        if !needed.contains(&id) {
                            continue;
                        }
                        let stamp = eligible[&id];
                        let (_, packet) = packets[&id];
                        let extent = packet.target().extent();
                        let Some(surface) = &mut slot.surface else {
                            continue;
                        };
                        match surface.acquire_owned(
                            &context,
                            owner,
                            stamp,
                            #[cfg(feature = "gpu-resource-stats")]
                            &mut present_wait_ns,
                        ) {
                            Ok(SurfaceAcquisition::Ready(frame)) if frame.extent() == extent => {
                                acquired.push((id, extent, frame));
                            }
                            Ok(SurfaceAcquisition::Ready(_)) => {
                                detached.push(id);
                            }
                            Ok(SurfaceAcquisition::Reconfigure) => {
                                detached.push(id);
                            }
                            // The surface retirement path owns bounded retries. Only a
                            // confirmed present resets its budget across rebindings.
                            Ok(SurfaceAcquisition::Occluded | SurfaceAcquisition::Retry) => {
                                detached.push(id)
                            }
                            Err(SurfaceError::Gpu(WgpuRenderError::GpuBoundaryBusy)) => {
                                slot.retry = SurfaceRetry::after_gpu_busy(stamp, now);
                            }
                            Ok(SurfaceAcquisition::Skipped) => invalidated.push(id),
                            Ok(SurfaceAcquisition::Lost) => {
                                detached.push(id);
                            }
                            Err(SurfaceError::Gpu(error)) => return Err(error),
                            Err(error) => {
                                acquire_errors
                                    .push((error.to_string(), classify_surface_error(&error)));
                                detached.push(id);
                            }
                        }
                    }
                    Ok(acquired)
                },
            );
            let submission = match submission {
                Ok(submission) => submission,
                Err(error) if crate::device::is_device_lost(&error, &context) => {
                    return self.recover_draw(world, handles, &frame);
                }
                Err(error) => return Err(desktop_error(error)),
            };
            (submission.output, submission.acquired, submission.prewarm)
        };
        for (error, kind) in acquire_errors {
            record_error(world, error, kind);
        }
        if let Some(report) = prewarm {
            debug_assert!(acquired.is_empty());
            drop((rendered, acquired));
            self.startup.prewarm(report);
            self.defer_frame(&eligible, &images, &image_packets, Instant::now());
            return Ok(false);
        }

        if (sync_requested
            || reconfigured
            || starting
            || !detached.is_empty()
            || !invalidated.is_empty())
            && let Some(Ok(output)) = &mut rendered
        {
            renderer.mark_sync_barrier(output);
        }
        let outcomes = acquired
            .into_iter()
            .map(|(id, extent, acquired)| {
                let mode = acquired.present_mode();
                let permit = acquired.permit();
                let result = if rendered
                    .as_ref()
                    .is_some_and(|out| should_present(out, &frame, id))
                {
                    acquired.present_timed(
                        &context,
                        index,
                        #[cfg(feature = "gpu-resource-stats")]
                        &mut present_wait_ns,
                    )
                } else {
                    Ok(None)
                };
                (id, extent, (mode, permit, result))
            })
            .collect();
        self.finish_draw(
            world,
            handles,
            DrawState {
                frame,
                index,
                eligible,
                images,
                image_packets,
                configured,
                invalidated,
                detached,
                busy,
                acquire_called,
                present_wait_ns,
            },
            rendered,
            outcomes,
        )
    }
}

pub(super) fn propagate_image_redraws(
    packets: &[RenderFramePacket],
    changed: &mut HashSet<RenderTarget>,
) {
    for packet in packets {
        if packet
            .image_inputs()
            .iter()
            .any(|&image| changed.contains(&RenderTarget::Image(image)))
        {
            changed.insert(packet.target().logical_id());
        }
    }
}

pub(super) fn capture_desktop_frame<'window>(
    world: &World,
    generation: RuntimeGeneration,
    index: u64,
    windows: impl IntoIterator<Item = &'window Window>,
    passes: Option<&RenderPassRegistry>,
) -> Result<Option<RenderFrame>, RenderFramePacketError> {
    let Some(views) = world.get_resource::<ExtractedViews>() else {
        return Ok(None);
    };
    let mut builder = RenderFrameBuilder::new(generation.into(), index, views);
    builder.primary_window(
        world
            .get_resource::<PrimaryWindowId>()
            .map(|primary| primary.0),
    );
    for window in windows {
        builder.add_window(window, passes.is_some_and(RenderPassRegistry::has_overlays));
    }
    builder.add_image_targets(views.image_targets());
    let frame = builder.build()?;
    Ok((!frame.packets().is_empty()).then_some(frame))
}

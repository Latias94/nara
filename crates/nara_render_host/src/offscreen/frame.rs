//! Capture, submit and settle immutable offscreen frame packets.

use super::*;

/// An image-only frame built from one extraction snapshot, including its target dependencies.
pub struct OffscreenFrame(
    pub(super) RenderFrame,
    pub(super) Option<nara_window::PresentationPermit>,
);

impl OffscreenFrame {
    /// Resolves targets in dependency order, breaking ties by registration order.
    /// Separate capture from submission when measuring submission time or managing app ticks externally.
    pub fn capture(
        views: &ExtractedViews,
        frame_index: u64,
        generation: RenderFrameSourceGeneration,
    ) -> Result<Self, RenderFramePacketError> {
        let mut builder = RenderFrameBuilder::new(generation, frame_index, views);
        builder.add_image_targets(views.image_targets());
        builder.build().map(|frame| Self(frame, None))
    }

    fn capture_window(
        views: &ExtractedViews,
        frame_index: u64,
        generation: RenderFrameSourceGeneration,
        window: &Window,
        image: RenderImagePacket,
    ) -> Result<Self, RenderFramePacketError> {
        let mut builder = RenderFrameBuilder::new(generation, frame_index, views);
        builder.primary_window(Some(window.id));
        builder.add_window(window, true);
        builder.add_image_targets(views.image_targets());
        builder
            .build()?
            .with_window_backing(window.id, image)
            .map(|frame| Self(frame, None))
    }

    /// Submit image leases and settle the frozen view values after GPU completion.
    pub fn submit(
        self,
        renderer: &mut Renderer,
        world: &mut World,
    ) -> Result<RenderFrameOutput, WgpuRenderError> {
        let output = renderer
            .render_frame(world, &self.0, &[])
            .and_then(|output| {
                self.validate(&output)?;
                poll_gpu(
                    renderer.context(),
                    Some(output.report.submission.clone()),
                    DEFAULT_GPU_TIMEOUT,
                )?;
                renderer.poll_gpu()?;
                if !self.0.packets().iter().all(|p| {
                    output
                        .report
                        .recorded_packet(p.target())
                        .is_some_and(|recorded| recorded.history_outcome() == Some(true))
                }) || output.report.ticket.status()
                    != nara_render_core::gpu::GpuWorkStatus::Complete
                {
                    return Err(WgpuRenderError::StaleSubmission);
                }
                Ok(output)
            });
        self.finish(world, output.is_ok());
        output
    }

    fn validate(&self, output: &RenderFrameOutput) -> Result<(), WgpuRenderError> {
        let outputs: std::collections::HashSet<_> =
            output.images.iter().map(|(id, _)| id.image()).collect();
        for packet in self.0.packets() {
            let RenderFrameTarget::Image(image) = packet.target() else {
                return Err(WgpuRenderError::InvalidTarget("expected image target"));
            };
            let accepted = if packet.presentation_window().is_some() {
                output.report.awaiting_presentation(packet.target())
            } else {
                output.report.published(packet.target())
            };
            if !accepted || !outputs.contains(&image.image()) {
                return Err(WgpuRenderError::IncompleteImage(image.image()));
            }
        }
        Ok(())
    }

    pub(super) fn discard(
        &self,
        runtime: &mut RuntimeInstance,
    ) -> Result<(), OffscreenRunnerError> {
        if let Some(permit) = self.1
            && let Some(machine) = runtime
                .world()
                .get_resource::<nara_window::LifecycleStateMachine>()
        {
            machine.discard(permit);
        }
        runtime
            .with_driver_scope(|scope| scope.with_world_mut(|world| self.finish(world, false)))?;
        Ok(())
    }

    // All targets captured together share the same immutable override snapshot.
    fn finish(&self, world: &mut World, success: bool) {
        if let Some(packet) = self.0.packets().first()
            && packet.finish_submission(world, success)
            && !success
            && world
                .get_resource::<nara_render_core::OverrideSnapshot>()
                .is_some_and(|s| s.generation() == packet.override_generation())
        {
            discard_candidate(world);
        }
    }
}

fn discard_candidate(world: &mut World) {
    if let Some(mut candidate) = world.get_resource_mut::<nara_render_core::CanvasCandidate>() {
        *candidate = Default::default();
    }
}

#[test]
fn failed_offscreen_submission_keeps_committed_overrides_and_canvas() {
    use nara_render_core::{CameraCanvasInputs, CanvasCandidate, PixelArtPreset2d, RenderTarget};
    use nara_render_core::{OverrideSnapshot, RenderViewId, ViewOverrides, WorldCanvas};
    let mut app = App::new();
    CanvasCandidate::install(&mut app).unwrap();
    let entity = app.world_mut().unwrap().spawn_empty().id();
    app.insert_resource(CameraCanvasInputs {
        declarations: vec![(
            entity,
            RenderTarget::PrimaryWindow,
            PixelArtPreset2d::default(),
        )],
        failed: false,
    })
    .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    assert!(world.resource::<CanvasCandidate>().canvas().is_some());
    let canvas = WorldCanvas::new(640, 360).unwrap();
    world.insert_resource(canvas);
    let id = RenderViewId::try_acquire().unwrap();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut values = ViewOverrides::<u64>::default();
    for (generation, success, expected) in [(1, true, 1), (2, false, 1), (3, true, 3)] {
        values.begin(generation);
        values.insert(id, generation);
        let mut snapshot = OverrideSnapshot::new(generation);
        snapshot.capture(&values);
        world.insert_resource(values);
        world.insert_resource(snapshot.clone());
        let mut views = ExtractedViews::default();
        views.set_overrides(snapshot);
        let mut builder = RenderFrameBuilder::new(source, generation, &views);
        for _ in 0..2 {
            builder.add_image(
                RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), canvas.extent())
                    .unwrap(),
            );
        }
        let frame = OffscreenFrame(builder.build().unwrap(), None);
        frame.finish(world, success);
        assert!(!frame.0.packets()[1].finish_submission(world, !success));
        frame.finish(world, !success);
        if generation == 1 {
            assert!(world.resource::<CanvasCandidate>().canvas().is_some());
        }
        if !success {
            assert!(world.resource::<CanvasCandidate>().canvas().is_none());
        }
        values = world.remove_resource::<ViewOverrides<u64>>().unwrap();
        assert_eq!(values.get(id), Some(&expected));
        assert_eq!(values.pending_generation(), None);
        assert_eq!(world.resource::<WorldCanvas>(), &canvas);
    }
}

/// Low-level read-only submission for callers that manage their own presentation and polling.
/// Use [`OffscreenFrame::submit`] to confirm the extraction in the world at queue submission.
pub fn render_offscreen_frame(
    renderer: &mut Renderer,
    world: &World,
    frame_index: u64,
    generation: RenderFrameSourceGeneration,
) -> Result<RenderFrameOutput, WgpuRenderError> {
    let views = world
        .get_resource::<ExtractedViews>()
        .ok_or(WgpuRenderError::InvalidTarget(
            "missing offscreen view extraction",
        ))?;
    let frame = OffscreenFrame::capture(views, frame_index, generation)?;
    renderer.render_frame(world, &frame.0, &[])
}

impl OffscreenRunner {
    pub(super) fn capture_frame(&mut self) -> Result<(u64, OffscreenFrame), OffscreenRunnerError> {
        self.refresh_window()?;
        self.recover_window()?;
        self.adopt_pending_passes()?;
        let index = self
            .frame_index
            .checked_add(1)
            .ok_or(WgpuRenderError::Capacity("offscreen frame index"))?;
        let generation = self.runtime.generation().into();
        if let Some(backing) = &self.window
            && backing
                .window
                .as_ref()
                .is_none_or(|window| window.resolution.is_zero_sized())
        {
            return Err(OffscreenRunnerError::WindowSuspended);
        }
        let main_image = self.primary;
        let density = self
            .runtime
            .world()
            .get_resource::<nara_render_settings::HostDynamicResolutionPolicy>()
            .filter(|p| p.0.enabled)
            .map(|p| {
                let max = if p.0.max_scale.is_finite() {
                    p.0.max_scale.clamp(0.25, 1.)
                } else {
                    1.
                };
                (self.resolution.current_scale().clamp(0.25, max), max)
            });
        self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                let mut host = world
                    .get_resource_or_insert_with::<nara_render_core::gpu::HostResolution>(
                        Default::default,
                    );
                host.main_image = main_image;
                host.density = density;
            })
        })?;
        let captured = self
            .runtime
            .world()
            .get_resource::<ExtractedViews>()
            .ok_or(WgpuRenderError::InvalidTarget(
                "missing offscreen view extraction",
            ))
            .and_then(|views| {
                if let Some(backing) = &self.window {
                    let window = backing
                        .window
                        .as_ref()
                        .filter(|window| !window.resolution.is_zero_sized())
                        .ok_or(WgpuRenderError::InvalidTarget(
                            "offscreen primary window is suspended",
                        ))?;
                    let image = RenderImagePacket::new(
                        self.primary.ok_or(WgpuRenderError::InvalidTarget(
                            "missing window backing image",
                        ))?,
                        Extent2d {
                            width: window.resolution.physical_width,
                            height: window.resolution.physical_height,
                        },
                    )?;
                    OffscreenFrame::capture_window(views, index, generation, window, image)
                        .map_err(Into::into)
                } else {
                    OffscreenFrame::capture(views, index, generation).map_err(Into::into)
                }
            });
        let mut frame = match captured {
            Ok(frame) => frame,
            Err(error) => {
                self.runtime.with_driver_scope(|scope| {
                    scope.with_world_mut(|world| {
                        if world
                            .get_resource::<nara_render_core::OverrideSnapshot>()
                            .cloned()
                            .is_none_or(|snapshot| snapshot.finish(world, false))
                        {
                            discard_candidate(world);
                        }
                    })
                })?;
                return Err(error.into());
            }
        };
        if let Some(backing) = &mut self.window {
            match backing.acquire(&self.runtime, self.renderer.context().epoch().nonzero()) {
                Ok(permit) => frame.1 = Some(permit),
                Err(error) => {
                    self.runtime.with_driver_scope(|scope| {
                        scope.with_world_mut(|world| frame.finish(world, false))
                    })?;
                    return Err(error);
                }
            }
        }
        Ok((index, frame))
    }
    pub(super) fn submit_captured(
        &mut self,
        index: u64,
        frame: OffscreenFrame,
    ) -> Result<(OffscreenFrame, RenderFrameOutput), OffscreenRunnerError> {
        match self
            .renderer
            .render_frame(self.runtime.world(), &frame.0, &[])
        {
            Ok(output) => {
                self.frame_index = index;
                Ok((frame, output))
            }
            Err(error) => self.reject(&frame, error),
        }
    }
    pub(super) fn reject<T>(
        &mut self,
        frame: &OffscreenFrame,
        error: WgpuRenderError,
    ) -> Result<T, OffscreenRunnerError> {
        let discarded = frame.discard(&mut self.runtime);
        if crate::device::is_device_lost(&error, self.renderer.context()) {
            self.record_device_loss(Instant::now())?;
        }
        discarded?;
        Err(error.into())
    }

    pub(super) fn complete(
        &mut self,
        frame: OffscreenFrame,
        mut output: RenderFrameOutput,
        elapsed: Duration,
        completion: Result<(), WgpuRenderError>,
        allow_staged_incomplete: bool,
    ) -> Result<RenderFrameOutput, OffscreenRunnerError> {
        let index = self.frame_index;
        let context = self.renderer.context();
        let lost = match &completion {
            Ok(()) => context.is_lost(),
            Err(error) => crate::device::is_device_lost(error, context),
        };
        if lost && let Err(error) = self.record_device_loss(Instant::now()) {
            frame.discard(&mut self.runtime)?;
            return Err(error);
        }
        let mut validated = (|| {
            completion?;
            frame.validate(&output)?;
            let primary = self
                .primary
                .map(|primary| {
                    let (packet, _) = Self::image(&output, primary)?;
                    output
                        .report
                        .presented_packet(RenderFrameTarget::Image(*packet))
                        .map(|_| *packet)
                        .ok_or(OffscreenRunnerError::MissingImage(primary))
                })
                .transpose()?;
            Ok::<_, OffscreenRunnerError>(primary)
        })();
        if let Some(backing) = &mut self.window {
            let current = backing.commit(
                &mut self.runtime,
                &mut self.renderer,
                &frame,
                &mut output,
                validated.is_ok(),
            );
            match current {
                Err(error) => {
                    if let Some(p) = frame.1 {
                        backing.discard(&self.runtime, p);
                    }
                    if !lost
                        && matches!(
                            &error,
                            OffscreenRunnerError::Gpu(gpu_error)
                                if crate::device::is_device_lost(gpu_error, self.renderer.context())
                        )
                        && let Err(record_error) = self.record_device_loss(Instant::now())
                    {
                        return Err(record_error);
                    }
                    validated = Err(error);
                }
                Ok(false) if validated.is_ok() => {
                    validated = Err(OffscreenRunnerError::WindowSuspended)
                }
                _ => {}
            }
        }
        #[cfg(any(
            feature = "render-diagnostics",
            all(
                feature = "dev-runtime",
                any(windows, target_os = "linux", target_os = "macos")
            )
        ))]
        let effective = {
            let epoch = output.report.ticket.ticket().epoch.nonzero().get();
            self.pressure_epoch = validated.is_ok().then_some(epoch);
            self.live_pressure()
        };
        if validated.is_ok() {
            if let Err(e) = self.renderer.poll_gpu() {
                validated = Err(e.into());
            } else if let Some(policy) = self
                .runtime
                .world()
                .get_resource::<nara_render_settings::HostDynamicResolutionPolicy>()
                .filter(|p| p.0.enabled)
                && let nara_render_core::gpu::SubmissionFeedback::Ready(_, elapsed) =
                    self.renderer.submission_feedback(&output.report.ticket)
                && validated
                    .as_ref()
                    .ok()
                    .copied()
                    .flatten()
                    .and_then(|p| output.report.presented_packet(RenderFrameTarget::Image(p)))
                    .is_some_and(|p| p.history_outcome() == Some(true))
            {
                self.resolution
                    .record_gpu_frame_ms(&policy.0, elapsed.as_secs_f32() * 1000.);
            }
        }
        let observation = self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                let accepted = validated.is_ok()
                    && output.report.ticket.status()
                        == nara_render_core::gpu::GpuWorkStatus::Complete
                    && frame.0.packets().iter().all(|p| {
                        output
                            .report
                            .recorded_packet(p.target())
                            .is_some_and(|recorded| recorded.history_outcome() == Some(true))
                    });
                frame.finish(world, accepted);
                #[cfg(any(
                    feature = "render-diagnostics",
                    all(
                        feature = "dev-runtime",
                        any(windows, target_os = "linux", target_os = "macos")
                    )
                ))]
                crate::recovery::publish_health(world, effective);
                #[cfg(feature = "gpu-resource-stats")]
                self.renderer
                    .publish_submission(world, &output.report, true);
                self.renderer.publish_telemetry(world)
            })
        })?;
        if let Some(fault) = observation.post_operation_fault {
            return Err(nara_app::RuntimeScopeError::Faulted { fault }.into());
        }
        let steady = index > self.config.warmup_frames;
        // Multi-frame staged texture uploads intentionally skip publishing targets while
        // strips are still in flight across warmup/intermediate frames of `step_frames`.
        if allow_staged_incomplete
            && matches!(
                validated,
                Err(OffscreenRunnerError::Gpu(WgpuRenderError::IncompleteImage(
                    _
                )))
            )
            && self.renderer.has_deferred_image_uploads()
            && !(steady && self.config.assert_zero_steady_allocations)
        {
            return Ok(output);
        }
        let _primary = validated?;
        if !cfg!(feature = "gpu-resource-stats")
            && steady
            && self.config.assert_zero_steady_allocations
        {
            return Err(OffscreenRunnerError::StatsUnavailable);
        }
        let work = output.report.work;
        if steady
            && self.config.assert_zero_steady_allocations
            && (work.created_buffer_calls != 0 || work.created_texture_calls != 0)
        {
            return Err(OffscreenRunnerError::SteadyAllocations {
                frame_index: index,
                work: Box::new(work),
            });
        }
        if steady {
            self.config.steady_state_budget.check(index, work)?;
        }
        #[cfg(feature = "render-diagnostics")]
        if self.config.diagnostics {
            let primary = _primary.and_then(|packet| {
                output
                    .report
                    .presented_packet(RenderFrameTarget::Image(packet))
            });
            self.publish_diagnostics(&output, primary)?;
        }
        if cfg!(feature = "gpu-resource-stats") && steady && self.config.collect_timings {
            self.samples.record_cpu(elapsed);
            #[cfg(feature = "timestamp-support")]
            self.samples
                .record_gpu(&self.renderer, output.report.ticket.ticket());
        }
        Ok(output)
    }
}

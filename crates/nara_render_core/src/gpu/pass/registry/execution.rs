use super::*;

fn consumer_query<'a>(
    frame: &'a RenderFramePacket,
    consumers: &'a [Vec<&'static str>],
) -> impl Fn(crate::RenderViewId, &'static str) -> bool + 'a {
    move |id, label| {
        frame
            .views()
            .iter()
            .zip(consumers)
            .any(|(view, labels)| view.id == id && labels.contains(&label))
    }
}

macro_rules! frame_hook {
    ($registry:ident, $hook:ident) => {
        $registry
            .views
            .iter_mut()
            .for_each(|(_, pass)| pass.$hook());
        $registry.overlays_mut().for_each(|pass| pass.$hook());
        $registry
            .post_process
            .iter_mut()
            .for_each(|entry| entry.pass.$hook());
    };
}

impl RenderPassRegistry {
    /// Captures overlays for a manually managed destination.
    pub fn prepare(&mut self, world: &World, frame: &RenderFramePacket) {
        self.for_each_overlay(frame, |pass| pass.prepare(world, frame));
    }

    pub(in crate::gpu) fn for_each_overlay(
        &mut self,
        frame: &RenderFramePacket,
        mut visit: impl FnMut(&mut dyn RenderPass),
    ) {
        for (_, pass) in &mut self.overlays {
            visit(pass.as_mut());
        }
        for (dimension, _, pass) in &mut self.view_overlays {
            if frame
                .views()
                .iter()
                .any(|view| view.dimension() == *dimension)
            {
                visit(pass.as_mut());
            }
        }
    }

    pub(in crate::gpu) fn collect_post_process_errors(
        &self,
        errors: &mut Vec<crate::gpu::PostProcessShaderDiagnostic>,
    ) {
        for entry in &self.post_process {
            entry.pass.collect_diagnostics(errors);
        }
    }

    pub(in crate::gpu) fn collect_mip_demands(
        &self,
        out: &mut Vec<nara_render_settings::ImageMipDemand>,
    ) {
        for (_, pass) in &self.views {
            pass.collect_mip_demands(out);
        }
    }

    pub(in crate::gpu) fn collect_telemetry(
        &self,
        telemetry: &mut crate::gpu::GpuTelemetry,
        errors: &mut crate::gpu::RenderShaderErrors,
    ) {
        telemetry.gpu_driven_stats.clear();
        errors.material_pipeline_errors.clear();
        errors.custom_post_process_errors.clear();
        for (_, pass) in &self.views {
            pass.collect_telemetry(telemetry, errors);
        }
        self.collect_post_process_errors(&mut errors.custom_post_process_errors);
    }

    pub(in crate::gpu) fn extract_views(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        shared_consumers: &[Vec<&'static str>],
    ) -> bool {
        let mut needs_hdr = false;
        let has_consumer = consumer_query(frame, shared_consumers);
        let inherits_effects = frame.post_process_mode() == crate::PostProcessMode::Inherit;
        for (pipeline, pass) in &mut self.views {
            let scoped = frame.for_pipeline(world, *pipeline);
            if !scoped.views().is_empty() {
                pass.extract(world, &scoped, &has_consumer);
                needs_hdr |= pass.requires_linear_scene() || inherits_effects && pass.needs_hdr();
            }
        }
        needs_hdr
    }

    pub(in crate::gpu) fn frame_image_reads(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        gpu: &GpuContext,
        shared_consumers: &[Vec<&'static str>],
        mut read: impl FnMut(Handle<RenderImage2d>),
    ) -> Result<(), WgpuRenderError> {
        if let RenderFrameTarget::Image(image) = frame.target()
            && self.producers.contains_key(&image.image())
        {
            return Ok(());
        }
        for (_, pass) in &self.overlays {
            pass.frame_image_reads(world, frame, &mut read)?;
        }
        for (dimension, _, pass) in &self.view_overlays {
            if frame.views().iter().any(|v| v.dimension() == *dimension) {
                pass.frame_image_reads(world, frame, &mut read)?;
            }
        }
        let has_consumer = consumer_query(frame, shared_consumers);
        for (pipeline, pass) in &mut self.views {
            let scoped = frame.for_pipeline(world, *pipeline);
            if !scoped.views().is_empty() {
                pass.frame_image_reads(world, &scoped, gpu.device(), &has_consumer, &mut read)?;
            }
        }
        Ok(())
    }

    pub(in crate::gpu) fn begin_view_frame(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
    ) {
        for (pipeline, pass) in &mut self.views {
            let scoped: Vec<_> = frames
                .iter()
                .map(|frame| frame.for_pipeline(world, *pipeline))
                .collect();
            let packets: Vec<_> = scoped.iter().map(std::borrow::Cow::as_ref).collect();
            pass.begin_frame(world, &packets);
        }
    }

    pub(in crate::gpu) fn begin_view_target(
        &mut self,
        routes: &[ViewPipelineId],
        frame: &RenderFramePacket,
    ) {
        for (pipeline, pass) in &mut self.views {
            if routes.contains(pipeline) {
                pass.begin_target(frame.target());
            }
        }
    }

    pub(in crate::gpu) fn plan_submission(
        &self,
        world: &World,
        frames: &[&RenderFramePacket],
    ) -> Result<SubmissionPlan, WgpuRenderError> {
        let mut declaration = SubmissionDeclaration::default();
        let mut seen = HashSet::new();
        for view in frames.iter().flat_map(|frame| frame.views()) {
            let pipeline = view.pipeline(world);
            if seen.insert(pipeline)
                && let Some(pass) = self.view_renderer(pipeline)
            {
                pass.plan_submission(&mut SubmissionGraph {
                    declaration: &mut declaration,
                    pipeline,
                })?;
            }
        }
        declaration.compile()
    }

    pub(in crate::gpu) fn record_submission(
        &mut self,
        context: &mut SubmissionPassContext<'_>,
    ) -> Result<(), WgpuRenderError> {
        let node = context.pass.node;
        self.views
            .iter_mut()
            .find(|(id, _)| *id == node.pipeline)
            .map(|(_, pass)| pass)
            .ok_or(WgpuRenderError::InvalidTarget(
                "unregistered renderer in the submission graph",
            ))?
            .record_submission(context, node.step)
    }

    /// Divide a renderer-wide budget once, even when multiple overlays share a table.
    pub fn apply_overlay_budget(
        &mut self,
        bytes: Option<u64>,
        pressure: nara_core::MemoryPressureLevel,
    ) {
        use nara_core::MemoryPressureLevel::*;
        let scale = |n: u64| match pressure {
            Nominal => n,
            Elevated => n.div_ceil(2),
            Critical => n.div_ceil(4),
        };
        let mut mounts = std::mem::take(&mut self.atlas_mounts);
        mounts.clear();
        for pass in self.overlays_mut() {
            pass.atlas_mounts(&mut |table, id, screen, requested| {
                mounts.push(AtlasMount {
                    table,
                    id,
                    screen,
                    requested,
                    order: mounts.len(),
                    share: 0,
                });
            });
        }
        mounts.sort_unstable_by_key(|m| (m.table, m.id, m.order));
        mounts.dedup_by_key(|m| (m.table, m.id));
        mounts.sort_unstable_by_key(|m| (!m.screen, m.id, m.order));
        let mut remaining = bytes.map(scale);
        let mut count = mounts.iter().filter(|m| m.requested > 0).count() as u64;
        for m in &mut mounts {
            if m.requested == 0 {
                continue;
            }
            m.share = if let Some(left) = &mut remaining {
                let minimum = super::super::traits::MIN_GLYPH_ATLAS_BYTES;
                let active = count.min(*left / minimum);
                let share = if active == 0 {
                    0
                } else {
                    left.div_ceil(active).min(m.requested)
                };
                *left -= share;
                share
            } else {
                scale(m.requested)
            };
            count -= 1;
        }
        mounts.sort_unstable_by_key(|m| (m.table, m.id));
        for pass in self.overlays_mut() {
            pass.apply_atlas_shares(&|table, id| {
                mounts
                    .binary_search_by_key(&(table, id), |m| (m.table, m.id))
                    .map_or(0, |index| mounts[index].share)
            });
        }
        self.atlas_mounts = mounts;
    }

    pub(in crate::gpu) fn begin_overlays(&mut self) {
        self.overlays_mut().for_each(|pass| pass.begin_frame());
        self.post_process
            .iter_mut()
            .for_each(|entry| entry.pass.begin_frame());
    }

    pub(in crate::gpu) fn begin_frame_extraction(
        &mut self,
        gpu: &GpuContext,
        world: &World,
        frames: &[&RenderFramePacket],
        complete: bool,
    ) {
        for entry in &mut self.post_process {
            entry.pass.begin_planning();
        }
        for (pipeline, pass) in &mut self.views {
            pass.prepare_device(gpu);
            let scoped: Vec<_> = frames
                .iter()
                .map(|frame| frame.for_pipeline(world, *pipeline))
                .collect();
            let packets: Vec<_> = scoped.iter().map(std::borrow::Cow::as_ref).collect();
            pass.begin_frame_extraction(world, &packets, complete);
        }
    }

    pub(in crate::gpu) fn finish_frame_extraction(&mut self, submitted: bool) {
        for (_, pass) in &mut self.views {
            pass.finish_frame_extraction(submitted);
        }
    }

    pub(in crate::gpu) fn finish_unpresented_target(
        &mut self,
        frame: &RenderFramePacket,
        submitted: bool,
    ) {
        for (_, pass) in &mut self.views {
            pass.finish_unpresented_target(frame, submitted);
        }
    }

    pub fn has_startup_prewarm(&self) -> bool {
        self.views
            .iter()
            .any(|(_, pass)| pass.has_startup_prewarm())
    }

    pub(in crate::gpu) fn prepare_draw_pipelines(
        &mut self,
        gpu: &GpuContext,
    ) -> Result<(), WgpuRenderError> {
        for (_, pass) in &mut self.views {
            pass.prepare_draw_pipelines(gpu)?;
        }
        Ok(())
    }

    pub(in crate::gpu) fn step_startup_prewarm(
        &mut self,
        gpu: &GpuContext,
        budget: Option<usize>,
    ) -> Result<Option<crate::gpu::PsoPrewarmReport>, WgpuRenderError> {
        for (_, pass) in &mut self.views {
            if let Some(progress) = pass.step_startup_prewarm(gpu, budget)? {
                return Ok(Some(progress));
            }
        }
        Ok(None)
    }

    pub(crate) fn abort_frame(&mut self) {
        for entry in self.producers.values_mut() {
            entry.abort();
        }
        if let Some(pass) = self.reconstruction.as_mut() {
            pass.abort_frame();
        }
        frame_hook!(self, abort_frame);
    }

    pub(in crate::gpu) fn record_overlay(
        &mut self,
        index: usize,
        for_view: bool,
        context: &mut RenderPassContext<'_>,
    ) -> Result<(), WgpuRenderError> {
        let pass = if for_view {
            self.view_overlays.get_mut(index).map(|(_, _, pass)| pass)
        } else {
            self.overlays.get_mut(index).map(|(_, pass)| pass)
        }
        .ok_or(WgpuRenderError::InvalidTarget(
            "unregistered overlay in the frame plan",
        ))?;
        let Some((write, mask)) = context
            .overlay_reactive_mask()
            .filter(|_| pass.reactive_alpha_layer())
        else {
            return pass.execute(context);
        };
        // Preserve premultiplied coverage even when foreground and background colors match.
        let layer = context.scratch_texture(0)?.target;
        let scene = std::mem::replace(&mut context.target, layer);
        context.clear(crate::Color::TRANSPARENT);
        let result = pass.execute(context);
        context.target = scene;
        result?;
        let rect = write.output().region.active;
        let (pipeline, groups) = OverlayMaskCache::get_or_insert_with(
            &mut self.overlay_mask,
            context.epoch,
            scene.format,
            || coverage_pipeline(context.device, scene.format, context.pipeline_cache()),
        );
        let key = layer.view.clone();
        let frame = context.frame.frame_index();
        groups.prune(frame);
        let group = groups.get_or_create(&key, frame, || {
            crate::gpu::bind_group(
                context.device,
                "nara_overlay_coverage",
                &pipeline.get_bind_group_layout(0),
                &[crate::gpu::texture_binding(0, layer.view)],
            )
        });
        let mut draw = crate::gpu::begin_raster_pass(
            context,
            "nara_overlay_reactive",
            &[
                crate::gpu::color_attachment(scene.view, wgpu::LoadOp::Load, None),
                crate::gpu::color_attachment(mask.view, write.load(), None),
            ],
            None,
        );
        crate::gpu::set_viewport(&mut draw, rect);
        draw.set_pipeline(pipeline);
        draw.set_bind_group(0, group, &[]);
        draw.draw(0..3, 0..1);
        drop(draw);
        context.record_draw_calls(1);
        Ok(())
    }

    pub fn clear_caches(&mut self, epoch: crate::gpu::GpuEpoch) {
        #[cfg(not(target_family = "wasm"))]
        if self.adapters.has_pending() {
            self.adapters.reset_pending = Some(epoch);
            self.retire_native(|_| true);
        } else if let Some(dispatcher) = self.native_reconstruction_mut() {
            dispatcher.reset_device(epoch);
            self.adapters.reset();
        }
        #[cfg(target_family = "wasm")]
        let _ = epoch;
        self.overlay_mask = None;
        self.windows.clear();
        // Published images remain tracked until the owner can withdraw their snapshots from World.
        for entry in self.producers.values_mut() {
            entry.clear();
        }
        if let Some(pass) = self.reconstruction_mut() {
            pass.clear_caches();
        }
        frame_hook!(self, clear_caches);
    }
}

impl RenderPassRegistry {
    fn visit_histories(&mut self, mut visit: impl FnMut(&mut dyn crate::gpu::HistoryHook)) {
        for (_, pass) in &mut self.views {
            if let Some(hook) = pass.history_hook() {
                visit(hook);
            }
        }
        for pass in self.overlays_mut() {
            if let Some(hook) = pass.history_hook() {
                visit(hook);
            }
        }
        for pass in &mut self.post_process {
            if let Some(hook) = pass.pass.history_hook() {
                visit(hook);
            }
        }
        if let Some(hook) = self.reconstruction.as_mut().and_then(|p| p.history_hook()) {
            visit(hook);
        }
    }
}
impl crate::gpu::HistoryHook for RenderPassRegistry {
    fn submitted(
        &mut self,
        id: crate::gpu::HistoryTransactionId,
        ticket: crate::gpu::SubmissionTicket,
    ) {
        self.visit_histories(|h| h.submitted(id, ticket));
    }
    fn retire_views(&mut self, matches: &dyn Fn(crate::gpu::TemporalViewId) -> bool) {
        self.visit_histories(|h| h.retire_views(matches));
        if let Some(pass) = self.reconstruction.as_mut() {
            pass.retire_views(matches);
        }
        #[cfg(not(target_family = "wasm"))]
        self.retire_native(matches);
    }
    fn commit(&mut self, id: crate::gpu::HistoryTransactionId) {
        self.visit_histories(|hook| hook.commit(id));
    }
    fn abort(&mut self, id: crate::gpu::HistoryTransactionId) {
        self.visit_histories(|hook| hook.abort(id));
    }
    fn retire(&mut self, id: crate::gpu::HistoryTransactionId) {
        self.visit_histories(|hook| hook.retire(id));
    }
}

pub(super) fn coverage_color_targets(
    format: wgpu::TextureFormat,
) -> [Option<wgpu::ColorTargetState>; 2] {
    let max = wgpu::BlendComponent {
        src_factor: wgpu::BlendFactor::One,
        dst_factor: wgpu::BlendFactor::One,
        operation: wgpu::BlendOperation::Max,
    };
    let reactive = wgpu::ColorTargetState {
        format: crate::gpu::REACTIVE_MASK_FORMAT,
        blend: Some(wgpu::BlendState {
            color: max,
            alpha: max,
        }),
        write_mask: wgpu::ColorWrites::RED,
    };
    [
        Some(wgpu::ColorTargetState {
            format,
            blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
            write_mask: wgpu::ColorWrites::ALL,
        }),
        Some(reactive),
    ]
}

pub(super) fn coverage_pipeline(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    cache: Option<&wgpu::PipelineCache>,
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("nara_overlay_coverage"),
        source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::OVERLAY_COVERAGE.into()),
    });
    let targets = coverage_color_targets(format);
    crate::gpu::RasterPipeline {
        cache,
        ..crate::gpu::RasterPipeline::fullscreen(
            "nara_overlay_coverage",
            &shader,
            "fs_coverage",
            &targets,
        )
    }
    .create(device)
}

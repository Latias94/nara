use std::sync::Arc;

use nara_ecs::World;
use nara_window::WindowId;

use crate::{
    ClearColor, Color, Extent2d, RenderFrame, RenderFramePacket, RenderFrameTarget,
    RenderImagePacket, ViewDimension, ViewLoadOp,
};

use super::{
    GpuContext, GpuFrameResources, PooledTextureDescriptor, PostProcess2d, RenderPassContext,
    RenderPassRegistry, RenderTargetView, TextureCache, TextureCacheStats, WgpuImageOutput,
    WgpuNativeWorkStats, WgpuRenderError,
    canvas::CanvasPipelines,
    frame_graph::{FrameDeclaration, FrameNode, FramePlan, GraphBindings},
    post_process::{BloomMode, HdrSettings, PostProcessPass, ToneMapping},
};

#[cfg(all(test, not(target_family = "wasm")))]
mod tests;

/// Immutable view packet and target-wide rendering settings for one destination.
#[derive(Clone)]
pub struct RenderInput {
    packet: RenderFramePacket,
    clear: Color,
    post_process: PostProcess2d,
    hdr: Option<HdrSettings>,
}

impl RenderInput {
    /// Captures target-wide settings. Registered passes prepare their own data from the world.
    pub fn capture(world: &World, packet: RenderFramePacket) -> Self {
        let post_process = world
            .get_resource::<PostProcess2d>()
            .copied()
            .unwrap_or_default();
        let has_3d = packet
            .views()
            .iter()
            .any(|view| view.dimension() == ViewDimension::ThreeD);
        let hdr = world
            .get_resource::<HdrSettings>()
            .copied()
            .unwrap_or_else(|| {
                if has_3d {
                    HdrSettings {
                        tone_mapping: ToneMapping::Aces,
                        bloom: BloomMode::MipChain,
                    }
                } else {
                    HdrSettings::default()
                }
            });
        Self {
            clear: world
                .get_resource::<ClearColor>()
                .copied()
                .unwrap_or_default()
                .0,
            post_process,
            hdr: (has_3d || hdr.needs_tone_mapping() || post_process.is_active()).then_some(hdr),
            packet,
        }
    }

    pub fn packet(&self) -> &RenderFramePacket {
        &self.packet
    }

    pub fn clear_color(&self) -> Color {
        self.clear
    }

    /// Returns the effects captured with this frame.
    #[must_use]
    pub const fn post_process(&self) -> PostProcess2d {
        self.post_process
    }
}

/// One texture for each image output or exclusive slot, plus the largest working set of
/// each reusable descriptor across the sequential target graphs.
struct SubmissionLeases {
    reusable: Vec<PooledTextureDescriptor>,
    count: usize,
}

impl SubmissionLeases {
    fn include_target(&mut self, slots: &[PooledTextureDescriptor]) {
        let mut remaining = self.reusable.len();
        for slot in slots {
            let descriptor = slot.normalized();
            if descriptor.can_alias() {
                // Each existing lease covers at most one slot in this target.
                if let Some(index) = self.reusable[..remaining]
                    .iter()
                    .position(|entry| *entry == descriptor)
                {
                    remaining -= 1;
                    self.reusable.swap(index, remaining);
                    continue;
                }
                self.reusable.push(descriptor);
            }
            self.count += 1;
        }
    }
}

struct TargetPlan {
    frame: Arc<FramePlan>,
    hdr: Option<HdrSettings>,
}

/// Facts returned after successfully submitting the frame.
pub struct RenderReport {
    pub submission: wgpu::SubmissionIndex,
    pub work: WgpuNativeWorkStats,
    instances: Vec<(RenderFrameTarget, usize)>,
}

impl RenderReport {
    /// Returns the world instance count recorded by the passes drawing this destination.
    pub fn world_instances(&self, target: RenderFrameTarget) -> usize {
        self.instances
            .iter()
            .find(|(drawn, _)| *drawn == target)
            .map_or(0, |(_, count)| *count)
    }
}

/// Outputs produced together by one GPU submission, in target dependency order.
pub struct RenderFrameOutput {
    pub report: RenderReport,
    pub images: Vec<(RenderImagePacket, WgpuImageOutput)>,
}

/// Executes ordered scene views, compositing, and overlays into window or image targets.
pub struct Renderer {
    context: GpuContext,
    #[cfg(feature = "gpu-timestamps")]
    timing: Option<super::GpuTimestampProfiler>,
    error_cursor: u64,
    resources: GpuFrameResources,
    canvas: CanvasPipelines,
    post_process: PostProcessPass,
    plans: Vec<Arc<FramePlan>>,
    passes: RenderPassRegistry,
}

impl Renderer {
    pub fn new(context: GpuContext) -> Self {
        let resources = GpuFrameResources::new(&context);
        Self {
            #[cfg(feature = "gpu-timestamps")]
            timing: super::GpuTimestampProfiler::new(&context),
            context,
            error_cursor: 0,
            resources,
            canvas: CanvasPipelines::default(),
            post_process: PostProcessPass::default(),
            plans: Vec::new(),
            passes: RenderPassRegistry::default(),
        }
    }

    pub fn context(&self) -> &GpuContext {
        &self.context
    }

    pub fn texture_cache_stats(&self) -> TextureCacheStats {
        self.resources.textures.stats()
    }

    /// Sets the shared pool's budget for retaining idle attachments.
    pub fn set_idle_texture_budget_bytes(&mut self, budget_bytes: u64) {
        self.resources.textures.set_idle_budget_bytes(budget_bytes);
    }

    pub fn passes(&self) -> &RenderPassRegistry {
        &self.passes
    }

    pub fn passes_mut(&mut self) -> &mut RenderPassRegistry {
        &mut self.passes
    }

    /// Installs pending plugin registrations in order. Conflicts leave both registries intact.
    pub fn adopt_passes(&mut self, world: &mut World) -> Result<(), WgpuRenderError> {
        if let Some(mut pending) = world.get_non_send_mut::<RenderPassRegistry>() {
            self.passes.adopt(&mut pending)?;
            world.remove_non_send::<RenderPassRegistry>();
        }
        Ok(())
    }

    pub fn check_errors(&mut self) -> Result<(), WgpuRenderError> {
        self.poll_gpu().map(|_| ())
    }

    /// Services completion callbacks and returns any recorded device error without waiting.
    pub fn poll_gpu(&mut self) -> Result<wgpu::PollStatus, WgpuRenderError> {
        let polled = self.context.device().poll(wgpu::PollType::Poll);
        #[cfg(feature = "gpu-timestamps")]
        if let Some(timing) = &mut self.timing {
            timing.collect();
        }
        let result = self
            .context
            .check_signal(&mut self.error_cursor)
            .and_then(|()| polled.map_err(|error| WgpuRenderError::Device(error.to_string())));
        if result.is_err() {
            self.discard_caches();
        }
        result
    }

    #[cfg(feature = "gpu-timestamps")]
    pub fn latest_gpu_timing(&self) -> Option<super::GpuFrameTiming> {
        self.timing.as_ref()?.latest()
    }

    fn discard_caches(&mut self) {
        self.resources.discard_caches();
        self.canvas = CanvasPipelines::default();
        self.post_process = PostProcessPass::default();
        self.passes.clear_caches();
        #[cfg(feature = "gpu-timestamps")]
        {
            self.timing = if self.context.is_lost() {
                None
            } else {
                super::GpuTimestampProfiler::new(&self.context)
            };
        }
    }

    /// Draws into an acquired attachment with views prepared from `world`. The caller presents it
    /// and may provide overlay snapshots through [`RenderPassRegistry::prepare`].
    pub fn render_to_view(
        &mut self,
        world: &World,
        input: &RenderInput,
        target: RenderTargetView<'_>,
    ) -> Result<RenderReport, WgpuRenderError> {
        self.validate_extent(input, target.extent)?;
        Ok(self.submit(world, &[(input, Some(target))], false)?.report)
    }

    /// Draws into a leased sRGB image for sampling on the same queue, using caller-prepared overlays.
    /// Returns [`WgpuRenderError::TargetsBusy`] when the shared pool has no room for this target.
    pub fn render_to_image(
        &mut self,
        world: &World,
        input: &RenderInput,
    ) -> Result<(WgpuImageOutput, RenderReport), WgpuRenderError> {
        let RenderFrameTarget::Image(image) = input.packet.target() else {
            return Err(WgpuRenderError::InvalidTarget(
                "offscreen rendering requires an image packet",
            ));
        };
        self.validate_extent(input, image.extent())?;
        let RenderFrameOutput { report, mut images } =
            self.submit(world, &[(input, None)], false)?;
        let (_, output) = images
            .pop()
            .ok_or(WgpuRenderError::InvalidTarget("missing rendered image"))?;
        Ok((output, report))
    }

    /// Encodes every destination into one submission. Windows are presented by the caller.
    pub fn render_frame(
        &mut self,
        world: &World,
        frame: &RenderFrame,
        windows: &[(WindowId, RenderTargetView<'_>)],
    ) -> Result<RenderFrameOutput, WgpuRenderError> {
        let inputs: Vec<_> = frame
            .packets()
            .iter()
            .cloned()
            .map(|packet| RenderInput::capture(world, packet))
            .collect();
        let mut jobs = Vec::with_capacity(inputs.len());
        for input in &inputs {
            let (target, extent) = match input.packet.target() {
                RenderFrameTarget::Window(window) => {
                    let target = windows
                        .iter()
                        .find(|(id, _)| *id == window.id)
                        .map(|(_, target)| *target)
                        .ok_or(WgpuRenderError::InvalidTarget(
                            "missing window attachment for frame",
                        ))?;
                    (Some(target), target.extent)
                }
                RenderFrameTarget::Image(image) => (None, image.extent()),
            };
            self.validate_extent(input, extent)?;
            jobs.push((input, target));
        }
        self.submit(world, &jobs, true)
    }

    fn validate_extent(
        &self,
        input: &RenderInput,
        target: Extent2d,
    ) -> Result<(), WgpuRenderError> {
        if target.is_empty() || input.packet.target().extent() != target {
            return Err(WgpuRenderError::InvalidTarget(
                "attachment extent differs from the extracted frame",
            ));
        }
        let limit = self.context.device().limits().max_texture_dimension_2d;
        let too_large = |extent: Extent2d| extent.width > limit || extent.height > limit;
        if too_large(target)
            || input
                .packet
                .world_canvas()
                .is_some_and(|canvas| too_large(canvas.extent()))
        {
            return Err(WgpuRenderError::Capacity("scene attachment size"));
        }
        Ok(())
    }

    fn compile_frame_plan(
        &mut self,
        world: &World,
        frame: &RenderInput,
        format: wgpu::TextureFormat,
        hdr: Option<HdrSettings>,
    ) -> Result<Arc<FramePlan>, WgpuRenderError> {
        let declaration = FrameDeclaration::new(
            world,
            frame,
            self.context.device(),
            format,
            hdr,
            &self.passes,
        )?;
        if let Some(plan) = self
            .plans
            .iter()
            .find(|plan| plan.declaration == declaration)
        {
            return Ok(Arc::clone(plan));
        }
        let plan = declaration.compile()?;
        for slot in plan.graph.slot_descriptors() {
            slot.validate_on(&self.context)?;
        }
        let plan = Arc::new(plan);
        if self.plans.len() == 8 {
            self.plans.remove(0);
        }
        self.plans.push(Arc::clone(&plan));
        Ok(plan)
    }

    fn plan_submission(
        &mut self,
        world: &World,
        jobs: &[(&RenderInput, Option<RenderTargetView<'_>>)],
        outputs: usize,
    ) -> Result<Vec<TargetPlan>, WgpuRenderError> {
        let mut leases = SubmissionLeases {
            reusable: Vec::new(),
            count: outputs,
        };
        let mut plans = Vec::with_capacity(jobs.len());
        for &(frame, target) in jobs {
            let needs_hdr = self.passes.prepare_views(world, frame.packet());
            let hdr = frame.hdr.or_else(|| needs_hdr.then(HdrSettings::default));
            let format = target.map_or(WgpuImageOutput::FORMAT, |target| target.format);
            let plan = self.compile_frame_plan(world, frame, format, hdr)?;
            leases.include_target(plan.graph.slot_descriptors());
            if leases.count > TextureCache::MAX_ACTIVE {
                return Err(WgpuRenderError::Capacity("render frame texture leases"));
            }
            plans.push(TargetPlan { frame: plan, hdr });
        }
        self.resources.textures.check_available(leases.count)?;
        Ok(plans)
    }

    fn record_target(
        &mut self,
        frame: &RenderInput,
        target: Option<RenderTargetView<'_>>,
        plan: &TargetPlan,
        images: &mut Vec<(RenderImagePacket, WgpuImageOutput)>,
        encoder: &mut wgpu::CommandEncoder,
        work: &mut WgpuNativeWorkStats,
    ) -> Result<usize, WgpuRenderError> {
        let graph = &plan.frame.graph;
        let slots = self
            .resources
            .graph_textures(&self.context, graph.slot_descriptors(), work)?;
        let output = if target.is_none() {
            let RenderFrameTarget::Image(packet) = frame.packet.target() else {
                return Err(WgpuRenderError::InvalidTarget(
                    "missing window attachment for frame",
                ));
            };
            let lease = self.resources.textures.acquire(
                &self.context,
                PooledTextureDescriptor::target(packet.extent(), WgpuImageOutput::FORMAT),
                work,
            )?;
            Some((packet, WgpuImageOutput::new(lease)?))
        } else {
            None
        };
        let target = target
            .or_else(|| output.as_ref().and_then(|(_, output)| output.target()))
            .ok_or(WgpuRenderError::DeviceLost)?;
        let bindings = GraphBindings::new(&plan.frame, &slots, target);
        let scene_target = bindings.scene_target()?;
        let mut context = RenderPassContext::new(
            &self.context,
            encoder,
            scene_target,
            frame.packet(),
            work,
            &mut self.resources,
        )
        .with_frame_images(images);

        self.post_process.begin_target();
        let recorded = (|| {
            let views = frame.packet.views();
            for compiled in graph.passes() {
                let pass = bindings.pass(compiled);
                match compiled.node {
                    FrameNode::Clear(view) => {
                        let view = view.map(|index| views[index]);
                        let clear = match view.map(|view| view.load) {
                            Some(ViewLoadOp::Clear(clear)) => clear,
                            _ => frame.clear,
                        };
                        context.set_node(pass.write(0)?.target, view, None, None);
                        context.clear(clear);
                    }
                    FrameNode::View { view, step } => {
                        context.set_node(scene_target, Some(views[view]), None, None);
                        self.passes
                            .record_view(&mut context, &views[view], step, pass)?;
                    }
                    FrameNode::ViewOverlay {
                        view,
                        overlay,
                        depth,
                    } => {
                        let depth = depth
                            .then(|| pass.read(1).map(|depth| depth.target))
                            .transpose()?;
                        context.set_node(
                            pass.write(0)?.target,
                            Some(views[view]),
                            depth,
                            Some(pass),
                        );
                        self.passes.record_overlay(overlay, true, &mut context)?;
                    }
                    FrameNode::PostProcess(step) => {
                        context.set_node(target, None, None, None);
                        self.post_process.record(
                            &mut context,
                            step,
                            pass,
                            frame.post_process(),
                            plan.hdr.ok_or(WgpuRenderError::InvalidTarget(
                                "missing HDR settings in frame plan",
                            ))?,
                        )?;
                    }
                    FrameNode::Canvas => {
                        context.set_node(pass.write(0)?.target, None, None, None);
                        if let Some(canvas) = frame.packet.world_canvas() {
                            self.canvas.composite(
                                &mut context,
                                pass.read(0)?.target.view,
                                canvas,
                            )?;
                        }
                    }
                    FrameNode::Overlay(overlay) => {
                        context.set_node(pass.write(0)?.target, None, None, Some(pass));
                        self.passes.record_overlay(overlay, false, &mut context)?;
                    }
                }
            }
            Ok(context.world_instances)
        })();
        images.extend(output);
        recorded
    }

    fn submit(
        &mut self,
        world: &World,
        jobs: &[(&RenderInput, Option<RenderTargetView<'_>>)],
        prepare_overlays: bool,
    ) -> Result<RenderFrameOutput, WgpuRenderError> {
        self.check_errors()?;
        let outputs = jobs.iter().filter(|(_, target)| target.is_none()).count();
        if outputs > TextureCache::MAX_ACTIVE {
            return Err(WgpuRenderError::Capacity("render frame texture leases"));
        }
        // Freeze the target graphs from CPU snapshots before starting the GPU frame.
        let plans = match self.plan_submission(world, jobs, outputs) {
            Ok(plans) => plans,
            Err(error) => {
                let error = self
                    .context
                    .check_signal(&mut self.error_cursor)
                    .err()
                    .unwrap_or(error);
                if matches!(
                    error,
                    WgpuRenderError::Device(_) | WgpuRenderError::DeviceLost
                ) {
                    self.discard_caches();
                }
                return Err(error);
            }
        };
        let mut encoder =
            self.context
                .device()
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("nara_frame"),
                });
        #[cfg(feature = "gpu-timestamps")]
        let timing = jobs.first().and_then(|(frame, _)| {
            self.timing
                .as_ref()?
                .begin(&mut encoder)
                .map(|index| (index, frame.packet()))
        });
        self.resources.begin_frame();
        self.passes.begin_frame();
        self.post_process.begin_frame();
        let mut work = WgpuNativeWorkStats::default();
        let mut instances = Vec::with_capacity(jobs.len());
        let mut images = Vec::with_capacity(outputs);
        let encoded = jobs
            .iter()
            .zip(&plans)
            .try_for_each(|(&(frame, target), plan)| {
                if prepare_overlays {
                    self.passes.prepare(world, frame.packet());
                }
                // Rebuild the recording snapshot after the pass frame hooks. Use the frozen graph.
                self.passes.prepare_views(world, frame.packet());
                let count =
                    self.record_target(frame, target, plan, &mut images, &mut encoder, &mut work)?;
                instances.push((frame.packet.target(), count));
                Ok(())
            });
        let mut submitted = false;
        let rendered = (|| {
            let queue = self.context.queue();
            let retire_writes = || {
                if !self.context.is_lost()
                    && (work.issued_buffer_write_calls != 0 || work.issued_texture_write_calls != 0)
                {
                    queue.submit([]);
                }
            };
            if let Err(error) = encoded {
                drop(encoder);
                // Retire queued staging writes after dropping the failed encoder.
                retire_writes();
                self.context.check_signal(&mut self.error_cursor)?;
                return Err(error);
            }
            #[cfg(feature = "gpu-timestamps")]
            if let (Some((index, _)), Some(profiler)) = (timing, &self.timing) {
                profiler.resolve(index, &mut encoder);
            }
            let commands = encoder.finish();
            if let Err(error) = self.context.check_signal(&mut self.error_cursor) {
                drop(commands);
                retire_writes();
                return Err(error);
            }
            let submission = queue.submit([commands]);
            submitted = true;
            #[cfg(feature = "gpu-timestamps")]
            if let (Some((index, packet)), Some(profiler)) = (timing, &mut self.timing) {
                profiler.submitted(index, packet);
            }
            if !images.is_empty() {
                let outputs = images.clone();
                queue.on_submitted_work_done(move || drop(outputs));
            }
            self.context.check_signal(&mut self.error_cursor)?;
            Ok(RenderReport {
                submission,
                work,
                instances,
            })
        })();
        self.resources
            .end_frame(self.context.queue(), submitted, rendered.is_ok());
        if rendered.is_err() {
            self.passes.abort_frame();
            for (_, output) in &images {
                output.0.discard();
            }
        }
        if matches!(
            rendered,
            Err(WgpuRenderError::Device(_) | WgpuRenderError::DeviceLost)
        ) {
            self.discard_caches();
        }
        Ok(RenderFrameOutput {
            report: rendered?,
            images,
        })
    }
}

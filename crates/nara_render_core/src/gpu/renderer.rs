use std::{
    collections::HashSet,
    num::NonZeroU64,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use nara_asset::{Handle, RuntimeAssetSource};
use nara_ecs::World;
use nara_window::WindowId;

use crate::{
    ClearColor, Color, Extent2d, PostProcessMode, RenderFrame, RenderFramePacket,
    RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderPresentationStamp, RenderTarget,
    RenderTargetDependency, ViewDimension, ViewLoadOp, frame::order_target_dependencies,
};

use super::{
    GpuContext, GpuFrameResources, GpuSubmission, PooledTextureDescriptor, PostProcess2d,
    RenderPassContext, RenderPassRegistry, RenderTargetView, TextureCache, TextureCacheStats,
    WgpuImageOutput, WgpuNativeWorkStats, WgpuRenderError,
    canvas::CanvasPipelines,
    frame_graph::{FrameDeclaration, FrameNode, FramePlan, GraphBindings},
    post_process::{BloomMode, HdrSettings, SceneComposite, ToneMapping},
};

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
        let clear = world
            .get_resource::<ClearColor>()
            .copied()
            .unwrap_or_default()
            .0;
        if packet.post_process_mode() == PostProcessMode::Disabled {
            return Self {
                packet,
                clear,
                post_process: PostProcess2d::default(),
                hdr: None,
            };
        }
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
            clear,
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

    pub(super) const fn hdr(&self) -> Option<HdrSettings> {
        self.hdr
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

struct SubmissionRecording<'a> {
    encoder: &'a mut wgpu::CommandEncoder,
    work: &'a mut WgpuNativeWorkStats,
    #[cfg(feature = "gpu-timestamps")]
    timing: Option<&'a mut super::timing::TimestampRecording>,
    #[cfg(feature = "debug-draw")]
    debug_shadows: bool,
}

struct TargetReport {
    packet: RenderFramePacket,
    image_output: bool,
    views: usize,
    world_instances: usize,
    draw_calls: usize,
    passes: Arc<[crate::graph::PassId]>,
    shared_outputs: Arc<[&'static str]>,
}

/// Facts returned after successfully submitting the frame.
pub struct RenderReport {
    pub ticket: GpuSubmission,
    /// Raw index for callers performing explicit native diagnostics. The engine tracks `ticket`.
    pub submission: wgpu::SubmissionIndex,
    pub work: WgpuNativeWorkStats,
    targets: Vec<TargetReport>,
    #[cfg(feature = "winit")]
    pub(super) needs_fresh_extraction: HashSet<RenderTarget>,
}

impl RenderReport {
    /// Whether this destination was recorded and can be presented.
    pub fn includes_target(&self, target: RenderFrameTarget) -> bool {
        self.target(target).is_some()
    }

    /// Returns the packet stamped with the submission that rendered this destination.
    pub fn presented_packet(&self, target: RenderFrameTarget) -> Option<&RenderFramePacket> {
        Some(&self.target(target)?.packet)
    }

    /// Returns the exact presentation stamp for a successfully submitted destination.
    pub fn presentation_stamp(&self, target: RenderFrameTarget) -> Option<RenderPresentationStamp> {
        Some(self.presented_packet(target)?.presentation_stamp())
    }

    /// Returns the number of views in a successfully recorded destination.
    pub fn view_count(&self, target: RenderFrameTarget) -> usize {
        self.target(target).map_or(0, |report| report.views)
    }

    /// Returns the number of graph passes executed for a successfully recorded destination.
    pub fn pass_count(&self, target: RenderFrameTarget) -> usize {
        self.target(target).map_or(0, |report| report.passes.len())
    }

    /// Returns the world instance count recorded by the passes drawing this destination.
    pub fn world_instances(&self, target: RenderFrameTarget) -> usize {
        self.target(target)
            .map_or(0, |report| report.world_instances)
    }

    /// Returns the draw commands reported by the passes of this destination.
    pub fn draw_calls(&self, target: RenderFrameTarget) -> usize {
        self.target(target).map_or(0, |report| report.draw_calls)
    }

    /// Ordered pass IDs from the compiled graph for this submission.
    pub fn pass_ids(&self, target: RenderFrameTarget) -> &[crate::graph::PassId] {
        self.target(target).map_or(&[], |report| &report.passes)
    }

    /// Shared view transients published by the graph for this target.
    pub fn shared_outputs(&self, target: RenderFrameTarget) -> &[&'static str] {
        self.target(target)
            .map_or(&[], |report| &report.shared_outputs)
    }

    #[cfg(feature = "render-diagnostics")]
    pub(super) fn active_passes(
        &self,
        target: RenderFrameTarget,
    ) -> Option<&Arc<[crate::graph::PassId]>> {
        Some(&self.target(target)?.passes)
    }

    fn target(&self, target: RenderFrameTarget) -> Option<&TargetReport> {
        self.targets
            .iter()
            .find(|report| report.packet.target() == target)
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
    post_process: SceneComposite,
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
            post_process: SceneComposite::default(),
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

    /// Estimated backing memory available for reuse in the renderer's texture pool.
    pub fn estimated_idle_texture_bytes(&self) -> u64 {
        self.resources.textures.estimated_idle_bytes()
    }

    /// Sets the shared pool's budget for retaining idle attachments.
    pub fn set_idle_texture_budget_bytes(&mut self, budget_bytes: u64) {
        if let Ok(owner) = self.context.owner() {
            let _ = self.context.collect(&owner);
        }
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
        let result = self.context.poll().and_then(|status| {
            self.context.check_signal(&mut self.error_cursor)?;
            Ok(status)
        });
        match &result {
            Err(
                WgpuRenderError::Device(_)
                | WgpuRenderError::DeviceLost
                | WgpuRenderError::DeviceUnavailable,
            ) => self.discard_caches(),
            #[cfg(feature = "gpu-timestamps")]
            Ok(_) => {
                if let Some(timing) = &mut self.timing {
                    timing.collect(self.context.epoch());
                }
            }
            _ => {}
        }
        result
    }

    #[cfg(feature = "gpu-timestamps")]
    pub fn latest_gpu_timing(&self) -> Option<super::GpuFrameTiming> {
        self.timing.as_ref()?.latest()
    }

    /// Returns completed graph pass timings when render diagnostics requested a sample.
    #[cfg(feature = "gpu-timestamps")]
    pub fn latest_gpu_pass_timings(&self) -> Option<&super::GpuPassTimings> {
        self.timing.as_ref()?.latest_passes()
    }

    fn discard_caches(&mut self) {
        self.resources.discard_caches();
        self.canvas = CanvasPipelines::default();
        self.post_process = SceneComposite::default();
        self.passes.clear_caches();
        #[cfg(feature = "gpu-timestamps")]
        {
            self.timing = None;
        }
    }

    #[cfg(feature = "winit")]
    pub(super) fn retire_lost(mut self) -> RenderPassRegistry {
        self.passes.clear_caches();
        let passes = std::mem::take(&mut self.passes);
        let resources = (self.resources, self.canvas, self.post_process);
        #[cfg(feature = "gpu-timestamps")]
        let resources = (resources, self.timing);
        self.context.retire_on_worker(resources);
        passes
    }

    /// Draws into an acquired attachment with views prepared from `world`. The caller presents it
    /// and may provide overlay snapshots through [`RenderPassRegistry::prepare`].
    pub fn render_to_view(
        &mut self,
        world: &World,
        input: &RenderInput,
        target: RenderTargetView<'_>,
    ) -> Result<RenderReport, WgpuRenderError> {
        self.validate_attachment(input, target)?;
        Ok(self
            .submit(world, &[(input, Some(target))], None, None)?
            .report)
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
            self.submit(world, &[(input, None)], None, None)?;
        let (_, output) = images
            .pop()
            .ok_or(WgpuRenderError::InvalidTarget("missing rendered image"))?;
        Ok((output, report))
    }

    /// Submits ready destinations together. Callers present only reported windows.
    /// A destination waiting for a sampled image keeps its previous presentation.
    pub fn render_frame(
        &mut self,
        world: &World,
        frame: &RenderFrame,
        windows: &[(WindowId, RenderTargetView<'_>)],
    ) -> Result<RenderFrameOutput, WgpuRenderError> {
        self.render_window_batch(world, frame, windows, None)
    }

    #[cfg(feature = "winit")]
    pub(super) fn render_available_frame(
        &mut self,
        world: &World,
        frame: &RenderFrame,
        windows: &[(WindowId, RenderTargetView<'_>)],
        images: &HashSet<Handle<RenderImage2d>>,
    ) -> Result<RenderFrameOutput, WgpuRenderError> {
        self.render_window_batch(world, frame, windows, Some(images))
    }

    #[cfg(feature = "winit")]
    pub(super) fn redraw_packets(
        &mut self,
        world: &World,
        frame: &RenderFrame,
    ) -> Result<Option<Vec<RenderFramePacket>>, WgpuRenderError> {
        let context = self.context.clone();
        let _owner = context.owner()?;
        let frames: Vec<_> = frame.packets().iter().collect();
        self.passes
            .begin_frame_extraction(&context, world, &frames, true);
        Ok(self
            .resolve_frame_image_order(world, frames.iter().copied())?
            .map(|ordered| {
                ordered
                    .into_iter()
                    .map(|(index, inputs)| frames[index].clone().with_image_inputs(inputs))
                    .collect()
            }))
    }

    fn render_window_batch(
        &mut self,
        world: &World,
        frame: &RenderFrame,
        windows: &[(WindowId, RenderTargetView<'_>)],
        selected_images: Option<&HashSet<Handle<RenderImage2d>>>,
    ) -> Result<RenderFrameOutput, WgpuRenderError> {
        let inputs: Vec<_> = frame
            .packets()
            .iter()
            .cloned()
            .map(|packet| RenderInput::capture(world, packet))
            .collect();
        let mut jobs = Vec::with_capacity(inputs.len());
        for input in &inputs {
            let target = match input.packet.target() {
                RenderFrameTarget::Window(window) => {
                    let Some(target) = windows
                        .iter()
                        .find(|(id, _)| *id == window.id)
                        .map(|(_, target)| *target)
                    else {
                        if selected_images.is_none() {
                            return Err(WgpuRenderError::InvalidTarget(
                                "missing window attachment for frame",
                            ));
                        }
                        continue;
                    };
                    self.validate_attachment(input, target)?;
                    Some(target)
                }
                RenderFrameTarget::Image(_) => None,
            };
            jobs.push((input, target));
        }
        self.submit(world, &jobs, Some(frame), selected_images)
    }

    fn validate_attachment(
        &self,
        input: &RenderInput,
        target: RenderTargetView<'_>,
    ) -> Result<(), WgpuRenderError> {
        if target.view.texture().sample_count() != 1 {
            return Err(WgpuRenderError::InvalidTarget(
                "external render attachments must be single-sampled",
            ));
        }
        self.validate_extent(input, target.extent)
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
    ) -> Result<TargetPlan, WgpuRenderError> {
        let (declaration, hdr) =
            FrameDeclaration::new(world, frame, &self.context, format, &mut self.passes)?;
        if let Some(plan) = self
            .plans
            .iter()
            .find(|plan| plan.declaration == declaration)
        {
            return Ok(TargetPlan {
                frame: Arc::clone(plan),
                hdr,
            });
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
        Ok(TargetPlan { frame: plan, hdr })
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
            let format = target.map_or(WgpuImageOutput::FORMAT, |target| target.format);
            let plan = self.compile_frame_plan(world, frame, format)?;
            leases.include_target(plan.frame.graph.slot_descriptors());
            if leases.count > TextureCache::MAX_ACTIVE {
                return Err(WgpuRenderError::Capacity("render frame texture leases"));
            }
            plans.push(plan);
        }
        self.resources.textures.check_available(leases.count)?;
        Ok(plans)
    }

    fn record_target(
        &mut self,
        world: &World,
        frame: &RenderInput,
        target: Option<RenderTargetView<'_>>,
        plan: &TargetPlan,
        images: &mut Vec<(RenderImagePacket, WgpuImageOutput)>,
        recording: &mut SubmissionRecording<'_>,
    ) -> Result<(usize, usize), WgpuRenderError> {
        let graph = &plan.frame.graph;
        let slots = self.resources.graph_textures(
            &self.context,
            graph.slot_descriptors(),
            recording.work,
        )?;
        let output = if target.is_none() {
            let RenderFrameTarget::Image(packet) = frame.packet.target() else {
                return Err(WgpuRenderError::InvalidTarget(
                    "missing window attachment for frame",
                ));
            };
            let lease = self.resources.textures.acquire(
                &self.context,
                PooledTextureDescriptor::target(packet.extent(), WgpuImageOutput::FORMAT),
                recording.work,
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
            recording.encoder,
            scene_target,
            frame.packet(),
            recording.work,
            &mut self.resources,
        )
        .with_frame_images(images);
        #[cfg(feature = "debug-draw")]
        if recording.debug_shadows {
            context.shadow_debug = Some(crate::DebugDraw3d::default());
        }

        self.post_process.begin_target();
        let recorded = (|| {
            let views = frame.packet.views();
            for compiled in graph.passes() {
                #[cfg(feature = "gpu-timestamps")]
                let measurement = recording.timing.as_deref_mut().and_then(|timing| {
                    timing
                        .begin_pass(
                            context.encoder,
                            frame.packet.target().logical_id(),
                            compiled.id,
                        )
                        .map(|end| (timing, end))
                });
                let pass = bindings.pass(compiled);
                match compiled.node {
                    FrameNode::Clear(view) => {
                        let view = view.map(|index| views[index]);
                        let clear = match view.map(|view| view.load) {
                            Some(ViewLoadOp::Clear(clear) | ViewLoadOp::ClearViewport(clear)) => {
                                clear
                            }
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
                    FrameNode::Effect(index) => {
                        context.set_node(pass.write(0)?.target, None, None, None);
                        self.passes
                            .record_post_process(index, world, &mut context, pass)?;
                    }
                    FrameNode::BlitScene => {
                        context.set_node(pass.write(0)?.target, None, None, None);
                        self.canvas.composite(
                            &mut context,
                            pass.read(0)?.target.view,
                            frame.packet.world_canvas(),
                        )?;
                    }
                    FrameNode::Overlay(overlay) => {
                        context.set_node(pass.write(0)?.target, None, None, Some(pass));
                        self.passes.record_overlay(overlay, false, &mut context)?;
                    }
                }
                #[cfg(feature = "gpu-timestamps")]
                if let Some((timing, end)) = measurement {
                    timing.end_pass(context.encoder, end);
                }
            }
            Ok((context.world_instances, context.draw_calls))
        })();
        if recorded.is_ok() {
            images.extend(output);
        } else if let Some((_, output)) = output {
            output.0.discard();
        }
        recorded
    }

    fn submit(
        &mut self,
        world: &World,
        jobs: &[(&RenderInput, Option<RenderTargetView<'_>>)],
        frame: Option<&RenderFrame>,
        selected_images: Option<&HashSet<Handle<RenderImage2d>>>,
    ) -> Result<RenderFrameOutput, WgpuRenderError> {
        self.check_errors()?;
        let submission_id = next_presentation_id()?;
        let prepare_overlays = frame.is_some();
        let context = self.context.clone();
        let owner = context.owner()?;
        context.collect(&owner)?;
        let frames: Vec<_> = frame.map_or_else(
            || jobs.iter().map(|(input, _)| input.packet()).collect(),
            |frame| frame.packets().iter().collect(),
        );
        self.passes
            .begin_frame_extraction(&self.context, world, &frames, frame.is_some());
        let order =
            self.resolve_frame_image_order(world, jobs.iter().map(|(input, _)| input.packet()))?;
        let ordered_inputs = order.map(|order| {
            order
                .into_iter()
                .map(|(index, images)| {
                    let mut input = jobs[index].0.clone();
                    input.packet = input.packet.with_image_inputs(images);
                    (index, input)
                })
                .collect::<Vec<_>>()
        });
        let reordered_jobs;
        let jobs = if let Some(inputs) = &ordered_inputs {
            reordered_jobs = inputs
                .iter()
                .map(|(index, input)| (input, jobs[*index].1))
                .collect::<Vec<_>>();
            &reordered_jobs[..]
        } else {
            jobs
        };
        let filtered_jobs;
        let mut needs_fresh_extraction = HashSet::new();
        let jobs = if let Some(selected_images) = selected_images {
            filtered_jobs = retry_jobs(world, jobs, selected_images, &mut needs_fresh_extraction);
            &filtered_jobs
        } else {
            jobs
        };
        for (input, target) in jobs {
            if target.is_none() {
                self.validate_extent(input, input.packet.target().extent())?;
            }
        }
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
                    WgpuRenderError::Device(_)
                        | WgpuRenderError::DeviceLost
                        | WgpuRenderError::DeviceUnavailable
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
        let profile_passes = {
            #[cfg(feature = "render-diagnostics")]
            {
                world
                    .get_resource::<super::RenderDiagnostics>()
                    .is_some_and(super::RenderDiagnostics::is_enabled)
            }
            #[cfg(not(feature = "render-diagnostics"))]
            {
                false
            }
        };
        #[cfg(feature = "gpu-timestamps")]
        let mut timing = jobs.first().and_then(|(frame, _)| {
            self.timing
                .as_ref()?
                .begin_recording(&mut encoder, profile_passes)
                .map(|recording| (recording, frame.packet()))
        });
        self.resources
            .set_asset_source(world.get_resource::<RuntimeAssetSource>());
        self.resources.begin_frame(context.epoch());
        self.passes.begin_frame();
        self.post_process.begin_frame();
        let mut work = WgpuNativeWorkStats::default();
        let mut targets = Vec::with_capacity(jobs.len());
        let mut images: Vec<(RenderImagePacket, WgpuImageOutput)> = Vec::with_capacity(outputs);
        let isolate_targets = prepare_overlays
            && !context
                .device()
                .features()
                .contains(wgpu::Features::TEXTURE_COMPRESSION_BC);
        let mut commands = Vec::with_capacity(if isolate_targets { jobs.len() + 2 } else { 1 });
        #[cfg(feature = "gpu-timestamps")]
        if isolate_targets && timing.is_some() {
            commands.push(encoder.finish());
            encoder = self
                .context
                .device()
                .create_command_encoder(&Default::default());
        }
        let encoded = jobs
            .iter()
            .zip(&plans)
            .try_for_each(|(&(frame, target), plan)| {
                if isolate_targets
                    && frame
                        .packet
                        .image_inputs()
                        .iter()
                        .any(|input| !images.iter().any(|(packet, _)| packet.image() == *input))
                {
                    // A producer in this submission is still waiting for its own image upload.
                    return Ok(());
                }
                let mut frame = frame.clone();
                frame.packet.submission_id = Some(submission_id);
                frame.packet.presentation_epoch = Some(crate::frame::PresentationEpoch(
                    Arc::downgrade(context.unavailable_signal()),
                ));
                if frame.packet.image_registration.is_none()
                    && let RenderFrameTarget::Image(image) = frame.packet.target()
                {
                    frame.packet.image_registration = world
                        .get_resource::<crate::RenderImageTargets>()
                        .and_then(|targets| targets.registration(image));
                }
                if let Some(registration) = &mut frame.packet.image_registration {
                    registration.bind_presentation_to_epoch(context.unavailable_signal());
                }
                if prepare_overlays {
                    self.passes.prepare(world, frame.packet());
                }
                // Rebuild the recording snapshot after the pass frame hooks. Use the frozen graph.
                self.passes.prepare_views(
                    world,
                    frame.packet(),
                    plan.frame.declaration.shared_consumers(),
                );
                // A target can discover an image dependency in a pass. Keep its commands
                // private until the whole target is ready, so siblings can still present.
                let prior_metadata =
                    isolate_targets.then(|| self.resources.view_3d_metadata.clone());
                let mut target_encoder = isolate_targets
                    .then(|| context.device().create_command_encoder(&Default::default()));
                let result = self.record_target(
                    world,
                    &frame,
                    target,
                    plan,
                    &mut images,
                    &mut SubmissionRecording {
                        encoder: target_encoder.as_mut().unwrap_or(&mut encoder),
                        work: &mut work,
                        #[cfg(feature = "gpu-timestamps")]
                        timing: timing.as_mut().map(|(recording, _)| recording),
                        #[cfg(feature = "debug-draw")]
                        debug_shadows: world
                            .get_resource::<super::DebugDrawLayers>()
                            .is_some_and(|layers| layers.shadow_frustums),
                    },
                );
                let (world_instances, draw_calls) = match result {
                    Ok(recorded) => recorded,
                    Err(WgpuRenderError::TargetsBusy) if isolate_targets => {
                        if let Some(prior) = prior_metadata {
                            self.resources.view_3d_metadata = prior;
                        }
                        self.resources.discard_view_history(frame.packet().views());
                        self.passes.finish_unpresented_target(frame.packet(), false);
                        #[cfg(feature = "gpu-timestamps")]
                        {
                            timing = None;
                        }
                        return Ok(());
                    }
                    Err(error) => return Err(error),
                };
                if let Some(encoder) = target_encoder {
                    commands.push(encoder.finish());
                }
                targets.push(TargetReport {
                    views: frame.packet.views().len(),
                    packet: frame.packet,
                    image_output: target.is_none(),
                    world_instances,
                    draw_calls,
                    passes: Arc::clone(&plan.frame.pass_ids),
                    shared_outputs: Arc::clone(&plan.frame.shared_outputs),
                });
                Ok(())
            });
        let mut retired_submission = None;
        let rendered = (|| {
            let mut retire_writes = || {
                if work.issued_buffer_write_calls != 0 || work.issued_texture_write_calls != 0 {
                    retired_submission = context
                        .submit_owned(&owner, [], Vec::new())
                        .ok()
                        .map(|(ticket, _)| ticket);
                }
            };
            if let Err(error) = encoded {
                drop(encoder);
                drop(commands);
                // Retire queued staging writes after dropping the failed encoder.
                retire_writes();
                self.context.check_signal(&mut self.error_cursor)?;
                return Err(error);
            }
            #[cfg(feature = "gpu-timestamps")]
            if let (Some((recording, _)), Some(profiler)) = (timing.as_ref(), &self.timing) {
                profiler.resolve_recording(recording, &mut encoder);
            }
            commands.push(encoder.finish());
            if let Err(error) = self.context.check_signal(&mut self.error_cursor) {
                drop(commands);
                retire_writes();
                return Err(error);
            }
            let mut retained = Vec::new();
            if !images.is_empty() {
                retained.push(Box::new(images.clone()) as Box<dyn Send + Sync>);
            }
            self.resources.retain_transients(&mut retained);
            let (ticket, submission) = context.submit_owned(&owner, commands, retained)?;
            let mut image_outputs = images.iter();
            for target in &targets {
                if target.image_output
                    && let Some((_, image)) = image_outputs.next()
                {
                    image.mark_produced(&ticket, target.packet.presentation_stamp());
                }
            }
            #[cfg(feature = "gpu-timestamps")]
            if let (Some((recording, packet)), Some(profiler)) = (timing, &mut self.timing) {
                profiler.submit_recording(recording, packet, &context, &owner, &ticket);
            }
            self.context.check_signal(&mut self.error_cursor)?;
            Ok(RenderReport {
                ticket,
                submission,
                work,
                targets,
                #[cfg(feature = "winit")]
                needs_fresh_extraction,
            })
        })();
        self.resources.end_frame(
            &context,
            &owner,
            rendered.as_ref().ok().map(|report| &report.ticket),
            retired_submission.as_ref(),
        );
        if rendered.is_err() {
            self.passes.abort_frame();
            for (_, output) in &images {
                output.0.discard();
            }
        }
        if matches!(
            rendered,
            Err(WgpuRenderError::Device(_)
                | WgpuRenderError::DeviceLost
                | WgpuRenderError::DeviceUnavailable)
        ) {
            self.discard_caches();
        }
        let report = rendered?;
        let mut image_outputs = images.iter().map(|(_, output)| output);
        for target in &report.targets {
            let output = if target.image_output {
                image_outputs.next()
            } else {
                None
            };
            self.passes.on_submitted(world, &target.packet, output);
        }
        Ok(RenderFrameOutput { report, images })
    }

    fn resolve_frame_image_order<'a>(
        &mut self,
        world: &World,
        packets: impl Iterator<Item = &'a RenderFramePacket> + Clone,
    ) -> Result<Option<FrameImageOrder>, WgpuRenderError> {
        let mut reads = Vec::new();
        for frame in packets.clone() {
            let consumer = frame.target().logical_id();
            self.passes
                .frame_image_reads(world, frame, &self.context, |producer| {
                    let dependency = RenderTargetDependency { producer, consumer };
                    if !reads.contains(&dependency) {
                        reads.push(dependency);
                    }
                })?;
        }
        if reads.is_empty() {
            return Ok(None);
        }
        Ok(Some(order_target_dependencies(
            packets,
            reads.into_iter().map(Ok),
        )?))
    }
}

type FrameImageOrder = Vec<(usize, Vec<RenderImagePacket>)>;

fn retry_jobs<'a, 'view>(
    world: &World,
    jobs: &[(&'a RenderInput, Option<RenderTargetView<'view>>)],
    selected_images: &HashSet<Handle<RenderImage2d>>,
    needs_fresh_extraction: &mut HashSet<RenderTarget>,
) -> Vec<(&'a RenderInput, Option<RenderTargetView<'view>>)> {
    let registry = world.get_resource::<crate::RenderImageTargets>();
    let mut live = HashSet::new();
    let mut ready = Vec::with_capacity(jobs.len());
    // The inputs are producer-first. Exclude an entire dependency chain as soon as a
    // captured producer is no longer part of the current registration generation.
    for &(input, attachment) in jobs {
        let packet = input.packet();
        if !packet
            .image_inputs()
            .iter()
            .all(|image| live.contains(image))
        {
            needs_fresh_extraction.insert(packet.target().logical_id());
            continue;
        }
        if let RenderFrameTarget::Image(image) = packet.target() {
            let captured = packet.image_registration();
            if captured.is_some_and(|registration| !registration.is_live())
                || registry
                    .is_some_and(|registry| registry.registration(image).as_ref() != captured)
            {
                needs_fresh_extraction.insert(packet.target().logical_id());
                continue;
            }
            live.insert(image.image());
        }
        ready.push((input, attachment));
    }
    let mut required = selected_images.clone();
    ready.reverse();
    ready.retain(|(input, _)| {
        if let RenderFrameTarget::Image(image) = input.packet.target()
            && !required.contains(&image.image())
        {
            return false;
        }
        required.extend(input.packet.image_inputs().iter().copied());
        true
    });
    ready.reverse();
    ready
}

fn next_presentation_id() -> Result<NonZeroU64, WgpuRenderError> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .ok()
        .and_then(NonZeroU64::new)
        .ok_or(WgpuRenderError::Capacity("render presentation IDs"))
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;
    use crate::{
        Extent2d, ExtractedViews, RenderFrameTarget, RenderImage2d, RenderImagePacket,
        RenderTarget, RenderTargetDependency,
    };

    #[test]
    fn render_input_captures_hdr_setting_presence() {
        let extent = Extent2d::new(4, 4).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let packet = window_packet(extent, None, Color::BLACK)
            .with_image_target(image)
            .unwrap();
        let mut world = World::new();
        assert!(RenderInput::capture(&world, packet.clone()).hdr.is_none());
        world.insert_resource(HdrSettings {
            tone_mapping: ToneMapping::Aces,
            ..Default::default()
        });
        assert!(RenderInput::capture(&world, packet).hdr.is_some());
    }

    #[test]
    fn same_frame_retry_skips_consumers_of_replaced_or_retired_images() {
        let mut world = World::new();
        let image = |size| {
            RenderImagePacket::new(
                RenderImage2d::allocate_handle().unwrap(),
                Extent2d::new(size, size).unwrap(),
            )
            .unwrap()
        };
        let (producer, consumer, unrelated) = (image(8), image(8), image(8));
        let mut targets = crate::RenderImageTargets::default();
        for target in [producer, consumer, unrelated] {
            targets.insert(target);
        }
        targets.add_dependency(RenderTargetDependency {
            producer: producer.image(),
            consumer: RenderTarget::Image(consumer.image()),
        });
        world.insert_resource(targets);
        let views = ExtractedViews::default();
        let mut builder = crate::RenderFrameBuilder::new(
            crate::RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
        );
        builder.add_image_targets(world.resource::<crate::RenderImageTargets>());
        let frame = builder.build().unwrap();
        let inputs: Vec<_> = frame
            .packets()
            .iter()
            .map(|packet| RenderInput::capture(&world, packet.clone()))
            .collect();
        let jobs: Vec<_> = inputs.iter().map(|input| (input, None)).collect();
        let selected = HashSet::from([consumer.image(), unrelated.image()]);
        assert_eq!(
            retry_jobs(&world, &jobs, &selected, &mut HashSet::new()).len(),
            3
        );
        world
            .resource_mut::<crate::RenderImageTargets>()
            .remove(producer.image());
        for replace in [false, true] {
            if replace {
                world
                    .resource_mut::<crate::RenderImageTargets>()
                    .insert(producer);
            }
            let mut deferred = HashSet::new();
            let ready = retry_jobs(&world, &jobs, &selected, &mut deferred);
            assert_eq!(
                deferred,
                HashSet::from([
                    RenderTarget::Image(producer.image()),
                    RenderTarget::Image(consumer.image())
                ])
            );
            assert_eq!(ready.len(), 1);
            assert_eq!(
                ready[0].0.packet().target(),
                RenderFrameTarget::Image(unrelated)
            );
        }
    }

    use crate::{
        RenderFrameBuilder, RenderFrameSourceGeneration,
        gpu::{Bloom2d, RenderPass, RenderPassContext, WgpuNativeWorkStats},
        graph::PassId,
    };
    use nara_window::{Window, WindowResolution};
    use std::{cell::Cell, rc::Rc, sync::mpsc, time::Duration};

    fn gpu() -> Renderer {
        Renderer::new(
            GpuContext::request(
                wgpu::Instance::new(
                    wgpu::InstanceDescriptor::new_without_display_handle_from_env(),
                ),
                None,
            )
            .unwrap(),
        )
    }

    fn window_packet(
        extent: Extent2d,
        canvas: Option<crate::WorldCanvas>,
        clear: Color,
    ) -> RenderFramePacket {
        let window = Window::new(
            "test target",
            WindowResolution::new(extent.width, extent.height),
        );
        let scene_extent = canvas.map_or(extent, crate::WorldCanvas::extent);
        let viewport = crate::ViewportRect::from_extent(scene_extent).unwrap();
        let mut views = ExtractedViews::default();
        views.push(crate::ExtractedView {
            id: crate::RenderViewId::try_acquire().unwrap(),
            camera_entity: nara_ecs::Entity::PLACEHOLDER,
            target: RenderTarget::Window(window.id),
            order: 0,
            viewport,
            mapping: crate::ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 2.0, viewport)
                .unwrap()
                .into(),
            load: crate::ViewLoadOp::Clear(clear),
        });
        crate::frame::build_render_frame_packet_for_source(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            Some(window.id),
            [&window],
            &views,
            None,
            canvas,
        )
        .unwrap()
        .unwrap()
    }

    fn size(extent: Extent2d) -> wgpu::Extent3d {
        wgpu::Extent3d {
            width: extent.width,
            height: extent.height,
            depth_or_array_layers: 1,
        }
    }

    fn wait(device: &wgpu::Device, submission: Option<wgpu::SubmissionIndex>) {
        let _ = device.poll(wgpu::PollType::Wait {
            submission_index: submission,
            timeout: Some(Duration::from_secs(10)),
        });
    }

    fn copy_to_readback(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        texture: &wgpu::Texture,
        extent: Extent2d,
    ) -> (wgpu::Buffer, wgpu::SubmissionIndex) {
        let row_bytes = extent.width * 4;
        let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let padded_row = row_bytes.div_ceil(align) * align;
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("whitebox test readback"),
            size: u64::from(padded_row) * u64::from(extent.height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_row),
                    rows_per_image: Some(extent.height),
                },
            },
            size(extent),
        );
        (buffer, queue.submit([encoder.finish()]))
    }

    fn read_pixels(
        device: &wgpu::Device,
        buffer: wgpu::Buffer,
        submission: wgpu::SubmissionIndex,
        extent: Extent2d,
    ) -> Vec<[u8; 4]> {
        let (tx, rx) = mpsc::channel();
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |r| tx.send(r).unwrap());
        wait(device, Some(submission));
        rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
        let row_stride = (buffer.size() / u64::from(extent.height)) as usize;
        buffer
            .slice(..)
            .get_mapped_range()
            .unwrap()
            .chunks_exact(row_stride)
            .flat_map(|row| row[..extent.width as usize * 4].chunks_exact(4))
            .map(|pixel| pixel.try_into().unwrap())
            .collect()
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn busy_two_image_batch_preserves_idle_textures_and_skips_uploads() {
        struct UploadOverlay {
            buffer: wgpu::Buffer,
            descriptors: [PooledTextureDescriptor; 2],
            prepares: Rc<Cell<usize>>,
            prepared: Option<RenderFrameTarget>,
        }

        impl RenderPass for UploadOverlay {
            fn prepare(&mut self, _: &World, frame: &RenderFramePacket) {
                self.prepares.set(self.prepares.get() + 1);
                self.prepared = Some(frame.target());
            }

            fn scratch_textures(
                &self,
                _: &World,
                _: &RenderFramePacket,
                _: Extent2d,
                _: wgpu::TextureFormat,
            ) -> Vec<PooledTextureDescriptor> {
                assert_eq!(self.prepares.get(), 0);
                self.descriptors.to_vec()
            }

            fn execute(
                &mut self,
                context: &mut RenderPassContext<'_>,
            ) -> Result<(), WgpuRenderError> {
                assert_eq!(self.prepared.take(), Some(context.frame.target()));
                context.write_buffer(&self.buffer, 0, &[1, 2, 3, 4]);
                Ok(())
            }
        }

        let extent = Extent2d::new(8, 8).unwrap();
        let views = ExtractedViews::default();
        let mut builder = RenderFrameBuilder::new(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
        );
        for _ in 0..2 {
            builder.add_image(
                RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap(),
            );
        }
        let batch = builder.build().unwrap();

        let mut renderer = gpu();
        let gpu = renderer.context().clone();
        let device = gpu.device();
        let output = PooledTextureDescriptor::target(extent, WgpuImageOutput::FORMAT);
        let scratch = PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Rgba8Unorm);
        let upload = PooledTextureDescriptor {
            usage: scratch.usage | wgpu::TextureUsages::COPY_DST,
            ..scratch
        };
        let held_descriptor =
            PooledTextureDescriptor::target(Extent2d::new(1, 1).unwrap(), WgpuImageOutput::FORMAT);
        let mut cache_work = WgpuNativeWorkStats::default();
        let mut held: Vec<_> = (0..TextureCache::MAX_ACTIVE - 4)
            .map(|_| {
                renderer
                    .resources
                    .textures
                    .acquire(&gpu, held_descriptor, &mut cache_work)
                    .unwrap()
            })
            .collect();
        // Four leases are available. The two outputs, one reusable scratch and two upload
        // scratches need five. The first target could take all three of these idle textures.
        let idle = [output, scratch, upload].map(|descriptor| {
            renderer
                .resources
                .textures
                .acquire(&gpu, descriptor, &mut cache_work)
                .unwrap()
        });
        drop(idle);
        let cache = renderer.texture_cache_stats();
        assert_eq!(cache.idle, 3);

        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("batch upload sentinel"),
            size: 4,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let prepares = Rc::new(Cell::new(0));
        renderer
            .passes_mut()
            .register_overlay(
                PassId("test.upload"),
                UploadOverlay {
                    buffer: buffer.clone(),
                    descriptors: [scratch, upload],
                    prepares: Rc::clone(&prepares),
                    prepared: None,
                },
            )
            .unwrap();

        let world = World::new();
        assert!(matches!(
            renderer.render_frame(&world, &batch, &[]),
            Err(WgpuRenderError::TargetsBusy)
        ));
        assert_eq!(renderer.texture_cache_stats(), cache);
        assert_eq!(prepares.get(), 0);
        gpu.queue().submit([]);
        let (mapped, received) = mpsc::channel();
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                mapped.send(result).unwrap()
            });
        wait(device, None);
        received
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        assert_eq!(&*buffer.slice(..).get_mapped_range().unwrap(), &[0; 4]);
        buffer.unmap();

        drop(held.pop().unwrap());
        let retry = renderer.render_frame(&world, &batch, &[]).unwrap();
        assert_eq!(retry.images.len(), 2);
        assert_eq!(prepares.get(), 2);
        assert_eq!(retry.report.work.issued_buffer_write_calls, 2);
        assert_eq!(retry.report.work.created_texture_calls, 2);
        wait(device, Some(retry.report.submission));
        renderer.check_errors().unwrap();
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn offscreen_bloom_pool_reuses_separate_4k_and_5k_working_sets() {
        let context = gpu().context().clone();
        let sample_extent = Extent2d::new(1, 1).unwrap();
        for (width, height, frames) in [(3840, 2160, 2), (5120, 2880, 1)] {
            let extent = Extent2d::new(width, height).unwrap();
            let packet = window_packet(extent, None, Color::rgb(0.5, 0.0, 0.0));
            let image =
                RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
            let mut world = World::new();
            world.insert_resource(PostProcess2d {
                bloom: Some(Bloom2d {
                    threshold: 0.25,
                    intensity: 1.0,
                    radius: 8.0,
                }),
                ..Default::default()
            });
            let input = RenderInput::capture(&world, packet.with_image_target(image).unwrap());
            let mut renderer = Renderer::new(context.clone());

            for expected_creates in [4, 0] {
                let mut intermediate_leases = Vec::new();
                let mut outputs = Vec::new();
                for frame in 0..frames {
                    let (output, report) = renderer.render_to_image(&world, &input).unwrap();
                    assert_eq!(
                        report.work.created_texture_calls, expected_creates,
                        "{width}x{height} frame {frame}"
                    );
                    if frame + 1 < frames {
                        wait(context.device(), Some(report.submission));
                        renderer.poll_gpu().unwrap();
                        // Keep the first working set leased even if its producer finishes before
                        // the next render polls WGPU.
                        let mut work = WgpuNativeWorkStats::default();
                        let plan = renderer
                            .compile_frame_plan(&world, &input, WgpuImageOutput::FORMAT)
                            .unwrap();
                        intermediate_leases.extend(plan.frame.graph.slot_descriptors().iter().map(
                            |&descriptor| {
                                renderer
                                    .resources
                                    .textures
                                    .acquire(&context, descriptor, &mut work)
                                    .unwrap()
                            },
                        ));
                        assert_eq!(work.created_texture_calls, 0);
                    }
                    outputs.push(output);
                }
                for held in outputs.windows(2) {
                    assert_ne!(held[0].native_texture(), held[1].native_texture());
                }
                for output in outputs {
                    let (readback, sampled) = copy_to_readback(
                        context.device(),
                        context.queue(),
                        output.native_texture().unwrap(),
                        sample_extent,
                    );
                    context.queue().on_submitted_work_done(move || drop(output));
                    let pixel = read_pixels(context.device(), readback, sampled, sample_extent)[0];
                    assert!(pixel[0].abs_diff(225) <= 1 && pixel[1..] == [0, 0, 255]);
                }
                drop(intermediate_leases);
                wait(context.device(), None);
                renderer.poll_gpu().unwrap();
                assert_eq!(
                    renderer.texture_cache_stats().idle,
                    frames * 4,
                    "{width}x{height}"
                );
            }
        }
    }
}

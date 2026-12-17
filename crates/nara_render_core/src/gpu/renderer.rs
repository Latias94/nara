use std::{
    collections::{HashMap, HashSet},
    num::NonZeroU64,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

/// Availability of a GPU duration for one budget sample.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GpuTimingState {
    NotCompiled,
    Unsupported,
    Pending,
    Collected,
}

use nara_asset::{Handle, RuntimeAssetSource};
use nara_ecs::World;
use nara_window::WindowId;

use crate::{
    ClearColor, Color, Extent2d, PostProcessMode, RenderFrame, RenderFramePacket,
    RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderPresentationStamp, RenderTarget,
    RenderTargetDependency, ViewLoadOp, frame::order_target_dependencies, graph::CompiledPass,
};

#[cfg(feature = "timestamp-support")]
use super::timing::{
    self, CounterRecording, GpuCounterPool, GpuScopeKind, GpuScopeTimings, ScopeContext,
    TimestampRecording,
};
use super::{
    GpuContext, GpuFrameResources, GpuSubmission, GpuTelemetry, GraphResourceKey,
    PooledTextureDescriptor, RenderPassContext, RenderPassRegistry, RenderShaderErrors,
    RenderTargetView, SubmissionPassContext, TextureCacheStats, WgpuImageOutput,
    WgpuNativeWorkStats, WgpuRenderError,
    canvas::CanvasPipelines,
    frame_graph::{FrameDeclaration, FrameNode, FramePlan, FrameRequirements, GraphBindings},
    post_process::{CameraPostProcess, SceneComposite},
    submission::{SubmissionBindings, SubmissionPlan},
};

/// A drawable surface target acquired by a presentation host during frame submission.
pub trait SurfaceFrameTarget {
    /// View tied to an immutable borrow of the acquired target.
    type View<'a>
    where
        Self: 'a;

    fn format(&self) -> wgpu::TextureFormat;
    fn create_view(&self) -> Self::View<'_>;
    fn texture_view<'a, 'b>(view: &'a Self::View<'b>) -> &'a wgpu::TextureView
    where
        Self: 'b;
}

trait AcquiredSurfaceFrames: Default {
    type Views<'a>
    where
        Self: 'a;

    fn create_views(&self) -> Self::Views<'_>;
    fn target_view<'a, 'b>(
        _views: &'a Self::Views<'b>,
        _window: WindowId,
    ) -> Option<RenderTargetView<'a>>
    where
        Self: 'b,
    {
        None
    }
}

impl AcquiredSurfaceFrames for () {
    type Views<'a> = ();

    fn create_views(&self) -> Self::Views<'_> {}
}

impl<F: SurfaceFrameTarget> AcquiredSurfaceFrames for Vec<(WindowId, Extent2d, F)> {
    type Views<'a>
        = Vec<(WindowId, Extent2d, wgpu::TextureFormat, F::View<'a>)>
    where
        Self: 'a;

    fn create_views(&self) -> Self::Views<'_> {
        self.iter()
            .map(|(id, extent, frame)| (*id, *extent, frame.format(), frame.create_view()))
            .collect()
    }

    fn target_view<'a, 'b>(
        views: &'a Self::Views<'b>,
        window: WindowId,
    ) -> Option<RenderTargetView<'a>>
    where
        Self: 'b,
    {
        views
            .iter()
            .find(|(id, _, _, _)| *id == window)
            .map(|(_, extent, format, view)| RenderTargetView {
                view: F::texture_view(view),
                format: *format,
                extent: *extent,
            })
    }
}

#[derive(Clone, Copy)]
enum JobTarget<'a> {
    Attached(RenderTargetView<'a>),
    Deferred {
        window: WindowId,
        format: wgpu::TextureFormat,
    },
}

/// Bounds one cooperative startup shader prewarm slice inside [`Renderer::render_desktop_frame`].
pub struct PrewarmBudget<'a> {
    pub max_steps: usize,
    pub expired: &'a mut dyn FnMut() -> bool,
}

type PrewarmSlice<'a, 'b> = (Option<PrewarmBudget<'a>>, &'b mut Option<(usize, usize)>);
type SelectedImages<'a> = Option<&'a HashSet<Handle<RenderImage2d>>>;

/// Result of a deferred-acquire frame submission driven by a presentation host.
pub struct DesktopSubmission<F> {
    pub output: Option<Result<RenderFrameOutput, WgpuRenderError>>,
    pub acquired: Vec<(WindowId, Extent2d, F)>,
    pub prewarm: Option<(usize, usize)>,
}

/// Immutable view packet and captured stock camera settings for one destination.
#[derive(Clone)]
pub struct RenderInput {
    packet: RenderFramePacket,
    clear: Color,
    cameras: Vec<CameraPostProcess>,
}

impl RenderInput {
    fn capture_batch(world: &World, frame: &RenderFrame) -> Vec<Self> {
        frame
            .packets()
            .iter()
            .cloned()
            .map(|p| Self::capture(world, p))
            .collect()
    }

    /// Captures post-process settings by camera entity in the packet's view order.
    pub fn capture(world: &World, mut packet: RenderFramePacket) -> Self {
        let origin = packet.resolve_world_origin(world);
        packet.set_world_origin_offset(origin);
        if packet.virtual_time().is_none() {
            packet
                .set_fallback_virtual_time(world.get_resource::<nara_app::VirtualTime>().copied());
        }
        let clear = world
            .get_resource::<ClearColor>()
            .copied()
            .unwrap_or_default()
            .0;
        let cameras = if packet.post_process_mode() == PostProcessMode::Inherit {
            packet
                .views()
                .iter()
                .map(|view| {
                    CameraPostProcess::capture(
                        world,
                        view.camera_entity,
                        view.dimension() == crate::ViewDimension::ThreeD,
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        Self {
            packet,
            clear,
            cameras,
        }
    }

    pub fn packet(&self) -> &RenderFramePacket {
        &self.packet
    }

    pub fn clear_color(&self) -> Color {
        self.clear
    }

    pub(super) fn camera_post_process(&self, index: usize) -> CameraPostProcess {
        self.cameras.get(index).copied().unwrap_or_default()
    }

    pub(super) fn has_camera_post_process(&self) -> bool {
        self.cameras.iter().any(|camera| camera.is_active())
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
}

struct SubmissionRecording<'a> {
    encoder: &'a mut wgpu::CommandEncoder,
    work: &'a mut WgpuNativeWorkStats,
    #[cfg(feature = "timestamp-support")]
    timing: Option<&'a mut TimestampRecording>,
    #[cfg(feature = "timestamp-support")]
    counters: Option<&'a mut CounterRecording>,
    #[cfg(feature = "debug-draw")]
    debug_shadows: bool,
}

impl SubmissionRecording<'_> {
    fn record_frame<R>(&mut self, grouped: bool, record: impl FnOnce(&mut Self) -> R) -> R {
        #[cfg(feature = "timestamp-support")]
        if grouped {
            return timing::record_scope(self, GpuScopeKind::Frame, record);
        }
        #[cfg(not(feature = "timestamp-support"))]
        let _ = grouped;
        record(self)
    }

    fn record_pass<R>(
        &mut self,
        id: crate::graph::PassId,
        record: impl FnOnce(&mut Self) -> R,
    ) -> R {
        #[cfg(feature = "timestamp-support")]
        {
            timing::record_scope(self, GpuScopeKind::Pass(id), record)
        }
        #[cfg(not(feature = "timestamp-support"))]
        {
            let _ = id;
            record(self)
        }
    }
}

#[cfg(feature = "timestamp-support")]
impl ScopeContext for SubmissionRecording<'_> {
    fn scope_parts(&mut self) -> (&mut wgpu::CommandEncoder, Option<&mut TimestampRecording>) {
        (self.encoder, self.timing.as_deref_mut())
    }
}

struct TargetReport {
    packet: RenderFramePacket,
    image_output: Option<usize>,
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
    submission_passes: Vec<crate::graph::PassId>,
    targets: Vec<TargetReport>,
    pub needs_fresh_extraction: HashSet<RenderTarget>,
}

impl RenderReport {
    /// Passes recorded once, in encoder order, before all destination passes.
    pub fn submission_passes(&self) -> &[crate::graph::PassId] {
        &self.submission_passes
    }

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

pub use nara_render_settings::RenderMemoryBudget;
/// Executes ordered scene views, compositing, and overlays into window or image targets.
pub struct Renderer {
    context: GpuContext,
    native_work: Option<(super::SubmissionTicket, WgpuNativeWorkStats)>,
    #[cfg(feature = "timestamp-support")]
    timing: Option<super::GpuTimestampProfiler>,
    #[cfg(feature = "timestamp-support")]
    counters: Option<GpuCounterPool>,
    error_cursor: u64,
    resources: GpuFrameResources,
    memory_budget: RenderMemoryBudget,
    surface_pixels: HashMap<WindowId, u64>,
    canvas: CanvasPipelines,
    post_process: SceneComposite,
    plans: Vec<Arc<FramePlan>>,
    passes: RenderPassRegistry,
}

impl Renderer {
    /// Number of shader counter words shared by passes in one submission.
    #[cfg(feature = "timestamp-support")]
    pub const GPU_COUNTER_COUNT: usize = timing::GPU_COUNTER_COUNT;

    pub fn new(context: GpuContext) -> Self {
        let resources = GpuFrameResources::new(&context);
        Self {
            #[cfg(feature = "timestamp-support")]
            timing: super::GpuTimestampProfiler::new(&context),
            #[cfg(feature = "timestamp-support")]
            counters: None,
            context,
            native_work: None,
            error_cursor: 0,
            resources,
            memory_budget: RenderMemoryBudget::default(),
            surface_pixels: HashMap::new(),
            canvas: CanvasPipelines::default(),
            post_process: SceneComposite::default(),
            plans: Vec::new(),
            passes: RenderPassRegistry::with_stock_effects(),
        }
    }

    pub fn context(&self) -> &GpuContext {
        &self.context
    }

    /// Returns None when the backend does not report suballocations.
    pub fn residency_snapshot(&self) -> Option<super::GpuResidencySnapshot> {
        let report = self.context.device().generate_allocator_report()?;
        Some(super::GpuResidencySnapshot {
            active_bytes: report.total_allocated_bytes,
            reserved_bytes: report.total_reserved_bytes,
        })
    }

    pub fn texture_cache_stats(&self) -> TextureCacheStats {
        self.resources.textures.stats()
    }

    /// Estimated backing memory available for reuse in the transient and history pools.
    pub fn estimated_idle_texture_bytes(&self) -> u64 {
        self.resources.texture_residency().0
    }

    /// Sets the combined idle attachment budget, reserving one quarter for history textures.
    pub fn set_idle_texture_budget_bytes(&mut self, budget_bytes: u64) {
        if let Ok(owner) = self.context.owner() {
            let _ = self.context.collect(&owner);
        }
        self.memory_budget.idle_texture_budget_bytes = budget_bytes;
        self.refresh_memory_budget(None);
    }

    fn refresh_memory_budget(&mut self, budget: Option<&RenderMemoryBudget>) {
        let pixels = self.surface_pixels.values().copied().max().unwrap_or(0);
        self.resources
            .apply_budget(budget.copied().unwrap_or(self.memory_budget), pixels);
    }

    pub fn passes(&self) -> &RenderPassRegistry {
        &self.passes
    }

    pub fn passes_mut(&mut self) -> &mut RenderPassRegistry {
        &mut self.passes
    }

    /// Releases a named world field. GPU submissions retain their leases through completion.
    pub fn retire_submission_field(&mut self, key: GraphResourceKey) -> bool {
        self.resources.submission_fields.retire(key)
    }

    /// Installs pending plugin registrations in order. Conflicts leave both registries intact.
    pub fn adopt_passes(&mut self, world: &mut World) -> Result<(), WgpuRenderError> {
        if let Some(mut pending) = world.get_non_send_mut::<RenderPassRegistry>() {
            self.passes.append(&mut pending)?;
            world.remove_non_send::<RenderPassRegistry>();
        }
        Ok(())
    }

    pub fn check_errors(&mut self) -> Result<(), WgpuRenderError> {
        self.poll_gpu().map(|_| ())
    }

    /// Services completion callbacks and returns any recorded device error without waiting.
    pub fn poll_gpu(&mut self) -> Result<wgpu::PollStatus, WgpuRenderError> {
        let result = (|| {
            let owner = self.context.owner()?;
            let status = self.context.poll_owned(&owner)?;
            self.resources.submission_fields.settle();
            if self.resources.settle_in_flight_history() {
                self.context.collect(&owner)?;
            }
            self.context.check_signal(&mut self.error_cursor)?;
            #[cfg(feature = "timestamp-support")]
            {
                let epoch = self.context.epoch();
                if let Some(timing) = &mut self.timing {
                    timing.collect(epoch);
                }
                if let Some(counters) = &mut self.counters {
                    counters.collect(epoch);
                }
            }
            Ok(status)
        })();
        if result.as_ref().is_err_and(invalidates_gpu_caches) {
            self.discard_caches();
        }
        result
    }

    #[cfg(feature = "timestamp-support")]
    pub fn latest_gpu_timing(&self) -> Option<super::GpuFrameTiming> {
        self.timing.as_ref()?.latest()
    }

    /// Returns completed graph pass timings when render diagnostics requested a sample.
    #[cfg(feature = "timestamp-support")]
    pub fn latest_gpu_pass_timings(&self) -> Option<&super::GpuPassTimings> {
        self.timing.as_ref()?.latest_passes()
    }

    /// The full scope tree of the latest completed sample, when requested.
    #[cfg(feature = "timestamp-support")]
    pub fn latest_gpu_scope_timings(&self) -> Option<&GpuScopeTimings> {
        Some(self.latest_gpu_pass_timings()?.scopes())
    }

    /// Publishes the same ECS snapshot for window and offscreen hosts. A manual host can
    /// call this after a submission attempt and after servicing GPU completion callbacks.
    pub fn publish_telemetry(&self, world: &mut World) {
        world.init_resource::<GpuTelemetry>();
        world.resource_scope(|world, mut telemetry: nara_ecs::Mut<GpuTelemetry>| {
            telemetry.native_work = self.native_work;
            #[cfg(feature = "timestamp-support")]
            {
                telemetry.frame_timing = self.latest_gpu_timing();
                telemetry.pass_timings = self.latest_gpu_pass_timings().cloned();
                telemetry.counters = self.counters.as_ref().and_then(GpuCounterPool::latest);
            }
            let mut errors = world.get_resource_or_init::<RenderShaderErrors>();
            self.passes.collect_telemetry(&mut telemetry, &mut errors);
        });
    }

    /// Returns a completed counter sample after polling. The slot retains its values until
    /// its next successful readback. An unused bank produces no sample for that submission.
    #[cfg(feature = "timestamp-support")]
    pub fn gpu_counters_for_submission(&self, ticket: super::SubmissionTicket) -> Option<&[u32]> {
        self.counters.as_ref()?.for_submission(ticket)
    }

    /// Returns the retained frame and optional graph timings after polling the renderer.
    #[cfg(feature = "timestamp-support")]
    pub fn gpu_timings_for_submission(
        &self,
        ticket: super::SubmissionTicket,
    ) -> Option<(super::GpuFrameTiming, Option<&super::GpuPassTimings>)> {
        self.timing.as_ref()?.for_submission(ticket)
    }

    /// Drains retained timing samples for export after polling the renderer.
    #[cfg(feature = "timestamp-support")]
    pub fn drain_gpu_timings(
        &mut self,
    ) -> impl Iterator<
        Item = (
            super::SubmissionTicket,
            super::GpuFrameTiming,
            Option<super::GpuPassTimings>,
        ),
    > + '_ {
        self.timing
            .iter_mut()
            .flat_map(super::GpuTimestampProfiler::drain_completed)
    }

    /// Converts the latest completed pass timings to this recorder's timeline. Enable render
    /// diagnostics when submitting frames to request per-pass timestamp queries.
    #[cfg(feature = "timestamp-support")]
    pub fn latest_gpu_trace_spans(
        &self,
        recorder: &nara_app::profiling::ChromeTraceRecorder,
    ) -> Vec<nara_app::profiling::GpuTraceSpan> {
        self.latest_gpu_pass_timings()
            .map_or_else(Vec::new, |timings| timings.to_trace_spans(recorder))
    }

    /// Adds this report's allocations and the current transient and history pool residency.
    /// Includes GPU time when the retained timing matches the report and snapshot.
    pub fn populate_gpu_budget(
        &self,
        snapshot: &mut nara_app::profiling::RuntimeBudgetSnapshot,
        report: &RenderReport,
    ) -> GpuTimingState {
        snapshot.gpu_created_buffers = report.work.created_buffer_calls;
        snapshot.gpu_created_textures = report.work.created_texture_calls;
        let (idle_bytes, active) = self.resources.texture_residency();
        snapshot.gpu_idle_texture_bytes = idle_bytes;
        snapshot.gpu_active_textures = active as u64;
        snapshot.gpu_frame_ms = None;
        #[cfg(feature = "timestamp-support")]
        {
            let Some(profiler) = &self.timing else {
                return GpuTimingState::Unsupported;
            };
            if let Some((frame, _)) = profiler.for_submission(report.ticket.ticket())
                && frame.frame_index == snapshot.frame_index
            {
                snapshot.gpu_frame_ms = Some(frame.duration.as_secs_f64() * 1_000.0);
                GpuTimingState::Collected
            } else {
                GpuTimingState::Pending
            }
        }
        #[cfg(not(feature = "timestamp-support"))]
        GpuTimingState::NotCompiled
    }

    fn discard_caches(&mut self) {
        // Recoverable device errors clear view caches. Confirmed fields belong to the live epoch.
        if self.context.callbacks().check_live().is_err() {
            self.resources.submission_fields = Default::default();
        }
        self.resources.discard_caches();
        self.canvas = CanvasPipelines::default();
        self.post_process = SceneComposite::default();
        self.passes.clear_caches();
        #[cfg(feature = "timestamp-support")]
        {
            self.timing = None;
            self.counters = None;
        }
    }

    /// Clears cached GPU state, retires renderer resources on the worker, and returns the passes.
    pub fn retire_lost(mut self) -> RenderPassRegistry {
        self.passes.clear_caches();
        let passes = std::mem::take(&mut self.passes);
        let resources = (self.resources, self.canvas, self.post_process);
        #[cfg(feature = "timestamp-support")]
        let resources = (resources, self.timing, self.counters);
        self.context.retire_on_worker(resources);
        passes
    }

    /// Withdraws the window's presentation and temporal histories on surface reconfiguration.
    pub fn on_surface_invalidated(&mut self, world: &mut World, window: WindowId) {
        self.resources
            .retire_history(|target| target.window_id(None) == Some(window));
        self.passes.on_surface_invalidated(world, window);
        self.surface_pixels.remove(&window);
        self.refresh_memory_budget(world.get_resource());
    }

    /// Withdraws window histories and presentation as the host detaches its surfaces.
    pub fn on_surface_detached(&mut self, world: &mut World) {
        self.resources
            .retire_history(|target| target.window_id(None).is_some());
        self.passes.on_surface_detached(world);
        self.surface_pixels.clear();
        self.refresh_memory_budget(world.get_resource());
    }

    /// Withdraws an image's presentation and temporal history when its target is retired.
    pub fn on_image_invalidated(&mut self, world: &World, image: Handle<RenderImage2d>) {
        self.passes.on_image_invalidated(world, image);
        self.resources
            .retire_history(|target| target == RenderTarget::Image(image));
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
            .submit(world, &[(input, Some(JobTarget::Attached(target)))], None)?
            .report)
    }

    /// Draws into a leased image for sampling on the same queue, using caller-prepared overlays.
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
            self.submit(world, &[(input, None)], None)?;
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
        let inputs = RenderInput::capture_batch(world, frame);
        let mut jobs = Vec::with_capacity(inputs.len());
        for input in &inputs {
            let target = match input.packet.target() {
                RenderFrameTarget::Image(_) => None,
                RenderFrameTarget::Window(window) => {
                    let &(_, target) = windows.iter().find(|(id, _)| *id == window.id).ok_or(
                        WgpuRenderError::InvalidTarget("missing window attachment for frame"),
                    )?;
                    self.validate_attachment(input, target)?;
                    Some(JobTarget::Attached(target))
                }
            };
            jobs.push((input, target));
        }
        self.submit(world, &jobs, Some(frame))
    }

    /// Validates and submits a frame, acquiring window targets only after preflight succeeds.
    pub fn render_desktop_frame<F, E>(
        &mut self,
        world: &World,
        frame: &RenderFrame,
        windows: &[(WindowId, Extent2d, wgpu::TextureFormat)],
        images: &HashSet<Handle<RenderImage2d>>,
        prewarm_budget: Option<PrewarmBudget<'_>>,
        acquire: impl FnOnce(
            &super::work::GpuBoundary<'_>,
            &[WindowId],
        ) -> Result<Vec<(WindowId, Extent2d, F)>, E>,
    ) -> Result<DesktopSubmission<F>, E>
    where
        F: SurfaceFrameTarget,
    {
        let inputs = RenderInput::capture_batch(world, frame);
        let mut jobs = Vec::with_capacity(inputs.len());
        for input in &inputs {
            let target = match input.packet.target() {
                RenderFrameTarget::Window(window) => {
                    let Some(&(id, extent, format)) =
                        windows.iter().find(|(id, _, _)| *id == window.id)
                    else {
                        continue;
                    };
                    if let Err(error) = self.validate_extent(input, extent) {
                        return Ok(DesktopSubmission {
                            output: Some(Err(error)),
                            acquired: Vec::new(),
                            prewarm: None,
                        });
                    }
                    Some(JobTarget::Deferred { window: id, format })
                }
                RenderFrameTarget::Image(_) => None,
            };
            jobs.push((input, target));
        }
        let mut prewarm = None;
        let (output, acquired) = self.submit_with_acquire(
            world,
            &jobs,
            Some(frame),
            Some(images),
            (prewarm_budget, &mut prewarm),
            |owner, needed| {
                if needed.is_empty() {
                    Ok(Vec::new())
                } else {
                    acquire(owner, needed)
                }
            },
        )?;
        Ok(DesktopSubmission {
            output,
            acquired,
            prewarm,
        })
    }

    /// Resolves image-target dependency order when re-driving redraws on an existing frame.
    pub fn redraw_packets(
        &mut self,
        world: &World,
        frame: &RenderFrame,
    ) -> Result<Option<Vec<RenderFramePacket>>, WgpuRenderError> {
        let context = self.context.clone();
        let _owner = context.owner()?;
        let frames: Vec<_> = frame.packets().iter().collect();
        self.passes
            .begin_frame_extraction(&context, world, &frames, true);
        let inputs = RenderInput::capture_batch(world, frame);
        let requirements = self.inspect_requirements(world, inputs.iter());
        let result = self.resolve_frame_image_order(world, frames.iter().copied(), &requirements);
        self.passes.finish_frame_extraction(false);
        Ok(result?.map(|ordered| {
            ordered
                .into_iter()
                .map(|(index, inputs)| frames[index].clone().with_image_inputs(inputs))
                .collect()
        }))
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

    fn compile_target_plan(
        &mut self,
        world: &World,
        frame: &RenderInput,
        format: wgpu::TextureFormat,
        submission: Option<&SubmissionPlan>,
        requirements: FrameRequirements,
    ) -> Result<TargetPlan, WgpuRenderError> {
        let declaration = FrameDeclaration::new(
            world,
            frame,
            &self.context,
            format,
            &mut self.passes,
            submission,
            requirements,
        )?;
        if let Some(plan) = self
            .plans
            .iter()
            .find(|plan| plan.declaration == declaration)
        {
            return Ok(TargetPlan {
                frame: Arc::clone(plan),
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
        Ok(TargetPlan { frame: plan })
    }

    fn record_target(
        &mut self,
        world: &World,
        frame: &RenderInput,
        target: Option<RenderTargetView<'_>>,
        (plan, submission): (&TargetPlan, &SubmissionBindings),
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
                PooledTextureDescriptor::target(
                    packet.extent(),
                    WgpuImageOutput::format_for(packet),
                ),
                recording.work,
            )?;
            Some((packet, WgpuImageOutput::new(lease)?))
        } else {
            None
        };
        let target = target
            .or_else(|| output.as_ref().and_then(|(_, output)| output.target()))
            .ok_or(WgpuRenderError::DeviceLost)?;
        let bindings = GraphBindings::new(&plan.frame, &slots, target, submission);
        let scene_target = bindings.scene_target()?;
        let mut packet = frame.packet.clone();
        if !packet.image_inputs().is_empty() {
            crate::frame::bind_recorded_images(&mut packet, images);
        }
        let views = packet.views();
        let mut pipeline_frames = HashMap::new();
        let routes = || views.iter().map(|view| view.pipeline(world));
        let mut pipelines = routes();
        if let Some(first) = pipelines.next()
            && pipelines.any(|pipeline| pipeline != first)
        {
            for pipeline in routes() {
                pipeline_frames
                    .entry(pipeline)
                    .or_insert_with(|| packet.for_pipeline(world, pipeline));
            }
        }
        let mut context = RenderPassContext::new(
            &self.context,
            recording.encoder,
            scene_target,
            &packet,
            recording.work,
            &mut self.resources,
        );
        #[cfg(feature = "timestamp-support")]
        context.set_recorders(
            recording.timing.as_deref_mut(),
            recording.counters.as_deref_mut(),
        );
        #[cfg(feature = "debug-draw")]
        if recording.debug_shadows {
            context.shadow_debug = Some(crate::DebugDraw3d::default());
        }

        self.post_process.begin_target();
        let recorded = record_graph_nodes(&mut context, graph.passes(), |context, compiled| {
            let pass = bindings.pass(compiled);
            match compiled.node {
                FrameNode::ClearTransparent => {
                    context.set_node(pass.write(0)?.target, None, None, None);
                    context.clear(Color::TRANSPARENT);
                }
                FrameNode::Clear(view) => {
                    let view = view.map(|index| views[index]);
                    let clear = match view.map(|view| view.load) {
                        Some(ViewLoadOp::Clear(clear) | ViewLoadOp::ClearViewport(clear)) => clear,
                        _ => frame.clear,
                    };
                    context.set_node(pass.write(0)?.target, view, None, None);
                    if let Some(view) =
                        view.filter(|view| matches!(view.load, ViewLoadOp::ClearViewport(_)))
                    {
                        self.canvas.clear_viewport(
                            context,
                            view.viewport,
                            clear,
                            !compiled.reads.is_empty(),
                        )?;
                    } else {
                        context.clear(clear);
                    }
                }
                FrameNode::View {
                    pipeline,
                    view,
                    step,
                    keys_start,
                    scene,
                } => {
                    context.set_node(bindings.bind(scene)?.target, Some(views[view]), None, None);
                    if let Some(scoped) = pipeline_frames.get(&pipeline) {
                        context.frame = scoped;
                    }
                    let result = self.passes.record_view(
                        context,
                        (pipeline, &views[view]),
                        step,
                        bindings.view_pass(compiled, keys_start),
                    );
                    context.frame = &packet;
                    result?;
                }
                FrameNode::ViewOverlay {
                    view,
                    overlay,
                    depth,
                } => {
                    let depth = depth
                        .then(|| pass.read(1).map(|depth| depth.target))
                        .transpose()?;
                    context.set_node(pass.write(0)?.target, Some(views[view]), depth, Some(pass));
                    self.passes.record_overlay(overlay, true, context)?;
                }
                FrameNode::PostProcess { step, view } => {
                    context.set_node(target, view.map(|index| views[index]), None, None);
                    self.post_process.record(
                        context,
                        step,
                        pass,
                        view.map(|index| frame.camera_post_process(index)),
                    )?;
                }
                FrameNode::Effect {
                    index,
                    invocation,
                    view,
                } => {
                    context
                        .set_effect_target(pass.write(0)?.target, view.map(|index| views[index]));
                    self.passes
                        .record_post_process(index, invocation, world, context, pass)?;
                }
                FrameNode::BlitScene => {
                    context.set_node(pass.write(0)?.target, None, None, None);
                    self.canvas.composite(
                        context,
                        pass.read(0)?.target.view,
                        frame.packet.world_canvas(),
                    )?;
                }
                FrameNode::Overlay(overlay) => {
                    context.set_node(pass.write(0)?.target, None, None, Some(pass));
                    self.passes.record_overlay(overlay, false, context)?;
                }
            }
            Ok(())
        })
        .map(|()| (context.world_instances, context.draw_calls));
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
        jobs: &[(&RenderInput, Option<JobTarget<'_>>)],
        frame: Option<&RenderFrame>,
    ) -> Result<RenderFrameOutput, WgpuRenderError> {
        let mut prewarm = None;
        let (output, ()) = self.submit_with_acquire::<(), WgpuRenderError>(
            world,
            jobs,
            frame,
            None,
            (None, &mut prewarm),
            |_, _| Ok(()),
        )?;
        output.ok_or(WgpuRenderError::InvalidTarget("missing render submission"))?
    }

    fn submit_with_acquire<A, E>(
        &mut self,
        world: &World,
        jobs: &[(&RenderInput, Option<JobTarget<'_>>)],
        frame: Option<&RenderFrame>,
        selected_images: SelectedImages<'_>,
        prewarm_slice: PrewarmSlice<'_, '_>,
        acquire: impl FnOnce(&super::work::GpuBoundary<'_>, &[WindowId]) -> Result<A, E>,
    ) -> Result<(Option<Result<RenderFrameOutput, WgpuRenderError>>, A), E>
    where
        A: AcquiredSurfaceFrames,
    {
        if let Err(error) = self.check_errors() {
            return Ok((Some(Err(error)), A::default()));
        }
        for (input, _) in jobs {
            if let RenderFrameTarget::Window(window) = input.packet.target() {
                let pixels = u64::from(window.resolution.physical_width)
                    * u64::from(window.resolution.physical_height);
                self.surface_pixels.insert(window.id, pixels);
            }
        }
        self.refresh_memory_budget(world.get_resource());
        self.prune_image_presentations(world);
        #[cfg(feature = "timestamp-support")]
        if self.counters.is_none()
            && world
                .get_resource::<super::GpuProfilerConfig>()
                .is_some_and(super::GpuProfilerConfig::uses_counters)
        {
            match GpuCounterPool::new(&self.context) {
                Ok(pool) => self.counters = Some(pool),
                Err(error) => return Ok((Some(Err(error)), A::default())),
            }
        }
        let submission_id = match next_presentation_id() {
            Ok(id) => id,
            Err(error) => return Ok((Some(Err(error)), A::default())),
        };
        let context = self.context.clone();
        let owner = match context.owner() {
            Ok(owner) => owner,
            Err(error) => return Ok((Some(Err(error)), A::default())),
        };
        if let Err(error) = context.collect(&owner) {
            return Ok((Some(Err(error)), A::default()));
        }
        let native_work = super::work::FrameWorkScope::begin(context.device());
        let frames: Vec<_> = frame.map_or_else(
            || jobs.iter().map(|(input, _)| input.packet()).collect(),
            |frame| frame.packets().iter().collect(),
        );
        self.passes
            .begin_frame_extraction(&self.context, world, &frames, frame.is_some());
        let encoded = self.encode_submission(
            world,
            jobs,
            (frame.is_some(), frames.is_empty(), submission_id),
            (selected_images, prewarm_slice),
            (&context, &owner),
            acquire,
        );
        let (result, acquired) = match encoded {
            Ok(pair) => pair,
            Err(error) => {
                self.passes.finish_frame_extraction(false);
                return Err(error);
            }
        };
        let committed = result.as_ref().is_some_and(|res| {
            res.as_ref()
                .is_ok_and(|output| frames.is_empty() || !output.report.targets.is_empty())
        });
        self.passes.finish_frame_extraction(committed);
        let Some(result) = result else {
            return Ok((None, acquired));
        };
        let mut output = match result {
            Ok(output) => output,
            Err(error) => return Ok((Some(Err(error)), acquired)),
        };
        for target in &output.report.targets {
            let image = target.image_output.map(|index| &output.images[index].1);
            self.passes.on_submitted(world, &target.packet, image);
        }
        self.prune_image_presentations(world);
        native_work.collect(&mut output.report.work);
        self.native_work = Some((output.report.ticket.ticket(), output.report.work));
        Ok((Some(Ok(output)), acquired))
    }

    fn prune_image_presentations(&mut self, world: &World) {
        self.passes.prune_image_presentations(world, |image| {
            self.resources
                .retire_history(|target| target == RenderTarget::Image(image));
        });
    }

    fn encode_submission<A, E>(
        &mut self,
        world: &World,
        jobs: &[(&RenderInput, Option<JobTarget<'_>>)],
        (prepare_overlays, commit_empty, submission_id): (bool, bool, NonZeroU64),
        (selected_images, (prewarm_budget, prewarm)): (SelectedImages<'_>, PrewarmSlice<'_, '_>),
        (context, owner): (&GpuContext, &super::work::GpuBoundary<'_>),
        acquire: impl FnOnce(&super::work::GpuBoundary<'_>, &[WindowId]) -> Result<A, E>,
    ) -> Result<(Option<Result<RenderFrameOutput, WgpuRenderError>>, A), E>
    where
        A: AcquiredSurfaceFrames,
    {
        let mut requirements =
            self.inspect_requirements(world, jobs.iter().map(|(input, _)| *input));
        let order = match self.resolve_frame_image_order(
            world,
            jobs.iter().map(|(input, _)| input.packet()),
            &requirements,
        ) {
            Ok(order) => order,
            Err(error) => return Ok((Some(Err(error)), A::default())),
        };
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
        let reordered_jobs = ordered_inputs.as_ref().map(|inputs| {
            inputs
                .iter()
                .map(|(index, input)| (input, jobs[*index].1))
                .collect::<Vec<_>>()
        });
        let jobs = reordered_jobs.as_deref().unwrap_or(jobs);
        let mut needs_fresh_extraction = HashSet::new();
        let filtered_jobs = selected_images
            .map(|images| retry_jobs(world, jobs, images, &mut needs_fresh_extraction));
        let jobs = filtered_jobs.as_deref().unwrap_or(jobs);
        for (input, target) in jobs {
            if target.is_none()
                && let Err(error) = self.validate_extent(input, input.packet.target().extent())
            {
                return Ok((Some(Err(error)), A::default()));
            }
        }
        let outputs = jobs.iter().filter(|(_, target)| target.is_none()).count();
        let jobs: Vec<_> = jobs
            .iter()
            .map(|&(frame, target)| {
                let mut frame = frame.clone();
                frame.packet.set_submission(
                    submission_id,
                    crate::frame::PresentationEpoch::new(Arc::downgrade(
                        context.unavailable_signal(),
                    )),
                );
                (frame, target)
            })
            .collect();
        let frames: Vec<_> = jobs.iter().map(|(frame, _)| frame.packet()).collect();
        self.passes.begin_view_frame(world, &frames);
        let mut leases = SubmissionLeases {
            reusable: Vec::new(),
            count: outputs,
        };
        // Validate every graph, submission field update, and the combined lease budget before
        // acquiring any swapchain surface texture, preparing overlays, or recording commands.
        let plans = (|| {
            context.callbacks().check_submission_capacity()?;
            let submission = self.passes.plan_submission(world, &frames)?;
            submission.check_updates(&mut self.resources, world.id(), context.epoch())?;
            let mut plans = Vec::with_capacity(jobs.len());
            for (frame, target) in &jobs {
                let format = match target {
                    Some(JobTarget::Attached(view)) => view.format,
                    Some(JobTarget::Deferred { format, .. }) => *format,
                    None => match frame.packet.target() {
                        RenderFrameTarget::Image(image) => WgpuImageOutput::format_for(image),
                        RenderFrameTarget::Window(_) => WgpuImageOutput::FORMAT,
                    },
                };
                let plan = self.compile_target_plan(
                    world,
                    frame,
                    format,
                    Some(&submission),
                    requirements
                        .remove(&frame.packet().target().logical_id())
                        .ok_or(WgpuRenderError::InvalidTarget("missing frame requirements"))?,
                )?;
                leases.include_target(plan.frame.graph.slot_descriptors());
                plans.push(plan);
            }
            self.resources.textures.check_available(leases.count)?;
            self.resources.plan_history(
                context,
                world.id(),
                plans
                    .iter()
                    .flat_map(|plan| &plan.frame.declaration.history),
            )?;
            Ok((submission, plans))
        })();
        let (submission_plan, plans) = match plans {
            Ok(plans) => plans,
            Err(error) => {
                let error = self
                    .context
                    .check_signal(&mut self.error_cursor)
                    .err()
                    .unwrap_or(error);
                if invalidates_gpu_caches(&error) {
                    self.discard_caches();
                }
                return Ok((Some(Err(error)), A::default()));
            }
        };
        if let Some(budget) = prewarm_budget {
            let mut progress = None;
            for _ in 0..budget.max_steps.max(1) {
                match self.passes.step_startup_prewarm(context, Some(1)) {
                    Ok(None) => break,
                    Ok(Some(state)) => {
                        progress = Some(state);
                        if state.0 >= state.1 || (budget.expired)() {
                            break;
                        }
                    }
                    Err(err) => {
                        self.passes.abort_frame();
                        return Ok((Some(Err(err)), A::default()));
                    }
                }
            }
            if let Some(state) = progress {
                *prewarm = Some(state);
                self.passes.abort_frame();
                return Ok((None, A::default()));
            }
        }
        let needed: Vec<WindowId> = jobs
            .iter()
            .filter_map(|(_, target)| match *target {
                Some(JobTarget::Deferred { window, .. }) => Some(window),
                _ => None,
            })
            .collect();
        let acquired = match acquire(owner, &needed) {
            Ok(acquired) => acquired,
            Err(error) => {
                self.passes.abort_frame();
                return Err(error);
            }
        };
        let views = acquired.create_views();
        let mut active_jobs = Vec::with_capacity(jobs.len());
        let mut active_plans = Vec::with_capacity(plans.len());
        for ((frame, target), plan) in jobs.into_iter().zip(plans) {
            let resolved = match target {
                None => Some(None),
                Some(JobTarget::Attached(view)) => Some(Some(view)),
                Some(JobTarget::Deferred { window, .. }) => {
                    A::target_view(&views, window).map(Some)
                }
            };
            if let Some(view) = resolved {
                active_jobs.push((frame, view));
                active_plans.push(plan);
            } else {
                self.passes.finish_unpresented_target(frame.packet(), false);
            }
        }
        if active_jobs.is_empty() && !commit_empty {
            self.passes.abort_frame();
            drop(active_jobs);
            drop(views);
            return Ok((None, acquired));
        }
        let mut encoder =
            self.context
                .device()
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("nara_frame"),
                });
        #[cfg(feature = "timestamp-support")]
        let profiling = world.get_resource::<super::GpuProfilerConfig>();
        #[cfg(feature = "timestamp-support")]
        let mut timing = active_jobs.first().and_then(|(frame, _)| {
            let pass_profiling = profiling.is_some_and(|config| config.pass_profiling);
            #[cfg(feature = "render-diagnostics")]
            let pass_profiling = pass_profiling
                || world
                    .get_resource::<super::RenderDiagnostics>()
                    .is_some_and(super::RenderDiagnostics::is_enabled);
            self.timing
                .as_ref()?
                .begin_recording(
                    &mut encoder,
                    pass_profiling,
                    profiling.is_some_and(|config| config.scope_profiling),
                )
                .map(|recording| (recording, frame.packet()))
        });
        #[cfg(feature = "timestamp-support")]
        let mut counters = self
            .counters
            .as_mut()
            .filter(|_| profiling.is_some_and(super::GpuProfilerConfig::uses_counters))
            .and_then(|pool| pool.begin(context.epoch()));
        self.resources
            .images
            .set_asset_source(world.get_resource::<RuntimeAssetSource>());
        self.resources.scope_history(world.id());
        self.resources.begin_frame(context.epoch());
        self.resources
            .submission_fields
            .begin(world.id(), context.epoch());
        self.passes.begin_overlays();
        self.post_process.begin_frame();
        let mut work = WgpuNativeWorkStats::default();
        let mut targets = Vec::with_capacity(active_jobs.len());
        let mut images: Vec<(RenderImagePacket, WgpuImageOutput)> = Vec::with_capacity(outputs);
        // A frame can commit a subset of destinations. Direct renders propagate retries.
        let isolate_targets = prepare_overlays;
        let mut commands = Vec::with_capacity(if isolate_targets {
            active_jobs.len() + 2
        } else {
            1
        });
        #[cfg(feature = "timestamp-support")]
        if isolate_targets && timing.is_some() {
            commands.push(encoder.finish());
            encoder = self
                .context
                .device()
                .create_command_encoder(&Default::default());
        }
        let mut recording = SubmissionRecording {
            encoder: &mut encoder,
            work: &mut work,
            #[cfg(feature = "timestamp-support")]
            timing: timing.as_mut().map(|(recording, _)| recording),
            #[cfg(feature = "timestamp-support")]
            counters: counters.as_mut(),
            #[cfg(feature = "debug-draw")]
            debug_shadows: world
                .get_resource::<super::DebugDrawLayers>()
                .is_some_and(|layers| layers.shadow_frustums),
        };
        let encoded = recording.record_frame(!isolate_targets, |recording| {
            submission_plan.prepare(&mut self.resources, context, recording.work)?;
            for pass in submission_plan.graph.passes() {
                recording.record_pass(pass.id, |recording| {
                    self.passes.record_submission(&mut SubmissionPassContext {
                        encoder: recording.encoder,
                        gpu: context,
                        resources: &mut self.resources,
                        work: recording.work,
                        plan: &submission_plan,
                        pass,
                    })
                })?;
            }
            let fields = submission_plan.bindings(&self.resources)?;
            if isolate_targets && !submission_plan.graph.passes().is_empty() {
                // Recoverable target retries can discard their encoder independently.
                let next = context.device().create_command_encoder(&Default::default());
                commands.push(std::mem::replace(recording.encoder, next).finish());
            }
            for ((frame, target), plan) in active_jobs.iter().zip(&active_plans) {
                let target = *target;
                if isolate_targets
                    && frame
                        .packet
                        .image_inputs()
                        .iter()
                        .any(|input| !images.iter().any(|(packet, _)| packet.image() == *input))
                {
                    // A producer in this submission is still waiting for its own image upload.
                    continue;
                }
                let mut frame = frame.clone();
                if frame.packet.image_registration().is_none()
                    && let RenderFrameTarget::Image(image) = frame.packet.target()
                {
                    *frame.packet.image_registration_mut() = world
                        .get_resource::<crate::RenderImageTargets>()
                        .and_then(|targets| targets.registration(image));
                }
                if let Some(registration) = frame.packet.image_registration_mut() {
                    registration.bind_presentation_to_epoch(context.unavailable_signal());
                }
                if prepare_overlays {
                    self.passes.prepare(world, frame.packet());
                }
                self.passes.begin_view_target(world, frame.packet());
                // A target can discover an image dependency in a pass. Keep its commands
                // private until the whole target is ready, so siblings can still present.
                let mut target_encoder = isolate_targets
                    .then(|| context.device().create_command_encoder(&Default::default()));
                let retained_checkpoint = self.resources.retained.len();
                #[cfg(feature = "timestamp-support")]
                let prior_scopes = recording
                    .timing
                    .as_deref()
                    .map(TimestampRecording::checkpoint);
                #[cfg(feature = "timestamp-support")]
                let prior_counter_use = recording
                    .counters
                    .as_deref()
                    .is_some_and(|counters| counters.used);
                let mut target_recording = SubmissionRecording {
                    encoder: target_encoder.as_mut().unwrap_or(recording.encoder),
                    work: recording.work,
                    #[cfg(feature = "timestamp-support")]
                    timing: recording.timing.as_deref_mut(),
                    #[cfg(feature = "timestamp-support")]
                    counters: recording.counters.as_deref_mut(),
                    #[cfg(feature = "debug-draw")]
                    debug_shadows: recording.debug_shadows,
                };
                let result = target_recording.record_frame(isolate_targets, |recording| {
                    self.record_target(
                        world,
                        &frame,
                        target,
                        (plan, &fields),
                        &mut images,
                        recording,
                    )
                });
                let (world_instances, draw_calls) = match result {
                    Ok(recorded) => recorded,
                    Err(WgpuRenderError::TargetsBusy) if isolate_targets => {
                        drop(target_encoder.take());
                        self.resources.retained.truncate(retained_checkpoint);
                        self.resources.discard_target_history(frame.packet());
                        self.passes.finish_unpresented_target(frame.packet(), false);
                        #[cfg(feature = "timestamp-support")]
                        {
                            if let Some((timing, checkpoint)) =
                                recording.timing.as_deref_mut().zip(prior_scopes)
                            {
                                timing.discard_target(checkpoint);
                            }
                            if let Some(counters) = recording.counters.as_deref_mut() {
                                counters.used = prior_counter_use;
                            }
                        }
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                if let Some(encoder) = target_encoder {
                    commands.push(encoder.finish());
                }
                self.resources.stage_target(frame.packet.temporal_target());
                targets.push(TargetReport {
                    views: frame.packet.views().len(),
                    packet: frame.packet,
                    image_output: target.is_none().then(|| images.len() - 1),
                    world_instances,
                    draw_calls,
                    passes: Arc::clone(&plan.frame.pass_ids),
                    shared_outputs: Arc::clone(&plan.frame.shared_outputs),
                });
            }
            Ok(())
        });
        #[cfg(feature = "timestamp-support")]
        if let Some((recording, _)) = &mut timing {
            recording.end_frame(&mut encoder);
        }
        let encoded = encoded.map(|()| {
            #[cfg(feature = "timestamp-support")]
            if let (Some((recording, _)), Some(profiler)) = (timing.as_ref(), &self.timing) {
                profiler.resolve_recording(recording, &mut encoder);
            }
            #[cfg(feature = "timestamp-support")]
            if let (Some(recording), Some(pool)) = (&counters, &self.counters) {
                pool.resolve(recording, &mut encoder);
            }
            commands.push(encoder.finish());
        });
        let mut retired_submission = None;
        let rendered = (|| {
            if let Err(error) = self
                .context
                .check_signal(&mut self.error_cursor)
                .and(encoded)
            {
                drop(commands);
                // Retire queued staging writes after dropping the failed commands.
                if work.issued_buffer_write_calls != 0 || work.issued_texture_write_calls != 0 {
                    retired_submission = context
                        .submit_owned(owner, [], Vec::new())
                        .ok()
                        .map(|(ticket, _)| ticket);
                }
                return Err(error);
            }
            let mut retained = std::mem::take(&mut self.resources.retained);
            if !images.is_empty() {
                retained.push(Box::new(images.clone()) as Box<dyn Send + Sync>);
            }
            self.resources.retain_transients(&mut retained);
            submission_plan.retain(&self.resources, &mut retained);
            #[cfg(feature = "timestamp-support")]
            let submitted_at = timing
                .as_ref()
                .map(|_| nara_app::profiling::TraceInstant::now());
            let (ticket, submission, staging_maps) = context.submit_owned_with_staging(
                owner,
                commands,
                retained,
                self.resources.uploads.recording_staging(),
            )?;
            self.resources.uploads.finish_mapped(staging_maps);
            for target in &targets {
                if let Some(index) = target.image_output {
                    images[index]
                        .1
                        .mark_produced(&ticket, target.packet.presentation_stamp());
                }
            }
            #[cfg(feature = "timestamp-support")]
            if let (Some((recording, packet)), Some(profiler), Some(submitted_at)) =
                (timing, &mut self.timing, submitted_at)
            {
                profiler.submit_recording(
                    recording,
                    (packet, submitted_at),
                    context,
                    owner,
                    &ticket,
                );
            }
            #[cfg(feature = "timestamp-support")]
            if let (Some(recording), Some(pool)) = (counters, &mut self.counters) {
                pool.submit(recording, context, owner, &ticket);
            }
            self.context.check_signal(&mut self.error_cursor)?;
            work.created_buffer_calls = work
                .created_buffer_calls
                .saturating_add(context.take_compute_buffer_creations());
            Ok(RenderReport {
                ticket,
                submission,
                work,
                submission_passes: submission_plan
                    .graph
                    .passes()
                    .iter()
                    .map(|pass| pass.id)
                    .collect(),
                targets,
                needs_fresh_extraction,
            })
        })();
        let report = rendered.as_ref().ok();
        self.resources.end_frame(
            context,
            owner,
            report
                .filter(|report| commit_empty || !report.targets.is_empty())
                .map(|report| &report.ticket),
            report
                .map(|report| &report.ticket)
                .or(retired_submission.as_ref()),
        );
        if rendered.is_err() {
            self.passes.abort_frame();
            for (_, output) in &images {
                output.0.discard();
            }
        }
        if rendered.as_ref().is_err_and(invalidates_gpu_caches) {
            self.discard_caches();
        }
        drop(active_jobs);
        drop(views);
        let output = rendered.map(|report| RenderFrameOutput { report, images });
        Ok((Some(output), acquired))
    }

    fn inspect_requirements<'a>(
        &self,
        world: &World,
        inputs: impl Iterator<Item = &'a RenderInput>,
    ) -> HashMap<RenderTarget, FrameRequirements> {
        inputs
            .map(|input| {
                (
                    input.packet().target().logical_id(),
                    FrameRequirements::inspect(world, input, &self.context, &self.passes),
                )
            })
            .collect()
    }
    fn resolve_frame_image_order<'a>(
        &mut self,
        world: &World,
        packets: impl Iterator<Item = &'a RenderFramePacket> + Clone,
        requirements: &HashMap<RenderTarget, FrameRequirements>,
    ) -> Result<Option<FrameImageOrder>, WgpuRenderError> {
        let mut reads = Vec::new();
        for frame in packets.clone() {
            let consumer = frame.target().logical_id();
            self.passes.frame_image_reads(
                world,
                frame,
                &self.context,
                &requirements[&consumer].shared_consumers,
                |producer| {
                    let dependency = RenderTargetDependency { producer, consumer };
                    if !reads.contains(&dependency) {
                        reads.push(dependency);
                    }
                },
            )?;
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

fn record_graph_nodes<'a>(
    context: &mut RenderPassContext<'a>,
    nodes: &'a [CompiledPass<FrameNode>],
    mut record: impl FnMut(
        &mut RenderPassContext<'a>,
        &'a CompiledPass<FrameNode>,
    ) -> Result<(), WgpuRenderError>,
) -> Result<(), WgpuRenderError> {
    let mut record_nodes = |context: &mut RenderPassContext<'a>,
                            nodes: &'a [CompiledPass<FrameNode>]| {
        for node in nodes {
            context.record_profiled(
                #[cfg(feature = "timestamp-support")]
                GpuScopeKind::Pass(node.id),
                |context| record(context, node),
            )?;
        }
        Ok::<(), WgpuRenderError>(())
    };
    context.record_profiled(
        #[cfg(feature = "timestamp-support")]
        GpuScopeKind::Target(context.frame.target().logical_id()),
        |context| {
            #[cfg(feature = "timestamp-support")]
            {
                // The compiled graph can return to a view later in the same target.
                // Group contiguous nodes so the trace follows actual encoder order.
                for nodes in nodes.chunk_by(|a, b| scope_view(a.node) == scope_view(b.node)) {
                    if let Some(view) = scope_view(nodes[0].node) {
                        let id = context.frame.views()[view].id;
                        context.record_profiled(GpuScopeKind::View(id), |context| {
                            record_nodes(context, nodes)
                        })?;
                    } else {
                        record_nodes(context, nodes)?;
                    }
                }
                Ok(())
            }
            #[cfg(not(feature = "timestamp-support"))]
            record_nodes(context, nodes)
        },
    )
}

#[cfg(feature = "timestamp-support")]
fn scope_view(node: FrameNode) -> Option<usize> {
    match node {
        FrameNode::Clear(view) | FrameNode::Effect { view, .. } => view,
        FrameNode::View { view, .. } | FrameNode::ViewOverlay { view, .. } => Some(view),
        FrameNode::PostProcess { view, .. } => view,
        FrameNode::ClearTransparent | FrameNode::BlitScene | FrameNode::Overlay(_) => None,
    }
}

fn invalidates_gpu_caches(error: &WgpuRenderError) -> bool {
    matches!(
        error,
        WgpuRenderError::Device(_)
            | WgpuRenderError::DeviceLost
            | WgpuRenderError::DeviceUnavailable
    )
}

type FrameImageOrder = Vec<(usize, Vec<RenderImagePacket>)>;

fn retry_jobs<'a, 'view>(
    world: &World,
    jobs: &[(&'a RenderInput, Option<JobTarget<'view>>)],
    selected_images: &HashSet<Handle<RenderImage2d>>,
    needs_fresh_extraction: &mut HashSet<RenderTarget>,
) -> Vec<(&'a RenderInput, Option<JobTarget<'view>>)> {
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
    NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .ok()
        .and_then(NonZeroU64::new)
        .ok_or(WgpuRenderError::Capacity("render presentation IDs"))
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/renderer.rs"]
mod tests;

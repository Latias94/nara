mod residency;
mod targets;
mod telemetry;
pub use residency::RenderMemoryPressure;
use residency::{PressureScope, PressureState};
mod record;
pub use submit::ExtractedPipelinedFrame;
#[cfg(not(target_family = "wasm"))]
pub type ThreadPasses = Box<dyn FnOnce() -> RenderPassRegistry + Send>;

mod submit;
mod validate;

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

use super::debug::{self, GpuScopeKind, ScopeContext, ScopeParts};
#[cfg(feature = "timestamp-support")]
use super::timing::{self, CounterRecording, GpuCounterPool, GpuScopeTimings, TimestampRecording};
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
    /// Hosts may tie the view wrapper to the borrow of the acquired target.
    type View<'a>
    where
        Self: 'a;

    fn format(&self) -> wgpu::TextureFormat;
    fn create_view(&self) -> Self::View<'_>;
    /// Borrow the raw view for recording this frame. The reference borrows the
    /// wrapper, but an owned clone of the WGPU handle has no such lifetime.
    /// Callers must release all clones before presenting or discarding the frame
    /// and before reconfiguring or releasing its surface. Retaining a clone
    /// beyond any of these events violates the presentation contract.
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
        = HashMap<WindowId, (Extent2d, wgpu::TextureFormat, F::View<'a>)>
    where
        Self: 'a;

    fn create_views(&self) -> Self::Views<'_> {
        self.iter()
            .map(|(id, extent, frame)| (*id, (*extent, frame.format(), frame.create_view())))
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
            .get(&window)
            .map(|(extent, format, view)| RenderTargetView {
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

type PrewarmSlice<'a, 'b> = (
    Option<PrewarmBudget<'a>>,
    &'b mut Option<crate::gpu::PsoPrewarmReport>,
);
type SelectedImages<'a> = Option<&'a HashSet<Handle<RenderImage2d>>>;

/// Result of a deferred-acquire frame submission driven by a presentation host.
pub struct DesktopSubmission<F, T = RenderFrameOutput> {
    pub output: Option<Result<T, WgpuRenderError>>,
    pub acquired: Vec<(WindowId, Extent2d, F)>,
    pub prewarm: Option<crate::gpu::PsoPrewarmReport>,
}

/// Immutable view packet and captured stock camera settings for one destination.
#[derive(Clone)]
pub struct RenderInput {
    pub(in crate::gpu) compact_bloom: HashSet<usize>,
    pub(in crate::gpu) grading: HashMap<usize, super::CompositeInvocation>,
    pub(in crate::gpu) fusion: HashMap<usize, super::CompositeFusionPlan>,
    resolution_request: crate::ViewResolutionRequest,
    #[cfg(feature = "gpu-resource-stats")]
    frame_key: Option<nara_telemetry::FrameKey>,
    packet: RenderFramePacket,
    clear: Color,
    #[cfg(not(target_family = "wasm"))]
    external_retry: super::external_upscaler::ExternalRetryBatch,
    explicit_plans: HashSet<crate::RenderViewId>,
    plans: HashMap<crate::RenderViewId, super::ResolvedViewPlan>,
    cameras: Vec<CameraPostProcess>,
    routes: Vec<crate::ViewPipelineId>,
    scoped: HashMap<crate::ViewPipelineId, RenderFramePacket>,
}

// Capture and window attachments follow the same dense packet order. Keep the first
// supplied attachment for each window, including when the host sends duplicates.
fn window_slots<'a, T>(
    frame: &RenderFrame,
    windows: &'a [T],
    id: impl Fn(&T) -> WindowId,
) -> Vec<Option<&'a T>> {
    let mut slots = vec![None; frame.packets().len()];
    for window in windows {
        if let Some(index) = frame.packet_index(RenderTarget::Window(id(window))) {
            slots[index].get_or_insert(window);
        }
    }
    slots
}

/// The host freezes one density for the primary window and its optional main image.
#[derive(nara_ecs::Resource, Default, Clone, Copy)]
pub struct HostResolution {
    pub primary: Option<WindowId>,
    pub main_image: Option<Handle<RenderImage2d>>,
    pub density: Option<(f32, f32)>,
}
impl HostResolution {
    fn capture(world: &World, packet: &RenderFramePacket) -> crate::ViewResolutionRequest {
        use crate::ViewTargetRole::*;
        let settings = world.get_resource::<Self>().copied().unwrap_or_default();
        let role = if packet.world_canvas().is_some() {
            ManualCanvas
        } else {
            match packet.target() {
                RenderFrameTarget::Window(w)
                    if w.id == settings.primary.unwrap_or(WindowId::PRIMARY) =>
                {
                    PrimaryWindow
                }
                RenderFrameTarget::Image(i)
                    if Some(i.image()) == settings.main_image
                        || packet.presentation_window().is_some() =>
                {
                    MainImage
                }
                _ => Auxiliary,
            }
        };
        let (requested_scale, maximum_scale) = settings
            .density
            .filter(|_| {
                matches!(role, PrimaryWindow | MainImage)
                    || (role == Auxiliary
                        && packet.post_process_mode() == PostProcessMode::ReconstructOnly)
            })
            .unwrap_or((1., 1.));
        crate::ViewResolutionRequest {
            role,
            requested_scale,
            maximum_scale,
        }
    }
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
        if let RenderFrameTarget::Image(image) = packet.target()
            && packet.image_registration().is_none()
        {
            *packet.image_registration_mut() = world
                .get_resource::<crate::RenderImageTargets>()
                .and_then(|r| r.registration(image));
        }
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
            #[cfg(feature = "gpu-resource-stats")]
            frame_key: record::capture_key(world, &packet),
            compact_bloom: HashSet::new(),
            grading: HashMap::new(),
            fusion: HashMap::new(),
            resolution_request: HostResolution::capture(world, &packet),
            #[cfg(not(target_family = "wasm"))]
            external_retry: Default::default(),
            explicit_plans: HashSet::new(),
            plans: HashMap::new(),
            routes: Vec::new(),
            scoped: HashMap::new(),
            packet,
            clear,
            cameras,
        }
    }

    pub fn composite_plans(&self) -> impl Iterator<Item = &super::CompositeFusionPlan> {
        self.fusion.values()
    }
    pub fn resolution_request(&self) -> crate::ViewResolutionRequest {
        self.resolution_request
    }
    pub fn with_resolution_request(mut self, request: crate::ViewResolutionRequest) -> Self {
        if self.packet.world_canvas().is_none() {
            self.resolution_request = request;
        }
        self
    }
    /// Attach admission results to this capture before graph compilation.
    pub fn with_view_plan(
        mut self,
        id: crate::RenderViewId,
        plan: super::ResolvedViewPlan,
    ) -> Result<Self, WgpuRenderError> {
        let r = plan.resolution;
        let display = crate::ImageRegion::new(r.display_rect, r.display_allocation);
        let render = crate::ImageRegion::new(r.render_rect, r.render_allocation);
        if display
            .zip(render)
            .and_then(|(d, r)| crate::ViewResolution::new(d, r))
            .is_none()
            || display.is_some_and(|d| super::RegionUniform::try_from(d).is_err())
            || render.is_some_and(|r| super::RegionUniform::try_from(r).is_err())
            || (plan.reconstruction == super::ReconstructionMode::Identity && display != render)
            || plan.transaction.is_some_and(|t| {
                t.view().view_id != id
                    || t.view().source != self.packet.source_generation()
                    || t.view().target != self.packet.temporal_target()
            })
            || plan.sampling.current.resolution != r
            || !self
                .packet
                .views()
                .iter()
                .any(|v| v.id == id && v.viewport == r.display_rect)
        {
            return Err(WgpuRenderError::InvalidTarget("invalid admitted view plan"));
        }
        self.explicit_plans.insert(id);
        self.plans.insert(id, plan);
        Ok(self)
    }
    pub fn view_plan(&self, id: crate::RenderViewId) -> Option<super::ResolvedViewPlan> {
        self.plans
            .get(&id)
            .copied()
            .or_else(|| super::native_view_plan(&self.packet, id))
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

enum TargetPlan {
    Graph(Arc<FramePlan>),
    Producer(super::ImageProducerPlan),
}
impl TargetPlan {
    fn graph(&self) -> Option<&FramePlan> {
        match self {
            Self::Graph(graph) => Some(graph),
            Self::Producer(_) => None,
        }
    }
}

struct SubmissionRecording<'a> {
    parallel: bool,
    extra: Vec<wgpu::CommandBuffer>,
    parallel_encoders: u32,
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
        if grouped && !self.parallel {
            return debug::record_scope(self, GpuScopeKind::Frame, record);
        }
        record(self)
    }

    fn record_pass<R>(
        &mut self,
        id: crate::graph::PassId,
        record: impl FnOnce(&mut Self) -> R,
    ) -> R {
        debug::record_scope(self, GpuScopeKind::Pass(id), record)
    }
}

impl ScopeContext for SubmissionRecording<'_> {
    fn scope_parts(&mut self) -> ScopeParts<'_> {
        ScopeParts {
            encoder: self.encoder,
            #[cfg(feature = "timestamp-support")]
            timing: self.timing.as_deref_mut(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Publication {
    Recorded,
    AwaitingPresentation,
    Published,
    Rejected,
}

struct TargetReport {
    #[cfg(feature = "gpu-resource-stats")]
    frame_key: Option<nara_telemetry::FrameKey>,
    packet: RenderFramePacket,
    publication: Publication,
    image_output: Option<usize>,
    views: usize,
    world_instances: usize,
    ui_draws: usize,
    draw_calls: usize,
    passes: Arc<[crate::graph::PassId]>,
    inspection: Arc<super::RenderGraphInspection>,
    shared_outputs: Arc<[&'static str]>,
}

/// Facts returned after successfully submitting the frame.
pub struct RenderReport {
    owner: Arc<()>,
    world: nara_ecs::bevy_ecs::world::WorldId,
    revision: u64,
    submitted: crate::gpu::SubmissionTicket,
    bindings: Option<Vec<(RenderImagePacket, WgpuImageOutput)>>,
    #[cfg(feature = "gpu-resource-stats")]
    telemetry_owner: u64,
    #[cfg(feature = "gpu-resource-stats")]
    pub frame_key: Option<nara_telemetry::FrameKey>,
    pub ticket: GpuSubmission,
    /// Raw index for callers performing explicit native diagnostics. The engine tracks `ticket`.
    pub submission: Option<wgpu::SubmissionIndex>,
    pub work: WgpuNativeWorkStats,
    /// Effective recording mode for this submission, including threshold fallbacks.
    pub threading_status: RenderThreadingStatus,
    submission_passes: Vec<crate::graph::PassId>,
    targets: Vec<TargetReport>,
    target_indices: HashMap<RenderTarget, usize>,
    pub needs_fresh_extraction: HashSet<RenderTarget>,
}

impl RenderReport {
    /// Renderer owner identity that produced this submission report.
    #[cfg(feature = "gpu-resource-stats")]
    pub fn telemetry_owner(&self) -> u64 {
        self.telemetry_owner
    }

    /// Complete allocation and upload evidence, when instrumentation was compiled in.
    pub fn resource_work(&self) -> Option<&WgpuNativeWorkStats> {
        cfg!(feature = "gpu-resource-stats").then_some(&self.work)
    }

    /// Passes recorded once, in encoder order, before all destination passes.
    pub fn submission_passes(&self) -> &[crate::graph::PassId] {
        &self.submission_passes
    }

    /// Whether recording succeeded, including subsequently rejected destinations.
    pub fn includes_target(&self, target: RenderFrameTarget) -> bool {
        self.target(target).is_some()
    }

    /// True only after image publication or a successful host presentation transaction.
    pub fn published(&self, target: RenderFrameTarget) -> bool {
        self.target(target)
            .is_some_and(|t| t.publication == Publication::Published)
    }

    /// A window submission still awaiting native confirmation and presentation hooks.
    pub fn awaiting_presentation(&self, target: RenderFrameTarget) -> bool {
        self.target(target)
            .is_some_and(|t| t.publication == Publication::AwaitingPresentation)
    }

    pub fn recorded_packet(&self, target: RenderFrameTarget) -> Option<&RenderFramePacket> {
        Some(&self.target(target)?.packet)
    }

    /// A packet approved for presentation or already published.
    pub fn presented_packet(&self, target: RenderFrameTarget) -> Option<&RenderFramePacket> {
        let recorded = self.target(target)?;
        matches!(
            recorded.publication,
            Publication::AwaitingPresentation | Publication::Published
        )
        .then_some(&recorded.packet)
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

    /// Actual UI commands recorded for this destination, excluding fullscreen passes.
    pub fn ui_draws(&self, target: RenderFrameTarget) -> usize {
        self.target(target).map_or(0, |report| report.ui_draws)
    }

    /// Returns the draw commands reported by the passes of this destination.
    pub fn draw_calls(&self, target: RenderFrameTarget) -> usize {
        self.target(target).map_or(0, |report| report.draw_calls)
    }

    /// The compiled attachment lifetimes and execution order for a submitted target.
    pub fn graph_inspection(
        &self,
        target: RenderFrameTarget,
    ) -> Option<&super::RenderGraphInspection> {
        Some(&self.target(target)?.inspection)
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
        let index = self.target_indices.get(&target.logical_id())?;
        let report = &self.targets[*index];
        (report.packet.target() == target).then_some(report)
    }
}

/// Outputs produced together by one GPU submission, in target dependency order.
pub struct RenderFrameOutput {
    pub report: RenderReport,
    pub images: Vec<(RenderImagePacket, WgpuImageOutput)>,
}

use nara_core::MemoryPressureLevel;

#[cfg(feature = "gpu-resource-stats")]
use super::telemetry::profile;
#[cfg(feature = "gpu-resource-stats")]
use nara_render_settings::MaterialSubmissionStats;
pub use nara_render_settings::RenderMemoryBudget;
use nara_render_settings::{RenderThreadingFallback, RenderThreadingMode, RenderThreadingStatus};
#[cfg(feature = "gpu-resource-stats")]
type MaterialStatsProvider =
    fn(&dyn std::any::Any, RenderTarget, crate::RenderViewId) -> Option<MaterialSubmissionStats>;

/// CPU-side registrations and policy surviving a device replacement.
pub struct RendererRecovery {
    passes: RenderPassRegistry,
    pressure_override: MemoryPressureLevel,
    pressure: PressureState,
    idle_budget_override: Option<u64>,
    #[cfg(feature = "gpu-resource-stats")]
    material_provider: Option<MaterialStatsProvider>,
}
impl RendererRecovery {
    pub fn passes(&self) -> &RenderPassRegistry {
        &self.passes
    }
    pub fn install(self, context: GpuContext) -> Renderer {
        let mut renderer = Renderer::new(context);
        renderer.pressure_override = self.pressure_override;
        renderer.pressure = self.pressure;
        renderer.idle_budget_override = self.idle_budget_override;
        renderer.passes = self.passes;
        #[cfg(feature = "gpu-resource-stats")]
        {
            renderer.material_provider = self.material_provider;
        }
        renderer
    }
}

/// Executes ordered scene views, compositing, and overlays into window or image targets.
pub struct Renderer<P = RenderPassRegistry> {
    identity: Arc<()>,
    pass_revision: u64,
    extraction: Option<NonZeroU64>,
    unpublished: Option<(crate::gpu::SubmissionTicket, Vec<RenderFramePacket>)>,
    #[cfg(feature = "gpu-resource-stats")]
    material_provider: Option<MaterialStatsProvider>,
    #[cfg(feature = "gpu-resource-stats")]
    mesh_view: Option<(RenderTarget, crate::RenderViewId)>,
    #[cfg(feature = "gpu-resource-stats")]
    material_submission: MaterialSubmissionStats,
    #[cfg(feature = "gpu-resource-stats")]
    threading_status: RenderThreadingStatus,
    #[cfg(feature = "gpu-resource-stats")]
    telemetry_owner: u64,
    #[cfg(feature = "timestamp-support")]
    timestamp_policy: bool,
    context: GpuContext,
    native_work: Option<(super::SubmissionTicket, WgpuNativeWorkStats)>,
    #[cfg(feature = "timestamp-support")]
    timing: Option<super::GpuTimestampProfiler>,
    #[cfg(all(feature = "timestamp-support", feature = "gpu-resource-stats"))]
    timing_error: Option<timing::TimestampError>,
    #[cfg(feature = "timestamp-support")]
    counters: Option<GpuCounterPool>,
    error_cursor: u64,
    resources: GpuFrameResources,
    memory_budget: RenderMemoryBudget,
    pressure_override: MemoryPressureLevel,
    pressure: PressureState,
    idle_budget_override: Option<u64>,
    canvas: CanvasPipelines,
    post_process: SceneComposite,
    plans: validate::FramePlanCache<FrameDeclaration, FramePlan>,
    passes: P,
}

#[cfg(not(target_family = "wasm"))]
impl<P> Renderer<P> {
    fn map_passes<Q>(self, convert: impl FnOnce(P) -> Q) -> Renderer<Q> {
        Renderer {
            identity: self.identity,
            pass_revision: self.pass_revision,
            extraction: self.extraction,
            unpublished: self.unpublished,
            #[cfg(feature = "gpu-resource-stats")]
            material_provider: self.material_provider,
            #[cfg(feature = "gpu-resource-stats")]
            mesh_view: self.mesh_view,
            #[cfg(feature = "gpu-resource-stats")]
            material_submission: self.material_submission,
            #[cfg(feature = "gpu-resource-stats")]
            threading_status: self.threading_status,
            #[cfg(feature = "gpu-resource-stats")]
            telemetry_owner: self.telemetry_owner,
            #[cfg(feature = "timestamp-support")]
            timestamp_policy: self.timestamp_policy,
            context: self.context,
            native_work: self.native_work,
            #[cfg(feature = "timestamp-support")]
            timing: self.timing,
            #[cfg(all(feature = "timestamp-support", feature = "gpu-resource-stats"))]
            timing_error: self.timing_error,
            #[cfg(feature = "timestamp-support")]
            counters: self.counters,
            error_cursor: self.error_cursor,
            resources: self.resources,
            memory_budget: self.memory_budget,
            pressure_override: self.pressure_override,
            pressure: self.pressure,
            idle_budget_override: self.idle_budget_override,
            canvas: self.canvas,
            post_process: self.post_process,
            plans: self.plans,
            passes: convert(self.passes),
        }
    }
}
#[cfg(not(target_family = "wasm"))]
impl Renderer<ThreadPasses> {
    pub fn unpack(self) -> Renderer {
        self.map_passes(|passes| passes())
    }
}
#[cfg(not(target_family = "wasm"))]
impl Renderer {
    pub fn into_thread_renderer(self) -> Renderer<ThreadPasses> {
        self.map_passes(RenderPassRegistry::into_thread_passes)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmissionFeedback {
    Pending,
    Unavailable,
    Ready(
        nara_render_settings::ResolutionTimingSource,
        std::time::Duration,
    ),
}
#[cfg(feature = "gpu-resource-stats")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuWorkHealth {
    pub pressure: MemoryPressureLevel,
    pub epoch: u64,
    pub submissions: usize,
    pub maps: usize,
    pub completed_serial: u64,
}
impl Renderer {
    pub fn new(context: GpuContext) -> Self {
        Self::initialize(context, true)
    }

    /// Moves warmed caches and passes to the worker. The vacant host slot retains
    /// the device identity without allocating a second set of GPU timing resources.
    pub fn take_for_handoff(&mut self) -> Self {
        let vacant = Self::initialize(self.context.clone(), false);
        std::mem::replace(self, vacant)
    }

    fn initialize(context: GpuContext, _active: bool) -> Self {
        let resources = GpuFrameResources::new(&context);
        #[cfg(feature = "timestamp-support")]
        let timestamp_policy = _active && super::device::timestamp_policy_enabled();
        #[cfg(feature = "timestamp-support")]
        let timing = super::GpuTimestampProfiler::try_new(&context, timestamp_policy);
        #[cfg(feature = "gpu-resource-stats")]
        static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);
        Self {
            identity: Arc::new(()),
            pass_revision: 0,
            extraction: None,
            unpublished: None,
            #[cfg(all(feature = "timestamp-support", feature = "gpu-resource-stats"))]
            timing_error: timing.as_ref().err().copied(),
            #[cfg(feature = "timestamp-support")]
            timestamp_policy,
            #[cfg(feature = "gpu-resource-stats")]
            telemetry_owner: if _active {
                NEXT_OWNER.fetch_add(1, Ordering::Relaxed)
            } else {
                0
            },
            #[cfg(feature = "timestamp-support")]
            timing: timing.ok(),
            #[cfg(feature = "timestamp-support")]
            counters: None,
            context,
            native_work: None,
            #[cfg(feature = "gpu-resource-stats")]
            material_provider: None,
            #[cfg(feature = "gpu-resource-stats")]
            mesh_view: None,
            #[cfg(feature = "gpu-resource-stats")]
            material_submission: MaterialSubmissionStats::default(),
            #[cfg(feature = "gpu-resource-stats")]
            threading_status: RenderThreadingStatus::default(),
            error_cursor: 0,
            resources,
            memory_budget: RenderMemoryBudget::for_target(),
            pressure_override: MemoryPressureLevel::Nominal,
            pressure: Default::default(),
            idle_budget_override: None,
            canvas: CanvasPipelines::default(),
            post_process: SceneComposite::default(),
            plans: validate::FramePlanCache::default(),
            passes: RenderPassRegistry::default(),
        }
    }

    pub fn context(&self) -> &GpuContext {
        &self.context
    }

    /// Retain host and game policy across a device epoch, never the old GPU caches.
    pub fn replace_lost_device(&mut self, context: GpuContext) {
        let vacant = Self::initialize(self.context.clone(), false);
        *self = std::mem::replace(self, vacant)
            .into_recovery()
            .install(context);
    }
    pub fn into_recovery(mut self) -> RendererRecovery {
        self.cancel_extraction();
        RendererRecovery {
            pressure_override: self.pressure_override,
            pressure: std::mem::take(&mut self.pressure),
            idle_budget_override: self.idle_budget_override,
            #[cfg(feature = "gpu-resource-stats")]
            material_provider: self.material_provider,
            passes: self.retire_lost(),
        }
    }

    pub fn passes(&self) -> &RenderPassRegistry {
        &self.passes
    }

    // A mutable borrow permits wholesale replacement as well as individual edits.
    pub fn passes_mut(&mut self) -> &mut RenderPassRegistry {
        self.cancel_extraction();
        self.pass_revision = self.pass_revision.wrapping_add(1);
        &mut self.passes
    }

    /// Releases a named world field. GPU submissions retain their leases through completion.
    pub fn retire_submission_field(&mut self, key: GraphResourceKey) -> bool {
        self.resources.submission_fields.retire(key)
    }

    /// Installs pending plugin registrations in order. Conflicts leave both registries intact.
    pub fn adopt_passes(&mut self, world: &mut World) -> Result<(), WgpuRenderError> {
        if let Some(mut pending) = world.get_non_send_mut::<RenderPassRegistry>() {
            self.passes_mut().append(&mut pending)?;
            world.remove_non_send::<RenderPassRegistry>();
        }
        Ok(())
    }

    pub fn check_errors(&mut self) -> Result<(), WgpuRenderError> {
        self.poll_gpu().map(|_| ())
    }

    /// Services completion callbacks and returns any recorded device error without waiting.
    pub fn poll_gpu(&mut self) -> Result<wgpu::PollStatus, WgpuRenderError> {
        self.poll_gpu_inner().map(|(status, _)| status)
    }

    /// Services completion callbacks and, on adapters with deferred timestamp resolves
    /// (such as Apple Silicon Metal), waits up to `timeout` for pending resolve blits so
    /// synchronous callers (offscreen runners, tests) can observe timings immediately while
    /// keeping [`Self::poll_gpu`] strictly non-blocking.
    #[cfg(not(target_family = "wasm"))]
    pub fn wait_for_pending_timings(
        &mut self,
        timeout: std::time::Duration,
    ) -> Result<(), WgpuRenderError> {
        let (_, resolve_index) = self.poll_gpu_inner()?;
        if let Some(index) = resolve_index {
            super::poll_gpu(&self.context, Some(index), timeout)?;
            self.poll_gpu()?;
        }
        Ok(())
    }

    fn poll_gpu_inner(
        &mut self,
    ) -> Result<(wgpu::PollStatus, Option<wgpu::SubmissionIndex>), WgpuRenderError> {
        let result = (|| {
            let owner = self.context.owner()?;
            let status = self.context.poll_owned(&owner)?;
            for entry in self.passes.producers.values_mut() {
                entry.settle();
            }
            self.resources.submission_fields.settle();
            self.resources.images.settle_retired(&self.context);
            self.resources.settle_views(&mut self.passes, false, false);
            if self.resources.settle_in_flight_history() {
                self.context.collect(&owner)?;
            }
            self.context.check_signal(&mut self.error_cursor)?;
            #[cfg(feature = "timestamp-support")]
            let resolve_index = {
                let epoch = self.context.epoch();
                let index = self
                    .timing
                    .as_mut()
                    .and_then(|timing| timing.collect_with_context(&self.context, &owner));
                if let Some(counters) = &mut self.counters {
                    counters.collect(epoch);
                }
                index
            };
            #[cfg(not(feature = "timestamp-support"))]
            let resolve_index = None;
            Ok((status, resolve_index))
        })();
        if result.as_ref().is_err_and(invalidates_gpu_caches) {
            self.discard_caches();
        }
        result
    }

    fn discard_caches(&mut self) {
        // Recoverable device errors clear view caches. Confirmed fields belong to the live epoch.
        let lost = self.context.callbacks().check_live().is_err();
        if lost {
            self.resources.submission_fields = Default::default();
        }
        self.resources.discard_caches();
        self.resources.settle_views(&mut self.passes, true, lost);
        self.canvas = CanvasPipelines::default();
        self.post_process = SceneComposite::default();
        self.passes.clear_caches(self.context.epoch());
        #[cfg(feature = "timestamp-support")]
        {
            self.timing = None;
            self.counters = None;
        }
    }

    /// Clears cached GPU state, retires renderer resources on the worker, and returns the passes.
    pub fn retire_lost(mut self) -> RenderPassRegistry {
        self.resources.settle_views(&mut self.passes, true, true);
        self.passes.clear_caches(self.context.epoch());
        let passes = std::mem::take(&mut self.passes);
        let resources = (self.resources, self.canvas, self.post_process);
        #[cfg(feature = "timestamp-support")]
        let resources = (resources, self.timing, self.counters);
        self.context.retire_on_worker(resources);
        passes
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

#[cfg(all(test, not(target_family = "wasm")))]
use submit::{finish_pre_record_error, retry_jobs};
#[cfg(all(test, not(target_family = "wasm")))]
use validate::{FramePlanCache, PLAN_CACHE_MIN_CAPACITY};

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/renderer.rs"]
mod tests;

/// Native GPU jobs move between the host and its recording thread.
#[cfg(not(target_family = "wasm"))]
pub trait MaybeSend: Send {}
#[cfg(target_family = "wasm")]
pub trait MaybeSend {}
#[cfg(not(target_family = "wasm"))]
impl<T: Send + ?Sized> MaybeSend for T {}
#[cfg(target_family = "wasm")]
impl<T: ?Sized> MaybeSend for T {}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn renderer_is_send() {
    fn assert_renderer_send<T: Send>() {}
    assert_renderer_send::<Renderer<ThreadPasses>>();
    assert_renderer_send::<ExtractedPipelinedFrame>();
}

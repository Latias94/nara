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
    #[cfg(feature = "gpu-resource-stats")]
    frame_key: Option<nara_telemetry::FrameKey>,
    packet: RenderFramePacket,
    clear: Color,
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
            routes: Vec::new(),
            scoped: HashMap::new(),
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
    pub submission: wgpu::SubmissionIndex,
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

/// Optional game pressure floor, independent of platform warnings and suspension.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, nara_ecs::Resource)]
pub struct RenderMemoryPressure(pub nara_core::MemoryPressureLevel);

use nara_core::MemoryPressureLevel;

// Extraction borrows the world immutably. Keep the observed platform pressure
// local to this renderer call, including nested extractions and early returns.
thread_local! {
    static EXTRACTION_PRESSURE: std::cell::Cell<Option<(nara_ecs::bevy_ecs::world::WorldId, MemoryPressureLevel)>> = const { std::cell::Cell::new(None) };
}
struct PressureScope(Option<(nara_ecs::bevy_ecs::world::WorldId, MemoryPressureLevel)>);
impl Drop for PressureScope {
    fn drop(&mut self) {
        EXTRACTION_PRESSURE.set(self.0);
    }
}
impl RenderMemoryPressure {
    /// World and particle budgets for this extraction, including platform pressure.
    pub fn budget(world: &World) -> RenderMemoryBudget {
        let pressure = EXTRACTION_PRESSURE
            .get()
            .filter(|(id, _)| *id == world.id())
            .map_or_else(
                || world.get_resource::<Self>().copied().unwrap_or_default().0,
                |(_, level)| level,
            );
        RenderMemoryBudget::effective(world).effective_for_pressure(pressure)
    }
}

#[derive(Default)]
struct PressureState {
    suspended: bool,
    world: Option<nara_ecs::bevy_ecs::world::WorldId>,
    serial: u64,
    service: Option<(
        nara_window::MemoryPressureLevel,
        nara_ecs::bevy_ecs::change_detection::Tick,
    )>,
    platform: MemoryPressureLevel,
    effective: MemoryPressureLevel,
}

fn map_pressure(level: nara_window::MemoryPressureLevel) -> MemoryPressureLevel {
    use nara_window::MemoryPressureLevel as Platform;
    match level {
        Platform::Normal => MemoryPressureLevel::Nominal,
        Platform::Warning => MemoryPressureLevel::Elevated,
        Platform::Critical => MemoryPressureLevel::Critical,
    }
}
impl PressureState {
    fn observe(&mut self, world: &World, fallback: MemoryPressureLevel) -> MemoryPressureLevel {
        use nara_window::{ApplicationPhase, LifecycleStateMachine, PlatformServiceState};
        if self.world != Some(world.id()) {
            *self = Self {
                world: Some(world.id()),
                suspended: self.suspended,
                ..Default::default()
            };
        }
        let machine = world.get_resource::<LifecycleStateMachine>();
        let state = world.get_resource::<PlatformServiceState>();
        let service = state
            .zip(world.get_resource_change_ticks::<PlatformServiceState>())
            .map(|(s, t)| (s.memory_pressure, t.changed));
        let (serial, level, peak) = machine
            .map(|m| m.cache_trims_since(self.serial))
            .unwrap_or_default();
        // A newly committed event wins over a stale frame-ingress mirror. Once consumed,
        // an independent subsequent service write can override it in either direction.
        if self.serial != serial && level.is_some() {
            self.platform = map_pressure(level.unwrap_or_default());
        } else if service != self.service || serial == 0 {
            self.platform = map_pressure(service.map(|s| s.0).or(level).unwrap_or_default());
        }
        self.serial = serial;
        self.service = service;
        self.effective = if self.suspended
            || machine.is_some_and(|m| {
                matches!(
                    m.application(),
                    ApplicationPhase::Suspended | ApplicationPhase::Background
                )
            })
            || state.is_some_and(|s| !s.is_foreground)
        {
            MemoryPressureLevel::Critical
        } else {
            self.platform.max(
                world
                    .get_resource::<RenderMemoryPressure>()
                    .map_or(fallback, |p| p.0),
            )
        };
        map_pressure(peak)
    }
}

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
    surface_pixels: HashMap<WindowId, u64>,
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
            surface_pixels: self.surface_pixels,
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
    #[cfg(feature = "gpu-resource-stats")]
    pub fn gpu_work_health(&self) -> GpuWorkHealth {
        let (submissions, maps, completed_serial) = self.context.callbacks().work_counts();
        GpuWorkHealth {
            pressure: self.effective_memory_pressure(),
            epoch: self.context.epoch().get(),
            submissions,
            maps,
            completed_serial,
        }
    }
    /// Read one ticket without consuming the timing export stream. Never substitute
    /// a queue estimate for a pending, dropped or failed timestamp query.
    pub fn submission_feedback(&self, submission: &GpuSubmission) -> SubmissionFeedback {
        use SubmissionFeedback::*;
        use nara_render_settings::ResolutionTimingSource;
        if self.context.is_lost() || submission.ticket().epoch != self.context.epoch() {
            return Unavailable;
        }
        match submission.status() {
            super::GpuWorkStatus::Pending => return Pending,
            super::GpuWorkStatus::Complete => {}
            _ => return Unavailable,
        }
        #[cfg(feature = "timestamp-support")]
        if let Some(profiler) = &self.timing {
            let ticket = submission.ticket();
            if let Some((sample, _)) = profiler.for_submission(ticket) {
                return Ready(ResolutionTimingSource::GpuTimestamp, sample.duration);
            }
            return if profiler.is_pending(ticket) {
                Pending
            } else {
                Unavailable
            };
        }
        submission
            .completion_latency()
            .filter(|t| !t.is_zero() && *t < std::time::Duration::from_millis(100))
            .map_or(Unavailable, |t| {
                Ready(ResolutionTimingSource::CompletionEstimate, t)
            })
    }
    /// Number of shader counter words shared by passes in one submission.
    #[cfg(feature = "timestamp-support")]
    pub const GPU_COUNTER_COUNT: usize = timing::GPU_COUNTER_COUNT;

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
            surface_pixels: HashMap::new(),
            canvas: CanvasPipelines::default(),
            post_process: SceneComposite::default(),
            plans: validate::FramePlanCache::default(),
            passes: RenderPassRegistry::default(),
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

    /// Sets the current GPU memory pressure level (`Elevated` adds +1 mip bias; `Critical`
    /// clamps unpinned textures toward their tail). Overridden by [`RenderMemoryPressure`] when
    /// present in the ECS [`World`].
    pub fn set_memory_pressure(&mut self, pressure: nara_core::MemoryPressureLevel) {
        self.pressure_override = pressure;
        self.resources.set_pressure(pressure);
        self.refresh_memory_budget(None);
    }

    /// Apply host lifecycle changes even when there is no drawable surface.
    pub fn sync_memory_pressure(&mut self, world: &World, suspended: bool) {
        self.pressure.suspended = suspended;
        self.update_memory_pressure(world);
    }

    pub fn effective_memory_pressure(&self) -> MemoryPressureLevel {
        self.pressure.effective
    }

    pub fn effective_memory_budget(&self, world: &World) -> RenderMemoryBudget {
        self.idle_texture_cap()
            .apply(RenderMemoryBudget::effective(world))
    }
    pub fn idle_texture_cap(&self) -> nara_render_settings::IdleTextureCap {
        nara_render_settings::IdleTextureCap(self.idle_budget_override)
    }
    fn update_memory_pressure(&mut self, world: &World) {
        let peak = self.pressure.observe(world, self.pressure_override);
        let budget = self.effective_memory_budget(world);
        if peak > self.pressure.effective {
            self.apply_pressure(peak, budget);
        }
        self.apply_pressure(self.pressure.effective, budget);
    }

    fn apply_pressure(&mut self, pressure: MemoryPressureLevel, budget: RenderMemoryBudget) {
        self.resources.set_pressure(pressure);
        self.refresh_memory_budget(Some(&budget));
        self.passes
            .apply_overlay_budget(budget.max_total_ui_atlas_bytes, pressure);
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

    /// Returns sampled-image mip residency counters on this renderer.
    #[must_use]
    pub fn mip_residency_stats(&self) -> super::MipResidencyStats {
        self.resources.images.mip_residency_stats()
    }

    /// Submits an explicit mip residency demand to be applied on the next submission's pre-consumer
    /// migration step.
    pub fn submit_mip_demand(&mut self, demand: super::ImageMipDemand) {
        self.resources.images.submit_mip_demand(demand);
    }

    /// Submits a continuous quarter-mip residency demand (`floor(lod * 4.0)`).
    pub fn submit_mip_demand_quarter_mips(
        &mut self,
        hash: nara_asset::image::ImageContentHash,
        quarter_mips: u32,
        pinned: bool,
        priority: u32,
    ) {
        self.resources
            .images
            .submit_mip_demand_quarter_mips(hash, quarter_mips, pinned, priority);
    }

    /// Submits a coherent mip residency demand for a `D2Array` texture stack.
    pub fn submit_array_mip_demand(
        &mut self,
        layers: &[nara_asset::image::ImageAsset],
        desired_mip: u32,
        pinned: bool,
        priority: u32,
    ) {
        self.resources
            .images
            .submit_array_mip_demand(layers, desired_mip, pinned, priority);
    }

    /// Returns the currently resident base mip level for a cached sampled image.
    #[must_use]
    pub fn image_resident_base_mip(
        &self,
        hash: nara_asset::image::ImageContentHash,
    ) -> Option<u32> {
        self.resources.images.resident_base_mip(hash)
    }

    /// Returns the currently resident base mip level for a cached 2D image array.
    #[must_use]
    pub fn array_resident_base_mip(&self, layers: &[nara_asset::image::ImageAsset]) -> Option<u32> {
        self.resources.images.array_resident_base_mip(layers)
    }

    /// Returns the current physical revision for a cached sampled image.
    #[must_use]
    pub fn image_physical_revision(
        &self,
        hash: nara_asset::image::ImageContentHash,
    ) -> Option<super::PhysicalImageRevision> {
        self.resources.images.physical_revision(hash)
    }

    /// Returns the current physical [`super::GpuAllocationId`] for a cached sampled image.
    #[must_use]
    pub fn image_allocation_id(
        &self,
        hash: nara_asset::image::ImageContentHash,
    ) -> Option<super::GpuAllocationId> {
        self.resources.images.allocation_id(hash)
    }

    /// Estimated backing memory available for reuse in the transient and history pools.
    pub fn estimated_idle_texture_bytes(&self) -> u64 {
        self.resources.texture_residency().0
    }

    /// Sets the combined idle attachment budget, capping idle history at one quarter and
    /// giving the remaining headroom to transient targets.
    pub fn set_idle_texture_budget_bytes(&mut self, budget_bytes: u64) {
        if let Ok(owner) = self.context.owner() {
            let _ = self.context.collect(&owner);
        }
        self.idle_budget_override = Some(budget_bytes);
        self.refresh_memory_budget(None);
    }

    fn refresh_memory_budget(&mut self, budget: Option<&RenderMemoryBudget>) {
        let pixels = self.surface_pixels.values().copied().max().unwrap_or(0);
        let mut budget = budget.copied().unwrap_or(self.memory_budget);
        if let Some(cap) = self.idle_budget_override {
            budget.idle_texture_budget_bytes = budget.idle_texture_budget_bytes.min(cap);
        }
        self.resources.apply_budget(budget, pixels);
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

    #[cfg(feature = "gpu-resource-stats")]
    pub fn vram_ledger(&self) -> nara_telemetry::VramLedgerSnapshot {
        self.vram_ledger_with_residency(self.residency_snapshot(), 0)
    }

    /// Reuse a throttled allocator report while updating the pool totals every frame.
    #[cfg(feature = "gpu-resource-stats")]
    pub fn vram_ledger_with_residency(
        &self,
        residency: Option<super::GpuResidencySnapshot>,
        sample_age_frames: u32,
    ) -> nara_telemetry::VramLedgerSnapshot {
        use nara_telemetry::{Measurement::Measured, VramLedgerSnapshot};
        let (active, idle) = self.resources.textures.tracked_bytes();
        let images = self.resources.images.mip_residency_stats();
        let sampled = images
            .active_bytes
            .saturating_add(images.pending_upload_bytes)
            .saturating_add(images.pending_migration_bytes)
            .saturating_add(images.unretired_bytes);
        let ring = self.resources.uploads.active_bytes();
        // The device-wide mesh pool is repeated per view. Query one submitted
        // view, excluding old snapshots retained for other targets.
        let mesh = self
            .passes
            .view_renderer(crate::ViewPipelineId::RENDER_3D)
            .map_or(Some(0), |pass| {
                let key = self.mesh_view?;
                let mut telemetry = GpuTelemetry::default();
                pass.collect_telemetry(&mut telemetry, &mut RenderShaderErrors::default());
                telemetry
                    .gpu_driven_stats
                    .get(&key)
                    .map(|stats| stats.pool_bytes)
            });
        let total = [active, idle, sampled, ring, mesh.unwrap_or(0)]
            .into_iter()
            .fold(0u64, u64::saturating_add);
        let mut v = VramLedgerSnapshot {
            transient_targets: Measured(active),
            idle_pool: Measured(idle),
            sampled_images: Measured(sampled),
            mesh_pool: mesh.map(Measured).unwrap_or_default(),
            frame_ring: Measured(ring),
            nara_tracked_bytes: Measured(total),
            coverage: if mesh.is_some() {
                nara_telemetry::TrackingCoverage::Complete
            } else {
                nara_telemetry::TrackingCoverage::Partial
            },
            sample_age_frames,
            ..Default::default()
        };
        if let Some(r) = residency {
            v.allocator_active = Measured(r.active_bytes);
            v.allocator_reserved = Measured(r.reserved_bytes);
        }
        v
    }
    /// Register a read-only lookup on the host's concrete 3D view pass.
    /// Hosts with mesh rendering should install this before submitting profiled frames.
    #[cfg(feature = "gpu-resource-stats")]
    pub fn set_material_stats_provider(&mut self, provider: MaterialStatsProvider) {
        self.material_provider = Some(provider);
    }

    /// Capture CPU and resource state before another submission can replace it.
    /// The caller supplies its frame interval, excluding readback waits.
    #[cfg(feature = "gpu-resource-stats")]
    pub fn record_profile(
        &self,
        telemetry: &mut GpuTelemetry,
        report: &RenderReport,
        cpu_elapsed: std::time::Duration,
        label: Option<String>,
    ) -> Result<(), WgpuRenderError> {
        use nara_telemetry::{Measurement, ProfileSnapshotV1, SubmissionTicket};
        let raw = report.ticket.ticket();
        if report.telemetry_owner != self.telemetry_owner
            || self.native_work.map(|(id, _)| id) != Some(raw)
        {
            return Err(WgpuRenderError::InvalidTarget(
                "profile requires the renderer's current submission",
            ));
        }
        if telemetry.profile_owner != Some(self.telemetry_owner) {
            if telemetry.profile_owner.is_some() {
                telemetry.profiles = Default::default();
            }
            telemetry.profile_owner = Some(self.telemetry_owner);
        }
        telemetry.threading_status = self.threading_status;
        telemetry.material_submission = self.material_submission;
        let ticket = SubmissionTicket {
            epoch: raw.epoch.get(),
            serial: raw.serial,
        };
        let mut snapshot = ProfileSnapshotV1::new(ticket);
        snapshot.label = label;
        snapshot.cpu_total_ns =
            Measurement::Measured(cpu_elapsed.as_nanos().try_into().unwrap_or(u64::MAX));
        snapshot.threading = profile::threading(self.threading_status);
        snapshot.submission = profile::submission(self.material_submission);
        snapshot.vram = self.vram_ledger();
        telemetry.profiles.record_cpu(ticket, snapshot);
        self.resolve_profiles(telemetry);
        Ok(())
    }

    /// Check every pending ticket, including completions skipped by latest-only polling.
    #[cfg(feature = "gpu-resource-stats")]
    pub fn resolve_profiles(&self, telemetry: &mut GpuTelemetry) {
        if telemetry.profile_owner != Some(self.telemetry_owner) {
            return;
        }
        let history = &mut telemetry.profiles;
        for ticket in history.pending_tickets().collect::<Vec<_>>() {
            let raw = super::SubmissionTicket {
                epoch: self.context.epoch(),
                serial: ticket.serial,
            };
            let status = if raw.epoch.get() == ticket.epoch {
                self.timing_status(raw)
            } else {
                nara_telemetry::Measurement::Expired(nara_telemetry::ReasonCode::EpochReplaced)
            };
            if status.is_pending() {
                continue;
            }
            #[cfg(feature = "timestamp-support")]
            let passes = self
                .gpu_timings_for_submission(raw)
                .and_then(|(_, passes)| passes)
                .map(profile::passes)
                .unwrap_or_default();
            #[cfg(not(feature = "timestamp-support"))]
            let passes = Vec::new();
            history.record_gpu_status(ticket, status, passes);
        }
    }

    #[cfg(feature = "gpu-resource-stats")]
    pub fn timing_status(
        &self,
        ticket: super::SubmissionTicket,
    ) -> nara_telemetry::Measurement<u64> {
        #[cfg(feature = "timestamp-support")]
        {
            use nara_telemetry::{Measurement, ReasonCode};
            if let Some(error) = self.timing_error {
                error.measurement()
            } else if ticket.epoch != self.context.epoch() {
                Measurement::Expired(ReasonCode::EpochReplaced)
            } else if self.context.is_lost() {
                Measurement::Expired(ReasonCode::DeviceLost)
            } else {
                self.timing
                    .as_ref()
                    .map_or(Measurement::Expired(ReasonCode::DeviceLost), |p| {
                        p.status(ticket)
                    })
            }
        }
        #[cfg(not(feature = "timestamp-support"))]
        {
            let _ = ticket;
            nara_telemetry::Measurement::Disabled
        }
    }
    #[cfg(feature = "gpu-resource-stats")]
    pub fn publish_submission(&self, _world: &mut World, _report: &RenderReport, _capture: bool) {
        nara_app::with_telemetry!({
            use nara_telemetry::{Measurement::Measured, SubmissionTicket};
            if _report.telemetry_owner != self.telemetry_owner {
                return;
            }
            let Some(key) = _report.frame_key else { return };
            let Some(mut t) = _world.get_resource_mut::<nara_app::RuntimeTelemetry>() else {
                return;
            };
            let id = _report.ticket.ticket();
            let ticket = SubmissionTicket {
                epoch: id.epoch.get(),
                serial: id.serial,
            };
            if !t.register_gpu(self.telemetry_owner, key, ticket) {
                return;
            }
            let (residency, age) = if !_capture
                && !t.capture_mode
                && let Some(sample) = t.allocator
                && let Some(age) = sample.age(ticket.epoch, key.sequence)
            {
                (
                    sample.bytes.map(|(active_bytes, reserved_bytes)| {
                        super::GpuResidencySnapshot {
                            active_bytes,
                            reserved_bytes,
                        }
                    }),
                    age,
                )
            } else {
                let residency = self.residency_snapshot();
                t.allocator = Some(nara_telemetry::AllocatorSample {
                    epoch: ticket.epoch,
                    sequence: key.sequence,
                    bytes: residency.map(|r| (r.active_bytes, r.reserved_bytes)),
                });
                (residency, 0)
            };
            let v = self.vram_ledger_with_residency(residency, age);
            let Some(f) = t.history.iter_mut().find(|f| f.key == key) else {
                return;
            };
            f.vram = v;
            let work = _report.work;
            let add = |m: &mut nara_telemetry::Measurement<u64>, n: u64| {
                *m = Measured(m.value().copied().unwrap_or_default().saturating_add(n))
            };
            add(
                &mut f.allocations,
                work.created_texture_calls
                    .saturating_add(work.created_buffer_calls),
            );
            add(&mut f.uploaded_bytes, work.total_uploaded_bytes);
            add(
                &mut f.draw_calls,
                _report
                    .targets
                    .iter()
                    .map(|r| _report.draw_calls(r.packet.target()) as u64)
                    .sum(),
            );
        });
    }
    /// Unique query pool owner even when multiple renderers share a device.
    #[cfg(feature = "gpu-resource-stats")]
    pub fn telemetry_owner(&self) -> u64 {
        self.telemetry_owner
    }

    /// Call on explicit device replacement, before dropping this renderer.
    #[cfg(feature = "gpu-resource-stats")]
    pub fn retire_telemetry(&self, _world: &mut World) {
        nara_app::with_telemetry!({
            if let Some(mut t) = _world.get_resource_mut::<nara_app::RuntimeTelemetry>() {
                t.resolve_gpu(self.telemetry_owner, self.context.epoch().get(), |_, _| {
                    nara_telemetry::Measurement::Expired(nara_telemetry::ReasonCode::EpochReplaced)
                });
            }
        });
    }
    #[cfg(feature = "gpu-resource-stats")]
    fn publish_completions(&self, _world: &mut World) {
        nara_app::with_telemetry!({
            let Some(mut t) = _world.get_resource_mut::<nara_app::RuntimeTelemetry>() else {
                return;
            };
            let epoch = self.context.epoch();
            #[cfg(feature = "timestamp-support")]
            let mut details = std::mem::take(&mut t.gpu_details);
            t.resolve_gpu(self.telemetry_owner, epoch.get(), |_key, ticket| {
                let raw = super::SubmissionTicket {
                    epoch,
                    serial: ticket.serial,
                };
                let state = self.timing_status(raw);
                #[cfg(feature = "timestamp-support")]
                if let Some((_, Some(passes))) = self.gpu_timings_for_submission(raw) {
                    if details.len() >= 32 {
                        details.pop_front();
                    }
                    details.push_back(passes.scopes().pass_tree(_key, ticket, state));
                }
                state
            });
            #[cfg(feature = "timestamp-support")]
            {
                t.gpu_details = details;
            }
        });
    }
    /// Publishes the same ECS snapshot for window and offscreen hosts. A manual host can
    /// call this after a submission attempt and after servicing GPU completion callbacks.
    pub fn publish_telemetry(&self, world: &mut World) {
        #[cfg(feature = "gpu-resource-stats")]
        self.publish_completions(world);
        world.init_resource::<GpuTelemetry>();
        world.resource_scope(|world, mut telemetry: nara_ecs::Mut<GpuTelemetry>| {
            telemetry.native_work = self.native_work;
            #[cfg(feature = "gpu-resource-stats")]
            {
                telemetry.threading_status = self.threading_status;
                telemetry.material_submission = self.material_submission;
                self.resolve_profiles(&mut telemetry);
            }
            #[cfg(feature = "timestamp-support")]
            {
                telemetry.publish_completed(
                    self.timing.as_ref().and_then(|p| p.latest_submission()),
                    self.counters.as_ref().and_then(GpuCounterPool::latest),
                );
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
    /// Without resource statistics, returns NotCompiled. Pool residency is still live,
    /// and independent timestamp samples remain accessible through GpuTelemetry.
    pub fn populate_gpu_budget(
        &self,
        snapshot: &mut nara_app::profiling::RuntimeBudgetSnapshot,
        report: &RenderReport,
    ) -> GpuTimingState {
        let work = report.resource_work();
        snapshot.gpu_created_buffers = work.map_or(0, |w| w.created_buffer_calls);
        snapshot.gpu_created_textures = work.map_or(0, |w| w.created_texture_calls);
        let (idle_bytes, active) = self.resources.texture_residency();
        snapshot.gpu_idle_texture_bytes = idle_bytes;
        snapshot.gpu_active_textures = active as u64;
        snapshot.gpu_frame_ms = None;
        if work.is_none() {
            return GpuTimingState::NotCompiled;
        }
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

    /// Commit a confirmed host window exactly once, including image-backed windows.
    pub fn present_window(
        &mut self,
        world: &mut World,
        report: &mut RenderReport,
        target: RenderFrameTarget,
    ) -> Result<(), WgpuRenderError> {
        if !Arc::ptr_eq(&report.owner, &self.identity)
            || report.world != world.id()
            || report.submitted != report.ticket.ticket()
            || !report.awaiting_presentation(target)
            || report.ticket.ticket().epoch != self.context.epoch()
        {
            return Err(WgpuRenderError::StaleSubmission);
        }
        let index = report.target_indices[&target.logical_id()];
        let entry = &mut report.targets[index];
        let packet = &entry.packet;
        if let Err(error) = self.passes.publish_window(world, packet) {
            entry.publication = Publication::Rejected;
            self.resources
                .retire_history(|t| t == packet.temporal_target());
            if let Some(window) = packet.presentation_window() {
                self.surface_pixels.remove(&window.id);
                self.refresh_memory_budget(Some(&self.effective_memory_budget(world)));
            }
            return Err(error);
        }
        entry.publication = Publication::Published;
        Ok(())
    }

    /// Withdraws the window's presentation and temporal histories on surface reconfiguration.
    pub fn on_surface_invalidated(&mut self, world: &mut World, window: WindowId) {
        self.resources
            .retire_history(|target| target.window_id(None) == Some(window));
        self.passes.on_surface_invalidated(world, window);
        self.surface_pixels.remove(&window);
        self.refresh_memory_budget(Some(&self.effective_memory_budget(world)));
    }

    /// Withdraws window histories and presentation as the host detaches its surfaces.
    pub fn on_surface_detached(&mut self, world: &mut World) {
        self.resources
            .retire_history(|target| target.window_id(None).is_some());
        self.passes.on_surface_detached(world);
        self.surface_pixels.clear();
        self.refresh_memory_budget(Some(&self.effective_memory_budget(world)));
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
        let slots = window_slots(frame, windows, |entry| entry.0);
        for (input, attachment) in inputs.iter().zip(slots) {
            let target = match input.packet.target() {
                RenderFrameTarget::Image(_) => None,
                RenderFrameTarget::Window(_) => {
                    let &(_, target) = attachment.ok_or(WgpuRenderError::InvalidTarget(
                        "missing window attachment for frame",
                    ))?;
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
        let prepared = self.prepare_desktop(
            world,
            frame,
            windows,
            images,
            prewarm_budget,
            |owner, needed| acquire(&owner, needed),
        )?;
        let mut output = prepared
            .output
            .map(|job| job.and_then(|job| self.run_prepared(job, world)));
        if let Some(Ok(frame)) = &mut output
            && let Err(error) = self.finish_submission(world, frame, false)
        {
            output = Some(Err(error));
        }
        Ok(DesktopSubmission {
            output,
            acquired: prepared.acquired,
            prewarm: prepared.prewarm,
        })
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn extract_desktop_frame<F, E>(
        &mut self,
        world: &World,
        frame: &RenderFrame,
        windows: &[(WindowId, Extent2d, wgpu::TextureFormat)],
        images: &HashSet<Handle<RenderImage2d>>,
        prewarm_budget: Option<PrewarmBudget<'_>>,
        acquire: impl FnOnce(&[WindowId]) -> Result<Vec<(WindowId, Extent2d, F)>, E>,
    ) -> Result<DesktopSubmission<F, ExtractedPipelinedFrame>, E>
    where
        F: SurfaceFrameTarget,
    {
        let mut prepared = self.prepare_desktop(
            world,
            frame,
            windows,
            images,
            prewarm_budget,
            |owner, needed| {
                drop(owner);
                acquire(needed)
            },
        )?;
        if let Some(Ok(job)) = &prepared.output
            && let Err(error) = self.freeze_passes(world, job)
        {
            prepared.output = Some(Err(error));
        }
        Ok(prepared)
    }

    fn prepare_desktop<F, E>(
        &mut self,
        world: &World,
        frame: &RenderFrame,
        windows: &[(WindowId, Extent2d, wgpu::TextureFormat)],
        images: &HashSet<Handle<RenderImage2d>>,
        prewarm_budget: Option<PrewarmBudget<'_>>,
        acquire: impl FnOnce(
            super::work::GpuBoundary<'_>,
            &[WindowId],
        ) -> Result<Vec<(WindowId, Extent2d, F)>, E>,
    ) -> Result<DesktopSubmission<F, ExtractedPipelinedFrame>, E>
    where
        F: SurfaceFrameTarget,
    {
        let inputs = RenderInput::capture_batch(world, frame);
        let mut jobs = Vec::with_capacity(inputs.len());
        let slots = window_slots(frame, windows, |entry| entry.0);
        for (input, attachment) in inputs.iter().zip(slots) {
            let target = match input.packet.target() {
                RenderFrameTarget::Window(_) => {
                    let Some(&(id, extent, format)) = attachment else {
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
        let (output, acquired) = self.prepare_with_acquire(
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

#[cfg(all(test, feature = "gpu-resource-stats", not(target_family = "wasm")))]
#[test]
fn profile_rejects_stale_cpu_reports_and_preserves_unavailable_gpu_status() {
    use crate::{ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration};
    use nara_render_settings::{RenderThreadingConfig, RenderThreadingMode};
    use nara_telemetry::{Measurement::Measured, ProfileTicketAlignment, TrackingCoverage};
    use std::time::Duration;
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::NOOP;
    descriptor.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    descriptor.backend_options.noop.features = Some(wgpu::Features::empty());
    let context = GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap();
    let mut renderer = Renderer::new(context);
    let mut world = World::new();
    world.insert_resource(RenderThreadingConfig::new(RenderThreadingMode::Pipelined));
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let views = ExtractedViews::default();
    let target = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(16, 16).unwrap(),
    )
    .unwrap();
    let frame = |index| {
        let mut builder = RenderFrameBuilder::new(source, index, &views);
        builder.add_image(target);
        builder.build().unwrap()
    };
    let mut telemetry = GpuTelemetry::default();
    let first = renderer.render_frame(&world, &frame(1), &[]).unwrap();
    let elapsed = Duration::from_nanos(123);
    renderer
        .record_profile(&mut telemetry, &first.report, elapsed, None)
        .unwrap();
    renderer.render_frame(&world, &frame(2), &[]).unwrap();
    assert!(
        renderer
            .record_profile(&mut telemetry, &first.report, elapsed, None)
            .is_err()
    );
    renderer.resolve_profiles(&mut telemetry);
    let sample = telemetry.latest_profile().unwrap();
    assert_eq!(
        sample.cpu_ticket.serial,
        first.report.ticket.ticket().serial
    );
    assert_eq!(sample.gpu_ticket, None);
    assert_eq!(sample.alignment, ProfileTicketAlignment::Unavailable);
    assert_eq!(sample.cpu_total_ns, Measured(123));
    assert_eq!(
        sample.gpu_total_ns,
        renderer.timing_status(first.report.ticket.ticket())
    );
    assert_eq!(sample.threading.effective, "SingleThreaded");
    assert_eq!(
        sample.threading.fallback_reason.as_deref(),
        Some("RenderThreadUnavailable")
    );
    assert!(sample.passes.is_empty());
    let graph = first
        .report
        .graph_inspection(RenderFrameTarget::Image(target))
        .unwrap();
    assert_eq!(
        graph.scheduling_layers().iter().flatten().count(),
        graph.passes.len()
    );
    let v = sample.vram;
    assert_eq!(v.coverage, TrackingCoverage::Complete);
    let total = [
        v.transient_targets,
        v.idle_pool,
        v.sampled_images,
        v.mesh_pool,
        v.frame_ring,
    ]
    .into_iter()
    .map(|m| *m.value().unwrap())
    .sum();
    assert_eq!(v.nara_tracked_bytes, Measured(total));
}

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

//! Native frame submission, readback, and benchmarking for headless apps.

use std::{
    cell::RefCell,
    collections::VecDeque,
    fmt,
    path::Path,
    time::{Duration, Instant},
};

use crate::pipelined::{CompletedPipelinedFrame, PipelinedRenderWorker};
use nara_app::{
    App, AppExit, AppRunError, PluginError, RuntimeDriveError, RuntimeInstance, RuntimeRetirement,
};
use nara_asset::{AssetError, Handle};
use nara_ecs::World;
use nara_render_core::{
    Extent2d, ExtractedViews, RenderFrame, RenderFrameBuilder, RenderFramePacketError,
    RenderFrameSourceGeneration, RenderFrameTarget, RenderImage2d, RenderImagePacket,
    RenderImageTargets,
    gpu::{
        DEFAULT_GPU_TIMEOUT, FrameReadback, GpuContext, GpuDeviceRequirements,
        GpuResidencySnapshot, PipelineCacheConfig, RenderFrameOutput, RenderPassRegistry, Renderer,
        WgpuImageOutput, WgpuNativeWorkStats, WgpuRenderError, init_telemetry_resources, poll_gpu,
    },
};
#[cfg(feature = "render-diagnostics")]
use nara_render_core::{RenderFramePacket, gpu::RenderDiagnostics};
#[cfg(feature = "timestamp-support")]
use nara_render_core::{
    RenderTarget,
    gpu::{GpuScopeKind, SubmissionTicket},
    graph::PassId,
};
pub use nara_render_settings::{
    RenderThreadingConfig, RenderThreadingFallback, RenderThreadingMode, RenderThreadingStatus,
};
use nara_window::Window;
#[cfg(feature = "timestamp-support")]
use std::collections::BTreeMap;

use crate::png::{ReadbackError, unpremultiply_srgb_rgba8, write_rgba8_png};

mod health;
mod readback;
mod startup;
mod timing;
#[cfg(feature = "timestamp-support")]
pub use timing::OffscreenPassSummary;
use timing::TimingSamples;
pub use timing::{OffscreenDurationSummary, OffscreenTimingSummary, SteadyStateBudget};
mod window;
pub use window::OffscreenWindowPresentation;
use window::WindowBacking;
#[cfg(all(
    feature = "dev-runtime",
    any(target_os = "linux", target_os = "macos", windows)
))]
mod supervised;
#[cfg(all(
    feature = "dev-runtime",
    any(target_os = "linux", target_os = "macos", windows)
))]
pub use supervised::SupervisedOffscreenRunner;

/// An image-only frame built from one extraction snapshot, including its target dependencies.
pub struct OffscreenFrame(RenderFrame, Option<nara_window::PresentationPermit>);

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

    /// Submits the frame and returns its image leases. The caller owns GPU completion waits.
    pub fn submit(
        self,
        renderer: &mut Renderer,
        world: &mut World,
    ) -> Result<RenderFrameOutput, WgpuRenderError> {
        let output = renderer
            .render_frame(world, &self.0, &[])
            .and_then(|output| {
                self.validate(&output)?;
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

#[derive(Debug, Clone, Copy)]
pub struct OffscreenRunnerConfig {
    /// Number of initial submissions to exclude from timing and allocation checks.
    pub warmup_frames: u64,
    /// Fail when a steady submission creates any GPU buffers or textures tracked by the renderer.
    pub assert_zero_steady_allocations: bool,
    /// Limits on tracked GPU work per submission after warmup.
    pub steady_state_budget: SteadyStateBudget,
    /// Maximum wait for a frame submission.
    pub gpu_timeout: Duration,
    /// Maximum wait for the image copy and map during readback.
    pub readback_timeout: Duration,
    /// Retain samples for the steady-state timing summary.
    pub collect_timings: bool,
    /// Enable graph-pass timestamps and publish diagnostics for rendered images.
    #[cfg(feature = "render-diagnostics")]
    pub diagnostics: bool,
}

impl Default for OffscreenRunnerConfig {
    fn default() -> Self {
        Self {
            warmup_frames: 0,
            assert_zero_steady_allocations: false,
            steady_state_budget: SteadyStateBudget::default(),
            gpu_timeout: DEFAULT_GPU_TIMEOUT,
            readback_timeout: DEFAULT_GPU_TIMEOUT,
            collect_timings: cfg!(feature = "gpu-resource-stats"),
            #[cfg(feature = "render-diagnostics")]
            diagnostics: false,
        }
    }
}

impl OffscreenRunnerConfig {
    /// Sets whether the runner retains steady-state timing samples.
    pub const fn with_collect_timings(mut self, collect: bool) -> Self {
        self.collect_timings = collect;
        self
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum OffscreenRunnerError {
    #[error(transparent)]
    Recovery(#[from] crate::GpuRecoveryFault),
    #[error(transparent)]
    Lifecycle(#[from] nara_window::LifecycleError),
    #[error(transparent)]
    Gpu(#[from] WgpuRenderError),
    #[error(transparent)]
    Frame(#[from] RenderFramePacketError),
    #[error(transparent)]
    Asset(#[from] AssetError),
    #[error(transparent)]
    Plugin(#[from] PluginError),
    #[error(transparent)]
    Startup(#[from] AppRunError),
    #[error(transparent)]
    Drive(#[from] RuntimeDriveError),
    #[error("offscreen runtime stopped or exited ({0:?})")]
    RuntimeStopped(Option<AppExit>),
    #[error(transparent)]
    RuntimeScope(#[from] nara_app::RuntimeScopeError),
    #[error(transparent)]
    Retirement(#[from] Box<RuntimeRetirement>),
    #[error(transparent)]
    Png(#[from] ReadbackError),
    #[error("at least one offscreen frame is required")]
    ZeroFrames,
    #[error("offscreen runner has no primary image")]
    NoPrimaryImage,
    #[error(transparent)]
    Channel(#[from] std::io::Error),
    #[error("offscreen primary window is suspended")]
    WindowSuspended,
    #[error("offscreen runner requires a nonzero primary window")]
    MissingPrimaryWindow,
    #[error("offscreen frame did not produce image {0:?}")]
    MissingImage(Handle<RenderImage2d>),
    #[error("steady allocation budgets require gpu-resource-stats")]
    StatsUnavailable,
    #[error("steady frame {frame_index} allocated GPU resources: {work:?}")]
    SteadyAllocations {
        frame_index: u64,
        work: Box<WgpuNativeWorkStats>,
    },
    #[error("steady frame {frame_index} exceeded its {metric} budget ({actual} > {max})")]
    SteadyBudgetExceeded {
        frame_index: u64,
        metric: &'static str,
        actual: u64,
        max: u64,
    },
}

/// Configures the scene against an allocated primary target before starting the runtime.
pub struct OffscreenRunnerBuilder {
    gpu: GpuContext,
    app: App,
    primary: RenderImagePacket,
    config: OffscreenRunnerConfig,
}

impl OffscreenRunnerBuilder {
    pub fn app_mut(&mut self) -> &mut App {
        &mut self.app
    }

    pub const fn primary_image(&self) -> RenderImagePacket {
        self.primary
    }

    pub fn start(self) -> Result<OffscreenRunner, OffscreenRunnerError> {
        self.start_with(|_, _| Ok(()))
    }

    /// Runs a setup hook after Startup and pass adoption, before the first submission.
    pub fn start_with<E: From<OffscreenRunnerError>>(
        self,
        configure: impl FnOnce(&mut Renderer, &mut World) -> Result<(), E>,
    ) -> Result<OffscreenRunner, E> {
        OffscreenRunner::start(
            Renderer::new(self.gpu),
            self.app,
            Some(self.primary.image()),
            self.config,
            configure,
        )
    }
}

/// Drives a native runtime and submits its image targets using one renderer and GPU context.
pub struct OffscreenRunner {
    // Join before the runtime, handoff renderer and device transition are released.
    worker: RefCell<Option<PipelinedRenderWorker>>,
    returned: std::cell::OnceCell<CompletedPipelinedFrame>,
    pending: Option<(OffscreenFrame, Option<Instant>)>,
    extent: Option<Extent2d>,
    status: RenderThreadingStatus,
    runtime: RuntimeInstance,
    renderer: Renderer,
    transition: crate::device::DeviceTransition,
    #[cfg(any(
        feature = "render-diagnostics",
        all(
            feature = "dev-runtime",
            any(windows, target_os = "linux", target_os = "macos")
        )
    ))]
    pressure_epoch: Option<u64>,
    readback: RefCell<FrameReadback>,
    primary: Option<Handle<RenderImage2d>>,
    config: OffscreenRunnerConfig,
    frame_index: u64,
    samples: TimingSamples,
    window: Option<WindowBacking>,
    resume_serial: u64,
}

impl OffscreenRunner {
    pub const fn runtime(&self) -> &RuntimeInstance {
        &self.runtime
    }

    pub fn runtime_mut(&mut self) -> &mut RuntimeInstance {
        &mut self.runtime
    }

    pub fn renderer(&self) -> &Renderer {
        self.wait_for_worker().expect("render worker disconnected");
        self.returned
            .get()
            .map_or(&self.renderer, |reply| &reply.renderer)
    }

    pub fn residency_snapshot(&self) -> Option<GpuResidencySnapshot> {
        self.renderer().residency_snapshot()
    }

    pub fn renderer_mut(&mut self) -> &mut Renderer {
        self.wait_for_worker().expect("render worker disconnected");
        self.returned
            .get_mut()
            .map_or(&mut self.renderer, |reply| &mut reply.renderer)
    }

    pub const fn frame_index(&self) -> u64 {
        self.frame_index
    }

    /// Excludes upcoming submissions from steady checks and timings after a scene change.
    /// Timing samples already collected are retained.
    pub fn warm_up_again(&mut self, frames: u64) {
        self.config.warmup_frames = self.frame_index.saturating_add(frames);
    }

    /// Complete the previous submission before retiring its image registration.
    /// Drive the next tick to extract views at the new extent.
    pub fn resize_primary(&mut self, extent: Extent2d) -> Result<(), OffscreenRunnerError> {
        self.flush_and_sync()?;
        let image = self.primary.ok_or(OffscreenRunnerError::NoPrimaryImage)?;
        let current = self
            .runtime
            .world()
            .get_resource::<RenderImageTargets>()
            .and_then(|targets| targets.get(image))
            .ok_or(OffscreenRunnerError::MissingImage(image))?;
        let mut packet = RenderImagePacket::new(image, extent)?
            .with_post_process_mode(current.post_process_mode());
        if current.is_hdr() {
            packet = packet.with_hdr();
        }
        let outcome = self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.resource_mut::<RenderImageTargets>().insert(packet);
            })
        })?;
        if let Some(fault) = outcome.post_operation_fault {
            return Err(nara_app::RuntimeScopeError::Faulted { fault }.into());
        }
        Ok(())
    }

    pub fn set_threading_mode(
        &mut self,
        mode: RenderThreadingMode,
    ) -> Result<(), OffscreenRunnerError> {
        self.flush_and_sync()?;
        let outcome = self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| world.insert_resource(RenderThreadingConfig::new(mode)))
        })?;
        if let Some(fault) = outcome.post_operation_fault {
            return Err(nara_app::RuntimeScopeError::Faulted { fault }.into());
        }
        Ok(())
    }
    fn requested(&self) -> RenderThreadingMode {
        self.runtime
            .world()
            .get_resource::<RenderThreadingConfig>()
            .copied()
            .unwrap_or_default()
            .mode
    }
    pub fn threading_status(&self) -> RenderThreadingStatus {
        self.status
    }
    pub fn in_flight_depth(&self) -> u32 {
        self.worker
            .borrow()
            .as_ref()
            .map_or(0, PipelinedRenderWorker::in_flight_depth)
    }
    pub fn worker_thread_id(&self) -> Option<std::thread::ThreadId> {
        self.worker
            .borrow()
            .as_ref()
            .map(PipelinedRenderWorker::worker_thread_id)
    }

    // Immutable readback APIs can reclaim the renderer without publishing to the ECS.
    fn wait_for_worker(&self) -> Result<(), WgpuRenderError> {
        if let Some(worker) = self.worker.borrow_mut().as_mut()
            && let Some(reply) = worker.flush_and_sync()?
        {
            assert!(self.returned.set(reply).is_ok());
        }
        Ok(())
    }
    /// Reclaim the last submission and publish its hooks and telemetry exactly once.
    pub fn flush_and_sync(&mut self) -> Result<Option<RenderFrameOutput>, OffscreenRunnerError> {
        self.wait_for_worker()?;
        let Some(reply) = self.returned.take() else {
            return Ok(None);
        };
        let (frame, start) = self
            .pending
            .take()
            .ok_or(WgpuRenderError::StaleSubmission)?;
        self.renderer = reply.renderer;
        self.sync_pressure();
        let mut output = match reply.output {
            Ok(output) => output,
            Err(error) => return self.reject(&frame, error),
        };
        let outcome = self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| self.renderer.finish_pipelined_output(world, &mut output))
        })?;
        if let Some(fault) = outcome.post_operation_fault {
            return Err(nara_app::RuntimeScopeError::Faulted { fault }.into());
        }
        if let Err(error) = outcome.output {
            return self.reject(&frame, error);
        }
        self.finish_output(frame, output, start).map(Some)
    }

    /// Synchronously renders the latest extraction for capture or picking.
    pub fn render_current(&mut self) -> Result<RenderFrameOutput, OffscreenRunnerError> {
        self.flush_and_sync()?;
        self.render(self.start_timing())
    }

    pub fn capture_rgba8(&mut self) -> Result<Vec<u8>, OffscreenRunnerError> {
        let output = self.render_current()?;
        self.readback_primary(&output)
    }

    /// Drive simulation first. A deferred submission returns the previous output, if any.
    /// A synchronous fallback returns the current output, just like step().
    pub fn step_pipelined(
        &mut self,
        delta: Duration,
    ) -> Result<Option<RenderFrameOutput>, OffscreenRunnerError> {
        let start = self.start_timing();
        if self.requested() != RenderThreadingMode::Pipelined {
            self.flush_and_sync()?;
        }
        if self.pending.is_none() {
            self.refresh_window()?;
        }
        let driven = self.runtime.drive(delta);
        let prior = self.flush_and_sync()?;
        let tick = driven?.frame();
        let exit = tick.and_then(|f| f.exit);
        if tick.is_none() || exit.is_some() {
            return Err(OffscreenRunnerError::RuntimeStopped(exit));
        }
        let (index, frame) = self.capture_frame()?;
        let capture = self
            .runtime
            .world()
            .get_resource::<crate::ExternalCaptureController>()
            .and_then(|controller| controller.begin_frame(self.renderer.context().device()));
        let barrier = self.take_sync_request()? || capture.is_some();
        let resized = self.resized(&frame);
        if self.requested() != RenderThreadingMode::Pipelined
            || !self.renderer.passes().supports_pipelined_execution()
            || resized
            || barrier
        {
            return self
                .render_captured(index, frame, start, resized || barrier)
                .map(Some);
        }
        let worker = match self.worker.get_mut() {
            Some(worker) => worker,
            slot => slot.insert(PipelinedRenderWorker::new()?),
        };

        let job = match self
            .renderer
            .extract_pipelined_frame(self.runtime.world(), &frame.0, &[])
        {
            Ok(job) => job,
            Err(error) => return self.reject(&frame, error),
        };
        let renderer = self.renderer.take_for_handoff();
        let previous = worker.submit_extracted(renderer, job)?;
        if let Some(reply) = previous {
            self.renderer = reply.renderer;
            return self.reject(
                &frame,
                reply
                    .output
                    .err()
                    .unwrap_or(WgpuRenderError::StaleSubmission),
            );
        }
        self.frame_index = index;
        self.pending = Some((frame, start));
        self.status = crate::pipelined::active_status();
        #[cfg(feature = "gpu-resource-stats")]
        {
            let outcome = self.runtime.with_driver_scope(|scope| {
                scope.with_world_mut(crate::pipelined::publish_dispatch)
            })?;
            if let Some(fault) = outcome.post_operation_fault {
                return Err(nara_app::RuntimeScopeError::Faulted { fault }.into());
            }
        }
        Ok(prior)
    }

    /// Advances the runtime and returns this tick's completed output.
    pub fn step(&mut self, delta: Duration) -> Result<RenderFrameOutput, OffscreenRunnerError> {
        self.step_frames(1, delta)
    }
    pub fn step_frames(
        &mut self,
        count: u64,
        delta: Duration,
    ) -> Result<RenderFrameOutput, OffscreenRunnerError> {
        if count == 0 {
            return Err(OffscreenRunnerError::ZeroFrames);
        }
        for _ in 1..count {
            self.step_pipelined(delta)?;
        }
        let last = self.step_pipelined(delta)?;
        self.flush_and_sync()?
            .or(last)
            .ok_or(OffscreenRunnerError::ZeroFrames)
    }

    fn take_sync_request(&mut self) -> Result<bool, OffscreenRunnerError> {
        use crate::pipelined::SyncRenderBarrier;
        if !self
            .runtime
            .world()
            .contains_resource::<SyncRenderBarrier>()
        {
            return Ok(false);
        }
        let outcome = self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| world.remove_resource::<SyncRenderBarrier>())
        })?;
        if let Some(fault) = outcome.post_operation_fault {
            return Err(nara_app::RuntimeScopeError::Faulted { fault }.into());
        }
        Ok(outcome.output.is_some())
    }

    fn resized(&mut self, frame: &OffscreenFrame) -> bool {
        let Some(packet) = self
            .primary
            .and_then(|id| frame.0.packet(nara_render_core::RenderTarget::Image(id)))
        else {
            return false;
        };
        let extent = packet.target().extent();
        self.extent.replace(extent).is_some_and(|old| old != extent)
    }

    fn start_timing(&self) -> Option<Instant> {
        (cfg!(feature = "gpu-resource-stats") && self.config.collect_timings).then(Instant::now)
    }
    fn render(
        &mut self,
        start: Option<Instant>,
    ) -> Result<RenderFrameOutput, OffscreenRunnerError> {
        self.take_sync_request()?;
        let (index, frame) = self.capture_frame()?;
        let _capture = self
            .runtime
            .world()
            .get_resource::<crate::ExternalCaptureController>()
            .and_then(|controller| controller.begin_frame(self.renderer.context().device()));
        self.resized(&frame);
        self.render_captured(index, frame, start, true)
    }
    fn render_captured(
        &mut self,
        index: u64,
        frame: OffscreenFrame,
        start: Option<Instant>,
        barrier: bool,
    ) -> Result<RenderFrameOutput, OffscreenRunnerError> {
        let (frame, mut output) = self.submit_captured(index, frame)?;
        if barrier {
            self.renderer.mark_sync_barrier(&mut output);
        }
        self.finish_output(frame, output, start)
    }
    fn finish_output(
        &mut self,
        frame: OffscreenFrame,
        output: RenderFrameOutput,
        start: Option<Instant>,
    ) -> Result<RenderFrameOutput, OffscreenRunnerError> {
        self.status = output.report.threading_status;
        let elapsed = start.map_or(Duration::ZERO, |t| t.elapsed());
        let completion = poll_gpu(
            self.renderer.context(),
            Some(output.report.submission.clone()),
            self.config.gpu_timeout,
        )
        .and_then(|_| {
            self.renderer
                .wait_for_pending_timings(self.config.gpu_timeout)
        });
        self.complete(frame, output, elapsed, completion)
    }

    #[cfg(all(
        feature = "dev-runtime",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    fn submit(&mut self) -> Result<(OffscreenFrame, RenderFrameOutput), OffscreenRunnerError> {
        let (index, frame) = self.capture_frame()?;
        self.submit_captured(index, frame)
    }
    fn capture_frame(&mut self) -> Result<(u64, OffscreenFrame), OffscreenRunnerError> {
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
                        self.primary.expect("window backing owns an image"),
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
    fn submit_captured(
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
    fn reject<T>(
        &mut self,
        frame: &OffscreenFrame,
        error: WgpuRenderError,
    ) -> Result<T, OffscreenRunnerError> {
        if matches!(error, WgpuRenderError::DeviceLost) {
            self.record_device_loss(std::time::Instant::now())?;
        } else {
            self.observe_device_loss()?;
        }
        if let (Some(backing), Some(permit)) = (&mut self.window, frame.1) {
            backing.discard(&self.runtime, permit);
        }
        self.runtime
            .with_driver_scope(|scope| scope.with_world_mut(|world| frame.finish(world, false)))?;
        Err(error.into())
    }

    fn complete(
        &mut self,
        frame: OffscreenFrame,
        mut output: RenderFrameOutput,
        elapsed: Duration,
        completion: Result<(), WgpuRenderError>,
    ) -> Result<RenderFrameOutput, OffscreenRunnerError> {
        let index = self.frame_index;
        if matches!(completion, Err(WgpuRenderError::DeviceLost)) {
            self.record_device_loss(std::time::Instant::now())?;
        } else {
            self.observe_device_loss()?;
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
        let observation = self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                frame.finish(world, validated.is_ok());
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
        let _primary = validated?;
        let steady = index > self.config.warmup_frames;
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

    /// Retires the runtime and returns the renderer with its warmed passes and caches.
    pub fn into_renderer(mut self) -> Result<Renderer, OffscreenRunnerError> {
        self.flush_and_sync()?;
        if let Some(worker) = self.worker.get_mut().take() {
            worker.shutdown()?;
        }
        let gpu = self.renderer.check_errors();
        self.observe_device_loss()?;
        if let Some(machine) = self
            .runtime
            .world()
            .get_resource::<nara_window::LifecycleStateMachine>()
        {
            machine.record(nara_window::LifecycleEvent::Close)?;
        }
        let finished = self.runtime.finish();
        self.transition.flush();
        finished.map_err(Box::new)?;
        gpu?;
        Ok(self.renderer)
    }

    pub fn finish(self) -> Result<(), OffscreenRunnerError> {
        self.into_renderer().map(drop)
    }
}

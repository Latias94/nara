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

/// Inclusive limits across all targets in one steady-state submission. The default is unbounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SteadyStateBudget {
    pub max_buffer_creations: u64,
    pub max_texture_creations: u64,
    pub max_bind_group_creations: u64,
    pub max_pipeline_creations: u64,
    pub max_uploaded_bytes_per_frame: u64,
    pub max_dirty_draw_slots: usize,
}

impl Default for SteadyStateBudget {
    fn default() -> Self {
        Self {
            max_buffer_creations: u64::MAX,
            max_texture_creations: u64::MAX,
            max_bind_group_creations: u64::MAX,
            max_pipeline_creations: u64::MAX,
            max_uploaded_bytes_per_frame: u64::MAX,
            max_dirty_draw_slots: usize::MAX,
        }
    }
}

#[cfg(all(test, not(feature = "gpu-resource-stats")))]
#[test]
fn disabled_stats_cannot_certify_a_finite_budget() {
    let budget = SteadyStateBudget {
        max_texture_creations: 0,
        ..Default::default()
    };
    assert!(matches!(
        budget.check(1, Default::default()),
        Err(OffscreenRunnerError::StatsUnavailable)
    ));
    SteadyStateBudget::default()
        .check(1, Default::default())
        .unwrap();
    assert!(!OffscreenRunnerConfig::default().collect_timings);
}

impl SteadyStateBudget {
    /// Checks a submission report at the given frame index.
    pub fn check(
        &self,
        frame_index: u64,
        work: WgpuNativeWorkStats,
    ) -> Result<(), OffscreenRunnerError> {
        if !cfg!(feature = "gpu-resource-stats") && *self != Self::default() {
            return Err(OffscreenRunnerError::StatsUnavailable);
        }
        for (metric, actual, max) in [
            (
                "buffer creations",
                work.created_buffer_calls,
                self.max_buffer_creations,
            ),
            (
                "texture creations",
                work.created_texture_calls,
                self.max_texture_creations,
            ),
            (
                "bind group creations",
                work.total_bind_group_calls(),
                self.max_bind_group_creations,
            ),
            (
                "pipeline creations",
                work.created_pipeline_calls,
                self.max_pipeline_creations,
            ),
            (
                "uploaded bytes",
                work.total_uploaded_bytes,
                self.max_uploaded_bytes_per_frame,
            ),
            (
                "dirty draw slots",
                work.dirty_draw_slots as u64,
                self.max_dirty_draw_slots as u64,
            ),
        ] {
            if actual > max {
                return Err(OffscreenRunnerError::SteadyBudgetExceeded {
                    frame_index,
                    metric,
                    actual,
                    max,
                });
            }
        }
        Ok(())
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
    /// Requests an adapter without a surface, using environment defaults for unset options
    /// and loading the desktop GPU pipeline cache from the environment unless overridden.
    pub fn request_gpu(
        backends: Option<wgpu::Backends>,
        requirements: Option<GpuDeviceRequirements>,
    ) -> Result<GpuContext, WgpuRenderError> {
        let mut requirements = requirements.unwrap_or_default();
        if requirements.pipeline_cache.is_none() {
            requirements.pipeline_cache =
                Some(crate::default_pipeline_cache_config(None, "offscreen"));
        }
        Self::request_gpu_with_requirements(backends, requirements)
    }

    /// Includes all view owners registered before offscreen device creation.
    pub fn request_gpu_for_passes(
        backends: Option<wgpu::Backends>,
        requirements: Option<GpuDeviceRequirements>,
        passes: &RenderPassRegistry,
    ) -> Result<GpuContext, WgpuRenderError> {
        let requirements = Self::requirements_for_passes(requirements, passes);
        Self::request_gpu_with_requirements(backends, requirements)
    }

    fn requirements_for_passes(
        requirements: Option<GpuDeviceRequirements>,
        passes: &RenderPassRegistry,
    ) -> GpuDeviceRequirements {
        let mut requirements = requirements.unwrap_or_default();
        let config = requirements
            .pipeline_cache
            .get_or_insert_with(|| crate::default_pipeline_cache_config(None, "offscreen"));
        crate::include_pass_shaders(config, passes);
        requirements
    }

    /// Requests an adapter without a surface using an explicit [`PipelineCacheConfig`].
    pub fn request_gpu_with_pipeline_cache(
        backends: Option<wgpu::Backends>,
        requirements: Option<GpuDeviceRequirements>,
        pipeline_cache: PipelineCacheConfig,
    ) -> Result<GpuContext, WgpuRenderError> {
        let mut requirements = requirements.unwrap_or_default();
        requirements.pipeline_cache = Some(pipeline_cache);
        Self::request_gpu_with_requirements(backends, requirements)
    }

    fn request_gpu_with_requirements(
        backends: Option<wgpu::Backends>,
        requirements: GpuDeviceRequirements,
    ) -> Result<GpuContext, WgpuRenderError> {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        if let Some(backends) = backends {
            descriptor.backends = backends;
        }
        let instance = wgpu::Instance::new(descriptor);
        GpuContext::request_with_requirements(instance, None, requirements)
    }

    /// Starts an app with its existing image targets and an optional primary image to register.
    pub fn new(
        gpu: GpuContext,
        app: App,
        primary_image: Option<RenderImagePacket>,
        config: OffscreenRunnerConfig,
    ) -> Result<Self, OffscreenRunnerError> {
        Self::start_with_renderer(Renderer::new(gpu), app, primary_image, config)
    }

    /// Starts an app whose logical primary window is backed by an offscreen image.
    pub fn new_window(
        gpu: GpuContext,
        mut app: App,
        config: OffscreenRunnerConfig,
    ) -> Result<Self, OffscreenRunnerError> {
        Self::prepare(&mut app, None, config)?;
        app.init_resource::<nara_window::LifecycleStateMachine>()?;
        let image = RenderImage2d::allocate_handle()?;
        let mut runner = Self::start::<OffscreenRunnerError>(
            Renderer::new(gpu),
            app,
            Some(image),
            config,
            |_, _| Ok(()),
        )?;
        runner.window = Some(WindowBacking::default());
        runner.refresh_window()?;
        if runner
            .window
            .as_ref()
            .and_then(|backing| backing.window.as_ref())
            .is_none()
        {
            return Err(OffscreenRunnerError::MissingPrimaryWindow);
        }
        Ok(runner)
    }

    /// Starts a new runtime on an existing renderer, adopting any nonconflicting app passes.
    pub fn start_with_renderer(
        renderer: Renderer,
        mut app: App,
        primary_image: Option<RenderImagePacket>,
        config: OffscreenRunnerConfig,
    ) -> Result<Self, OffscreenRunnerError> {
        Self::prepare(&mut app, primary_image, config)?;
        Self::start(
            renderer,
            app,
            primary_image.map(RenderImagePacket::image),
            config,
            |_, _| Ok(()),
        )
    }

    /// Allocates and registers a primary image before the caller sets up the scene.
    pub fn builder(
        gpu: GpuContext,
        mut app: App,
        extent: Extent2d,
        config: OffscreenRunnerConfig,
    ) -> Result<OffscreenRunnerBuilder, OffscreenRunnerError> {
        let primary = RenderImagePacket::new(RenderImage2d::allocate_handle()?, extent)?;
        Self::prepare(&mut app, Some(primary), config)?;
        Ok(OffscreenRunnerBuilder {
            gpu,
            app,
            primary,
            config,
        })
    }

    fn prepare(
        app: &mut App,
        primary: Option<RenderImagePacket>,
        _config: OffscreenRunnerConfig,
    ) -> Result<(), OffscreenRunnerError> {
        init_telemetry_resources(app)?;
        if let Some(image) = primary {
            app.init_resource::<RenderImageTargets>()?
                .world_mut()?
                .resource_mut::<RenderImageTargets>()
                .insert(image);
        }
        #[cfg(feature = "render-diagnostics")]
        if _config.diagnostics {
            app.init_resource::<RenderDiagnostics>()?
                .world_mut()?
                .resource_mut::<RenderDiagnostics>()
                .set_enabled(true);
        }
        Ok(())
    }

    fn start<E: From<OffscreenRunnerError>>(
        renderer: Renderer,
        app: App,
        primary: Option<Handle<RenderImage2d>>,
        config: OffscreenRunnerConfig,
        configure: impl FnOnce(&mut Renderer, &mut World) -> Result<(), E>,
    ) -> Result<Self, E> {
        let mut transition = crate::device::DeviceTransition::default();
        transition.track(renderer.context());
        transition.history.install(
            renderer.context().epoch().nonzero().get(),
            std::time::Instant::now(),
        );
        let mut runner = Self {
            worker: Default::default(),
            returned: Default::default(),
            pending: None,
            extent: None,
            status: Default::default(),
            runtime: RuntimeInstance::start(app).map_err(OffscreenRunnerError::from)?,
            #[cfg(any(
                feature = "render-diagnostics",
                all(
                    feature = "dev-runtime",
                    any(windows, target_os = "linux", target_os = "macos")
                )
            ))]
            pressure_epoch: Some(renderer.context().epoch().nonzero().get()),
            renderer,
            transition,
            readback: RefCell::new(FrameReadback::default()),
            primary,
            config,
            frame_index: 0,
            samples: TimingSamples::default(),
            window: None,
            resume_serial: 0,
        };
        if let Some(machine) = runner
            .runtime
            .world()
            .get_resource::<nara_window::LifecycleStateMachine>()
            && machine.snapshot(None).gpu_epoch.is_none()
        {
            machine
                .record(nara_window::LifecycleEvent::DeviceAvailable {
                    epoch: runner.renderer.context().epoch().nonzero(),
                })
                .map_err(OffscreenRunnerError::from)?;
        }
        runner.adopt_pending_passes()?;
        let outcome = runner
            .runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    world.insert_resource(runner.transition.history.stats);
                    world.insert_resource(runner.renderer.idle_texture_cap());
                    crate::install_render_config(world, runner.renderer.context());
                    let result = configure(&mut runner.renderer, world);
                    world.insert_resource(runner.renderer.idle_texture_cap());
                    let resolved = world
                        .resource::<crate::ResolvedRenderConfig>()
                        .effective(world);
                    world.insert_resource(resolved);
                    result
                })
            })
            .map_err(OffscreenRunnerError::from)?;
        if let Some(fault) = outcome.post_operation_fault {
            return Err(
                OffscreenRunnerError::from(nara_app::RuntimeScopeError::Faulted { fault }).into(),
            );
        }
        outcome.output?;
        #[cfg(any(
            feature = "render-diagnostics",
            all(
                feature = "dev-runtime",
                any(windows, target_os = "linux", target_os = "macos")
            )
        ))]
        runner.sync_health()?;
        Ok(runner)
    }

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
        let (frame, start) = self.pending.take().expect("in-flight frame");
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
        if self.worker.get_mut().is_none() {
            *self.worker.get_mut() = Some(PipelinedRenderWorker::new()?);
        }

        let job = match self
            .renderer
            .extract_pipelined_frame(self.runtime.world(), &frame.0, &[])
        {
            Ok(job) => job,
            Err(error) => return self.reject(&frame, error),
        };
        let renderer = self.renderer.take_for_handoff();
        let previous = self
            .worker
            .get_mut()
            .as_mut()
            .unwrap()
            .submit_extracted(renderer, job)?;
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

    fn observe_device_loss(&mut self) -> Result<(), OffscreenRunnerError> {
        if self.renderer.context().is_lost() {
            self.record_device_loss(std::time::Instant::now())?;
        }
        Ok(())
    }
    fn record_device_loss(&mut self, now: std::time::Instant) -> Result<(), OffscreenRunnerError> {
        let epoch = self.renderer.context().epoch().nonzero();
        let before = self.gpu_recovery();
        self.transition.history.lose(epoch.get(), now);
        if before != self.gpu_recovery() {
            let outcome = self.runtime.with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    world.insert_resource(self.transition.history.stats);
                    #[cfg(any(
                        feature = "render-diagnostics",
                        all(
                            feature = "dev-runtime",
                            any(windows, target_os = "linux", target_os = "macos")
                        )
                    ))]
                    crate::recovery::publish_health(world, None);
                })
            })?;
            if let Some(fault) = outcome.post_operation_fault {
                return Err(nara_app::RuntimeScopeError::Faulted { fault }.into());
            }
        }
        if let Some(machine) = self
            .runtime
            .world()
            .get_resource::<nara_window::LifecycleStateMachine>()
            && machine.gpu().phase == nara_window::RecoveryPhase::Available
        {
            machine.record(nara_window::LifecycleEvent::DeviceLost { epoch })?;
        }
        Ok(())
    }
    fn refresh_window(&mut self) -> Result<(), OffscreenRunnerError> {
        self.observe_device_loss()?;
        if let Some(backing) = &mut self.window {
            backing.refresh(&mut self.runtime, &mut self.renderer)?;
        }
        self.sync_pressure();
        #[cfg(any(
            feature = "render-diagnostics",
            all(
                feature = "dev-runtime",
                any(windows, target_os = "linux", target_os = "macos")
            )
        ))]
        self.sync_health()?;
        Ok(())
    }

    #[cfg(any(
        feature = "render-diagnostics",
        all(
            feature = "dev-runtime",
            any(windows, target_os = "linux", target_os = "macos")
        )
    ))]
    fn live_pressure(&self) -> Option<nara_render_core::gpu::RenderMemoryPressure> {
        let ctx = self.renderer.context();
        let epoch = ctx.epoch().nonzero();
        let lifecycle = self
            .runtime
            .world()
            .get_resource::<nara_window::LifecycleStateMachine>();
        (self.pressure_epoch == Some(epoch.get())
            && self.transition.history.is_live(epoch.get())
            && !ctx.is_lost()
            && lifecycle.is_none_or(|m| m.snapshot(None).gpu_epoch == Some(epoch)))
        .then(|| {
            nara_render_core::gpu::RenderMemoryPressure(self.renderer.effective_memory_pressure())
        })
    }

    #[cfg(any(
        feature = "render-diagnostics",
        all(
            feature = "dev-runtime",
            any(windows, target_os = "linux", target_os = "macos")
        )
    ))]
    fn sync_health(&mut self) -> Result<(), OffscreenRunnerError> {
        let effective = self.live_pressure();
        let outcome = self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                crate::recovery::publish_health(world, effective);
            })
        })?;
        if let Some(fault) = outcome.post_operation_fault {
            return Err(nara_app::RuntimeScopeError::Faulted { fault }.into());
        }
        Ok(())
    }

    fn sync_pressure(&mut self) {
        let suspended = matches!(
            self.runtime.simulation_availability(),
            nara_app::SimulationAvailability::Suspended
        );
        let resume = self.runtime.resume_simulation_report().resume_serial;
        if suspended || resume != self.resume_serial {
            self.transition.history.interrupt();
        }
        crate::sync_host_pressure(
            &mut self.renderer,
            self.runtime.world(),
            suspended,
            &mut self.resume_serial,
            resume,
        );
    }

    fn adopt_pending_passes(&mut self) -> Result<(), OffscreenRunnerError> {
        let renderer = &mut self.renderer;
        let outcome = self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                let result = renderer.adopt_passes(world);
                if result.is_err() {
                    world.remove_non_send::<RenderPassRegistry>();
                }
                result
            })
        })?;
        if let Some(fault) = outcome.post_operation_fault {
            return Err(nara_app::RuntimeScopeError::Faulted { fault }.into());
        }
        Ok(outcome.output?)
    }

    #[cfg(feature = "render-diagnostics")]
    fn publish_diagnostics(
        &mut self,
        output: &RenderFrameOutput,
        primary: Option<&RenderFramePacket>,
    ) -> Result<(), OffscreenRunnerError> {
        let outcome = self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                if let Some(mut diagnostics) = world.get_resource_mut::<RenderDiagnostics>() {
                    let auxiliary_frames = output
                        .images
                        .iter()
                        .filter(|(packet, _)| Some(packet.image()) != self.primary)
                        .filter_map(|(packet, _)| {
                            output
                                .report
                                .presented_packet(RenderFrameTarget::Image(*packet))
                        });
                    for frame in auxiliary_frames.chain(primary) {
                        diagnostics.presented(&self.renderer, frame, &output.report);
                    }
                }
            });
        })?;
        if let Some(fault) = outcome.post_operation_fault {
            return Err(nara_app::RuntimeScopeError::Faulted { fault }.into());
        }
        Ok(())
    }

    /// Reads the primary output as tightly packed, premultiplied sRGB RGBA8.
    pub fn readback_primary(
        &self,
        output: &RenderFrameOutput,
    ) -> Result<Vec<u8>, OffscreenRunnerError> {
        self.readback_target(
            output,
            self.primary.ok_or(OffscreenRunnerError::NoPrimaryImage)?,
        )
    }

    /// Reads an image output as tightly packed, premultiplied sRGB RGBA8.
    pub fn readback_target(
        &self,
        output: &RenderFrameOutput,
        image: Handle<RenderImage2d>,
    ) -> Result<Vec<u8>, OffscreenRunnerError> {
        self.read_image(&Self::image(output, image)?.1)
    }

    /// Writes the primary output as a straight-alpha sRGB PNG.
    pub fn write_primary_png(
        &self,
        output: &RenderFrameOutput,
        path: impl AsRef<Path>,
    ) -> Result<(), OffscreenRunnerError> {
        let (packet, image) = Self::image(
            output,
            self.primary.ok_or(OffscreenRunnerError::NoPrimaryImage)?,
        )?;
        let extent = packet.extent();
        let mut pixels = self.read_image(image)?;
        unpremultiply_srgb_rgba8(&mut pixels);
        Ok(write_rgba8_png(path, extent.width, extent.height, &pixels)?)
    }

    fn image(
        output: &RenderFrameOutput,
        image: Handle<RenderImage2d>,
    ) -> Result<&(RenderImagePacket, WgpuImageOutput), OffscreenRunnerError> {
        output
            .images
            .iter()
            .find(|(packet, _)| packet.image() == image)
            .ok_or(OffscreenRunnerError::MissingImage(image))
    }

    /// Returns whether the runner's reusable readback staging buffer is currently populated.
    pub fn has_cached_readback(&self) -> bool {
        self.readback.borrow().has_staging_buffer()
    }

    fn read_image(&self, image: &WgpuImageOutput) -> Result<Vec<u8>, OffscreenRunnerError> {
        self.wait_for_worker()?;
        if let Some(reply) = self.returned.get() {
            reply.output.as_ref().map_err(Clone::clone)?;
        }
        Ok(self.readback.borrow_mut().read_image_rgba8(
            self.renderer().context(),
            image,
            self.config.readback_timeout,
        )?)
    }

    /// Controls sample collection for subsequent frames and preserves existing samples.
    pub fn set_collect_timings(&mut self, collect: bool) {
        self.config.collect_timings = collect;
    }

    /// Discards timing samples and frees their storage.
    pub fn clear_timings(&mut self) {
        self.samples = TimingSamples::default();
    }

    /// Summarizes successful steady submissions and their completed timestamp samples.
    pub fn timing_summary(&self) -> OffscreenTimingSummary {
        self.samples.summarize()
    }

    /// Retires the runtime and returns the renderer with its warmed passes and caches.
    pub fn into_renderer(mut self) -> Result<Renderer, OffscreenRunnerError> {
        self.flush_and_sync()?;
        self.worker.get_mut().take();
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

pub use nara_render_settings::OffscreenDurationSummary;

#[cfg(feature = "timestamp-support")]
#[derive(Debug, Clone, PartialEq)]
pub struct OffscreenPassSummary {
    pub target: RenderTarget,
    pub id: PassId,
    pub duration: OffscreenDurationSummary,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct OffscreenTimingSummary {
    /// Number of steady samples evicted since the last explicit reset.
    pub dropped_timing_samples: u64,
    /// Zero-based steady sample indices, inclusive.
    pub retained_range: Option<std::ops::RangeInclusive<u64>>,
    /// CPU time includes submission and, for `step`, runtime update. GPU waits are excluded.
    pub cpu: Option<OffscreenDurationSummary>,
    #[cfg(feature = "timestamp-support")]
    pub gpu: Option<OffscreenDurationSummary>,
    /// Timings grouped by target and pass ID in order of first appearance in the compiled graph.
    #[cfg(feature = "timestamp-support")]
    pub passes: Vec<OffscreenPassSummary>,
    /// Inclusive GPU subpass durations by label. Repeated occurrences in a
    /// submission contribute one summed sample. Missing timestamps are skipped.
    #[cfg(feature = "timestamp-support")]
    pub scope_timings: BTreeMap<String, OffscreenDurationSummary>,
}

impl fmt::Display for OffscreenTimingSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fn write_duration(
            f: &mut fmt::Formatter<'_>,
            summary: Option<OffscreenDurationSummary>,
        ) -> fmt::Result {
            match summary {
                Some(summary) => write!(f, "{summary}"),
                None => f.write_str("unavailable"),
            }
        }

        f.write_str("CPU frame: ")?;
        write_duration(f, self.cpu)?;
        #[cfg(feature = "timestamp-support")]
        {
            f.write_str(" | GPU total: ")?;
            write_duration(f, self.gpu)?;
            for pass in &self.passes {
                write!(
                    f,
                    "\n  {:?} / {:<30} {}",
                    pass.target, pass.id.0, pass.duration
                )?;
            }
            for (label, duration) in &self.scope_timings {
                write!(f, "\n    scope / {label:<30} {duration}")?;
            }
        }
        Ok(())
    }
}

const TIMING_CAPACITY: usize = 100_000;

#[cfg(feature = "timestamp-support")]
#[derive(Default)]
struct TimingSeries(VecDeque<(u64, Duration)>);
#[cfg(feature = "timestamp-support")]
impl TimingSeries {
    fn retain_from(&mut self, first: u64) -> bool {
        while self.0.front().is_some_and(|(index, _)| *index < first) {
            self.0.pop_front();
        }
        !self.0.is_empty()
    }
    fn summary(&self) -> Option<OffscreenDurationSummary> {
        OffscreenDurationSummary::from_samples(&self.0.iter().map(|(_, d)| *d).collect::<Vec<_>>())
    }
}
#[derive(Default)]
struct TimingSamples {
    dropped: u64,
    cpu: VecDeque<Duration>,
    #[cfg(feature = "timestamp-support")]
    gpu: TimingSeries,
    #[cfg(feature = "timestamp-support")]
    scopes: BTreeMap<&'static str, TimingSeries>,
    #[cfg(feature = "timestamp-support")]
    passes: Vec<(RenderTarget, PassId, TimingSeries)>,
}

impl TimingSamples {
    fn record_cpu(&mut self, elapsed: Duration) {
        if self.cpu.len() == TIMING_CAPACITY {
            self.cpu.pop_front();
            self.dropped += 1;
            #[cfg(feature = "timestamp-support")]
            {
                self.gpu.retain_from(self.dropped);
                self.scopes.retain(|_, s| s.retain_from(self.dropped));
                self.passes
                    .retain_mut(|(_, _, s)| s.retain_from(self.dropped));
            }
        }
        self.cpu.push_back(elapsed);
    }
    fn current_index(&self) -> u64 {
        self.dropped + self.cpu.len().saturating_sub(1) as u64
    }

    #[cfg(feature = "timestamp-support")]
    fn record_gpu(&mut self, renderer: &Renderer, ticket: SubmissionTicket) {
        let Some((timing, passes)) = renderer.gpu_timings_for_submission(ticket) else {
            return;
        };
        let index = self.current_index();
        self.gpu.0.push_back((index, timing.duration));
        if let Some(timings) = passes {
            // Use this ticket's tree. The latest completed sample may belong to another frame.
            self.record_scopes(
                timings
                    .scopes()
                    .flat()
                    .iter()
                    .map(|scope| (scope.kind, scope.gpu_duration)),
            );
            for pass in timings.passes.iter() {
                if let Some(duration) = pass.duration {
                    if let Some((_, _, samples)) = self
                        .passes
                        .iter_mut()
                        .find(|(target, id, _)| *target == pass.target && *id == pass.id)
                    {
                        samples.0.push_back((index, duration));
                    } else {
                        self.passes.push((
                            pass.target,
                            pass.id,
                            TimingSeries(VecDeque::from([(index, duration)])),
                        ));
                    }
                }
            }
        }
    }

    #[cfg(feature = "timestamp-support")]
    fn record_scopes(&mut self, scopes: impl Iterator<Item = (GpuScopeKind, Option<Duration>)>) {
        let mut frame = BTreeMap::<_, Duration>::new();
        for (kind, duration) in scopes {
            if let (GpuScopeKind::Subpass(label), Some(elapsed)) = (kind, duration) {
                *frame.entry(label).or_default() += elapsed;
            }
        }
        for (label, elapsed) in frame {
            let index = self.current_index();
            self.scopes
                .entry(label)
                .or_default()
                .0
                .push_back((index, elapsed));
        }
    }

    fn summarize(&self) -> OffscreenTimingSummary {
        OffscreenTimingSummary {
            dropped_timing_samples: self.dropped,
            retained_range: (!self.cpu.is_empty()).then(|| self.dropped..=self.current_index()),
            cpu: OffscreenDurationSummary::from_samples(
                &self.cpu.iter().copied().collect::<Vec<_>>(),
            ),
            #[cfg(feature = "timestamp-support")]
            gpu: self.gpu.summary(),
            #[cfg(feature = "timestamp-support")]
            scope_timings: self
                .scopes
                .iter()
                .filter_map(|(&label, samples)| Some((label.to_owned(), samples.summary()?)))
                .collect(),
            #[cfg(feature = "timestamp-support")]
            passes: self
                .passes
                .iter()
                .filter_map(|(target, id, samples)| {
                    Some(OffscreenPassSummary {
                        target: *target,
                        id: *id,
                        duration: samples.summary()?,
                    })
                })
                .collect(),
        }
    }
}

#[cfg(all(test, feature = "timestamp-support"))]
mod scope_tests {
    use super::*;

    #[test]
    fn nested_scopes_count_once_per_measured_frame() {
        let mut samples = TimingSamples::default();
        let empty = samples.summarize().to_string();
        assert_eq!(empty, "CPU frame: unavailable | GPU total: unavailable");
        for ms in 1..=20 {
            let scope = GpuScopeKind::Subpass("nara.test.child");
            samples.record_scopes(
                [
                    (GpuScopeKind::Frame, Some(Duration::from_secs(1))),
                    (scope, Some(Duration::from_millis(ms))),
                    (scope, Some(Duration::from_millis(1))),
                    (GpuScopeKind::Subpass("nara.test.missing"), None),
                ]
                .into_iter(),
            );
        }
        let summary = samples.summarize();
        assert_eq!(summary.scope_timings.len(), 1);
        let stats = summary.scope_timings["nara.test.child"];
        assert_eq!(stats.samples, 20);
        assert_eq!(stats.median, Duration::from_micros(11500));
        assert_eq!(stats.p95, Duration::from_millis(20));
        assert!((stats.mean_ms - 11.5).abs() < 1e-9);
        assert!(
            summary
                .to_string()
                .starts_with(&format!("{empty}\n    scope / nara.test.child"))
        );
        assert!(summary.to_string().ends_with(&stats.to_string()));
    }
}

#[test]
fn offscreen_device_requirements_include_registered_shader_owners() {
    use nara_render_core::{
        ExtractedView, ViewPipelineId,
        gpu::{RenderPassContext, RenderViewPass, ViewGraph, ViewPassResources, ViewStepId},
    };
    struct Owner(u8);
    impl RenderViewPass for Owner {
        fn pipeline_cache_fingerprint(&self) -> Option<[u8; 32]> {
            Some([self.0; 32])
        }
        fn plan(&self, _: &mut ViewGraph<'_>, _: &ExtractedView) -> Result<(), WgpuRenderError> {
            Ok(())
        }
        fn record(
            &mut self,
            _: &mut RenderPassContext<'_>,
            _: &ExtractedView,
            _: ViewStepId,
            _: ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError> {
            unreachable!()
        }
    }
    let key = |byte| {
        let mut registry = RenderPassRegistry::default();
        registry
            .register_view_pass(ViewPipelineId::RENDER_3D, Owner(byte))
            .unwrap();
        OffscreenRunner::requirements_for_passes(None, &registry)
            .pipeline_cache
            .unwrap()
            .shader_fingerprint
    };
    assert_ne!(key(1), key(2));
}

#[test]
fn steady_timings_slide_without_clearing_or_retaining_sparse_old_scopes() {
    let mut samples = TimingSamples::default();
    samples.record_cpu(Duration::from_secs(5));
    #[cfg(feature = "timestamp-support")]
    samples.record_scopes(std::iter::once((
        GpuScopeKind::Subpass("old"),
        Some(Duration::ZERO),
    )));
    for ns in 1..=100_001 {
        samples.record_cpu(Duration::from_nanos(ns));
    }
    let summary = samples.summarize();
    assert_eq!(summary.dropped_timing_samples, 2);
    assert_eq!(summary.retained_range, Some(2..=100_001));
    let cpu = summary.cpu.unwrap();
    assert_eq!(cpu.samples, 100_000);
    assert_eq!(cpu.min, Duration::from_nanos(2));
    assert_eq!(cpu.max, Duration::from_nanos(100_001));
    #[cfg(feature = "timestamp-support")]
    assert!(summary.scope_timings.is_empty());
}

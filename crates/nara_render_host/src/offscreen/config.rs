//! Runner options, setup and typed errors.

use super::*;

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
    pub(super) gpu: GpuContext,
    pub(super) app: App,
    pub(super) primary: RenderImagePacket,
    pub(super) config: OffscreenRunnerConfig,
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

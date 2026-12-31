//! Direct WGPU presentation for a Winit session.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Display,
    sync::Arc,
    time::Duration,
};

use bevy_platform::time::Instant;
mod feedback;
pub use feedback::DesktopGpuHealth;
use nara_app::{
    App, AppExit, AppRunError, FrameExecutionStart, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId, RuntimeGeneration, RuntimeInstance, RuntimeState,
};
use nara_asset::Handle;
use nara_ecs::{QueryState, Resource, World};
use nara_window::{
    LifecycleEvent as Event, LifecycleStateMachine as Lifecycle, PrimaryWindowId,
    RecoveryPhase as Phase, RecoveryResult, RecoveryTicket, TransitionOutcome, WINDOW_PLUGIN_ID,
    Window, WindowId,
    backend::{
        BackendWindowHandles, PresentedWindowIme, WindowPresentationRequirement,
        WindowPresentationStamp, WindowSurfaceStamp, WindowSurfaceState,
    },
    winit::{
        WinitMaintenanceWake, WinitPresentationDriver, WinitPresentationProgress, WinitRunner,
    },
};

#[cfg(not(target_family = "wasm"))]
use nara_render_core::gpu::PipelineCacheConfig;
#[cfg(feature = "render-diagnostics")]
use nara_render_core::gpu::RenderDiagnostics;
#[cfg(any(target_os = "windows", target_os = "linux"))]
use nara_render_core::gpu::retire_on_worker_with;
#[cfg(all(feature = "timestamp-support", not(target_family = "wasm")))]
use nara_render_core::gpu::{GpuProfilerConfig, render_stats_enabled};
use nara_render_core::{
    Extent2d, ExtractedViews, RENDER_PLUGIN_ID, RenderFrame, RenderFrameBuilder, RenderFramePacket,
    RenderFramePacketError, RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderTarget,
    WorldInputMapping2d,
    gpu::{
        DeviceLifecycle, DeviceLifecycleState, GpuContext, GpuDeviceRequirements, GpuSubmission,
        GpuTelemetry, GpuWorkStatus, RenderPassRegistry, RenderShaderErrors, Renderer,
        WgpuNativeWorkStats, WgpuRenderError,
    },
    runtime_integration::{clear_presented_window_frame, clear_presented_world_frame},
    world_pointer::publish_managed_world_frame,
};
#[cfg(all(feature = "timestamp-support", not(target_family = "wasm")))]
use nara_render_settings::OffscreenDurationSummary;

use crate::surface::{DesktopSurface, SurfaceAcquisition, SurfaceError};
use crate::{StartupPhase, StartupProgress};

#[cfg(not(target_arch = "wasm32"))]
const GPU_POLL_INTERVAL: Duration = Duration::from_millis(2);
const SURFACE_RETRY_INTERVAL: Duration = Duration::from_millis(16);

#[cfg(target_arch = "wasm32")]
mod web;

/// Shared with the asynchronous device request so the adapter and device stages use one clock.
#[derive(Resource, Clone)]
pub struct StartupTimeline {
    start: Instant,
    latest: Arc<std::sync::Mutex<Option<StartupProgress>>>,
}

impl Default for StartupTimeline {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            latest: Default::default(),
        }
    }
}

impl StartupTimeline {
    pub fn latest(&self) -> Option<StartupProgress> {
        *self
            .latest
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn enter(&self, phase: StartupPhase) {
        self.publish(phase, 0, None);
    }

    fn prewarm(&self, report: nara_render_core::gpu::PsoPrewarmReport) {
        debug_assert_eq!(
            report.pending,
            report.queued + report.validating + report.waiting_assets
        );
        debug_assert_eq!(
            report.planned,
            report.pending + report.resident + report.failed + report.unsupported
        );
        debug_assert_eq!(report.resident, report.compiled + report.cache_hits);
        self.publish(
            StartupPhase::PipelinePrewarm,
            report.resident as u64,
            Some(report.planned as u64),
        );
    }

    fn publish(&self, phase: StartupPhase, completed: u64, total: Option<u64>) {
        let progress = StartupProgress {
            phase,
            completed,
            total,
            elapsed_ms: self.start.elapsed().as_millis() as u64,
        };
        let mut latest = self
            .latest
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if progress.follows(*latest) {
            *latest = Some(progress);
            drop(latest);
            #[cfg(target_arch = "wasm32")]
            web::emit_progress(progress);
        }
    }
}

/// Facts published after the rendered surface texture is handed to WGPU for presentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesktopPresentedFrame {
    pub window: WindowId,
    pub frame_index: u64,
    pub surface_generation: u64,
    pub presentation: WindowPresentationStamp,
    pub extent: Extent2d,
    pub present_mode: wgpu::PresentMode,
    pub direct_surface: bool,
    /// World instances submitted to this window by the registered view passes.
    pub world_instances: usize,
    pub work: WgpuNativeWorkStats,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DesktopErrorKind {
    Other,
    DeviceLost,
    RendererFallback,
}

/// The last completed native presentation. A skipped frame leaves this observation intact.
#[derive(Debug, Default, Resource)]
pub struct DesktopPresentation {
    latest: Option<DesktopPresentedFrame>,
    windows: BTreeMap<WindowId, DesktopPresentedFrame>,
    last_error: Option<String>,
    last_error_kind: Option<DesktopErrorKind>,
}

impl DesktopPresentation {
    pub const fn latest(&self) -> Option<DesktopPresentedFrame> {
        self.latest
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub const fn is_device_lost(&self) -> bool {
        matches!(self.last_error_kind, Some(DesktopErrorKind::DeviceLost))
    }

    pub const fn is_renderer_fallback(&self) -> bool {
        matches!(
            self.last_error_kind,
            Some(DesktopErrorKind::RendererFallback)
        )
    }

    pub fn presented_in(&self, window: WindowId) -> Option<DesktopPresentedFrame> {
        self.windows.get(&window).copied()
    }

    fn set_error(&mut self, error: Option<(String, DesktopErrorKind)>) {
        match error {
            Some((message, kind)) => {
                self.last_error = Some(message);
                self.last_error_kind = Some(kind);
            }
            None => {
                self.last_error = None;
                self.last_error_kind = None;
            }
        }
    }
}

/// Installs the direct WGPU desktop runner and its presentation observation.
#[derive(Debug, Default)]
pub struct DesktopPresentationPlugin;

const ID: PluginId = PluginId::new("nara.winit-runner");
const DECLARATION: PluginDeclaration = PluginDeclaration::new(ID, PluginCategory::Platform)
    .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
    .requires_plugins(&[WINDOW_PLUGIN_ID, RENDER_PLUGIN_ID]);

impl Plugin for DesktopPresentationPlugin {
    fn declaration() -> &'static PluginDeclaration {
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        if let Some(owner) = app.world().get_resource::<WindowPresentationRequirement>() {
            return Err(PluginError::SetupFailed {
                plugin: ID,
                message: format!("{} already owns window presentation", owner.backend()),
            });
        }
        app.insert_resource(WindowPresentationRequirement::new("wgpu"))?;
        app.init_resource::<DesktopPresentation>()?;
        app.init_resource::<crate::GpuRecoveryStats>()?;
        use nara_ecs::IntoScheduleConfigs;
        use nara_render_core::{CameraCanvasInputs, CameraCanvasSet};
        app.init_resource::<CameraCanvasInputs>()?
            .init_resource::<feedback::Resolution>()?
            .init_resource::<nara_render_settings::FramePacingConfig>()?
            .add_systems(
                nara_app::CoreStage::Extract,
                feedback::collect
                    .after(CameraCanvasSet::Collect)
                    .before(CameraCanvasSet::Resolve),
            )?;
        app.init_resource::<StartupTimeline>()?;
        app.world()
            .resource::<StartupTimeline>()
            .enter(StartupPhase::AppSetup);
        app.set_runner(run);
        Ok(())
    }
}

#[cfg(all(
    feature = "dev-runtime",
    any(target_os = "linux", target_os = "macos", windows)
))]
mod dev_session;

#[cfg(not(target_arch = "wasm32"))]
fn run(app: App) -> Result<AppExit, AppRunError> {
    run_native(app, None)
}

/// Entry point for android_main after installing DesktopPresentationPlugin.
#[cfg(target_os = "android")]
pub fn run_android(
    app: App,
    activity: nara_window::winit::AndroidApp,
) -> Result<AppExit, AppRunError> {
    run_native(
        app,
        Some(nara_window::winit::WinitEventLoop::new(activity)?),
    )
}

#[cfg(not(target_arch = "wasm32"))]
fn run_native(
    app: App,
    event_loop: Option<nara_window::winit::WinitEventLoop>,
) -> Result<AppExit, AppRunError> {
    app.world()
        .get_resource::<StartupTimeline>()
        .ok_or_else(|| AppRunError::runner("DesktopPresentationPlugin is missing"))?
        .enter(StartupPhase::SceneBuild);
    #[cfg(all(
        feature = "dev-runtime",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    if app
        .world()
        .contains_resource::<nara_dev_runtime::DevLaunchConfig>()
    {
        return dev_session::run(app);
    }
    let runtime = RuntimeInstance::start(app)?;
    let session = WinitRunner::default().run_with_presentation_on(
        runtime,
        Box::new(DesktopPresentationDriver::default()),
        Duration::from_secs(5),
        event_loop,
    );
    session
        .into_retired()
        .map_err(|_| AppRunError::runner("could not finish retiring the desktop window"))?
        .result
}

#[cfg(target_arch = "wasm32")]
fn run(app: App) -> Result<AppExit, AppRunError> {
    app.world()
        .resource::<StartupTimeline>()
        .enter(StartupPhase::SceneBuild);
    let runtime = RuntimeInstance::start(app).inspect_err(|error| {
        nara_window::report_web_error(&error.to_string());
    })?;
    WinitRunner::default()
        .spawn_with_presentation(runtime, Box::new(DesktopPresentationDriver::default()))?;
    Ok(AppExit::Success)
}

#[derive(Default)]
enum FirstFrame<T> {
    #[default]
    Awaiting,
    Pending(Vec<T>),
    Interactive,
}

impl<T: Clone> FirstFrame<T> {
    fn starting(&self) -> bool {
        !matches!(self, Self::Interactive)
    }

    // Poll after collecting GPU callbacks and immediately after presentation. A rejected
    // submission must trigger a new draw even if the application has stopped updating.
    fn observe(
        &mut self,
        submitted: Option<&T>,
        status: impl Fn(&T) -> GpuWorkStatus,
        timeline: &StartupTimeline,
    ) -> bool {
        if matches!(self, Self::Awaiting) && submitted.is_some() {
            *self = Self::Pending(Vec::new());
        }
        let Self::Pending(pending) = self else {
            return false;
        };
        // Several presented submissions may be in flight before the first callback.
        pending.extend(submitted.cloned());
        let mut completed = false;
        pending.retain(|ticket| match status(ticket) {
            GpuWorkStatus::Pending => true,
            GpuWorkStatus::Complete => {
                completed = true;
                false
            }
            GpuWorkStatus::Failed | GpuWorkStatus::Cancelled => false,
        });
        if completed {
            *self = Self::Interactive;
            timeline.enter(StartupPhase::Interactive);
            #[cfg(target_arch = "wasm32")]
            web::notify_ready();
        } else if pending.is_empty() {
            *self = Self::Awaiting;
            return true;
        }
        false
    }
}

/// A retry can submit only the targets which were busy on the previous draw.
#[derive(Default)]
struct TargetPublication {
    epoch: Option<nara_render_core::gpu::GpuEpoch>,
    generation: Option<(nara_render_core::RenderFrameSourceGeneration, u64, u64)>,
    submitted: HashSet<RenderTarget>,
}
impl TargetPublication {
    fn revoke(&mut self) {
        self.epoch = None;
        self.generation = None;
        self.submitted.clear();
    }

    fn observe(
        &mut self,
        world: &mut World,
        epoch: nara_render_core::gpu::GpuEpoch,
        packets: &[nara_render_core::RenderFramePacket],
        successes: impl IntoIterator<Item = RenderTarget>,
    ) {
        if self.epoch != Some(epoch) {
            self.revoke();
            self.epoch = Some(epoch);
        }
        let Some(first) = packets.first() else { return };
        let generation = (
            first.source_generation(),
            first.frame_index(),
            first.override_generation(),
        );
        if self.generation != Some(generation) {
            self.generation = Some(generation);
            self.submitted.clear();
        }
        self.submitted.extend(successes);
        let complete = packets
            .iter()
            .all(|packet| self.submitted.contains(&packet.target().logical_id()));
        first.finish_submission(world, complete);
    }
}

// A drawable borrows its surface. Pin the pair in one future, suspend exactly once
// after acquisition, and resume it only after recording has released every view.
// The surface itself returns to the event loop even if queue submission failed.
#[cfg(not(target_family = "wasm"))]
mod drawable {
    use super::*;
    use nara_render_core::gpu::SurfaceFrameTarget;
    use std::{
        future::{Future, poll_fn},
        pin::Pin,
        sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
        },
        task::{Context, Poll, Waker},
    };

    #[derive(Debug)]
    pub(super) enum Unavailable {
        Skipped,
        Detached,
        Error(SurfaceError),
    }
    pub(super) struct Presented {
        pub surface: DesktopSurface,
        pub result: Result<Option<WindowPresentationStamp>, WgpuRenderError>,
        pub wait: u64,
    }
    type Continuation = Pin<Box<dyn Future<Output = Presented> + Send>>;
    pub(super) struct Drawable {
        view: wgpu::TextureView,
        format: wgpu::TextureFormat,
        pub mode: wgpu::PresentMode,
        pub permit: nara_window::PresentationPermit,
        resume: Continuation,
        present: Arc<AtomicBool>,
    }
    impl SurfaceFrameTarget for Drawable {
        type View<'a> = wgpu::TextureView;
        fn format(&self) -> wgpu::TextureFormat {
            self.format
        }
        fn create_view(&self) -> wgpu::TextureView {
            self.view.clone()
        }
        fn texture_view<'a, 'b>(view: &'a Self::View<'b>) -> &'a wgpu::TextureView
        where
            Self: 'b,
        {
            view
        }
    }
    impl Drawable {
        pub fn acquire(
            mut surface: DesktopSurface,
            gpu: GpuContext,
            stamp: WindowSurfaceStamp,
            index: u64,
            extent: Extent2d,
        ) -> Result<Self, Box<(DesktopSurface, Unavailable)>> {
            let slot = Arc::new(Mutex::new(None));
            let signal = slot.clone();
            let present = Arc::new(AtomicBool::new(false));
            let should_present = present.clone();
            let mut resume: Continuation = Box::pin(async move {
                #[allow(unused_mut)]
                let mut wait = 0;
                let result = async {
                    let frame = {
                        let owner = gpu.owner()?;
                        match surface.acquire_owned(
                            &gpu,
                            &owner,
                            stamp,
                            #[cfg(feature = "gpu-resource-stats")]
                            &mut wait,
                        ) {
                            Ok(SurfaceAcquisition::Ready(frame)) if frame.extent() == extent => {
                                frame
                            }
                            other => {
                                *signal.lock().unwrap() = Some(Err(match other {
                                    Ok(SurfaceAcquisition::Skipped) => Unavailable::Skipped,
                                    Ok(_) => Unavailable::Detached,
                                    Err(error) => Unavailable::Error(error),
                                }));
                                return Ok(None);
                            }
                        }
                    };
                    *signal.lock().unwrap() = Some(Ok((
                        frame.create_view().view().clone(),
                        frame.format(),
                        frame.present_mode(),
                        frame.permit(),
                    )));
                    let mut suspend = true;
                    poll_fn(move |_| {
                        if std::mem::take(&mut suspend) {
                            Poll::Pending
                        } else {
                            Poll::Ready(())
                        }
                    })
                    .await;
                    if should_present.load(Ordering::Acquire) {
                        frame.present_timed(
                            &gpu,
                            index,
                            #[cfg(feature = "gpu-resource-stats")]
                            &mut wait,
                        )
                    } else {
                        Ok(None)
                    }
                }
                .await;
                Presented {
                    surface,
                    result,
                    wait,
                }
            });
            let state = resume
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()));
            let metadata = slot.lock().unwrap().take();
            match state {
                Poll::Ready(done) => Err(Box::new((
                    done.surface,
                    done.result
                        .err()
                        .map(|e| Unavailable::Error(SurfaceError::Gpu(e)))
                        .or_else(|| metadata.and_then(Result::err))
                        .unwrap_or(Unavailable::Detached),
                ))),
                Poll::Pending => {
                    let (view, format, mode, permit) = metadata
                        .expect("acquisition must publish before suspension")
                        .expect("only a ready drawable can suspend");
                    Ok(Self {
                        view,
                        format,
                        mode,
                        permit,
                        resume,
                        present,
                    })
                }
            }
        }
        #[cfg(test)]
        pub(super) fn probe(
            surface: DesktopSurface,
            gpu: &GpuContext,
            view: wgpu::TextureView,
            held: Arc<()>,
        ) -> Self {
            let present = Arc::new(AtomicBool::new(false));
            let requested = present.clone();
            Self {
                view,
                format: wgpu::TextureFormat::Rgba8Unorm,
                mode: wgpu::PresentMode::Fifo,
                permit: surface.probe_permit(gpu),
                resume: Box::pin(async move {
                    assert!(!requested.load(Ordering::Acquire));
                    drop(held);
                    Presented {
                        surface,
                        result: Ok(None),
                        wait: 0,
                    }
                }),
                present,
            }
        }

        pub fn finish(self, present: bool) -> Presented {
            drop(self.view);
            self.present.store(present, Ordering::Release);
            pollster::block_on(self.resume)
        }
    }
}

type PresentationResult = (
    wgpu::PresentMode,
    nara_window::PresentationPermit,
    Result<Option<WindowPresentationStamp>, WgpuRenderError>,
);
type PresentationOutcomes = Vec<(WindowId, Extent2d, PresentationResult)>;
struct DrawState {
    frame: RenderFrame,
    index: u64,
    eligible: BTreeMap<WindowId, WindowSurfaceStamp>,
    images: HashSet<Handle<RenderImage2d>>,
    image_packets: HashMap<Handle<RenderImage2d>, (RenderImagePacket, Option<u64>)>,
    configured: Vec<(WindowId, Extent2d, wgpu::TextureFormat)>,
    invalidated: Vec<WindowId>,
    detached: Vec<WindowId>,
    busy: Vec<WindowId>,
    acquire_called: bool,
}
#[cfg(not(target_family = "wasm"))]
type SurfaceReplies = Vec<(RenderFrameTarget, Extent2d, drawable::Drawable)>;

#[cfg(not(target_family = "wasm"))]
fn finish_drawable<T>(
    output: &Result<nara_render_core::gpu::RenderFrameOutput, WgpuRenderError>,
    target: RenderFrameTarget,
    finish: impl FnOnce(bool) -> T,
) -> T {
    finish(
        output
            .as_ref()
            .is_ok_and(|out| out.report.awaiting_presentation(target)),
    )
}

/// Owns the GPU epoch and per-window surface leases for a Winit session.
#[derive(Default)]
pub struct DesktopPresentationDriver {
    feedback: feedback::Feedback,
    #[cfg(any(
        feature = "render-diagnostics",
        all(
            feature = "dev-runtime",
            any(windows, target_os = "linux", target_os = "macos")
        )
    ))]
    worker_pressure: Option<nara_render_core::gpu::RenderMemoryPressure>,
    #[cfg(not(target_family = "wasm"))]
    worker: Option<crate::pipelined::PipelinedRenderWorker<SurfaceReplies>>,
    #[cfg(not(target_family = "wasm"))]
    pending: Option<DrawState>,
    startup: StartupTimeline,
    first_frame: FirstFrame<GpuSubmission>,
    surfaces: BTreeMap<WindowId, SurfaceSlot>,
    image_retries: HashMap<Handle<RenderImage2d>, ImageRetry>,
    renderer: Option<Renderer>,
    resume_serial: u64,
    #[cfg(all(feature = "timestamp-support", not(target_family = "wasm")))]
    stats: Option<PresentationStats>,
    device: DeviceLifecycle,
    transition: crate::device::DeviceTransition,
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    surface_retirement: Option<std::sync::mpsc::Receiver<bool>>,
    wake: Option<WinitMaintenanceWake>,
    windows: Option<QueryState<&'static Window>>,
    last_frame: Option<u64>,
    publication: TargetPublication,
    pending_registration_error: Option<(String, DesktopErrorKind)>,
    #[cfg(not(target_family = "wasm"))]
    pipeline_cache: Option<PipelineCacheConfig>,

    #[cfg(target_arch = "wasm32")]
    web: web::WebPresentation,
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
struct SurfaceRetirement {
    finished: std::sync::mpsc::Sender<bool>,
    wake: Option<WinitMaintenanceWake>,
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
impl Drop for SurfaceRetirement {
    fn drop(&mut self) {
        let _ = self.finished.send(std::thread::panicking());
        if let Some(wake) = &self.wake {
            let _ = wake.notify();
        }
    }
}

#[derive(Default)]
struct SurfaceSlot {
    blocked: bool,
    surface: Option<DesktopSurface>,
    resumed: Option<WindowSurfaceStamp>,
    retry: Option<SurfaceRetry>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RetryKind {
    Surface,
    GpuBusy,
}

#[derive(Clone, Copy)]
struct SurfaceRetry {
    stamp: WindowSurfaceStamp,
    kind: RetryKind,
    at: Instant,
}

impl SurfaceRetry {
    #[cfg(test)]
    fn after_attempt(stamp: WindowSurfaceStamp, now: Instant) -> Option<Self> {
        Some(Self {
            stamp,
            kind: RetryKind::Surface,
            at: now.checked_add(SURFACE_RETRY_INTERVAL)?,
        })
    }

    fn after_gpu_busy(stamp: WindowSurfaceStamp, now: Instant) -> Option<Self> {
        #[cfg(not(target_arch = "wasm32"))]
        let interval = GPU_POLL_INTERVAL;
        #[cfg(target_arch = "wasm32")]
        let interval = SURFACE_RETRY_INTERVAL;
        Some(Self {
            stamp,
            kind: RetryKind::GpuBusy,
            at: now.checked_add(interval)?,
        })
    }
}

struct ImageRetry {
    packet: RenderImagePacket,
    registration: Option<u64>,
    kind: RetryKind,
    at: Instant,
}

fn release_surface(
    world: &World,
    id: WindowId,
    surface: DesktopSurface,
) -> Result<(), AppRunError> {
    let lifecycle = world.get_resource::<Lifecycle>();
    if let Some(machine) = lifecycle {
        surface_lost(machine, id)?;
    }
    surface.release().map_err(desktop_error)?;
    if let Some(machine) = lifecycle {
        surface_retired(machine, id)?;
    }
    Ok(())
}
fn check_recovery(machine: &Lifecycle, primary: WindowId) -> Result<(), AppRunError> {
    if machine.gpu().phase == Phase::Exhausted {
        return Err(desktop_error("GPU device recovery exhausted"));
    }
    if machine
        .window(primary)
        .is_some_and(|w| !w.closing && w.recovery.phase == Phase::Exhausted)
    {
        return Err(desktop_error("primary window surface recovery exhausted"));
    }
    Ok(())
}
fn surface_lost(machine: &Lifecycle, id: WindowId) -> Result<(), AppRunError> {
    if let Some(w) = machine.window(id)
        && let Some(binding) = w.surface_generation
        && w.recovery.phase == Phase::Available
    {
        machine
            .record(Event::SurfaceLost {
                stamp: WindowSurfaceStamp::offscreen(id, binding, w.geometry_revision),
            })
            .map_err(desktop_error)?;
    }
    Ok(())
}
fn surface_retired(machine: &Lifecycle, id: WindowId) -> Result<(), AppRunError> {
    if let Some(w) = machine.window(id)
        && w.recovery.phase == Phase::WaitingForRetirement
        && let Some(ticket) = w.recovery.scheduled
    {
        machine
            .record(Event::RecoveryFinished {
                ticket,
                result: RecoveryResult::Retired,
            })
            .map_err(desktop_error)?;
    }
    Ok(())
}
impl DesktopPresentationDriver {
    #[cfg(not(target_family = "wasm"))]
    pub fn in_flight_depth(&self) -> u32 {
        self.worker
            .as_ref()
            .map_or(0, crate::pipelined::PipelinedRenderWorker::in_flight_depth)
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn worker_thread_id(&self) -> Option<std::thread::ThreadId> {
        self.worker
            .as_ref()
            .map(crate::pipelined::PipelinedRenderWorker::worker_thread_id)
    }

    fn sync_health(&self, world: &mut World, active: bool) {
        if world.get_resource::<crate::GpuRecoveryStats>() != Some(&self.transition.history.stats) {
            world.insert_resource(self.transition.history.stats);
        }
        #[cfg(not(target_family = "wasm"))]
        let worker_in_flight = self.pending.is_some();
        #[cfg(target_family = "wasm")]
        let worker_in_flight = false;
        let installed = world
            .get_resource::<Lifecycle>()
            .and_then(|m| m.snapshot(None).gpu_epoch)
            .is_some_and(|epoch| self.transition.history.is_live(epoch.get()));
        let live = active
            && installed
            && (worker_in_flight
                || (self
                    .renderer
                    .as_ref()
                    .is_some_and(|r| !r.context().is_lost())
                    && world
                        .get_resource::<DesktopPresentation>()
                        .is_some_and(|p| p.latest.is_some())));
        if live {
            self.feedback.publish(world, worker_in_flight);
        } else {
            world.remove_resource::<DesktopGpuHealth>();
        }
        #[cfg(any(
            feature = "render-diagnostics",
            all(
                feature = "dev-runtime",
                any(windows, target_os = "linux", target_os = "macos")
            )
        ))]
        {
            let effective = if !live {
                None
            } else if worker_in_flight {
                self.worker_pressure
            } else {
                self.renderer.as_ref().map(|renderer| {
                    nara_render_core::gpu::RenderMemoryPressure(
                        renderer.effective_memory_pressure(),
                    )
                })
            };
            crate::recovery::publish_health(world, effective);
        }
    }

    /// Drain presentation before inspecting a pick, capturing, or changing surface ownership.
    #[cfg(not(target_family = "wasm"))]
    pub fn flush_and_sync(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
    ) -> Result<(), AppRunError> {
        let Some(worker) = &mut self.worker else {
            return Ok(());
        };
        let Some(reply) = worker.flush_and_sync().map_err(desktop_error)? else {
            return Ok(());
        };
        let result = self.finish_reply(world, handles, reply, true);
        self.sync_health(world, result.is_ok());
        result
    }

    #[cfg(not(target_family = "wasm"))]
    fn finish_reply(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
        mut reply: crate::pipelined::CompletedPipelinedFrame<SurfaceReplies>,
        allow_present: bool,
    ) -> Result<(), AppRunError> {
        let state = self
            .pending
            .take()
            .ok_or_else(|| desktop_error("missing pending presentation"))?;
        let mut wait = 0;
        let mut outcomes = Vec::new();
        self.renderer = Some(reply.renderer);
        if let Ok(output) = &reply.output {
            self.feedback.submitted(&output.report.ticket);
        }
        if let Ok(output) = &mut reply.output
            && let Err(error) = self
                .renderer
                .as_mut()
                .unwrap()
                .finish_pipelined_output(world, output)
        {
            reply.output = Err(error);
        }
        for (target, extent, drawable) in reply.presentation {
            let mode = drawable.mode;
            let permit = drawable.permit;
            let done = finish_drawable(&reply.output, target, |present| {
                drawable.finish(
                    allow_present
                        && present
                        && handles.is_surface_target_active(permit.surface().window),
                )
            });
            let id = done.surface.window;
            self.surfaces.entry(id).or_default().surface = Some(done.surface);
            wait += done.wait;
            outcomes.push((id, extent, (mode, permit, done.result)));
        }
        if !allow_present && let Err(error) = reply.output {
            return Err(desktop_error(error));
        }
        if !self.finish_draw(world, handles, state, Some(reply.output), outcomes, wait)? {
            self.last_frame = None;
        }
        Ok(())
    }

    /// Join independently of World access. If the scope is closed, dropping the
    /// unread reply discards its views, frames and surfaces before returning.
    #[cfg(not(target_family = "wasm"))]
    fn shutdown_worker(
        &mut self,
        runtime: &mut RuntimeInstance,
        handles: &BackendWindowHandles,
    ) -> Result<(), AppRunError> {
        let reply = self
            .worker
            .take()
            .map(|worker| worker.shutdown())
            .transpose()
            .map(Option::flatten);
        let result = match reply {
            Err(error) => Err(desktop_error(error)),
            Ok(None) => Ok(()),
            Ok(Some(reply)) if runtime.state() == RuntimeState::Stopped => {
                reply.output.map(drop).map_err(desktop_error)
            }
            Ok(Some(reply)) => runtime
                .with_driver_scope(|scope| {
                    scope.with_world_mut(|world| self.finish_reply(world, handles, reply, false))
                })
                .map_err(desktop_error)
                .and_then(|outcome| {
                    outcome.output?;
                    outcome.post_operation_fault.map_or(Ok(()), |fault| {
                        Err(AppRunError::managed_runtime_fault(&fault))
                    })
                }),
        };
        self.pending = None;
        result
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn set_threading_mode(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
        mode: nara_render_settings::RenderThreadingMode,
    ) -> Result<(), AppRunError> {
        self.flush_and_sync(world, handles)?;
        world.insert_resource(nara_render_settings::RenderThreadingConfig::new(mode));
        Ok(())
    }
    /// Overrides the default desktop GPU pipeline cache configuration used when opening a device.
    #[cfg(not(target_family = "wasm"))]
    #[must_use]
    pub fn with_pipeline_cache(mut self, config: PipelineCacheConfig) -> Self {
        self.pipeline_cache = Some(config);
        self
    }

    #[cfg(any(target_os = "windows", target_os = "linux"))]
    fn retirement_pending(&mut self) -> Result<bool, AppRunError> {
        use std::sync::mpsc::TryRecvError;

        let Some(receiver) = &self.surface_retirement else {
            return Ok(false);
        };
        let failed = match receiver.try_recv() {
            Err(TryRecvError::Empty) => return Ok(true),
            Err(TryRecvError::Disconnected) => true,
            Ok(panicked) => panicked,
        };
        self.surface_retirement = None;
        if failed {
            return Err(desktop_error("GPU surface retirement failed"));
        }
        Ok(false)
    }

    fn maintain_frame(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
        generation: RuntimeGeneration,
        now: Instant,
    ) -> Result<WinitPresentationProgress, AppRunError> {
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        if self.retirement_pending()? {
            // SurfaceRetirement wakes the event loop once the entire cohort has dropped.
            return Ok(Default::default());
        }
        let mut redraw_targets = self.sync_surfaces(world, handles)?;
        let machine = world.resource::<Lifecycle>();
        if machine.gpu().phase == Phase::WaitingForRetirement && self.renderer.is_none() {
            machine
                .graphics_retired(self.surfaces.keys().copied())
                .map_err(desktop_error)?;
        }
        if let Some(fault) = self.transition.history.stats.fault {
            return Err(desktop_error(fault));
        }
        if machine.application() != nara_window::ApplicationPhase::Active {
            return Ok(Default::default());
        }
        #[cfg(target_arch = "wasm32")]
        if let Some(reply) = self.web.take_device()
            && self.device.pending_request() == Some(reply.epoch)
        {
            self.finish_device_request(world, reply.result, reply.ticket)?;
            self.last_frame = None;
        }
        let machine = world.resource::<Lifecycle>();
        if machine.gpu().phase == Phase::Backoff
            && machine
                .dispatch_due(machine.gpu().scheduled)
                .map_err(desktop_error)?
                .is_some()
        {
            self.ensure_renderer(world, new_instance(), None)?;
            self.last_frame = None;
        }
        let machine = world.resource::<Lifecycle>();
        if !matches!(machine.gpu().phase, Phase::Available | Phase::Invalidated) {
            return Ok(Default::default());
        }
        for &id in self.surfaces.keys() {
            if let Some(window) = machine.window(id)
                && machine
                    .dispatch_due(window.recovery.scheduled)
                    .map_err(desktop_error)?
                    .is_some()
            {
                redraw_targets.insert(RenderTarget::Window(id));
            }
        }
        let mut gpu_freed = false;
        if let Some(renderer) = &mut self.renderer {
            let (redraw_all, targets) = renderer.context().callbacks().take_redraws();
            if redraw_all {
                self.last_frame = None;
            }
            redraw_targets.extend(targets);
            let before_serial = renderer.context().callbacks().completed_serial();
            match renderer.poll_gpu() {
                Ok(_) | Err(WgpuRenderError::GpuBoundaryBusy) => {}
                Err(error) => return Err(desktop_error(error)),
            }
            let callbacks = renderer.context().callbacks();
            gpu_freed = self.feedback.poll(world, renderer)
                || callbacks.completed_serial() != before_serial
                || !callbacks.has_pending_work();
            if self
                .first_frame
                .observe(None, GpuSubmission::status, &self.startup)
            {
                self.last_frame = None;
            }
            #[cfg(feature = "render-diagnostics")]
            if let Some(mut diagnostics) = world.get_resource_mut::<RenderDiagnostics>() {
                diagnostics.collect_timings(renderer);
            }
        }
        if gpu_freed {
            self.wake_gpu_busy_retries(&mut redraw_targets);
        }
        #[cfg(target_arch = "wasm32")]
        if self.web.is_device_pending() {
            return Ok(WinitPresentationProgress::default());
        }
        if let Some(index) = world
            .get_resource::<FrameExecutionStart>()
            .map(|start| start.frame())
            && (self.last_frame != Some(index)
                || self.next_retry().is_some_and(|deadline| now >= deadline)
                || !redraw_targets.is_empty())
        {
            let drawn = self.draw_frame(world, handles, generation, index, now, &redraw_targets);
            if let Some(renderer) = &self.renderer {
                renderer.publish_telemetry(world);
            }
            self.last_frame = drawn?.then_some(index);
        } else if let Some(renderer) = &self.renderer {
            renderer.publish_telemetry(world);
        }
        // An overdue but temporarily ineligible target must not hide a sibling timer.
        let next_wake = self.retry_deadlines().filter(|at| *at > now).min();
        #[cfg(not(target_arch = "wasm32"))]
        let next_wake = if self.pending.is_some()
            || self
                .renderer
                .as_ref()
                .is_some_and(|renderer| renderer.context().callbacks().has_pending_work())
        {
            let poll = now + GPU_POLL_INTERVAL;
            Some(next_wake.map_or(poll, |retry| retry.min(poll)))
        } else {
            next_wake
        };
        Ok(WinitPresentationProgress {
            next_wake,
            ..Default::default()
        })
    }

    fn wake_gpu_busy_retries(&mut self, redraw_targets: &mut HashSet<RenderTarget>) {
        for (&id, slot) in &mut self.surfaces {
            if slot
                .retry
                .is_some_and(|retry| retry.kind == RetryKind::GpuBusy)
            {
                slot.retry = None;
                redraw_targets.insert(RenderTarget::Window(id));
            }
        }
        let mut ready_images = Vec::new();
        self.image_retries.retain(|&id, retry| {
            if retry.kind == RetryKind::GpuBusy {
                ready_images.push(id);
                false
            } else {
                true
            }
        });
        for id in ready_images {
            redraw_targets.insert(RenderTarget::Image(id));
        }
    }

    fn next_retry(&self) -> Option<Instant> {
        self.retry_deadlines().min()
    }

    fn retry_deadlines(&self) -> impl Iterator<Item = Instant> + '_ {
        self.surfaces
            .values()
            .filter(|slot| !slot.blocked)
            .filter_map(|slot| slot.retry.map(|retry| retry.at))
            .chain(self.image_retries.values().map(|retry| retry.at))
    }

    fn defer_frame(
        &mut self,
        eligible: &BTreeMap<WindowId, WindowSurfaceStamp>,
        images: &HashSet<Handle<RenderImage2d>>,
        image_packets: &HashMap<Handle<RenderImage2d>, (RenderImagePacket, Option<u64>)>,
        at: Instant,
    ) {
        for (&id, &stamp) in eligible {
            if let Some(slot) = self.surfaces.get_mut(&id) {
                slot.retry = SurfaceRetry::after_gpu_busy(stamp, at);
            }
        }
        if let Some(at) = at.checked_add(SURFACE_RETRY_INTERVAL) {
            for &id in images {
                let (packet, registration) = image_packets[&id];
                self.image_retries.insert(
                    id,
                    ImageRetry {
                        packet,
                        registration,
                        kind: RetryKind::GpuBusy,
                        at,
                    },
                );
            }
        }
    }

    fn draw_frame(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
        generation: RuntimeGeneration,
        index: u64,
        now: Instant,
        redraw_targets: &HashSet<RenderTarget>,
    ) -> Result<bool, AppRunError> {
        self.adopt_late_passes(world);
        let windows = self.windows.get_or_insert_with(|| world.query());
        let passes = self
            .renderer
            .as_ref()
            .map(Renderer::passes)
            .or(self.transition.passes())
            .or_else(|| world.get_non_send::<RenderPassRegistry>());
        let Some(frame) =
            capture_desktop_frame(world, generation, index, windows.iter(world), passes)
                .map_err(desktop_error)?
        else {
            self.detach_display(world, handles);
            return Ok(true);
        };
        let packets: BTreeMap<_, _> = frame
            .packets()
            .iter()
            .filter_map(|packet| match packet.target() {
                RenderFrameTarget::Window(window) => Some((window.id, (window, packet))),
                RenderFrameTarget::Image(_) => None,
            })
            .collect();
        let no_packet: Vec<_> = self
            .surfaces
            .keys()
            .filter(|id| frame.packet(RenderTarget::Window(**id)).is_none())
            .copied()
            .collect();
        for id in no_packet {
            self.clear_display(world, handles, id);
            if let Some(slot) = self.surfaces.get_mut(&id) {
                slot.retry = None;
            }
        }
        let new_frame = self.last_frame != Some(index);
        let image_packets: HashMap<_, _> = frame
            .packets()
            .iter()
            .filter_map(|packet| {
                let RenderFrameTarget::Image(image) = packet.target() else {
                    return None;
                };
                let registration = packet.image_registration();
                if registration.is_some_and(|registration| !registration.is_live()) {
                    return None;
                }
                Some((
                    image.image(),
                    (
                        image,
                        registration.map(|registration| registration.generation()),
                    ),
                ))
            })
            .collect();
        self.image_retries
            .retain(|id, retry| image_packets.get(id) == Some(&(retry.packet, retry.registration)));
        let mut images: HashSet<_> = image_packets
            .keys()
            .copied()
            .filter(|id| {
                self.image_retries.get(id).map_or_else(
                    || new_frame || redraw_targets.contains(&RenderTarget::Image(*id)),
                    |retry| now >= retry.at,
                )
            })
            .collect();
        let mut changed = redraw_targets.clone();
        if !new_frame && !images.is_empty() {
            changed.extend(images.iter().copied().map(RenderTarget::Image));
            let resolved = match self
                .renderer
                .as_mut()
                .map(|renderer| renderer.redraw_packets(world, &frame))
            {
                Some(Ok(packets)) => packets,
                Some(Err(error)) => {
                    record_wgpu_error(world, &error);
                    None
                }
                None => None,
            };
            propagate_image_redraws(resolved.as_deref().unwrap_or(frame.packets()), &mut changed);
            images.extend(image_packets.keys().copied().filter(|id| {
                changed.contains(&RenderTarget::Image(*id))
                    && self
                        .image_retries
                        .get(id)
                        .is_none_or(|retry| now >= retry.at)
            }));
        }
        let instance = self
            .renderer
            .as_ref()
            .map(|renderer| renderer.context().instance().clone());
        let instance = instance.unwrap_or_else(new_instance);
        let mut eligible = BTreeMap::new();
        for (&id, &(target, _)) in &packets {
            let slot = self.surfaces.entry(id).or_default();
            let Some(current) = handles.surface_lifecycle(id) else {
                slot.retry = None;
                continue;
            };
            slot.blocked =
                current.state != WindowSurfaceState::Ready && !handles.can_attach_surface(id);
            if slot.blocked {
                continue;
            }
            nara_window::sync_window_lifecycle(world, id).map_err(desktop_error)?;
            let machine = world.resource::<Lifecycle>();
            let Some(state) = machine.window(id) else {
                continue;
            };
            if state.closing
                || state.zero_extent
                || state.occluded
                || !matches!(
                    state.recovery.phase,
                    Phase::Invalidated | Phase::Available | Phase::Requesting
                )
            {
                continue;
            }
            let ticket = state.recovery.in_flight;
            let fresh =
                ticket.is_some() || new_frame || changed.contains(&RenderTarget::Window(id));
            if !slot.take_attempt(
                current.stamp,
                current.resolution == target.resolution,
                fresh,
                now,
            ) {
                continue;
            }
            if slot.surface.is_none() && handles.can_attach_surface(id) {
                match DesktopSurface::new(&instance, handles, id) {
                    Ok(surface) => {
                        let stamp = handles
                            .surface_lifecycle(id)
                            .ok_or_else(|| desktop_error("missing surface"))?
                            .stamp;
                        let event = match ticket {
                            Some(ticket) => Event::RecoveryFinished {
                                ticket,
                                result: RecoveryResult::Recovered(
                                    std::num::NonZeroU64::new(surface.generation())
                                        .ok_or_else(|| desktop_error("invalid binding"))?,
                                ),
                            },
                            None => Event::SurfaceBound { stamp },
                        };
                        if matches!(
                            machine.record(event).map_err(desktop_error)?,
                            TransitionOutcome::Applied | TransitionOutcome::Recovered
                        ) {
                            slot.surface = Some(surface)
                        } else {
                            surface.release().map_err(desktop_error)?;
                            surface_retired(machine, id)?;
                        }
                    }
                    Err(error) => {
                        if let Some(ticket) = ticket {
                            machine
                                .record(Event::RecoveryFinished {
                                    ticket,
                                    result: RecoveryResult::Failed,
                                })
                                .map_err(desktop_error)?;
                        } else if state.recovery.phase == Phase::Available {
                            surface_lost(machine, id)?;
                            surface_retired(machine, id)?;
                        } else {
                            machine
                                .record(Event::SurfaceCreationFailed { window: id })
                                .map_err(desktop_error)?;
                        }
                        record_surface_error(world, &error);
                    }
                }
            }
            if slot.surface.is_some()
                && let Some(current) = handles.surface_lifecycle(id)
                && current.state == WindowSurfaceState::Ready
                && current.resolution == target.resolution
            {
                eligible.insert(id, current.stamp);
            }
        }
        // Due retries join healthy work. Each failed acquisition has its own backoff.
        if eligible.is_empty() && images.is_empty() {
            return Ok(true);
        }
        #[cfg(target_arch = "wasm32")]
        let had_renderer = self.renderer.is_some();
        if !self.ensure_renderer(world, instance, eligible.keys().next().copied())? {
            return Ok(false);
        }
        #[cfg(target_arch = "wasm32")]
        if !had_renderer && self.first_frame.starting() {
            self.defer_frame(&eligible, &images, &image_packets, Instant::now());
            return Ok(false);
        }
        let pacing = feedback::pacing(world);
        if self.feedback.full(pacing.effective_limit()) {
            self.defer_frame(&eligible, &images, &image_packets, now);
            return Ok(false);
        }
        self.image_retries.retain(|id, _| !images.contains(id));
        let starting = self.first_frame.starting();
        let warming = starting
            && self
                .renderer
                .as_ref()
                .is_some_and(|renderer| renderer.passes().has_startup_prewarm());
        self.feedback.extract(world, &frame, new_frame && !warming);
        let slice_start = warming.then(Instant::now);
        let mut expired =
            || slice_start.is_some_and(|start| start.elapsed() >= Duration::from_millis(40));
        let prewarm_budget = warming.then_some(nara_render_core::gpu::PrewarmBudget {
            max_steps: 16,
            expired: &mut expired,
        });
        let renderer = self
            .renderer
            .as_mut()
            .ok_or_else(|| desktop_error("GPU epoch was not installed"))?;
        let context = renderer.context().clone();
        // Browser WebGPU's `getCurrentTexture()` allocates a cleared backbuffer for the current
        // animation frame even if dropped without drawing. Never acquire a canvas texture while
        // the previous GPU submission is still in flight.
        #[cfg(target_arch = "wasm32")]
        if context.callbacks().has_pending_work() {
            self.defer_frame(&eligible, &images, &image_packets, now);
            return Ok(false);
        }
        let mut invalidated = Vec::new();
        let mut detached = Vec::new();
        let mut reconfigured = false;
        let mut busy = Vec::new();
        let mut configured = Vec::new();
        for &id in eligible.keys() {
            let (target, packet) = packets[&id];
            let Some(slot) = self.surfaces.get_mut(&id) else {
                continue;
            };
            let Some(surface) = &mut slot.surface else {
                continue;
            };
            if !world.resource::<Lifecycle>().can_acquire(id) {
                continue;
            }
            let extent = packet.target().extent();
            match surface.configure(&context, extent, target.present_mode, pacing) {
                Ok(changed) => {
                    reconfigured |= changed;
                    if let Some(format) = surface.configured_format() {
                        configured.push((id, extent, format));
                    } else {
                        invalidated.push(id);
                    }
                }
                Err(SurfaceError::Gpu(WgpuRenderError::GpuBoundaryBusy)) => busy.push(id),
                Err(SurfaceError::Gpu(error)) => return Err(desktop_error(error)),
                Err(error) => {
                    record_surface_error(world, &error);
                    detached.push(id);
                }
            }
        }
        #[cfg(not(target_family = "wasm"))]
        let capture = world
            .get_resource::<crate::ExternalCaptureController>()
            .and_then(|controller| controller.begin_frame(context.device()));
        #[cfg(not(target_family = "wasm"))]
        let sync_requested = world
            .remove_resource::<crate::pipelined::SyncRenderBarrier>()
            .is_some()
            || capture.is_some();
        #[cfg(target_family = "wasm")]
        let sync_requested = false;
        #[cfg(not(target_family = "wasm"))]
        if !sync_requested
            && (!configured.is_empty() || !images.is_empty())
            && !reconfigured
            && !starting
            && detached.is_empty()
            && invalidated.is_empty()
            && world
                .get_resource::<nara_render_settings::RenderThreadingConfig>()
                .is_some_and(|c| c.mode == nara_render_settings::RenderThreadingMode::Pipelined)
            && renderer.passes().supports_pipelined_execution()
        {
            if self.worker.is_none() {
                self.worker =
                    Some(crate::pipelined::PipelinedRenderWorker::new().map_err(desktop_error)?);
            }
            let mut acquire_called = false;
            let mut errors = Vec::new();
            let submission = renderer.extract_desktop_frame(
                world,
                &frame,
                &configured,
                &images,
                None,
                |needed| {
                    acquire_called = true;
                    let mut acquired = Vec::new();
                    for &id in needed {
                        let slot = self.surfaces.get_mut(&id).expect("configured surface");
                        let surface = slot.surface.take().expect("configured surface");
                        let extent = packets[&id].1.target().extent();
                        match drawable::Drawable::acquire(
                            surface,
                            context.clone(),
                            eligible[&id],
                            index,
                            extent,
                        ) {
                            Ok(drawable) => acquired.push((id, extent, drawable)),
                            Err(unavailable) => {
                                use drawable::Unavailable;
                                let (surface, reason) = *unavailable;
                                slot.surface = Some(surface);
                                match reason {
                                    Unavailable::Skipped => invalidated.push(id),
                                    Unavailable::Detached => detached.push(id),
                                    Unavailable::Error(SurfaceError::Gpu(
                                        WgpuRenderError::GpuBoundaryBusy,
                                    )) => {
                                        slot.retry =
                                            SurfaceRetry::after_gpu_busy(eligible[&id], now);
                                    }
                                    Unavailable::Error(SurfaceError::Gpu(error)) => {
                                        for (window, _, drawable) in acquired {
                                            self.surfaces.entry(window).or_default().surface =
                                                Some(drawable.finish(false).surface);
                                        }
                                        return Err(desktop_error(error));
                                    }
                                    Unavailable::Error(error) => {
                                        errors.push(error);
                                        detached.push(id);
                                    }
                                }
                            }
                        }
                    }
                    Ok::<_, AppRunError>(acquired)
                },
            )?;
            for error in errors {
                record_surface_error(world, &error);
            }
            let state = DrawState {
                frame,
                index,
                eligible,
                images,
                image_packets,
                configured,
                invalidated,
                detached,
                busy,
                acquire_called,
            };
            let Some(Ok(job)) = submission.output else {
                for (window, _, drawable) in submission.acquired {
                    self.surfaces.entry(window).or_default().surface =
                        Some(drawable.finish(false).surface);
                }
                return self.finish_draw(
                    world,
                    handles,
                    state,
                    submission
                        .output
                        .map(|e| Err(e.err().expect("failed extraction"))),
                    Vec::new(),
                    0,
                );
            };
            let renderer = self.renderer.take().expect("installed renderer");
            #[cfg(any(
                feature = "render-diagnostics",
                all(
                    feature = "dev-runtime",
                    any(windows, target_os = "linux", target_os = "macos")
                )
            ))]
            {
                self.worker_pressure = Some(nara_render_core::gpu::RenderMemoryPressure(
                    renderer.effective_memory_pressure(),
                ));
            }
            let render_targets: HashMap<_, _> = state
                .frame
                .packets()
                .iter()
                .filter_map(|p| match p.target() {
                    RenderFrameTarget::Window(w) => Some((w.id, p.target())),
                    _ => None,
                })
                .collect();
            let previous = self
                .worker
                .as_mut()
                .unwrap()
                .submit_with_present(renderer, job, move |_, _| {
                    submission
                        .acquired
                        .into_iter()
                        .map(|(id, extent, drawable)| (render_targets[&id], extent, drawable))
                        .collect()
                })
                .map_err(desktop_error)?;
            debug_assert!(previous.is_none());
            self.pending = Some(state);
            #[cfg(feature = "gpu-resource-stats")]
            crate::pipelined::publish_dispatch(world);
            return Ok(true);
        }
        #[allow(unused_mut)]
        let mut present_wait_ns = 0u64;
        let mut acquire_called = false;
        let mut acquire_errors = Vec::new();

        let (mut rendered, acquired, prewarm) = if configured.is_empty() && images.is_empty() {
            (None, Vec::new(), None)
        } else {
            let surfaces = &mut self.surfaces;
            let submission = renderer.render_desktop_frame(
                world,
                &frame,
                &configured,
                &images,
                prewarm_budget,
                |owner, needed| {
                    if starting {
                        self.startup.enter(StartupPhase::FirstFrame);
                    }
                    acquire_called = true;
                    let mut acquired = Vec::with_capacity(needed.len());
                    for (&id, slot) in surfaces {
                        if !needed.contains(&id) {
                            continue;
                        }
                        let stamp = eligible[&id];
                        let (_, packet) = packets[&id];
                        let extent = packet.target().extent();
                        let Some(surface) = &mut slot.surface else {
                            continue;
                        };
                        match surface.acquire_owned(
                            &context,
                            owner,
                            stamp,
                            #[cfg(feature = "gpu-resource-stats")]
                            &mut present_wait_ns,
                        ) {
                            Ok(SurfaceAcquisition::Ready(frame)) if frame.extent() == extent => {
                                acquired.push((id, extent, frame));
                            }
                            Ok(SurfaceAcquisition::Ready(_)) => {
                                detached.push(id);
                            }
                            Ok(SurfaceAcquisition::Reconfigure) => {
                                detached.push(id);
                            }
                            // The surface retirement path owns bounded retries. Only a
                            // confirmed present resets its budget across rebindings.
                            Ok(SurfaceAcquisition::Occluded | SurfaceAcquisition::Retry) => {
                                detached.push(id)
                            }
                            Err(SurfaceError::Gpu(WgpuRenderError::GpuBoundaryBusy)) => {
                                slot.retry = SurfaceRetry::after_gpu_busy(stamp, now);
                            }
                            Ok(SurfaceAcquisition::Skipped) => invalidated.push(id),
                            Ok(SurfaceAcquisition::Lost) => {
                                detached.push(id);
                            }
                            Err(SurfaceError::Gpu(error)) => return Err(desktop_error(error)),
                            Err(error) => {
                                acquire_errors
                                    .push((error.to_string(), classify_surface_error(&error)));
                                detached.push(id);
                            }
                        }
                    }
                    Ok(acquired)
                },
            )?;
            (submission.output, submission.acquired, submission.prewarm)
        };
        for (error, kind) in acquire_errors {
            record_error(world, error, kind);
        }
        if let Some(report) = prewarm {
            debug_assert!(acquired.is_empty());
            drop((rendered, acquired));
            self.startup.prewarm(report);
            self.defer_frame(&eligible, &images, &image_packets, Instant::now());
            return Ok(false);
        }

        if (sync_requested
            || reconfigured
            || starting
            || !detached.is_empty()
            || !invalidated.is_empty())
            && let Some(Ok(output)) = &mut rendered
        {
            renderer.mark_sync_barrier(output);
        }
        let outcomes = acquired
            .into_iter()
            .map(|(id, extent, acquired)| {
                let mode = acquired.present_mode();
                let permit = acquired.permit();
                let result = if rendered.as_ref().is_some_and(|out| {
                    out.as_ref()
                        .is_ok_and(|o| o.report.awaiting_presentation(packets[&id].1.target()))
                }) {
                    acquired.present_timed(
                        &context,
                        index,
                        #[cfg(feature = "gpu-resource-stats")]
                        &mut present_wait_ns,
                    )
                } else {
                    Ok(None)
                };
                (id, extent, (mode, permit, result))
            })
            .collect();
        self.finish_draw(
            world,
            handles,
            DrawState {
                frame,
                index,
                eligible,
                images,
                image_packets,
                configured,
                invalidated,
                detached,
                busy,
                acquire_called,
            },
            rendered,
            outcomes,
            present_wait_ns,
        )
    }

    fn finish_draw(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
        state: DrawState,
        rendered: Option<Result<nara_render_core::gpu::RenderFrameOutput, WgpuRenderError>>,
        acquired: PresentationOutcomes,
        present_wait_ns: u64,
    ) -> Result<bool, AppRunError> {
        let DrawState {
            frame,
            index,
            eligible,
            mut images,
            image_packets,
            configured,
            mut invalidated,
            detached,
            mut busy,
            acquire_called,
        } = state;
        let packets: BTreeMap<_, _> = frame
            .packets()
            .iter()
            .filter_map(|p| match p.target() {
                RenderFrameTarget::Window(w) => Some((w.id, (w, p))),
                _ => None,
            })
            .collect();
        let mut image_retry_kind = RetryKind::Surface;
        let now = Instant::now();
        let renderer = self.renderer.as_mut().expect("reclaimed renderer");
        #[cfg(not(feature = "gpu-resource-stats"))]
        let _ = present_wait_ns;
        let mut retry_first_frame = false;
        let mut first_error = None;
        let mut failed_hooks = Vec::new();
        let mut presented = Vec::new();
        match (rendered, acquired) {
            (Some(Ok(mut output)), acquired) => {
                self.feedback.submitted(&output.report.ticket);
                let deferred = &output.report.needs_fresh_extraction;
                images.retain(|image| !deferred.contains(&RenderTarget::Image(*image)));
                for (packet, _) in &output.images {
                    images.remove(&packet.image());
                    self.image_retries.remove(&packet.image());
                }
                for (id, extent, acquired) in acquired {
                    let Some(stamp) = output.report.presentation_stamp(packets[&id].1.target())
                    else {
                        if deferred.contains(&RenderTarget::Window(id)) {
                            invalidated.push(id);
                        } else {
                            busy.push(id);
                            image_retry_kind = RetryKind::GpuBusy;
                        }
                        continue;
                    };
                    let (mode, permit, result) = acquired;
                    match result {
                        Ok(Some(stamp)) => {
                            #[cfg(all(feature = "timestamp-support", not(target_family = "wasm")))]
                            if let Some(stats) = &mut self.stats {
                                stats.pacing.present(
                                    world,
                                    id,
                                    stamp.surface.binding.get(),
                                    mode,
                                    Instant::now(),
                                );
                            }
                            presented.push((id, extent, mode, stamp, permit));
                        }
                        outcome => {
                            renderer.passes_mut().discard_window_submission(id, stamp);
                            match outcome {
                                Ok(_) => invalidated.push(id),
                                Err(WgpuRenderError::GpuBoundaryBusy) => busy.push(id),
                                Err(error) => {
                                    invalidated.push(id);
                                    first_error.get_or_insert_with(|| desktop_error(error));
                                }
                            }
                        }
                    }
                }
                let healthy = match renderer.check_errors() {
                    Ok(()) => true,
                    Err(error) => {
                        first_error.get_or_insert_with(|| desktop_error(error));
                        false
                    }
                };
                #[cfg(all(feature = "timestamp-support", not(target_family = "wasm")))]
                if let Some(stats) = &mut self.stats {
                    stats.record(renderer, presented.len());
                }
                #[cfg(feature = "gpu-resource-stats")]
                {
                    renderer.publish_submission(world, &output.report, false);
                    nara_app::with_telemetry!(
                        {
                            if let Some(key) = output.report.frame_key
                                && let Some(mut t) =
                                    world.get_resource_mut::<nara_app::RuntimeTelemetry>()
                            {
                                t.presented(
                                    key,
                                    present_wait_ns,
                                    (!presented.is_empty()).then(Instant::now),
                                );
                            }
                        },
                        {
                            let _ = present_wait_ns;
                        }
                    );
                }
                let mut successes = Vec::new();
                let mut published = false;
                for (id, extent, present_mode, stamp, permit) in presented {
                    let (_, input) = packets[&id];
                    let Some(packet) = output.report.presented_packet(input.target()) else {
                        continue;
                    };
                    if !healthy
                        || !handles
                            .confirm_lifecycle(world.resource::<Lifecycle>(), permit, stamp)
                            .unwrap_or_else(|error| {
                                first_error.get_or_insert_with(|| desktop_error(error));
                                false
                            })
                    {
                        renderer
                            .passes_mut()
                            .discard_window_submission(id, packet.presentation_stamp());
                        invalidated.push(id);
                        continue;
                    }
                    if let Err(error) =
                        renderer.present_window(world, &mut output.report, input.target())
                    {
                        world.resource::<Lifecycle>().withdraw_presentation(stamp);
                        self.publication.submitted.remove(&RenderTarget::Window(id));
                        failed_hooks.push(id);
                        first_error.get_or_insert_with(|| desktop_error(error));
                        continue;
                    }
                    let packet = output
                        .report
                        .presented_packet(input.target())
                        .expect("committed window");
                    if output.report.world_instances(input.target()) > 0
                        && !output
                            .report
                            .needs_fresh_extraction
                            .contains(&RenderTarget::Window(id))
                    {
                        self.feedback
                            .presented(world, &output.report.ticket, packet, id, extent);
                    }
                    publish_ime(world, handles, stamp);
                    publish_managed_world_frame(
                        world,
                        packet,
                        Some(WorldInputMapping2d::identity()),
                        handles,
                        stamp,
                    );
                    #[cfg(feature = "render-diagnostics")]
                    if let Some(mut diagnostics) = world.get_resource_mut::<RenderDiagnostics>() {
                        diagnostics.presented(renderer, packet, &output.report);
                    }
                    let frame = DesktopPresentedFrame {
                        window: id,
                        frame_index: index,
                        surface_generation: stamp.surface.binding.get(),
                        presentation: stamp,
                        extent,
                        present_mode,
                        direct_surface: packet.world_canvas().is_none(),
                        world_instances: output.report.world_instances(packet.target()),
                        work: output.report.work,
                    };
                    let mut observation = world.get_resource_or_init::<DesktopPresentation>();
                    observation.set_error(self.pending_registration_error.take());
                    observation.latest = Some(frame);
                    observation.windows.insert(id, frame);
                    successes.push(RenderTarget::Window(id));
                    published = true;
                }
                successes.extend(output.images.iter().filter_map(|(image, _)| {
                    output
                        .report
                        .presented_packet(RenderFrameTarget::Image(*image))
                        .map(|_| RenderTarget::Image(image.image()))
                }));
                for &id in invalidated.iter().chain(&detached) {
                    self.publication.submitted.remove(&RenderTarget::Window(id));
                }
                self.publication
                    .submitted
                    .retain(|target| !output.report.needs_fresh_extraction.contains(target));
                self.publication.observe(
                    world,
                    output.report.ticket.ticket().epoch,
                    frame.packets(),
                    successes,
                );
                if published {
                    retry_first_frame = self.first_frame.observe(
                        Some(&output.report.ticket),
                        GpuSubmission::status,
                        &self.startup,
                    );
                }
            }
            (
                Some(Err(WgpuRenderError::TargetsBusy | WgpuRenderError::GpuBoundaryBusy)),
                acquired,
            ) => {
                image_retry_kind = RetryKind::GpuBusy;
                if acquire_called {
                    for (id, _, _) in acquired {
                        busy.push(id);
                    }
                } else {
                    busy.extend(configured.iter().map(|&(id, _, _)| id));
                }
            }
            (Some(Err(error @ (WgpuRenderError::Device(_) | WgpuRenderError::DeviceLost))), _) => {
                return Err(desktop_error(error));
            }
            (Some(Err(error)), _) => {
                images.clear();
                if let Some(packet) = frame.packets().first() {
                    packet.finish_submission(world, false);
                }
                record_wgpu_error(world, &error);
            }
            (None, _) => {}
        }
        #[cfg(not(target_arch = "wasm32"))]
        let image_retry_interval = match image_retry_kind {
            RetryKind::GpuBusy => GPU_POLL_INTERVAL,
            RetryKind::Surface => SURFACE_RETRY_INTERVAL,
        };
        #[cfg(target_arch = "wasm32")]
        let image_retry_interval = SURFACE_RETRY_INTERVAL;
        if let Some(at) = now.checked_add(image_retry_interval) {
            for id in images {
                let (packet, registration) = image_packets[&id];
                self.image_retries.insert(
                    id,
                    ImageRetry {
                        packet,
                        registration,
                        kind: image_retry_kind,
                        at,
                    },
                );
            }
        }
        if retry_first_frame {
            busy.extend(eligible.keys().copied());
        }
        for id in busy {
            if let Some(slot) = self.surfaces.get_mut(&id) {
                slot.retry = SurfaceRetry::after_gpu_busy(eligible[&id], now);
            }
        }
        for id in failed_hooks {
            self.clear_receipt(world, handles, id);
        }
        for id in invalidated {
            self.clear_display(world, handles, id);
        }
        for id in detached {
            surface_lost(world.resource::<Lifecycle>(), id)?;
            self.clear_display(world, handles, id);
            if let Some(slot) = self.surfaces.get_mut(&id) {
                slot.retry = None;
                if let Some(surface) = slot.surface.take() {
                    surface.release().map_err(desktop_error)?;
                }
            }
            surface_retired(world.resource::<Lifecycle>(), id)?;
        }
        first_error.map_or(Ok(!retry_first_frame), Err)
    }

    #[cfg(not(target_family = "wasm"))]
    fn resolve_device_requirements(&self, world: &mut World) -> GpuDeviceRequirements {
        let mut requirements = world
            .get_resource::<GpuDeviceRequirements>()
            .cloned()
            .unwrap_or_default();
        if requirements.pipeline_cache.is_none() {
            requirements.pipeline_cache = Some(
                self.pipeline_cache
                    .clone()
                    .unwrap_or_else(|| desktop_pipeline_cache_config(world)),
            );
        }
        if let Some(passes) = self
            .transition
            .passes()
            .or_else(|| world.get_non_send::<RenderPassRegistry>())
            && let Some(config) = &mut requirements.pipeline_cache
        {
            crate::include_pass_shaders(config, passes);
        }
        requirements
    }

    fn ensure_renderer(
        &mut self,
        world: &mut World,
        instance: wgpu::Instance,
        compatible_window: Option<WindowId>,
    ) -> Result<bool, AppRunError> {
        if self.renderer.is_some() {
            return Ok(true);
        }
        let gpu = world.resource::<Lifecycle>().gpu();
        if !matches!(gpu.phase, Phase::Requesting | Phase::Invalidated) {
            return Ok(false);
        }
        let ticket = gpu.in_flight;
        #[cfg(not(target_family = "wasm"))]
        let requirements = self.resolve_device_requirements(world);
        #[cfg(target_family = "wasm")]
        let requirements = world
            .get_resource::<GpuDeviceRequirements>()
            .cloned()
            .unwrap_or_default();
        let requirements = match self.transition.history.requirements(requirements) {
            Ok(req) => req,
            Err(fault) => {
                self.transition
                    .history
                    .fail_request(world, ticket)
                    .map_err(desktop_error)?;
                return Err(desktop_error(fault));
            }
        };
        if let Some(startup) = world.get_resource::<StartupTimeline>() {
            self.startup = startup.clone();
        }
        self.startup.enter(StartupPhase::AdapterRequest);
        let epoch = self.device.begin_request().map_err(desktop_error)?;
        let wake = self
            .wake
            .clone()
            .map(|wake| -> Arc<dyn Fn() + Send + Sync> {
                Arc::new(move || {
                    #[cfg(not(target_arch = "wasm32"))]
                    let _ = wake.notify();
                    #[cfg(target_arch = "wasm32")]
                    {
                        let wake = wake.clone();
                        wasm_bindgen_futures::spawn_local(async move {
                            let _ = wake.notify();
                        });
                    }
                })
            });
        #[cfg(target_arch = "wasm32")]
        {
            let _ = compatible_window;
            self.web.request_device(
                (epoch, ticket),
                instance,
                requirements,
                wake,
                self.wake.clone(),
                self.startup.clone(),
            );
            Ok(false)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let surface = compatible_window
                .and_then(|id| self.surfaces.get(&id)?.surface.as_ref())
                .map(DesktopSurface::compatible_surface);
            let context = pollster::block_on(GpuContext::request_for_epoch(
                epoch,
                instance,
                surface,
                requirements,
                wake,
                Some(&|| self.startup.enter(StartupPhase::DeviceRequest)),
            ));
            self.finish_device_request(world, context, ticket)
        }
    }

    fn finish_device_request(
        &mut self,
        world: &mut World,
        result: Result<GpuContext, WgpuRenderError>,
        ticket: Option<RecoveryTicket>,
    ) -> Result<bool, AppRunError> {
        let machine = world.resource::<Lifecycle>();
        let error = match result {
            Ok(context) if !context.is_lost() => {
                let epoch = context.epoch().nonzero();
                let event = ticket.map_or(Event::DeviceAvailable { epoch }, |ticket| {
                    Event::RecoveryFinished {
                        ticket,
                        result: RecoveryResult::Recovered(epoch),
                    }
                });
                if matches!(
                    machine.record(event).map_err(desktop_error)?,
                    TransitionOutcome::Applied | TransitionOutcome::Recovered
                ) {
                    return self.install_renderer(world, context);
                }
                self.device.cancel_request(context.epoch());
                context.retire().map_err(desktop_error)?;
                drop(context);
                if let Some(ticket) = ticket {
                    machine
                        .record(Event::RecoveryFinished {
                            ticket,
                            result: RecoveryResult::Retired,
                        })
                        .map_err(desktop_error)?;
                }
                return Ok(false);
            }
            Ok(_) => WgpuRenderError::DeviceLost,
            Err(error) => error,
        };
        record_wgpu_error(world, &error);
        if let Some(epoch) = self.device.pending_request() {
            self.device.cancel_request(epoch);
        }
        let history = &mut self.transition.history;
        if history.stats.breaker == crate::GpuBreakerState::Degraded
            && matches!(error, WgpuRenderError::DeviceRequirements(_))
        {
            history.incompatible();
        }
        history.fail_request(world, ticket).map_err(desktop_error)?;
        // A subsequent adapter request creates a fresh instance. Never carry its
        // predecessor's native surfaces into that request.
        for (&id, slot) in &mut self.surfaces {
            if let Some(surface) = slot.surface.take() {
                release_surface(world, id, surface)?;
            }
        }
        if let Some(fault) = history.stats.fault {
            return Err(desktop_error(fault));
        }
        Ok(false)
    }

    fn install_renderer(
        &mut self,
        world: &mut World,
        context: GpuContext,
    ) -> Result<bool, AppRunError> {
        if !self.device.install(context.epoch()) {
            return Ok(false);
        }

        #[cfg(all(feature = "timestamp-support", not(target_family = "wasm")))]
        if render_stats_enabled() {
            let info = context.adapter().get_info();
            eprintln!(
                "[nara] GPU: {} ({:?}, {:?})",
                info.name, info.backend, info.device_type
            );
            world.init_resource::<GpuProfilerConfig>();
            world.resource_mut::<GpuProfilerConfig>().pass_profiling = true;
            self.stats = Some(PresentationStats {
                start: Instant::now(),
                presents: 0,
                pacing: PresentPacing::default(),
            });
        }
        self.startup.enter(StartupPhase::ResourceUpload);
        self.transition
            .history
            .install(context.epoch().nonzero().get(), Instant::now());
        world.insert_resource(self.transition.history.stats);
        let mut renderer = self.transition.install(world, context);
        renderer.sync_memory_pressure(world, false);
        // The driver receives the world only after RuntimeInstance::start runs Startup.
        renderer.adopt_passes(world).map_err(desktop_error)?;
        self.renderer = Some(renderer);
        Ok(true)
    }

    fn adopt_late_passes(&mut self, world: &mut World) {
        if let Some(renderer) = &mut self.renderer
            && let Err(error) = renderer.adopt_passes(world)
        {
            // Reject the pending batch as a unit. The active registry can still render the frame.
            world.remove_non_send::<RenderPassRegistry>();
            let message = error.to_string();
            let kind = classify_wgpu_error(&error);
            record_error(world, &message, kind);
            self.pending_registration_error = Some((message, kind));
        }
    }

    fn clear_display(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
        window: WindowId,
    ) {
        self.clear_receipt(world, handles, window);
        if let Some(renderer) = &mut self.renderer {
            renderer.on_surface_invalidated(world, window);
        }
    }
    fn clear_receipt(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
        window: WindowId,
    ) {
        self.publication
            .submitted
            .remove(&RenderTarget::Window(window));
        #[cfg(all(feature = "timestamp-support", not(target_family = "wasm")))]
        if let Some(stats) = &mut self.stats
            && stats
                .pacing
                .last
                .is_some_and(|(key, _)| key.window == window)
        {
            stats.pacing = PresentPacing::default();
        }
        handles.clear_presentation(window);
        clear_presented_window_frame(world, window);
        let entity = world
            .query::<(nara_ecs::Entity, &Window, &PresentedWindowIme)>()
            .iter(world)
            .find_map(|(entity, w, _)| (w.id == window).then_some(entity));
        if let Some(entity) = entity {
            world.entity_mut(entity).remove::<PresentedWindowIme>();
        }
        let mut observation = world.get_resource_or_init::<DesktopPresentation>();
        observation.windows.remove(&window);
        if observation
            .latest
            .is_some_and(|frame| frame.window == window)
        {
            observation.latest = observation
                .windows
                .values()
                .max_by_key(|frame| frame.frame_index)
                .copied();
        }
        #[cfg(feature = "render-diagnostics")]
        if let Some(mut diagnostics) = world.get_resource_mut::<RenderDiagnostics>() {
            diagnostics.revoke_target(RenderTarget::Window(window));
        }
        self.sync_health(world, true);
    }

    fn detach_display(&mut self, world: &mut World, handles: &BackendWindowHandles) {
        self.publication.revoke();
        #[cfg(all(feature = "timestamp-support", not(target_family = "wasm")))]
        if let Some(stats) = &mut self.stats {
            stats.pacing = PresentPacing::default();
        }
        self.image_retries.clear();
        for slot in self.surfaces.values_mut() {
            slot.retry = None;
        }
        let mut observation = world.get_resource_or_init::<DesktopPresentation>();
        for &window in observation.windows.keys() {
            handles.clear_presentation(window);
        }
        observation.windows.clear();
        observation.latest = None;
        world.insert_resource(GpuTelemetry::default());
        world.insert_resource(RenderShaderErrors::default());
        clear_presented_world_frame(world);
        #[cfg(feature = "render-diagnostics")]
        if let Some(mut diagnostics) = world.get_resource_mut::<RenderDiagnostics>() {
            diagnostics.clear();
        }
        if let Some(renderer) = &mut self.renderer {
            renderer.on_surface_detached(world);
        }
        self.sync_health(world, false);
    }

    fn sync_surfaces(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
    ) -> Result<HashSet<RenderTarget>, AppRunError> {
        let mut redraw = HashSet::new();
        let stale: Vec<_> = world
            .get_resource::<DesktopPresentation>()
            .into_iter()
            .flat_map(|observation| &observation.windows)
            .filter(|(id, frame)| handles.current_presentation(**id) != Some(frame.presentation))
            .map(|(&id, _)| id)
            .collect();
        for id in stale {
            self.clear_display(world, handles, id);
            // Viewport-only invalidation needs a fresh presentation even when
            // the host is paused on the same extraction.
            if handles
                .surface_lifecycle(id)
                .is_some_and(|c| c.state == WindowSurfaceState::Ready)
            {
                redraw.insert(RenderTarget::Window(id));
            }
        }
        for (&id, slot) in &mut self.surfaces {
            let current = handles.surface_lifecycle(id);
            if let Some(machine) = world.get_resource::<Lifecycle>()
                && machine
                    .window(id)
                    .is_some_and(|w| w.recovery.phase == Phase::WaitingForRetirement)
                && machine.gpu().phase != Phase::WaitingForRetirement
            {
                slot.retry = None;
                if let Some(surface) = slot.surface.take() {
                    surface.release().map_err(desktop_error)?;
                }
                surface_retired(machine, id)?;
                handles.clear_presentation(id);
            }
            let blocked = current.is_none_or(|c| {
                c.state != WindowSurfaceState::Ready && !handles.can_attach_surface(id)
            });
            if slot.blocked && !blocked {
                redraw.insert(RenderTarget::Window(id));
            }
            slot.blocked = blocked;
            if let Some(current) = current {
                slot.expire_retry(current.stamp);
                // Suspend and resume can both occur between two maintenance calls.
                if slot
                    .surface
                    .as_ref()
                    .is_some_and(|s| s.generation() != current.stamp.binding.get())
                    && let Some(surface) = slot.surface.take()
                {
                    release_surface(world, id, surface)?;
                }
                if current.state == WindowSurfaceState::Ready
                    && slot.surface.is_none()
                    && handles.can_attach_surface(id)
                    && slot.resumed != Some(current.stamp)
                {
                    slot.resumed = Some(current.stamp);
                    redraw.insert(RenderTarget::Window(id));
                }
            }
            match current.map(|current| current.state) {
                Some(WindowSurfaceState::Ready) => {}
                Some(WindowSurfaceState::ZeroExtent | WindowSurfaceState::Occluded) => {
                    slot.retry = None;
                }
                Some(WindowSurfaceState::SurfaceDetached) if handles.can_attach_surface(id) => {}
                _ => {
                    slot.retry = None;
                    if let Some(surface) = slot.surface.take() {
                        release_surface(world, id, surface)?;
                    }
                }
            }
        }
        Ok(redraw)
    }

    fn recover_device(
        &mut self,
        world: &mut World,
        handles: &BackendWindowHandles,
    ) -> Result<(), AppRunError> {
        self.publication.revoke();
        self.sync_health(world, false);
        let Some(context) = self
            .renderer
            .as_ref()
            .map(|renderer| renderer.context().clone())
        else {
            return Ok(());
        };
        let epoch = context.epoch();
        if self.first_frame.starting() {
            self.first_frame = FirstFrame::Awaiting;
        }
        let lost = world.resource::<Lifecycle>().record(Event::DeviceLost {
            epoch: epoch.nonzero(),
        });
        self.feedback = Default::default();
        feedback::Resolution::retire(world);
        self.device.lose(epoch);
        self.transition
            .history
            .lose(epoch.nonzero().get(), Instant::now());
        self.sync_health(world, false);
        lost.map_err(desktop_error)?;

        record_wgpu_error(world, &WgpuRenderError::DeviceLost);
        let windows: Vec<_> = self.surfaces.keys().copied().collect();
        for window in windows {
            self.clear_display(world, handles, window);
        }
        self.image_retries.clear();
        if let Some(renderer) = &mut self.renderer {
            self.transition
                .retire(world, renderer)
                .map_err(desktop_error)?;
        }
        self.device.retire(epoch);
        self.renderer = None;
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        {
            let surfaces: Vec<_> = self
                .surfaces
                .values_mut()
                .filter_map(|slot| {
                    slot.retry = None;
                    slot.surface.take()
                })
                .collect();
            // Device-only loss needs the same barrier as a surface cohort.
            let (finished, receiver) = std::sync::mpsc::channel();
            self.surface_retirement = Some(receiver);
            let completion = SurfaceRetirement {
                finished,
                wake: self.wake.clone(),
            };
            retire_on_worker_with(move || {
                drop(surfaces);
                drop(context);
                drop(completion);
            });
        }
        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        {
            for slot in self.surfaces.values_mut() {
                slot.surface = None;
                slot.retry = None;
            }
            drop(context);
        }
        self.device.restart(epoch);
        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        world
            .resource::<Lifecycle>()
            .graphics_retired(self.surfaces.keys().copied())
            .map_err(desktop_error)?;
        self.last_frame = None;
        self.sync_health(world, false);
        Ok(())
    }
}

impl SurfaceSlot {
    fn expire_retry(&mut self, stamp: WindowSurfaceStamp) {
        if self.retry.is_some_and(|retry| retry.stamp != stamp) {
            self.retry = None;
        }
    }

    fn take_attempt(
        &mut self,
        stamp: WindowSurfaceStamp,
        geometry_matches: bool,
        fresh: bool,
        now: Instant,
    ) -> bool {
        self.expire_retry(stamp);
        if !geometry_matches {
            self.retry = None;
            return false;
        }
        let due = self.retry.map_or(fresh, |retry| now >= retry.at);
        if due {
            self.retry = None;
        }
        due
    }
}

impl WinitPresentationDriver for DesktopPresentationDriver {
    fn set_maintenance_wake(&mut self, wake: WinitMaintenanceWake) {
        self.wake = Some(wake);
    }

    fn maintain(
        &mut self,
        runtime: &mut RuntimeInstance,
        handles: &BackendWindowHandles,
        now: Instant,
    ) -> Result<WinitPresentationProgress, AppRunError> {
        if matches!(
            self.device.state(),
            DeviceLifecycleState::Retiring(_) | DeviceLifecycleState::Closed
        ) || runtime.state() == RuntimeState::Stopped
        {
            return Ok(WinitPresentationProgress::default());
        }
        let generation = runtime.generation();
        let resume = runtime.resume_simulation_report().resume_serial;
        let active = !matches!(
            runtime.simulation_availability(),
            nara_app::SimulationAvailability::Closing | nara_app::SimulationAvailability::Suspended
        );
        let outcome = runtime
            .with_driver_scope(|scope| {
                let live = matches!(scope.state(), RuntimeState::Running | RuntimeState::Paused);
                scope.with_world_mut(|world| {
                    let result = (|| {
                        #[cfg(not(target_family = "wasm"))]
                        if let Err(error) = self.flush_and_sync(world, handles) {
                            if self
                                .renderer
                                .as_ref()
                                .is_some_and(|r| r.context().is_lost())
                            {
                                self.recover_device(world, handles)?;
                            } else {
                                return Err(error);
                            }
                        }
                        let resumed = self.resume_serial != resume;
                        if let Some(renderer) = &mut self.renderer {
                            crate::sync_host_pressure(
                                renderer,
                                world,
                                !active,
                                &mut self.resume_serial,
                                resume,
                            );
                        }
                        if !active || resumed {
                            self.transition.history.interrupt();
                            self.feedback.suspend();
                            if let Some(mut state) =
                                world.get_resource_mut::<feedback::Resolution>()
                            {
                                state.reset_timing();
                            }
                        }
                        let before = self.transition.history.stats;
                        self.transition.history.tick(
                            now,
                            active
                                && self
                                    .renderer
                                    .as_ref()
                                    .is_some_and(|r| !r.context().is_lost()),
                        );
                        if before != self.transition.history.stats {
                            world.insert_resource(self.transition.history.stats);
                            if before.breaker != self.transition.history.stats.breaker
                                && let Some(r) = &self.renderer
                            {
                                crate::install_render_config(world, r.context());
                            }
                        }
                        let machine = world.get_resource_or_init::<Lifecycle>();
                        machine.advance_clock(now);
                        if live
                            && active
                            && machine.application() == nara_window::ApplicationPhase::Starting
                        {
                            machine
                                .record(Event::ApplicationResumed)
                                .map_err(desktop_error)?;
                        }
                        if let Some(renderer) = &self.renderer
                            && machine.gpu().phase == Phase::Invalidated
                        {
                            machine
                                .record(Event::DeviceAvailable {
                                    epoch: renderer.context().epoch().nonzero(),
                                })
                                .map_err(desktop_error)?;
                        }
                        let mut progress = if live && active {
                            self.maintain_frame(world, handles, generation, now)
                        } else {
                            self.sync_surfaces(world, handles)
                                .map(|_| WinitPresentationProgress::default())
                        };
                        if live
                            && self.renderer.as_ref().is_some_and(|renderer| {
                                renderer.context().is_lost()
                                    || world.resource::<Lifecycle>().gpu().phase
                                        == Phase::WaitingForRetirement
                            })
                        {
                            progress = self
                                .recover_device(world, handles)
                                .map(|()| Default::default());
                        }
                        // Both synchronous startup and asynchronous web completions can
                        // exhaust the final ticket without leaving another wake deadline.
                        if live && active && progress.is_ok() {
                            let primary = world
                                .get_resource::<nara_window::PrimaryWindowId>()
                                .map_or(WindowId::PRIMARY, |p| p.0);
                            if let Err(error) =
                                check_recovery(world.resource::<Lifecycle>(), primary)
                            {
                                progress = Err(error);
                            }
                        }
                        if let Ok(progress) = &mut progress
                            && live
                            && active
                        {
                            let machine = world.resource::<Lifecycle>();
                            progress
                                .include_recovery(machine, machine.clock_origin().unwrap_or(now));
                        }
                        if !live || !active || progress.is_err() {
                            self.detach_display(world, handles);
                        } else if let Some(renderer) = &mut self.renderer {
                            renderer.passes_mut().sync_window_input(world);
                        }
                        progress
                    })();
                    self.sync_health(world, live && active && result.is_ok());
                    result
                })
            })
            .map_err(|error| {
                error
                    .fault()
                    .map_or_else(|| desktop_error(&error), AppRunError::managed_runtime_fault)
            })?;
        match (outcome.output, outcome.post_operation_fault) {
            (progress, None) => progress,
            (Ok(_), Some(fault)) => Err(AppRunError::managed_runtime_fault(&fault)),
            (Err(error), Some(fault)) => Err(AppRunError::runner_teardown(
                error,
                AppRunError::managed_runtime_fault(&fault),
            )),
        }
    }

    #[cfg(not(target_family = "wasm"))]
    fn suspend(
        &mut self,
        runtime: &mut RuntimeInstance,
        handles: &BackendWindowHandles,
        now: Instant,
    ) -> Result<(), AppRunError> {
        // Admission is already closed. Finish the original extraction while its World
        // is available, discarding every drawable even on a successful submission.
        let resume = runtime.resume_simulation_report().resume_serial;
        self.feedback.suspend();
        self.transition.history.tick(now, false);
        let worker = self.shutdown_worker(runtime, handles);
        let cleanup = if runtime.state() == RuntimeState::Stopped {
            Ok(())
        } else {
            runtime
                .with_driver_scope(|scope| {
                    scope.with_world_mut(|world| {
                        if let Some(renderer) = self.renderer.as_mut() {
                            crate::sync_host_pressure(
                                renderer,
                                world,
                                true,
                                &mut self.resume_serial,
                                resume,
                            );
                        }
                        self.detach_display(world, handles);
                        if let Some(mut state) = world.get_resource_mut::<feedback::Resolution>() {
                            state.reset_timing();
                        }
                        if let Some(machine) = world.get_resource::<Lifecycle>() {
                            machine.advance_clock(now);
                            if self.renderer.as_ref().is_some_and(|r| {
                                r.context().is_lost()
                                    || machine.gpu().phase == Phase::WaitingForRetirement
                            }) {
                                return self.recover_device(world, handles);
                            }
                        }
                        Ok(())
                    })
                })
                .map_err(desktop_error)
                .and_then(|outcome| {
                    outcome.output?;
                    outcome.post_operation_fault.map_or(Ok(()), |fault| {
                        Err(AppRunError::managed_runtime_fault(&fault))
                    })
                })
        };
        let mut result = match (worker, cleanup) {
            (Err(first), Err(second)) => Err(AppRunError::runner_teardown(first, second)),
            (worker, cleanup) => worker.and(cleanup),
        };
        self.last_frame = None;
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        if let Some(receiver) = self.surface_retirement.take()
            && !matches!(receiver.recv(), Ok(false))
        {
            result = result.and(Err(desktop_error("GPU surface retirement failed")));
        }
        for slot in self.surfaces.values_mut() {
            if let Some(surface) = slot.surface.take() {
                result = result.and(surface.release().map_err(desktop_error));
            }
            *slot = SurfaceSlot {
                blocked: true,
                ..Default::default()
            };
        }
        if let Some(machine) = runtime.world().get_resource::<Lifecycle>()
            && self.renderer.is_none()
            && machine.gpu().phase == Phase::WaitingForRetirement
        {
            result = result.and(
                machine
                    .graphics_retired(self.surfaces.keys().copied())
                    .map_err(desktop_error),
            );
        }
        result
    }

    fn retire(
        &mut self,
        runtime: &mut RuntimeInstance,
        handles: &BackendWindowHandles,
        _window_ids: &[WindowId],
        _now: Instant,
    ) -> Result<bool, AppRunError> {
        #[cfg(not(target_family = "wasm"))]
        let worker = self.shutdown_worker(runtime, handles);
        #[cfg(target_family = "wasm")]
        let worker = Ok(());
        if runtime.state() != RuntimeState::Stopped {
            let withdrawn = runtime
                .with_driver_scope(|scope| {
                    scope.with_world_mut(|world| self.detach_display(world, handles))
                })
                .map_err(desktop_error)?;
            if let Some(fault) = withdrawn.post_operation_fault {
                return Err(AppRunError::managed_runtime_fault(&fault));
            }
        }
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        let mut completion = match self.retirement_pending() {
            Ok(true) => return worker.map(|()| false),
            Ok(false) => worker,
            Err(error) => Err(error),
        };
        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        let mut completion = worker;
        #[cfg(target_arch = "wasm32")]
        self.web.cancel_device_request();
        if let Some(renderer) = &mut self.renderer {
            let epoch = renderer.context().epoch();
            self.device.retire(epoch);
            match renderer.poll_gpu() {
                Ok(_) if renderer.context().callbacks().has_pending_work() => return Ok(false),
                Ok(_) | Err(WgpuRenderError::DeviceLost) => {}
                Err(WgpuRenderError::GpuBoundaryBusy) => return Ok(false),
                Err(error) => completion = completion.and(Err(desktop_error(error))),
            }
            #[cfg(not(target_family = "wasm"))]
            self.transition.flush();
            renderer.context().retire().map_err(desktop_error)?;
        }
        for slot in std::mem::take(&mut self.surfaces).into_values() {
            if let Some(surface) = slot.surface {
                completion = completion.and(surface.release().map_err(desktop_error));
            }
        }
        self.renderer = None;
        self.feedback = Default::default();
        self.transition = Default::default();
        self.device.close();
        completion.map(|()| true)
    }
}

#[cfg(not(target_family = "wasm"))]
fn desktop_pipeline_cache_config(world: &mut World) -> PipelineCacheConfig {
    let primary = world
        .get_resource::<PrimaryWindowId>()
        .map(|primary| primary.0);
    let mut fallback = None;
    let mut title = None;
    for window in world.query::<&Window>().iter(world) {
        let candidate = window.title.trim();
        if candidate.is_empty() {
            continue;
        }
        if primary == Some(window.id) {
            title = Some(candidate.to_owned());
            break;
        }
        if fallback.is_none() {
            fallback = Some(candidate.to_owned());
        }
    }
    crate::default_pipeline_cache_config(title.or(fallback).as_deref(), "desktop")
}

fn propagate_image_redraws(packets: &[RenderFramePacket], changed: &mut HashSet<RenderTarget>) {
    for packet in packets {
        if packet
            .image_inputs()
            .iter()
            .any(|&image| changed.contains(&RenderTarget::Image(image)))
        {
            changed.insert(packet.target().logical_id());
        }
    }
}

fn capture_desktop_frame<'window>(
    world: &World,
    generation: RuntimeGeneration,
    index: u64,
    windows: impl IntoIterator<Item = &'window Window>,
    passes: Option<&RenderPassRegistry>,
) -> Result<Option<RenderFrame>, RenderFramePacketError> {
    let Some(views) = world.get_resource::<ExtractedViews>() else {
        return Ok(None);
    };
    let mut builder = RenderFrameBuilder::new(generation.into(), index, views);
    builder.primary_window(
        world
            .get_resource::<PrimaryWindowId>()
            .map(|primary| primary.0),
    );
    for window in windows {
        builder.add_window(window, passes.is_some_and(RenderPassRegistry::has_overlays));
    }
    builder.add_image_targets(views.image_targets());
    let frame = builder.build()?;
    Ok((!frame.packets().is_empty()).then_some(frame))
}

fn desktop_error(error: impl Display) -> AppRunError {
    AppRunError::runner(format!("WGPU window presentation failed: {error}"))
}

fn new_instance() -> wgpu::Instance {
    #[cfg(target_arch = "wasm32")]
    let descriptor = wgpu::InstanceDescriptor {
        backends: wgpu::Backends::BROWSER_WEBGPU,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    };
    #[cfg(not(target_arch = "wasm32"))]
    let descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    wgpu::Instance::new(descriptor)
}

fn classify_wgpu_error(error: &WgpuRenderError) -> DesktopErrorKind {
    match error {
        WgpuRenderError::DeviceLost => DesktopErrorKind::DeviceLost,
        WgpuRenderError::IncompleteImage(_) => DesktopErrorKind::RendererFallback,
        _ => DesktopErrorKind::Other,
    }
}

fn classify_surface_error(error: &SurfaceError) -> DesktopErrorKind {
    match error {
        SurfaceError::Gpu(error) => classify_wgpu_error(error),
        _ => DesktopErrorKind::Other,
    }
}

fn record_error(world: &mut World, error: impl Display, kind: DesktopErrorKind) {
    world
        .get_resource_or_init::<DesktopPresentation>()
        .set_error(Some((error.to_string(), kind)));
}

fn record_wgpu_error(world: &mut World, error: &WgpuRenderError) {
    record_error(world, error, classify_wgpu_error(error));
}

fn record_surface_error(world: &mut World, error: &SurfaceError) {
    record_error(world, error, classify_surface_error(error));
}

fn publish_ime(world: &mut World, handles: &BackendWindowHandles, stamp: WindowPresentationStamp) {
    if handles.current_presentation(stamp.surface.window) != Some(stamp) {
        return;
    }
    let target = world
        .query::<(
            nara_ecs::Entity,
            &Window,
            &nara_window::WindowImeState,
            &nara_window::WindowImeClient,
        )>()
        .iter(world)
        .find_map(|(entity, window, intent, client)| {
            (window.id == stamp.surface.window).then_some((entity, *intent, *client))
        });
    if let Some((entity, intent, client)) = target {
        world.entity_mut(entity).insert(PresentedWindowIme {
            stamp,
            intent,
            client,
        });
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../tests/unit/desktop.rs"]
mod tests;

#[cfg(all(feature = "timestamp-support", not(target_family = "wasm")))]
struct PresentationStats {
    start: Instant,
    presents: usize,
    pacing: PresentPacing,
}

#[cfg(all(feature = "timestamp-support", not(target_family = "wasm")))]
#[derive(Clone, Copy, PartialEq, Eq)]
struct PacingKey {
    window: WindowId,
    surface_generation: u64,
    mode: wgpu::PresentMode,
}

// Wall time between successful primary-window Present calls. This includes
// swapchain backpressure and CPU work, without claiming display scanout times.
#[cfg(all(feature = "timestamp-support", not(target_family = "wasm")))]
#[derive(Default)]
struct PresentPacing {
    last: Option<(PacingKey, Instant)>,
    intervals: Vec<Duration>,
}

#[cfg(all(feature = "timestamp-support", not(target_family = "wasm")))]
impl PresentPacing {
    fn present(
        &mut self,
        world: &World,
        window: WindowId,
        surface_generation: u64,
        mode: wgpu::PresentMode,
        now: Instant,
    ) {
        if world
            .get_resource::<PrimaryWindowId>()
            .is_none_or(|primary| primary.0 != window)
        {
            return;
        }
        let key = PacingKey {
            window,
            surface_generation,
            mode,
        };
        if let Some((old, previous)) = self.last.replace((key, now)) {
            if old == key {
                self.intervals.push(now.duration_since(previous));
            } else {
                self.intervals.clear();
            }
        }
    }

    fn report(&mut self) -> String {
        let summary = OffscreenDurationSummary::from_samples(&self.intervals);
        self.intervals.clear();
        let (Some(samples), Some((PacingKey { mode, .. }, _))) = (summary, self.last) else {
            return "windowed_present_p50_ms=n/a windowed_present_p95_ms=n/a".into();
        };
        format!(
            "windowed_present_p50_ms={:.3} windowed_present_p95_ms={:.3} (primary swapchain {mode:?}, n={})",
            samples.median.as_secs_f64() * 1000.0,
            samples.p95.as_secs_f64() * 1000.0,
            samples.samples,
        )
    }
}

#[cfg(all(feature = "timestamp-support", not(target_family = "wasm")))]
impl PresentationStats {
    fn record(&mut self, renderer: &Renderer, presents: usize) {
        self.presents += presents;
        let elapsed = self.start.elapsed();
        if elapsed < Duration::from_secs(1) {
            return;
        }
        let rate = self.presents as f64 / elapsed.as_secs_f64();
        self.start = Instant::now();
        self.presents = 0;
        let pacing = self.pacing.report();
        let Some(timing) = renderer.latest_gpu_pass_timings() else {
            eprintln!(
                "[nara] {rate:.1} presents/s (all windows) | {pacing} | GPU timing unavailable"
            );
            return;
        };
        let mut passes: Vec<_> = timing
            .passes
            .iter()
            .filter_map(|p| Some((p.duration?, p.id.0)))
            .collect();
        passes.sort_unstable_by_key(|p| std::cmp::Reverse(p.0));
        let top = passes
            .iter()
            .take(4)
            .map(|(d, id)| format!("{id} {:.2} ms", d.as_secs_f64() * 1000.))
            .collect::<Vec<_>>()
            .join(", ");
        eprintln!(
            "[nara] {rate:.1} presents/s (all windows) | {pacing} | latest GPU timestamp {:.2} ms | {top}",
            timing.frame.duration.as_secs_f64() * 1000.
        );
    }
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
#[test]
fn surface_unwind_reports_failure_once_and_releases_the_retirement_gate() {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let (finished, receiver) = std::sync::mpsc::channel();
    let mut driver = DesktopPresentationDriver {
        surface_retirement: Some(receiver),
        ..Default::default()
    };
    assert!(driver.retirement_pending().unwrap());
    let completion = SurfaceRetirement {
        finished,
        wake: None,
    };
    let result = catch_unwind(AssertUnwindSafe(move || {
        let _completion = completion;
        panic!("surface drop");
    }));
    assert!(result.is_err());
    assert!(driver.retirement_pending().is_err());
    assert!(!driver.retirement_pending().unwrap());
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn prewarm_bootstrap_publishes_only_validated_keys_and_waits_for_gpu_completion() {
    use nara_render_core::gpu::{PsoPrewarmOutcome, PsoPrewarmQueue};
    let timeline = StartupTimeline::default();
    let mut queue = PsoPrewarmQueue::default();
    queue.begin().extend(0..2);
    let dispatched = queue.step(Some(2), |_| PsoPrewarmOutcome::Pending);
    timeline.prewarm(dispatched);
    assert_eq!(timeline.latest().unwrap().completed, 0);
    let verified = queue.step(Some(1), |_| PsoPrewarmOutcome::Resident { cache_hit: true });
    timeline.prewarm(verified);
    timeline.prewarm(dispatched);
    let progress = timeline.latest().unwrap();
    assert_eq!(
        (progress.phase, progress.completed, progress.total),
        (StartupPhase::PipelinePrewarm, 2, Some(2))
    );
    timeline.enter(StartupPhase::FirstFrame);
    let mut first = FirstFrame::default();
    first.observe(Some(&1), |_| GpuWorkStatus::Pending, &timeline);
    timeline.prewarm(verified);
    assert_eq!(timeline.latest().unwrap().phase, StartupPhase::FirstFrame);
    first.observe(None, |_| GpuWorkStatus::Complete, &timeline);
    assert_eq!(timeline.latest().unwrap().phase, StartupPhase::Interactive);
}

#[test]
fn degraded_desktop_requirements_settle_the_dispatched_ticket() {
    let mut driver = DesktopPresentationDriver::default();
    driver.transition.history.stats.breaker = crate::GpuBreakerState::Degraded;
    let mut world = World::new();
    let machine = Lifecycle::default();
    machine.record(Event::ApplicationResumed).unwrap();
    machine.record(Event::DeviceRequestFailed).unwrap();
    let (deadline, ticket) = machine.next_retry().unwrap();
    machine
        .record_at(Event::RetryDue { ticket }, deadline)
        .unwrap();
    assert_eq!(machine.gpu().in_flight, Some(ticket));
    world.insert_resource(machine);
    world.insert_resource(GpuDeviceRequirements {
        required_features: wgpu::Features::EXPERIMENTAL_RAY_QUERY,
        ..Default::default()
    });
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::NOOP;
    desc.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    assert!(
        driver
            .ensure_renderer(&mut world, wgpu::Instance::new(desc), None)
            .is_err()
    );
    assert!(world.resource::<Lifecycle>().gpu().in_flight.is_none());
    let stats = world.resource::<crate::GpuRecoveryStats>();
    assert_eq!(
        stats.fault,
        Some(crate::GpuRecoveryFault::IncompatibleRequirements)
    );
    assert_eq!(*stats, driver.transition.history.stats);
}

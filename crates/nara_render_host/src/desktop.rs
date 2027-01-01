//! Direct WGPU presentation for a Winit session.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Display,
    sync::Arc,
    time::Duration,
};

use bevy_platform::time::Instant;
mod device;
mod draw;
#[cfg(not(target_family = "wasm"))]
mod drawable;
mod feedback;
mod lifecycle;
mod maintenance;
mod presentation;
mod surfaces;
#[cfg(not(target_family = "wasm"))]
mod worker;

use device::new_instance;
use presentation::should_present;
use surfaces::{check_recovery, release_surface, surface_lost, surface_retired};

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
        *self.progress_slot()
    }

    fn progress_slot(&self) -> std::sync::MutexGuard<'_, Option<StartupProgress>> {
        self.latest.lock().unwrap_or_else(|poison| {
            // Only whole Copy snapshots are assigned under the lock. Keep the
            // last completed publication so progress can never move backwards.
            self.latest.clear_poison();
            poison.into_inner()
        })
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
        let mut latest = self.progress_slot();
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
            .init_resource::<nara_render_core::gpu::HostResolution>()?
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
    pending: Vec<PublicationGroup>,
    receipts: HashMap<RenderTarget, (GpuSubmission, RenderFramePacket)>,
    epoch: Option<nara_render_core::gpu::GpuEpoch>,
    generation: Option<(nara_render_core::RenderFrameSourceGeneration, u64, u64)>,
    submitted: HashSet<RenderTarget>,
}
struct PublicationGroup {
    snapshot: RenderFramePacket,
    receipts: Vec<(GpuSubmission, RenderFramePacket)>,
}
impl TargetPublication {
    fn revoke(&mut self) {
        self.pending.clear();
        self.receipts.clear();
        self.epoch = None;
        self.generation = None;
        self.submitted.clear();
    }

    fn observe(
        &mut self,
        world: &mut World,
        report: &nara_render_core::gpu::RenderReport,
        packets: &[nara_render_core::RenderFramePacket],
        successes: impl IntoIterator<Item = RenderTarget>,
    ) {
        let successes: Vec<_> = successes.into_iter().collect();
        let complete = self.track(
            report.ticket.ticket().epoch,
            packets,
            successes.iter().copied(),
        );
        for p in packets {
            let target = p.target().logical_id();
            if successes.contains(&target)
                && let Some(recorded) = report.recorded_packet(p.target())
            {
                self.receipts
                    .insert(target, (report.ticket.clone(), recorded.clone()));
            }
        }
        if complete
            && !packets.is_empty()
            && packets
                .iter()
                .all(|p| self.receipts.contains_key(&p.target().logical_id()))
        {
            self.pending.push(PublicationGroup {
                snapshot: packets[0].clone(),
                receipts: packets
                    .iter()
                    .map(|p| self.receipts[&p.target().logical_id()].clone())
                    .collect(),
            });
            self.receipts.clear();
            self.submitted.clear();
            self.settle(world);
        }
    }
    fn track(
        &mut self,
        epoch: nara_render_core::gpu::GpuEpoch,
        packets: &[RenderFramePacket],
        successes: impl IntoIterator<Item = RenderTarget>,
    ) -> bool {
        if self.epoch != Some(epoch) {
            self.revoke();
            self.epoch = Some(epoch);
        }
        let Some(first) = packets.first() else {
            return false;
        };
        let generation = (
            first.source_generation(),
            first.frame_index(),
            first.override_generation(),
        );
        if self.generation != Some(generation) {
            self.receipts.clear();
            self.generation = Some(generation);
            self.submitted.clear();
        }
        self.submitted.extend(successes);
        packets
            .iter()
            .all(|packet| self.submitted.contains(&packet.target().logical_id()))
    }
    fn settle(&mut self, world: &mut World) {
        self.pending.retain(|group| {
            let failed = group.receipts.iter().any(|(ticket, p)| {
                matches!(
                    ticket.status(),
                    GpuWorkStatus::Cancelled | GpuWorkStatus::Failed
                ) || p.history_outcome() == Some(false)
            });
            if !failed
                && group.receipts.iter().any(|(ticket, p)| {
                    ticket.status() == GpuWorkStatus::Pending || p.history_outcome().is_none()
                })
            {
                return true;
            }
            group.snapshot.finish_submission(world, !failed);
            false
        });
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
    present_wait_ns: u64,
}
#[cfg(not(target_family = "wasm"))]
type SurfaceReplies = Vec<(WindowId, Extent2d, drawable::Drawable)>;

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
    // Join before dropping pending frame state, surfaces or the device transition.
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
    surface_retirement: SurfaceRetirementBarrier,
    retirement_error: Option<AppRunError>,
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

// A lost device can also have a cohort queued on the shared retirement thread.
#[cfg(any(target_os = "windows", target_os = "linux"))]
#[derive(Default)]
struct SurfaceRetirementBarrier(Option<std::sync::mpsc::Receiver<bool>>);

#[cfg(any(target_os = "windows", target_os = "linux"))]
impl Drop for SurfaceRetirementBarrier {
    fn drop(&mut self) {
        if let Some(receiver) = self.0.take() {
            let _ = receiver.recv();
        }
    }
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

fn desktop_error(error: impl Display) -> AppRunError {
    AppRunError::runner(format!("WGPU window presentation failed: {error}"))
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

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

mod config;
mod frame;
pub use config::{OffscreenRunnerBuilder, OffscreenRunnerConfig, OffscreenRunnerError};
pub use frame::{OffscreenFrame, render_offscreen_frame};

/// Drives a native runtime and submits its image targets using one renderer and GPU context.
pub struct OffscreenRunner {
    // Join before the runtime, handoff renderer and device transition are released.
    worker: RefCell<Option<PipelinedRenderWorker>>,
    returned: std::cell::OnceCell<CompletedPipelinedFrame>,
    extent: Option<Extent2d>,
    status: RenderThreadingStatus,
    runtime: RuntimeOwner,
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
    resolution: nara_render_settings::DynamicResolutionController,
    config: OffscreenRunnerConfig,
    frame_index: u64,
    samples: TimingSamples,
    window: Option<WindowBacking>,
    resume_serial: u64,
}

// Dropped after the worker joins and before the renderer is released. Explicit
// shutdown reports errors, implicit shutdown still retires the same runtime once.
struct RuntimeOwner {
    instance: Option<RuntimeInstance>,
    pending: Option<(OffscreenFrame, Option<Instant>)>,
}

impl RuntimeOwner {
    const fn get(&self) -> &RuntimeInstance {
        self.instance.as_ref().unwrap()
    }

    fn retire(&mut self) -> Result<(), OffscreenRunnerError> {
        let Some(mut runtime) = self.instance.take() else {
            return Ok(());
        };
        let discarded = self
            .pending
            .take()
            .map_or(Ok(()), |(frame, _)| frame.discard(&mut runtime));
        let close = runtime
            .world()
            .get_resource::<nara_window::LifecycleStateMachine>()
            .map(|machine| machine.record(nara_window::LifecycleEvent::Close))
            .transpose();
        runtime.finish().map_err(Box::new)?;
        close?;
        discarded
    }
}

impl std::ops::Deref for RuntimeOwner {
    type Target = RuntimeInstance;
    fn deref(&self) -> &Self::Target {
        self.get()
    }
}
impl std::ops::DerefMut for RuntimeOwner {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.instance.as_mut().unwrap()
    }
}
impl Drop for RuntimeOwner {
    fn drop(&mut self) {
        let _ = self.retire();
    }
}

impl OffscreenRunner {
    pub const fn runtime(&self) -> &RuntimeInstance {
        self.runtime.get()
    }

    pub fn runtime_mut(&mut self) -> &mut RuntimeInstance {
        &mut self.runtime
    }

    /// After a worker panic only the host's device context remains. Submission and
    /// readback stay failed. Use [Self::try_renderer] when warmed state is required.
    pub fn renderer(&self) -> &Renderer {
        self.try_renderer().unwrap_or(&self.renderer)
    }

    /// Waits for ownership to return and reports a disconnected worker.
    pub fn try_renderer(&self) -> Result<&Renderer, WgpuRenderError> {
        self.wait_for_worker()?;
        Ok(self
            .returned
            .get()
            .map_or(&self.renderer, |reply| &reply.renderer))
    }

    pub fn residency_snapshot(&self) -> Option<GpuResidencySnapshot> {
        self.try_renderer().ok()?.residency_snapshot()
    }

    /// Like [Self::renderer], retains access to the host context on disconnection.
    pub fn renderer_mut(&mut self) -> &mut Renderer {
        let _ = self.wait_for_worker();
        self.current_renderer_mut()
    }

    /// Returns the active renderer only if the handoff succeeded.
    pub fn try_renderer_mut(&mut self) -> Result<&mut Renderer, WgpuRenderError> {
        self.wait_for_worker()?;
        Ok(self.current_renderer_mut())
    }

    fn current_renderer_mut(&mut self) -> &mut Renderer {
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
            self.returned
                .set(reply)
                .map_err(|_| WgpuRenderError::StaleSubmission)?;
        }
        Ok(())
    }
    /// Reclaim the last submission and publish its hooks and telemetry exactly once.
    pub fn flush_and_sync(&mut self) -> Result<Option<RenderFrameOutput>, OffscreenRunnerError> {
        self.flush_and_sync_with_staged(false)
    }

    fn flush_and_sync_with_staged(
        &mut self,
        allow_staged_incomplete: bool,
    ) -> Result<Option<RenderFrameOutput>, OffscreenRunnerError> {
        if let Err(error) = self.wait_for_worker() {
            if let Some((frame, _)) = self.runtime.pending.take() {
                return self.reject(&frame, error);
            }
            return Err(error.into());
        }
        let Some(reply) = self.returned.take() else {
            return Ok(None);
        };
        self.renderer = reply.renderer;
        let (frame, start) = self
            .runtime
            .pending
            .take()
            .ok_or(WgpuRenderError::StaleSubmission)?;
        self.sync_pressure();
        let mut output = match reply.output {
            Ok(output) => output,
            Err(error) => return self.reject(&frame, error),
        };
        let outcome = self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| self.renderer.finish_pipelined_output(world, &mut output))
        });
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                frame.discard(&mut self.runtime)?;
                return Err(error.into());
            }
        };
        if let Some(fault) = outcome.post_operation_fault {
            frame.discard(&mut self.runtime)?;
            return Err(nara_app::RuntimeScopeError::Faulted { fault }.into());
        }
        if let Err(error) = outcome.output {
            return self.reject(&frame, error);
        }
        self.finish_output_with_staged(frame, output, start, allow_staged_incomplete)
            .map(Some)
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
        self.step_pipelined_with_staged(delta, false, false)
    }

    fn step_pipelined_with_staged(
        &mut self,
        delta: Duration,
        allow_staged_prior: bool,
        allow_staged_current: bool,
    ) -> Result<Option<RenderFrameOutput>, OffscreenRunnerError> {
        let start = self.start_timing();
        if self.requested() != RenderThreadingMode::Pipelined {
            self.flush_and_sync_with_staged(allow_staged_prior)?;
        }
        if self.runtime.pending.is_none() {
            self.wait_for_worker()?;
            self.refresh_window()?;
        }
        let driven = self.runtime.drive(delta);
        let prior = self.flush_and_sync_with_staged(allow_staged_prior)?;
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
        let barrier = match self.take_sync_request() {
            Ok(requested) => requested || capture.is_some(),
            Err(error) => {
                frame.discard(&mut self.runtime)?;
                return Err(error);
            }
        };
        let resized = self.resized(&frame);
        if self.requested() != RenderThreadingMode::Pipelined
            || !self.renderer.passes().supports_pipelined_execution()
            || resized
            || barrier
        {
            return self
                .render_captured_with_staged(
                    index,
                    frame,
                    start,
                    resized || barrier,
                    allow_staged_current,
                )
                .map(Some);
        }
        let worker = match self.worker.get_mut() {
            Some(worker) => worker,
            slot => match PipelinedRenderWorker::new() {
                Ok(worker) => slot.insert(worker),
                Err(error) => return self.reject(&frame, error),
            },
        };

        let job = match self
            .renderer
            .extract_pipelined_frame(self.runtime.world(), &frame.0, &[])
        {
            Ok(job) => job,
            Err(error) => return self.reject(&frame, error),
        };
        let renderer = self.renderer.take_for_handoff();
        let previous = match worker.submit_extracted(renderer, job) {
            Ok(previous) => previous,
            Err(error) => return self.reject(&frame, error),
        };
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
        self.runtime.pending = Some((frame, start));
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
            self.step_pipelined_with_staged(delta, true, true)?;
        }
        let last = self.step_pipelined_with_staged(delta, count > 1, false)?;
        self.flush_and_sync_with_staged(false)?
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
        self.render_captured_with_staged(index, frame, start, barrier, false)
    }

    fn render_captured_with_staged(
        &mut self,
        index: u64,
        frame: OffscreenFrame,
        start: Option<Instant>,
        barrier: bool,
        allow_staged_incomplete: bool,
    ) -> Result<RenderFrameOutput, OffscreenRunnerError> {
        let (frame, mut output) = self.submit_captured(index, frame)?;
        if barrier {
            self.renderer.mark_sync_barrier(&mut output);
        }
        self.finish_output_with_staged(frame, output, start, allow_staged_incomplete)
    }

    fn finish_output_with_staged(
        &mut self,
        frame: OffscreenFrame,
        output: RenderFrameOutput,
        start: Option<Instant>,
        allow_staged_incomplete: bool,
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
        self.complete(frame, output, elapsed, completion, allow_staged_incomplete)
    }

    #[cfg(all(
        feature = "dev-runtime",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    fn submit(&mut self) -> Result<(OffscreenFrame, RenderFrameOutput), OffscreenRunnerError> {
        let (index, frame) = self.capture_frame()?;
        self.submit_captured(index, frame)
    }
    /// Retires the runtime and returns the renderer with its warmed passes and caches.
    pub fn into_renderer(mut self) -> Result<Renderer, OffscreenRunnerError> {
        let flushed = self.flush_and_sync().map(drop);
        let joined = self
            .worker
            .get_mut()
            .take()
            .map(PipelinedRenderWorker::shutdown)
            .transpose();
        let gpu = self.renderer.check_errors();
        let loss = self.observe_device_loss();
        let retired = self.runtime.retire();
        self.transition.flush();
        retired?;
        flushed?;
        joined?;
        loss?;
        gpu?;
        Ok(self.renderer)
    }

    pub fn finish(self) -> Result<(), OffscreenRunnerError> {
        self.into_renderer().map(drop)
    }
}

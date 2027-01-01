use std::thread;

use nara_app::{AppExit, RuntimeControl, RuntimeFrameKind, RuntimeState};
use nara_dev_runtime::{DevLaunchMode, DevRuntimeHost, DevRuntimeProviders};
use nara_render_core::gpu::GpuWorkStatus;

use super::*;

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
#[derive(Clone, Default)]
struct OffscreenOutput {
    max_submitted_frame: Arc<AtomicU64>,
    renderer_generation: Arc<AtomicU64>,
    device_lost: Arc<AtomicBool>,
    fallback: Arc<AtomicBool>,
}
impl nara_dev_runtime::DevRuntimeOutputDriver for OffscreenOutput {
    fn camera_view<'a>(
        &self,
        world: &'a World,
        camera: nara_ecs::Entity,
    ) -> Option<nara_dev_runtime::providers::DevCameraView<'a>> {
        let view = world
            .get_resource::<ExtractedViews>()?
            .as_slice()
            .iter()
            .find(|view| view.camera_entity == camera)?;
        Some(nara_dev_runtime::providers::DevCameraView {
            id: &view.id,
            viewport: view.viewport,
        })
    }
    fn presented_frame(&self, world: &World) -> Option<u64> {
        world
            .get_resource::<OffscreenWindowPresentation>()
            .filter(|stamp| {
                world
                    .resource::<nara_window::LifecycleStateMachine>()
                    .window(stamp.window.surface.window)
                    .is_some_and(|w| w.last_presented == Some(stamp.window))
            })
            .map(|stamp| stamp.render.frame_index)
    }
    fn output_status(&self, world: &World) -> nara_dev_runtime::DevOutputStatus {
        let frame = self.presented_frame(world);
        nara_dev_runtime::DevOutputStatus {
            presented_frame: frame,
            submitted_frame: match self.max_submitted_frame.load(Ordering::Acquire) {
                0 => frame,
                submitted => Some(submitted),
            },
            renderer_generation: match self.renderer_generation.load(Ordering::Acquire) {
                0 => None,
                generation => Some(generation),
            },
            renderer_fallback: self.fallback.load(Ordering::Acquire)
                || world
                    .get_resource::<nara_render_core::gpu::RenderShaderErrors>()
                    .is_some_and(|e| {
                        !e.material_pipeline_errors.is_empty()
                            || !e.custom_post_process_errors.is_empty()
                    }),
            device_lost: self.device_lost.load(Ordering::Acquire),
        }
    }
}
/// Pumps simulation and presentation without using a native event loop or blocking on the GPU.
pub struct SupervisedOffscreenRunner {
    runner: OffscreenRunner,
    output: OffscreenOutput,
    host: DevRuntimeHost,
    latest: Option<RenderFrameOutput>,
    published_binding: Option<(std::num::NonZeroU64, nara_window::SurfaceBindingGen)>,
    pending: Option<PendingFrame>,
    last_frame: Instant,
}

struct PendingFrame {
    frame: OffscreenFrame,
    output: RenderFrameOutput,
    submitted_at: Instant,
    encode_time: Duration,
}

impl SupervisedOffscreenRunner {
    pub fn run_app(app: App) -> Result<AppExit, AppRunError> {
        let run = || -> Result<AppExit, OffscreenRunnerError> {
            let host = DevRuntimeHost::connect_from_env(DevLaunchMode::Offscreen)?;
            let requirements = app.world().get_resource::<GpuDeviceRequirements>().cloned();
            let gpu = if let Some(passes) = app.world().get_non_send::<RenderPassRegistry>() {
                OffscreenRunner::request_gpu_for_passes(None, requirements, passes)?
            } else {
                OffscreenRunner::request_gpu(None, requirements)?
            };
            Self::start(gpu, app, host)?.run()
        };
        run().map_err(|error| AppRunError::runner(error.to_string()))
    }

    pub fn start(
        gpu: GpuContext,
        mut app: App,
        host: DevRuntimeHost,
    ) -> Result<Self, OffscreenRunnerError> {
        let output = OffscreenOutput::default();
        app.init_resource::<DevRuntimeProviders>()?
            .world_mut()?
            .resource_mut::<DevRuntimeProviders>()
            .set_output(output.clone());
        let runner = OffscreenRunner::new_window(
            gpu,
            app,
            OffscreenRunnerConfig::default().with_collect_timings(false),
        )?;
        Ok(Self {
            runner,
            output,
            host,
            latest: None,
            published_binding: None,
            pending: None,
            last_frame: Instant::now(),
        })
    }

    pub const fn runtime(&self) -> &RuntimeInstance {
        self.runner.runtime()
    }
    pub fn runtime_mut(&mut self) -> &mut RuntimeInstance {
        self.runner.runtime_mut()
    }

    pub fn readiness(&self) -> nara_dev_runtime::SessionReadiness {
        self.host.readiness()
    }

    pub fn latest_frame(&self) -> Option<&RenderFrameOutput> {
        self.latest.as_ref()
    }

    pub fn finish(self) -> Result<(), OffscreenRunnerError> {
        self.runner.finish()
    }

    /// Reads the last committed primary frame. The GPU wait belongs to the caller of this API.
    pub fn readback_latest(&self) -> Result<Option<Vec<u8>>, OffscreenRunnerError> {
        self.latest
            .as_ref()
            .map(|output| self.runner.readback_primary(output))
            .transpose()
    }

    pub fn run(mut self) -> Result<AppExit, OffscreenRunnerError> {
        let result = loop {
            match self.poll() {
                Ok(None) if self.host.stepping_fixed() => {}
                Ok(None) => thread::sleep(Duration::from_millis(4)),
                Ok(Some(exit)) => break Ok(exit),
                Err(error) => break Err(error),
            }
        };
        let retirement = self.runner.finish();
        let exit = result?;
        retirement?;
        Ok(exit)
    }

    fn device_lost(&self) -> bool {
        self.runner.renderer.context().is_lost()
            || self
                .runner
                .runtime()
                .world()
                .get_resource::<nara_window::LifecycleStateMachine>()
                .is_some_and(|m| m.gpu().phase != nara_window::RecoveryPhase::Available)
    }

    /// Services a bounded amount of work and yields while a frame is in flight.
    pub fn poll(&mut self) -> Result<Option<AppExit>, OffscreenRunnerError> {
        if matches!(
            self.runner.runtime().state(),
            RuntimeState::Running | RuntimeState::Paused
        ) && self.runner.runtime().pending_control() != Some(RuntimeControl::Stop)
        {
            self.runner.maintain_recovery(Instant::now())?;
            self.runner.refresh_window()?;
            if nara_dev_runtime::DevRuntimeOutputDriver::presented_frame(
                &self.output,
                self.runner.runtime().world(),
            )
            .is_none()
            {
                self.latest = None;
            }
            // Observe the completed presentation before another drive can change content readiness.
            self.poll_output()?;
        }
        self.output
            .device_lost
            .store(self.device_lost(), Ordering::Release);
        self.host.poll_commands(self.runner.runtime_mut())?;
        let state = self.runner.runtime().state();
        if matches!(state, RuntimeState::Stopped | RuntimeState::CloseIncomplete) {
            self.host.flush(Duration::from_secs(1))?;
            return Ok(Some(AppExit::Requested));
        }
        let control = self.runner.runtime().pending_control();
        // Keep the existing extraction in flight. Controls that need no new
        // submission can still cross the drive boundary.
        if self.pending.is_some()
            && state != RuntimeState::Stopping
            && matches!(control, None | Some(RuntimeControl::StepHostFrame))
        {
            return Ok(None);
        }
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.last_frame);
        self.last_frame = now;
        let frame = self.runner.runtime_mut().drive_elapsed(elapsed)?;
        if let Some(exit) = frame.frame().and_then(|frame| frame.exit) {
            return Ok(Some(exit));
        }
        if self.pending.is_some() || frame.frame_kind() != Some(RuntimeFrameKind::FullFrame) {
            return Ok(None);
        }
        // Coalesce repeated Presented polls while this submission is in flight.
        let maintenance = state == RuntimeState::Paused
            && self
                .runner
                .runtime()
                .world()
                .resource::<DevRuntimeProviders>()
                .take_paused_present_request();
        if state == RuntimeState::Paused
            && !maintenance
            && self.latest.is_some()
            && control.is_none()
            && self.host.readiness().first_output_ready
        {
            return Ok(None);
        }
        match self.runner.submit() {
            Ok((frame, output)) => {
                self.pending = Some(PendingFrame {
                    frame,
                    output,
                    submitted_at: Instant::now(),
                    encode_time: now.elapsed(),
                })
            }
            Err(
                OffscreenRunnerError::WindowSuspended
                | OffscreenRunnerError::Gpu(
                    WgpuRenderError::TargetsBusy | WgpuRenderError::GpuBoundaryBusy,
                ),
            ) => {
                if maintenance {
                    self.runner
                        .runtime()
                        .world()
                        .resource::<DevRuntimeProviders>()
                        .request_paused_present();
                }
            }
            Err(OffscreenRunnerError::Gpu(ref error))
                if crate::device::is_device_lost(error, self.runner.renderer.context())
                    && self
                        .runner
                        .runtime
                        .world()
                        .resource::<nara_window::LifecycleStateMachine>()
                        .gpu()
                        .phase
                        != nara_window::RecoveryPhase::Exhausted =>
            {
                self.output
                    .device_lost
                    .store(self.device_lost(), Ordering::Release);
                self.latest = None
            }
            Err(error) => {
                self.output
                    .device_lost
                    .store(self.device_lost(), Ordering::Release);
                return Err(error);
            }
        }
        Ok(None)
    }

    fn poll_output(&mut self) -> Result<(), OffscreenRunnerError> {
        let Some(pending) = self.pending.as_ref() else {
            return Ok(());
        };
        let gpu = self.runner.renderer.poll_gpu().map(drop);
        let complete = match gpu {
            Ok(())
                if pending.output.report.ticket.status() == GpuWorkStatus::Pending
                    && pending.submitted_at.elapsed() < self.runner.config.gpu_timeout =>
            {
                return Ok(());
            }
            Ok(()) if pending.output.report.ticket.status() == GpuWorkStatus::Complete => Ok(()),
            Ok(()) => Err(WgpuRenderError::Device(
                "offscreen frame did not complete".into(),
            )),
            Err(error) => Err(error),
        };
        let pending = self.pending.take().expect("submission was pending");
        match self.runner.complete(
            pending.frame,
            pending.output,
            pending.encode_time,
            complete,
            false,
        ) {
            Ok(output) => {
                self.output.fallback.store(false, Ordering::Release);
                // RPC renderer generations count distinct confirmed bindings in this
                // session. GPU epochs are allocated process-wide.
                let stamp = self
                    .runner
                    .runtime()
                    .world()
                    .resource::<OffscreenWindowPresentation>()
                    .window;
                let binding = (stamp.gpu_epoch, stamp.surface.binding);
                if self.published_binding.replace(binding) != Some(binding) {
                    self.output
                        .renderer_generation
                        .fetch_add(1, Ordering::Release);
                }
                self.output
                    .max_submitted_frame
                    .fetch_max(self.runner.frame_index(), Ordering::Release);
                self.latest = Some(output)
            }
            Err(OffscreenRunnerError::WindowSuspended) => self.latest = None,
            Err(OffscreenRunnerError::Gpu(ref error))
                if crate::device::is_device_lost(error, self.runner.renderer.context()) =>
            {
                self.output
                    .device_lost
                    .store(self.device_lost(), Ordering::Release);
                self.latest = None;
            }
            Err(
                OffscreenRunnerError::MissingImage(_)
                | OffscreenRunnerError::Gpu(WgpuRenderError::IncompleteImage(_)),
            ) => {
                self.output.fallback.store(true, Ordering::Release);
            }
            Err(error) => {
                self.output
                    .device_lost
                    .store(self.device_lost(), Ordering::Release);
                return Err(error);
            }
        }
        Ok(())
    }
}

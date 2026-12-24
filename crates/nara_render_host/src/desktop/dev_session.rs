use nara_app::{
    FixedCheckpointError, FixedTimelineSnapshot, RollbackAdmission, RuntimeControl,
    RuntimeControlRequestResult, RuntimeControlStatus, RuntimeControlTicket, RuntimeDriverScope,
    RuntimeScopeError, RuntimeScopeOutcome,
};
use nara_dev_runtime::{DevLaunchMode, DevRuntimeDriver, DevRuntimeHost, DevRuntimeProviders};
use nara_window::winit::{WinitRunProgress, WinitSession};

use super::*;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[derive(Default, Clone)]
struct DesktopOutput {
    max_submitted_frame: Arc<AtomicU64>,
    renderer_generation: Arc<AtomicU64>,
    lost: Arc<AtomicBool>,
}

// Read the native device on its owner thread. The RPC observer only needs the result.
#[derive(Default)]
struct SupervisedPresentation {
    driver: DesktopPresentationDriver,
    output: DesktopOutput,
    device_epoch: Option<u64>,
    primary_surface: Option<(WindowId, u64)>,
}
impl SupervisedPresentation {
    fn observe_renderer(
        &mut self,
        epoch: u64,
        surface: Option<(WindowId, u64)>,
        submitted: Option<u64>,
    ) {
        // A temporarily detached surface retains its last binding until reattachment.
        let replaced = self.device_epoch != Some(epoch)
            || self
                .primary_surface
                .zip(surface)
                .is_some_and(|(old, new)| old != new);
        if replaced {
            self.output
                .renderer_generation
                .fetch_add(1, Ordering::Release);
        }
        self.device_epoch = Some(epoch);
        if surface.is_some() {
            self.primary_surface = surface;
        }
        if let Some(index) = submitted {
            self.output
                .max_submitted_frame
                .fetch_max(index, Ordering::Release);
        }
    }
}
impl WinitPresentationDriver for SupervisedPresentation {
    fn set_maintenance_wake(&mut self, wake: WinitMaintenanceWake) {
        self.driver.set_maintenance_wake(wake)
    }
    fn maintain(
        &mut self,
        runtime: &mut RuntimeInstance,
        handles: &BackendWindowHandles,
        now: Instant,
    ) -> Result<WinitPresentationProgress, AppRunError> {
        let lost = self
            .driver
            .renderer
            .as_ref()
            .is_some_and(|r| r.context().is_lost());
        let result = self.driver.maintain(runtime, handles, now);
        if let Some(renderer) = &self.driver.renderer {
            self.output
                .lost
                .store(lost || renderer.context().is_lost(), Ordering::Release);
            let surface = runtime
                .world()
                .get_resource::<nara_window::PrimaryWindowId>()
                .and_then(|primary| {
                    let surface = self.driver.surfaces.get(&primary.0)?.surface.as_ref()?;
                    Some((primary.0, surface.generation()))
                });
            // A busy surface can retry the same extraction after a live apply.
            // Fence the extracted frame even before target publication succeeds.
            let world = runtime.world();
            let extracted = world
                .get_resource::<ExtractedViews>()
                .filter(|views| !views.as_slice().is_empty())
                .and_then(|_| world.get_resource::<FrameExecutionStart>())
                .map(|start| start.frame());
            let submitted = self
                .driver
                .publication
                .generation
                .map(|(_, index, _)| index)
                .max(extracted);
            self.observe_renderer(renderer.context().epoch().get(), surface, submitted);
        } else if lost || result.is_err() {
            self.output.lost.store(true, Ordering::Release);
        }
        result
    }
    fn retire(
        &mut self,
        runtime: &mut RuntimeInstance,
        handles: &BackendWindowHandles,
        ids: &[WindowId],
        now: Instant,
    ) -> Result<bool, AppRunError> {
        self.driver.retire(runtime, handles, ids, now)
    }
}
impl nara_dev_runtime::DevRuntimeOutputDriver for DesktopOutput {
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
        let primary = world.get_resource::<nara_window::PrimaryWindowId>()?.0;
        world
            .get_resource::<DesktopPresentation>()?
            .presented_in(primary)
            .map(|f| f.frame_index)
    }
    fn output_status(&self, world: &World) -> nara_dev_runtime::DevOutputStatus {
        let frame = self.presented_frame(world);
        let error = world
            .get_resource::<DesktopPresentation>()
            .and_then(|p| p.last_error())
            .unwrap_or("")
            .to_ascii_lowercase();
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
            device_lost: self.lost.load(Ordering::Acquire)
                || error.contains("device") && error.contains("lost"),
            renderer_fallback: error.contains("fallback")
                || world.get_resource::<RenderShaderErrors>().is_some_and(|e| {
                    !e.material_pipeline_errors.is_empty()
                        || !e.custom_post_process_errors.is_empty()
                }),
        }
    }
}
pub(super) fn run(mut app: App) -> Result<AppExit, AppRunError> {
    let error = |error: std::io::Error| AppRunError::runner(error.to_string());
    let mut host = DevRuntimeHost::connect_from_env(DevLaunchMode::Windowed).map_err(error)?;
    let presentation = SupervisedPresentation::default();
    app.init_resource::<DevRuntimeProviders>()?
        .world_mut()?
        .resource_mut::<DevRuntimeProviders>()
        .set_output(presentation.output.clone());
    let runtime = RuntimeInstance::start(app)?;
    let mut session = WinitRunner::default().start_with_presentation_on(
        runtime,
        Box::new(presentation),
        Duration::from_secs(5),
        None,
    );
    let result = loop {
        let progress = session.poll(Duration::from_millis(16));
        if let Err(error) = host.poll_commands(&mut Driver(&mut session)) {
            session.request_close();
            session.execute();
            break Err(error);
        }
        if session.runtime().state() == nara_app::RuntimeState::Paused
            && session.runtime().pending_control().is_none()
            && session
                .runtime()
                .world()
                .resource::<DevRuntimeProviders>()
                .take_paused_present_request()
            && let Err(e) = session.request_paused_maintenance()
        {
            session.request_close();
            session.execute();
            break Err(std::io::Error::other(e.to_string()));
        }
        if matches!(
            progress,
            WinitRunProgress::Retired | WinitRunProgress::Incomplete
        ) {
            break host.flush(Duration::from_secs(1));
        }
    };
    let retired = session
        .into_retired()
        .map_err(|_| AppRunError::runner("could not finish retiring the desktop window"))?;
    result.map_err(error)?;
    retired.result
}

struct Driver<'a>(&'a mut WinitSession);

impl DevRuntimeDriver for Driver<'_> {
    fn world(&self) -> &World {
        self.0.runtime().world()
    }
    fn with_driver_scope<R>(
        &mut self,
        operation: impl FnOnce(&mut RuntimeDriverScope<'_>) -> R,
    ) -> Result<RuntimeScopeOutcome<R>, RuntimeScopeError> {
        self.0.with_driver_scope(operation)
    }
    fn request_control(&mut self, control: RuntimeControl) -> RuntimeControlRequestResult {
        self.0.request_control(control)
    }
    fn control_status(&self, ticket: RuntimeControlTicket) -> Option<RuntimeControlStatus> {
        self.0.control_status(ticket)
    }
    fn rollback_admission(&self) -> RollbackAdmission {
        self.0.rollback_admission()
    }
    fn capture_fixed_timeline(&self) -> Result<FixedTimelineSnapshot, FixedCheckpointError> {
        self.0.capture_fixed_timeline()
    }
    fn restore_fixed_timeline(
        &mut self,
        snapshot: &FixedTimelineSnapshot,
    ) -> Result<(), FixedCheckpointError> {
        self.0.restore_fixed_timeline(snapshot)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/dev_session.rs"]
mod tests;

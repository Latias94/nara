use nara_app::{
    FixedCheckpointError, FixedTimelineSnapshot, RollbackAdmission, RuntimeControl,
    RuntimeControlRequestResult, RuntimeControlStatus, RuntimeControlTicket, RuntimeDriverScope,
    RuntimeScopeError, RuntimeScopeOutcome,
};
use nara_dev_runtime::{DevLaunchMode, DevRuntimeDriver, DevRuntimeHost, DevRuntimeProviders};
use nara_window::winit::{WinitRunProgress, WinitSession};

use super::*;

use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default, Clone)]
struct DesktopOutput {
    lost: Arc<AtomicBool>,
}

// Read the native device on its owner thread. The RPC observer only needs the result.
#[derive(Default)]
struct SupervisedPresentation {
    driver: DesktopPresentationDriver,
    output: DesktopOutput,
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
            submitted_frame: frame,
            renderer_generation: world
                .get_resource::<nara_window::PrimaryWindowId>()
                .and_then(|primary| {
                    world
                        .get_resource::<DesktopPresentation>()?
                        .presented_in(primary.0)
                })
                .map(|f| f.presentation.presentation_sequence),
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

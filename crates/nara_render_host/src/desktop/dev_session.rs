use nara_app::{
    FixedCheckpointError, FixedTimelineSnapshot, RollbackAdmission, RuntimeControl,
    RuntimeControlRequestResult, RuntimeControlStatus, RuntimeControlTicket, RuntimeDriverScope,
    RuntimeScopeError, RuntimeScopeOutcome,
};
use nara_dev_runtime::{DevLaunchMode, DevRuntimeDriver, DevRuntimeHost, DevRuntimeProviders};
use nara_window::winit::{WinitRunProgress, WinitSession};

use super::*;

pub(super) fn run(mut app: App) -> Result<AppExit, AppRunError> {
    let error = |error: std::io::Error| AppRunError::runner(error.to_string());
    let mut host = DevRuntimeHost::connect_from_env(DevLaunchMode::Windowed).map_err(error)?;
    app.init_resource::<DevRuntimeProviders>()?
        .world_mut()?
        .resource_mut::<DevRuntimeProviders>()
        .set_output(|world: &World| {
            let primary = world.get_resource::<nara_window::PrimaryWindowId>()?.0;
            world
                .get_resource::<DesktopPresentation>()?
                .presented_in(primary)
                .map(|frame| frame.frame_index)
        });
    let runtime = RuntimeInstance::start(app)?;
    let mut session = WinitRunner::default().start_with_presentation_on(
        runtime,
        Box::new(DesktopPresentationDriver::default()),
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

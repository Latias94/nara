use std::{
    io, thread,
    time::{Duration, Instant},
};

use nara_app::{
    App, AppExit, AppRunError, RuntimeDriveError, RuntimeInstance, RuntimeRetirement, RuntimeState,
};

use crate::{DevLaunchMode, DevRuntimeHost};

#[derive(Debug, thiserror::Error)]
pub enum SimulationRunnerError {
    #[error(transparent)]
    Channel(#[from] io::Error),
    #[error(transparent)]
    Start(#[from] AppRunError),
    #[error(transparent)]
    Drive(#[from] RuntimeDriveError),
    #[error(transparent)]
    Retirement(#[from] Box<RuntimeRetirement>),
}

/// Drives an app and its task schedules without a window or GPU.
pub struct SimulationRunner {
    runtime: RuntimeInstance,
    host: DevRuntimeHost,
}

impl SimulationRunner {
    pub fn run_app(app: App) -> Result<AppExit, AppRunError> {
        let host = DevRuntimeHost::connect_from_env(DevLaunchMode::Headless)
            .map_err(|error| AppRunError::runner(error.to_string()))?;
        Self::start(app, host)?
            .run()
            .map_err(|error| AppRunError::runner(error.to_string()))
    }

    pub fn start(app: App, host: DevRuntimeHost) -> Result<Self, AppRunError> {
        Ok(Self {
            runtime: RuntimeInstance::start(app)?,
            host,
        })
    }

    pub fn run(mut self) -> Result<AppExit, SimulationRunnerError> {
        let result = self.drive();
        let retirement = self.runtime.finish().map_err(Box::new);
        let exit = result?;
        retirement?;
        Ok(exit)
    }

    fn drive(&mut self) -> Result<AppExit, SimulationRunnerError> {
        let mut last_frame = Instant::now();
        loop {
            self.host.poll_commands(&mut self.runtime)?;
            if matches!(
                self.runtime.state(),
                RuntimeState::Stopped | RuntimeState::CloseIncomplete
            ) {
                self.host.flush(Duration::from_secs(1))?;
                return Ok(AppExit::Requested);
            }
            let now = Instant::now();
            let frame = match self
                .runtime
                .drive_elapsed(now.saturating_duration_since(last_frame))
            {
                Ok(frame) => frame,
                Err(error) => {
                    self.host.interrupt_run(&mut self.runtime);
                    return Err(error.into());
                }
            };
            last_frame = now;
            if let Some(exit) = frame.frame().and_then(|frame| frame.exit) {
                return Ok(exit);
            }
            if !self.host.stepping_fixed() {
                thread::sleep(Duration::from_millis(4));
            }
        }
    }
}

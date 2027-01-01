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
        let cleanup = self.host.shutdown(&mut self.runtime);
        let retirement = self.runtime.finish().map_err(Box::new);
        cleanup?;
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
            let frame = self
                .runtime
                .drive_elapsed(now.saturating_duration_since(last_frame))?;
            last_frame = now;
            if let Some(exit) = frame.frame().and_then(|frame| frame.exit) {
                return Ok(exit);
            }
            // The command lanes are nonblocking. Pace idle polls without adding a full
            // delay to a busy frame or throttling an explicit fixed-step run.
            let wait = poll_delay(self.host.stepping_fixed(), now.elapsed());
            if !wait.is_zero() {
                thread::sleep(wait);
            }
        }
    }
}

fn poll_delay(stepping_fixed: bool, elapsed: Duration) -> Duration {
    if stepping_fixed {
        Duration::ZERO
    } else {
        Duration::from_millis(4).saturating_sub(elapsed)
    }
}

#[test]
fn fixed_steps_and_busy_frames_do_not_wait_for_another_poll_interval() {
    assert_eq!(poll_delay(true, Duration::ZERO), Duration::ZERO);
    assert_eq!(
        poll_delay(false, Duration::from_millis(1)),
        Duration::from_millis(3)
    );
    assert_eq!(poll_delay(false, Duration::from_millis(4)), Duration::ZERO);
    assert_eq!(poll_delay(false, Duration::MAX), Duration::ZERO);
}

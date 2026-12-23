//! Runs one trusted game executable in a contained native process tree.

#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use std::{
    ffi::{OsStr, OsString},
    io,
    path::PathBuf,
    process::ExitStatus,
    thread,
    time::{Duration, Instant},
};

use nara_cook::process::SupervisedProcess;
use nara_dev_protocol::dev_channel::{
    DEV_CHANNEL_ADDR_ENV, DEV_LAUNCH_CONFIG_ENV, DevChannelHost, DevControlCommand,
    DevControlEvent, DevControlRequest, DevFrameKind, TOPIC_CONTROL,
};
pub use nara_dev_protocol::dev_channel::{
    DevAudioMode, DevLaunchConfig, DevLaunchMode, DevSafeAreaInsets, SessionReadiness,
};

const POLL_INTERVAL: Duration = Duration::from_millis(5);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct DevSessionSpec {
    pub executable: PathBuf,
    pub args: Vec<OsString>,
    pub working_dir: PathBuf,
    pub launch: DevLaunchConfig,
    pub startup_timeout: Duration,
    pub extra_env: Vec<(String, OsString)>,
}

#[derive(Debug, thiserror::Error)]
pub enum DevSessionError {
    #[error("invalid development session specification: {0}")]
    InvalidSpec(String),
    #[error("game does not support dev-session takeover: {reason}")]
    UnsupportedTakeover { reason: String },
    #[error("game exited before the development request completed ({0})")]
    ExitedEarly(ExitStatus),
    #[error("game startup timed out at {0:?}")]
    StartupTimedOut(SessionReadiness),
    #[error("development control timed out")]
    ControlTimedOut,
    #[error("development control rejected: {0}")]
    Rejected(String),
    #[error("acquire a mutation lease before requesting this control")]
    LeaseRequired,
    #[error("development session is closed")]
    Closed,
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevSessionStop {
    Graceful,
    Forced,
    AlreadyStopped,
}

/// Owns the child and the authenticated channel throughout its lifecycle.
pub struct DevSession {
    process: Option<SupervisedProcess>,
    channel: DevChannelHost,
    readiness: SessionReadiness,
    lease_id: Option<u64>,
    connected: bool,
}

impl DevSession {
    pub fn spawn(spec: DevSessionSpec) -> Result<Self, DevSessionError> {
        let started = Instant::now();
        if spec.startup_timeout.is_zero() {
            return Err(DevSessionError::InvalidSpec(
                "startup timeout must be positive".into(),
            ));
        }
        let launch = spec
            .launch
            .encode_env()
            .map_err(|error| DevSessionError::InvalidSpec(error.to_string()))?;
        let mut environment = Vec::with_capacity(spec.extra_env.len() + 2);
        for (key, value) in &spec.extra_env {
            if key.eq_ignore_ascii_case(DEV_CHANNEL_ADDR_ENV)
                || key.eq_ignore_ascii_case(DEV_LAUNCH_CONFIG_ENV)
            {
                return Err(DevSessionError::InvalidSpec(format!(
                    "reserved bootstrap environment key {key}"
                )));
            }
            environment.push((key.as_str(), value.as_os_str()));
        }
        let mut channel = DevChannelHost::bind()?;
        let address = channel.address().to_string();
        environment.extend([
            (DEV_CHANNEL_ADDR_ENV, OsStr::new(&address)),
            (DEV_LAUNCH_CONFIG_ENV, OsStr::new(&launch)),
        ]);
        let process = SupervisedProcess::spawn_with_stdin(
            &spec.working_dir,
            &spec.executable,
            &spec.args,
            &environment,
            |pipe| match channel.write_bootstrap(pipe) {
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
                result => result,
            },
        )?;
        let mut session = Self {
            process: Some(process),
            channel,
            readiness: SessionReadiness::starting(spec.launch.mode),
            lease_id: None,
            connected: false,
        };
        session.wait_ready(started, spec.startup_timeout)?;
        Ok(session)
    }

    fn wait_ready(&mut self, started: Instant, timeout: Duration) -> Result<(), DevSessionError> {
        loop {
            self.connected |= self.channel.is_connected()?;
            let received = self.receive(None);
            if let Some(exit) = self.poll_process()? {
                return if exit.success() && !self.connected {
                    Err(unsupported("game exited without opening the runtime hook"))
                } else {
                    Err(DevSessionError::ExitedEarly(exit))
                };
            }
            received?;
            if self.readiness.is_ready() {
                return Ok(());
            }
            if started.elapsed() >= timeout {
                return if self.connected {
                    Err(DevSessionError::StartupTimedOut(self.readiness))
                } else {
                    Err(unsupported(
                        "game did not connect to the runtime hook before the startup deadline",
                    ))
                };
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    pub const fn last_readiness(&self) -> SessionReadiness {
        self.readiness
    }

    pub fn readiness(&mut self) -> Result<SessionReadiness, DevSessionError> {
        match self.request(DevControlCommand::QueryReadiness, None, CONTROL_TIMEOUT)? {
            DevControlEvent::Readiness(readiness) => Ok(readiness),
            event => Err(unexpected(event)),
        }
    }

    pub fn acquire_mutation_lease(
        &mut self,
        client_id: impl Into<String>,
    ) -> Result<u64, DevSessionError> {
        match self.request(
            DevControlCommand::AcquireLease {
                client_id: client_id.into(),
            },
            None,
            CONTROL_TIMEOUT,
        )? {
            DevControlEvent::LeaseGranted { lease_id } => {
                self.lease_id = Some(lease_id);
                Ok(lease_id)
            }
            event => Err(unexpected(event)),
        }
    }

    pub fn release_mutation_lease(&mut self, lease_id: u64) -> Result<(), DevSessionError> {
        match self.request(
            DevControlCommand::ReleaseLease { lease_id },
            None,
            CONTROL_TIMEOUT,
        )? {
            DevControlEvent::LeaseRevoked { .. } => {
                self.lease_id = None;
                Ok(())
            }
            event => Err(unexpected(event)),
        }
    }

    pub fn pause(&mut self) -> Result<(), DevSessionError> {
        self.mutate(DevControlCommand::Pause, DevControlEvent::Paused)
    }

    pub fn resume(&mut self) -> Result<(), DevSessionError> {
        self.mutate(DevControlCommand::Resume, DevControlEvent::Running)
    }

    pub fn step_fixed(&mut self, ticks: u32) -> Result<(), DevSessionError> {
        self.mutate(
            DevControlCommand::StepFixed { ticks },
            DevControlEvent::Stepped,
        )
    }

    pub fn step_host_frame(&mut self) -> Result<(), DevSessionError> {
        self.mutate(DevControlCommand::StepHostFrame, DevControlEvent::Stepped)
    }

    fn mutate(
        &mut self,
        command: DevControlCommand,
        expected: DevControlEvent,
    ) -> Result<(), DevSessionError> {
        let lease = self.lease_id.ok_or(DevSessionError::LeaseRequired)?;
        let event = self.request(command, Some(lease), CONTROL_TIMEOUT)?;
        if event == expected {
            Ok(())
        } else {
            Err(unexpected(event))
        }
    }

    /// Requests a runtime close, then tears down the process tree if the game does not exit.
    pub fn stop(&mut self) -> Result<DevSessionStop, DevSessionError> {
        if self.process.is_none() || self.poll_process()?.is_some() {
            return Ok(DevSessionStop::AlreadyStopped);
        }
        let started = Instant::now();
        let lease = self.lease_id.or_else(|| {
            match self
                .request(
                    DevControlCommand::AcquireLease {
                        client_id: "supervisor".into(),
                    },
                    None,
                    STOP_TIMEOUT,
                )
                .ok()?
            {
                DevControlEvent::LeaseGranted { lease_id } => Some(lease_id),
                _ => None,
            }
        });
        if let Some(lease_id) = lease {
            let remaining = STOP_TIMEOUT.saturating_sub(started.elapsed());
            if matches!(
                self.request(DevControlCommand::Stop, Some(lease_id), remaining),
                Ok(DevControlEvent::Stopped)
            ) {
                while started.elapsed() < STOP_TIMEOUT {
                    if let Some(status) = self.poll_process()? {
                        return if status.success() {
                            Ok(DevSessionStop::Graceful)
                        } else {
                            Err(DevSessionError::ExitedEarly(status))
                        };
                    }
                    thread::sleep(POLL_INTERVAL);
                }
            }
        }
        if let Some(mut process) = self.process.take() {
            process.wait(|| true, &mut |_| {})?;
        }
        self.lease_id = None;
        Ok(DevSessionStop::Forced)
    }

    fn request(
        &mut self,
        command: DevControlCommand,
        lease_id: Option<u64>,
        timeout: Duration,
    ) -> Result<DevControlEvent, DevSessionError> {
        if self.process.is_none() {
            return Err(DevSessionError::Closed);
        }
        let started = Instant::now();
        let frame = DevControlRequest { command, lease_id }.into_frame();
        let sequence = loop {
            match self.channel.send_frame(frame.clone()) {
                Ok(sequence) => break sequence,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.into()),
            }
            self.wait_control(started, timeout)?;
        };
        loop {
            let received = self.receive(Some(sequence));
            match received {
                Ok(Some(event)) => return Ok(event),
                Ok(None) => self.wait_control(started, timeout)?,
                Err(error) => {
                    if let Some(status) = self.poll_process()? {
                        return Err(DevSessionError::ExitedEarly(status));
                    }
                    return Err(error);
                }
            }
        }
    }

    fn wait_control(&mut self, started: Instant, timeout: Duration) -> Result<(), DevSessionError> {
        if let Some(status) = self.poll_process()? {
            return Err(DevSessionError::ExitedEarly(status));
        }
        if started.elapsed() >= timeout {
            return Err(DevSessionError::ControlTimedOut);
        }
        thread::sleep(POLL_INTERVAL);
        Ok(())
    }

    fn receive(
        &mut self,
        sequence: Option<u64>,
    ) -> Result<Option<DevControlEvent>, DevSessionError> {
        for _ in 0..16 {
            let Some(frame) = self.channel.try_recv()? else {
                break;
            };
            if frame.topic != TOPIC_CONTROL {
                continue;
            }
            if frame.kind == DevFrameKind::Ack && sequence != Some(frame.sequence) {
                continue;
            }
            let event = DevControlEvent::from_frame(&frame)?;
            match &event {
                DevControlEvent::Readiness(readiness) => {
                    if readiness.output_applicable != self.readiness.output_applicable {
                        return Err(unsupported(
                            "runtime reported output for a different launch mode",
                        ));
                    }
                    self.readiness = *readiness;
                }
                DevControlEvent::Ready => {
                    return Err(unsupported("game only implements Snapshot Play readiness"));
                }
                DevControlEvent::LeaseRevoked { .. } => self.lease_id = None,
                DevControlEvent::UnsupportedTakeover { reason } => return Err(unsupported(reason)),
                DevControlEvent::Rejected { reason } => {
                    return Err(DevSessionError::Rejected(reason.clone()));
                }
                _ => {}
            }
            if sequence.is_none() && self.readiness.is_ready() {
                return Ok(None);
            }
            if frame.kind == DevFrameKind::Ack {
                return Ok(Some(event));
            }
        }
        Ok(None)
    }

    fn poll_process(&mut self) -> io::Result<Option<ExitStatus>> {
        let Some(process) = self.process.as_mut() else {
            return Ok(None);
        };
        let exit = process.poll(&mut |_| {})?;
        if exit.is_some() {
            self.process = None;
            self.lease_id = None;
        }
        Ok(exit)
    }
}

impl Drop for DevSession {
    fn drop(&mut self) {
        if let Some(mut process) = self.process.take() {
            let _ = process.wait(|| true, &mut |_| {});
        }
    }
}

fn unsupported(reason: impl Into<String>) -> DevSessionError {
    DevSessionError::UnsupportedTakeover {
        reason: reason.into(),
    }
}

fn unexpected(event: DevControlEvent) -> DevSessionError {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("unexpected control response: {event:?}"),
    )
    .into()
}

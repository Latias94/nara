//! Runs one trusted game executable in a contained native process tree and provides
//! bounded development session services (`events`, `ops`, `probe`, `catalog`).

pub mod catalog;
pub mod codegen;
pub mod events;
pub mod ops;
pub mod probe;
pub mod rebuild;
pub mod rpc;
pub mod spatial;

pub use crate::workflow::replay;

use std::{
    ffi::{OsStr, OsString},
    io,
    path::PathBuf,
    process::ExitStatus,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use nara_cook::process::SupervisedProcess;
use nara_dev_protocol::dev_channel::{
    DEV_CHANNEL_ADDR_ENV, DEV_LAUNCH_CONFIG_ENV, DevChannelHost, DevControlCommand,
    DevControlEvent, DevControlRequest, DevFrameKind, TOPIC_CONTROL,
};
pub use nara_dev_protocol::dev_channel::{
    DevAudioMode, DevLaunchConfig, DevLaunchMode, DevSafeAreaInsets, MAX_STEP_FIXED_TICKS,
    SessionReadiness,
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
    #[error("development request cancelled, session retired")]
    Cancelled,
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

// The process owner drains both bounded line pipes even when the client is idle.
// Output has no subscriber in this API, so no backlog needs to be retained.
struct ProcessPump {
    stop: Arc<AtomicBool>,
    worker: thread::JoinHandle<io::Result<ExitStatus>>,
}

impl ProcessPump {
    fn start(mut process: SupervisedProcess) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let requested = stop.clone();
        let worker = thread::Builder::new()
            .name("nara-session-output".into())
            .spawn(move || process.wait(|| requested.load(Ordering::Acquire), &mut |_| {}))?;
        Ok(Self { stop, worker })
    }

    fn join(self) -> io::Result<ExitStatus> {
        self.stop.store(true, Ordering::Release);
        self.worker
            .join()
            .map_err(|_| io::Error::other("session process worker failed"))?
    }
}

/// Owns the child and the authenticated channel throughout its lifecycle.
pub struct DevSession {
    process: Option<ProcessPump>,
    pending_lease: Option<u64>,
    channel: DevChannelHost,
    readiness: SessionReadiness,
    lease_id: Option<u64>,
    connected: bool,
    inbox: rpc::Inbox,
    last_runtime_dropped: u64,
}

pub struct PendingSession(DevSession);
impl PendingSession {
    pub fn wait_ready(mut self, timeout: Duration) -> Result<DevSession, DevSessionError> {
        self.0.wait_ready(Instant::now(), timeout)?;
        Ok(self.0)
    }
}
impl DevSession {
    pub fn spawn(spec: DevSessionSpec) -> Result<Self, DevSessionError> {
        let timeout = spec.startup_timeout;
        Self::spawn_process(spec)?.wait_ready(timeout)
    }
    pub fn spawn_process(spec: DevSessionSpec) -> Result<PendingSession, DevSessionError> {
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
        let session = Self {
            process: Some(ProcessPump::start(process)?),
            pending_lease: None,
            channel,
            readiness: SessionReadiness::starting(spec.launch.mode),
            lease_id: None,
            connected: false,
            inbox: rpc::Inbox::default(),
            last_runtime_dropped: 0,
        };
        Ok(PendingSession(session))
    }

    fn wait_ready(&mut self, started: Instant, timeout: Duration) -> Result<(), DevSessionError> {
        loop {
            self.connected |= self.channel.is_connected()?;
            let received = self.receive(None, None);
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

    /// Non-blocking check for whether the supervised game process has exited.
    pub fn poll_exit(&mut self) -> Result<Option<ExitStatus>, DevSessionError> {
        Ok(self.poll_process()?)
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
        self.reconcile_lease(CONTROL_TIMEOUT)?;
        match self.request(
            DevControlCommand::AcquireLease {
                client_id: client_id.into(),
            },
            None,
            CONTROL_TIMEOUT,
        )? {
            DevControlEvent::LeaseGranted { lease_id } => Ok(lease_id),
            event => Err(unexpected(event)),
        }
    }

    pub fn release_mutation_lease(&mut self, lease_id: u64) -> Result<(), DevSessionError> {
        self.reconcile_lease(CONTROL_TIMEOUT)?;
        match self.request(
            DevControlCommand::ReleaseLease { lease_id },
            None,
            CONTROL_TIMEOUT,
        )? {
            DevControlEvent::LeaseRevoked { .. } => Ok(()),
            event => Err(unexpected(event)),
        }
    }

    pub fn pause(&mut self) -> Result<(), DevSessionError> {
        self.mutate(DevControlCommand::Pause, DevControlEvent::Paused)
    }

    pub fn resume(&mut self) -> Result<(), DevSessionError> {
        self.resume_effectively_paused().map(drop)
    }

    /// Clears explicit pause and returns whether a policy still suspends simulation.
    pub fn resume_effectively_paused(&mut self) -> Result<bool, DevSessionError> {
        self.reconcile_lease(CONTROL_TIMEOUT)?;
        let lease = self.lease_id.ok_or(DevSessionError::LeaseRequired)?;
        match self.request(DevControlCommand::Resume, Some(lease), CONTROL_TIMEOUT)? {
            DevControlEvent::Running => Ok(false),
            DevControlEvent::ResumedPolicyPaused => Ok(true),
            other => Err(unexpected(other)),
        }
    }

    pub fn step_fixed(&mut self, ticks: u32) -> Result<(), DevSessionError> {
        self.step_fixed_with_timeout(ticks, CONTROL_TIMEOUT)
    }

    /// On timeout, retire the session before returning. Already applied ticks cannot be undone.
    pub fn step_fixed_with_timeout(
        &mut self,
        ticks: u32,
        timeout: Duration,
    ) -> Result<(), DevSessionError> {
        if !(1..=MAX_STEP_FIXED_TICKS).contains(&ticks) || timeout.is_zero() {
            return Err(DevSessionError::InvalidSpec(format!(
                "fixed steps require 1..={MAX_STEP_FIXED_TICKS} ticks and a positive timeout"
            )));
        }
        let started = Instant::now();
        self.reconcile_lease(timeout)?;
        let lease = self.lease_id.ok_or(DevSessionError::LeaseRequired)?;
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(DevSessionError::ControlTimedOut);
        }
        match self.request(
            DevControlCommand::StepFixed { ticks },
            Some(lease),
            remaining,
        ) {
            Ok(DevControlEvent::Stepped) => Ok(()),
            Ok(event) => Err(unexpected(event)),
            Err(error @ DevSessionError::Rejected(_)) => Err(error),
            Err(error) => {
                self.stop()?;
                Err(error)
            }
        }
    }

    pub fn step_host_frame(&mut self) -> Result<(), DevSessionError> {
        self.mutate(DevControlCommand::StepHostFrame, DevControlEvent::Stepped)
    }

    fn mutate(
        &mut self,
        command: DevControlCommand,
        expected: DevControlEvent,
    ) -> Result<(), DevSessionError> {
        self.reconcile_lease(CONTROL_TIMEOUT)?;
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
        let reconciled = self.reconcile_lease(STOP_TIMEOUT).is_ok();
        let lease = self.lease_id.or_else(|| {
            if !reconciled {
                return None;
            }
            match self
                .request(
                    DevControlCommand::AcquireLease {
                        client_id: "supervisor".into(),
                    },
                    None,
                    STOP_TIMEOUT.saturating_sub(started.elapsed()),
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
        if let Some(process) = self.process.take() {
            process.join()?;
        }
        self.lease_id = None;
        Ok(DevSessionStop::Forced)
    }

    // Serialize lease transitions even across a timeout. Readiness queries may also consume
    // the late acknowledgement, but must never attribute it to the new request.
    fn reconcile_lease(&mut self, timeout: Duration) -> Result<(), DevSessionError> {
        let started = Instant::now();
        while self.pending_lease.is_some() {
            self.receive(None, None)?;
            if self.pending_lease.is_some() {
                self.wait_control(started, timeout)?;
            }
        }
        Ok(())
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
        let lease_transition = matches!(
            command,
            DevControlCommand::AcquireLease { .. } | DevControlCommand::ReleaseLease { .. }
        );
        let frame = DevControlRequest { command, lease_id }.into_frame();
        let sequence = loop {
            match self.channel.send_frame(frame.clone()) {
                Ok(sequence) => break sequence,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.into()),
            }
            self.wait_control(started, timeout)?;
        };
        if lease_transition {
            self.pending_lease = Some(sequence);
        }
        loop {
            let received = self.receive(Some(sequence), None);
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
        thread::sleep(POLL_INTERVAL.min(timeout.saturating_sub(started.elapsed())));
        Ok(())
    }

    fn receive(
        &mut self,
        sequence: Option<u64>,
        rpc_sequence: Option<u64>,
    ) -> Result<Option<DevControlEvent>, DevSessionError> {
        let starting = !self.readiness.is_ready();
        for _ in 0..16 {
            let Some(frame) = self.channel.try_recv()? else {
                break;
            };
            if frame.topic != TOPIC_CONTROL {
                if self
                    .inbox
                    .accept(frame, rpc_sequence, &mut self.last_runtime_dropped)
                {
                    break;
                }
                continue;
            }
            let ack = frame.kind == DevFrameKind::Ack;
            let lease_ack = ack && self.pending_lease == Some(frame.sequence);
            if ack && !lease_ack && sequence != Some(frame.sequence) {
                continue;
            }
            let event = DevControlEvent::from_frame(&frame)?;
            if lease_ack {
                self.pending_lease = None;
                match &event {
                    DevControlEvent::LeaseGranted { lease_id } => self.lease_id = Some(*lease_id),
                    DevControlEvent::LeaseRevoked { .. } => self.lease_id = None,
                    DevControlEvent::Rejected { .. } => {}
                    _ => return Err(unexpected(event)),
                }
                if sequence != Some(frame.sequence) {
                    continue;
                }
            }
            match &event {
                DevControlEvent::Readiness(readiness) => {
                    if readiness.active_mode != self.readiness.active_mode {
                        return Err(unsupported("runtime reported a different launch mode"));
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
            if starting && sequence.is_none() && rpc_sequence.is_none() && self.readiness.is_ready()
            {
                return Ok(None);
            }
            if frame.kind == DevFrameKind::Ack {
                return Ok(Some(event));
            }
        }
        Ok(None)
    }

    fn poll_process(&mut self) -> io::Result<Option<ExitStatus>> {
        if self
            .process
            .as_ref()
            .is_some_and(|process| process.worker.is_finished())
        {
            self.lease_id = None;
            self.pending_lease = None;
            return self.process.take().map(ProcessPump::join).transpose();
        }
        Ok(None)
    }
}

impl Drop for DevSession {
    fn drop(&mut self) {
        if let Some(process) = self.process.take() {
            let _ = process.join();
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

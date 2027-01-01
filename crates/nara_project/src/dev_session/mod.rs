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
    #[error("development request cancelled")]
    Cancelled,
    #[error("development control rejected: {0}")]
    Rejected(String),
    #[error("development control rejected: {code}: {message}")]
    RuntimeRejected { code: String, message: String },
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestPolicy {
    Observation,
    LeaseTransition,
    // A repeatable barrier or a terminal stop. No new gameplay effect on retry.
    Replayable,
    UncertainMutation,
}

mod pump;
use pump::ProcessPump;

/// Owns the child and the authenticated channel throughout its lifecycle.
pub struct DevSession {
    process: Option<ProcessPump>,
    exit: Option<ExitStatus>,
    outcome_unknown: bool,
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
    fn acquire_until(
        self,
        client: &str,
        deadline: Instant,
        cancel: impl Fn() -> bool,
    ) -> Result<DevSession, DevSessionError> {
        let mut host = self
            .wait_ready_cancellable(deadline.saturating_duration_since(Instant::now()), &cancel)?;
        host.acquire_cancellable(client.into(), deadline, &cancel)?;
        if cancel() {
            return Err(DevSessionError::Cancelled);
        }
        Ok(host)
    }

    pub fn wait_ready(self, timeout: Duration) -> Result<DevSession, DevSessionError> {
        self.wait_ready_cancellable(timeout, || false)
    }

    pub fn wait_ready_cancellable(
        mut self,
        timeout: Duration,
        cancel: impl FnMut() -> bool,
    ) -> Result<DevSession, DevSessionError> {
        self.0.wait_ready(Instant::now(), timeout, cancel)?;
        Ok(self.0)
    }
}
impl DevSession {
    pub fn spawn_supervised(
        spec: DevSessionSpec,
        client: &str,
        cancel: impl Fn() -> bool,
    ) -> Result<Self, DevSessionError> {
        Self::spawn_guarded(spec, client, cancel, None)
    }

    pub(crate) fn spawn_guarded(
        spec: DevSessionSpec,
        client: &str,
        cancel: impl Fn() -> bool,
        guard: Option<Box<dyn Send>>,
    ) -> Result<Self, DevSessionError> {
        let deadline = deadline_after(spec.startup_timeout)?;
        if cancel() {
            return Err(DevSessionError::Cancelled);
        }
        Self::spawn_generation(spec, guard)?.acquire_until(client, deadline, cancel)
    }

    pub fn spawn(spec: DevSessionSpec) -> Result<Self, DevSessionError> {
        let timeout = spec.startup_timeout;
        Self::spawn_process(spec)?.wait_ready(timeout)
    }
    pub fn spawn_process(spec: DevSessionSpec) -> Result<PendingSession, DevSessionError> {
        Self::spawn_generation(spec, None)
    }

    fn spawn_generation(
        spec: DevSessionSpec,
        guard: Option<Box<dyn Send>>,
    ) -> Result<PendingSession, DevSessionError> {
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
        let mut bootstrap = Ok(());
        let process = ProcessPump::start(
            || {
                SupervisedProcess::spawn_with_stdin(
                    &spec.working_dir,
                    &spec.executable,
                    &spec.args,
                    &environment,
                    |pipe| {
                        // Transfer the group to the pump even if bootstrap fails.
                        bootstrap = match channel.write_bootstrap(pipe) {
                            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
                            result => result,
                        };
                        Ok(())
                    },
                )
            },
            guard,
        )?;
        bootstrap?;
        let session = Self {
            process: Some(process),
            exit: None,
            outcome_unknown: false,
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

    fn wait_ready(
        &mut self,
        started: Instant,
        timeout: Duration,
        mut cancel: impl FnMut() -> bool,
    ) -> Result<(), DevSessionError> {
        loop {
            if cancel() {
                return Err(DevSessionError::Cancelled);
            }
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
        self.readiness_until(Instant::now() + CONTROL_TIMEOUT, || false)
    }
    pub fn readiness_until(
        &mut self,
        deadline: Instant,
        cancel: impl Fn() -> bool,
    ) -> Result<SessionReadiness, DevSessionError> {
        match self.request_cancellable(DevControlCommand::QueryReadiness, None, deadline, cancel)? {
            DevControlEvent::Readiness(readiness) => Ok(readiness),
            event => Err(unexpected(event)),
        }
    }

    pub fn acquire_mutation_lease(
        &mut self,
        client_id: impl Into<String>,
    ) -> Result<u64, DevSessionError> {
        self.acquire_cancellable(client_id.into(), Instant::now() + CONTROL_TIMEOUT, || false)
    }

    pub(crate) fn acquire_cancellable(
        &mut self,
        client_id: String,
        deadline: Instant,
        cancel: impl Fn() -> bool,
    ) -> Result<u64, DevSessionError> {
        self.reconcile_cancellable(deadline, &cancel)?;
        match self.request_cancellable(
            DevControlCommand::AcquireLease { client_id },
            None,
            deadline,
            cancel,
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
        self.set_pause_cancellable(true, || false).map(drop)
    }

    pub fn resume(&mut self) -> Result<(), DevSessionError> {
        self.resume_effectively_paused().map(drop)
    }

    /// Clears explicit pause and returns whether a policy still suspends simulation.
    pub fn resume_effectively_paused(&mut self) -> Result<bool, DevSessionError> {
        self.set_pause_cancellable(false, || false)
    }

    pub(crate) fn set_pause_cancellable(
        &mut self,
        paused: bool,
        cancel: impl Fn() -> bool,
    ) -> Result<bool, DevSessionError> {
        self.set_pause_until(paused, Instant::now() + CONTROL_TIMEOUT, cancel)
    }
    pub fn set_pause_until(
        &mut self,
        paused: bool,
        deadline: Instant,
        cancel: impl Fn() -> bool,
    ) -> Result<bool, DevSessionError> {
        self.reconcile_cancellable(deadline, &cancel)?;
        let lease = self.lease_id.ok_or(DevSessionError::LeaseRequired)?;
        let command = if paused {
            DevControlCommand::Pause
        } else {
            DevControlCommand::Resume
        };
        match self.request_cancellable(command, Some(lease), deadline, cancel)? {
            DevControlEvent::Paused => Ok(true),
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
        if timeout.is_zero() {
            return Err(DevSessionError::InvalidSpec(
                "fixed steps require a positive timeout".into(),
            ));
        }
        self.step_fixed_until(ticks, deadline_after(timeout)?, || false)
    }
    pub fn step_fixed_until(
        &mut self,
        ticks: u32,
        deadline: Instant,
        cancel: impl Fn() -> bool,
    ) -> Result<(), DevSessionError> {
        if !(1..=MAX_STEP_FIXED_TICKS).contains(&ticks) {
            return Err(DevSessionError::InvalidSpec(format!(
                "fixed steps require 1..={MAX_STEP_FIXED_TICKS} ticks"
            )));
        }
        self.reconcile_cancellable(deadline, &cancel)?;
        let lease = self.lease_id.ok_or(DevSessionError::LeaseRequired)?;
        match self.request_cancellable(
            DevControlCommand::StepFixed { ticks },
            Some(lease),
            deadline,
            cancel,
        )? {
            DevControlEvent::Stepped => Ok(()),
            event => Err(unexpected(event)),
        }
    }

    pub fn step_host_frame(&mut self) -> Result<(), DevSessionError> {
        self.reconcile_lease(CONTROL_TIMEOUT)?;
        let lease = self.lease_id.ok_or(DevSessionError::LeaseRequired)?;
        self.request(
            DevControlCommand::StepHostFrame,
            Some(lease),
            CONTROL_TIMEOUT,
        )
        .map(drop)
    }

    /// A submitted mutation lost its receipt. This session cannot be reused.
    pub fn outcome_unknown(&self) -> bool {
        self.outcome_unknown
    }

    /// Requests a runtime close, then tears down the process tree if the game does not exit.
    pub fn stop(&mut self) -> Result<DevSessionStop, DevSessionError> {
        self.stop_with_reap_budget(pump::STOP_BUDGET)
    }

    fn stop_with_reap_budget(
        &mut self,
        budget: Duration,
    ) -> Result<DevSessionStop, DevSessionError> {
        if self.process.is_none() || self.poll_process()?.is_some() {
            return Ok(DevSessionStop::AlreadyStopped);
        }
        if self.process.as_ref().is_some_and(ProcessPump::stopping) {
            return self.force_stop(budget);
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
        self.force_stop(budget)
    }

    fn force_stop(&mut self, budget: Duration) -> Result<DevSessionStop, DevSessionError> {
        let process = self.process.as_mut().ok_or(DevSessionError::Closed)?;
        let status = process.stop(budget)?;
        self.record_exit(status);
        Ok(DevSessionStop::Forced)
    }

    fn record_exit(&mut self, status: ExitStatus) {
        self.exit = Some(status);
        self.process = None;
        self.lease_id = None;
        self.pending_lease = None;
    }

    // Serialize lease transitions even across a timeout. Readiness queries may also consume
    // the late acknowledgement, but must never attribute it to the new request.
    fn reconcile_lease(&mut self, timeout: Duration) -> Result<(), DevSessionError> {
        self.reconcile_cancellable(Instant::now() + timeout, &|| false)
    }

    fn reconcile_cancellable(
        &mut self,
        deadline: Instant,
        cancel: &impl Fn() -> bool,
    ) -> Result<(), DevSessionError> {
        while self.pending_lease.is_some() {
            if cancel() {
                return Err(DevSessionError::Cancelled);
            }
            self.receive(None, None)?;
            if self.pending_lease.is_some() {
                self.wait_control(deadline)?;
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
        self.request_cancellable(command, lease_id, deadline_after(timeout)?, || false)
    }

    fn request_cancellable(
        &mut self,
        command: DevControlCommand,
        lease_id: Option<u64>,
        deadline: Instant,
        cancel: impl Fn() -> bool,
    ) -> Result<DevControlEvent, DevSessionError> {
        use DevControlCommand as C;
        use DevControlEvent as E;
        let policy = match command {
            C::QueryReadiness => RequestPolicy::Observation,
            C::AcquireLease { .. } | C::ReleaseLease { .. } => RequestPolicy::LeaseTransition,
            C::Stop => RequestPolicy::Replayable,
            C::Pause | C::Resume | C::StepFixed { .. } | C::StepHostFrame => {
                RequestPolicy::UncertainMutation
            }
        };
        let frame = DevControlRequest {
            command: command.clone(),
            lease_id,
        }
        .into_frame();
        self.exchange(frame, policy, deadline, cancel, |session, seq| {
            let Some(event) = session.receive(Some(seq), None)? else {
                return Ok(None);
            };
            if matches!(
                (&command, &event),
                (C::Pause, E::Paused)
                    | (C::Resume, E::Running | E::ResumedPolicyPaused)
                    | (C::StepFixed { .. } | C::StepHostFrame, E::Stepped)
                    | (C::Stop, E::Stopped)
                    | (C::QueryReadiness, E::Readiness(_))
                    | (C::AcquireLease { .. }, E::LeaseGranted { .. })
                    | (C::ReleaseLease { .. }, E::LeaseRevoked { .. })
            ) {
                Ok(Some(event))
            } else {
                Err(unexpected(event))
            }
        })
    }

    // The exclusive borrow spans submission through a matching receipt or retirement.
    fn exchange<T>(
        &mut self,
        frame: nara_dev_protocol::dev_channel::DevChannelFrame,
        policy: RequestPolicy,
        deadline: Instant,
        cancel: impl Fn() -> bool,
        mut receive: impl FnMut(&mut Self, u64) -> Result<Option<T>, DevSessionError>,
    ) -> Result<T, DevSessionError> {
        if self.process.as_ref().is_none_or(ProcessPump::stopping) {
            return Err(DevSessionError::Closed);
        }
        let mut submitted = None;
        let result = (|| loop {
            if cancel() {
                return Err(DevSessionError::Cancelled);
            }
            if submitted.is_none() {
                if Instant::now() >= deadline {
                    return Err(DevSessionError::ControlTimedOut);
                }
                match self.channel.send_frame(frame.clone()) {
                    Ok(seq) => {
                        submitted = Some(seq);
                        if policy == RequestPolicy::LeaseTransition {
                            self.pending_lease = Some(seq);
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => return Err(error.into()),
                }
            }
            if let Some(seq) = submitted {
                // A matching success or rejection is conclusive even if the process just exited.
                if let Some(reply) = receive(self, seq)? {
                    return Ok(reply);
                }
            }
            self.wait_control(deadline)?;
        })();
        if let Err(error) = &result
            && submitted.is_some()
            && policy == RequestPolicy::UncertainMutation
            && !matches!(
                error,
                DevSessionError::Rejected(_) | DevSessionError::RuntimeRejected { .. }
            )
        {
            self.outcome_unknown = true;
            let _ = self.stop();
        }
        result
    }

    fn wait_control(&mut self, deadline: Instant) -> Result<(), DevSessionError> {
        if let Some(status) = self.poll_process()? {
            return Err(DevSessionError::ExitedEarly(status));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(DevSessionError::ControlTimedOut);
        }
        thread::sleep(POLL_INTERVAL.min(remaining));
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
        if let Some(process) = &self.process
            && let Some(status) = process.poll()?
        {
            self.record_exit(status);
        }
        Ok(self.exit)
    }
}

fn deadline_after(timeout: Duration) -> Result<Instant, DevSessionError> {
    Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| DevSessionError::InvalidSpec("deadline out of range".into()))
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

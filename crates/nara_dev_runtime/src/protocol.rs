use std::{
    collections::{BTreeMap, VecDeque},
    io,
    time::{Duration, Instant},
};

use nara_app::{
    FixedCheckpointError, FixedTimelineSnapshot, RollbackAdmission, RuntimeControl,
    RuntimeControlRequestResult, RuntimeControlStatus, RuntimeControlTicket, RuntimeDriverScope,
    RuntimeFrameStatus, RuntimeInstance, RuntimeScopeError, RuntimeScopeOutcome,
};
use nara_dev_protocol::dev_channel::{
    DevChannelClient, DevControlCommand, DevControlEvent, DevControlRequest, DevFrameKind,
};
use nara_dev_protocol::{
    dev_channel::{DevChannelFrame, new_session_epoch},
    session_rpc::*,
};
use nara_ecs::World;
mod replay;
mod rpc;
mod run;
use run::ActiveRun;

use crate::{DevLaunchMode, DevRuntimeProviders, SessionReadiness};

/// The runtime boundary needed by both app-owned and window-owned event loops.
pub trait DevRuntimeDriver {
    fn world(&self) -> &World;
    /// Only an isolated simulation driver may opt into simulated suspend/resume.
    /// A native window driver has no authority to manufacture OS lifecycle events.
    fn test_simulation(&mut self) -> Option<&mut RuntimeInstance> {
        None
    }
    fn with_driver_scope<R>(
        &mut self,
        operation: impl FnOnce(&mut RuntimeDriverScope<'_>) -> R,
    ) -> Result<RuntimeScopeOutcome<R>, RuntimeScopeError>;
    fn request_control(&mut self, control: RuntimeControl) -> RuntimeControlRequestResult;
    fn control_status(&self, ticket: RuntimeControlTicket) -> Option<RuntimeControlStatus>;
    fn rollback_admission(&self) -> RollbackAdmission;
    fn capture_fixed_timeline(&self) -> Result<FixedTimelineSnapshot, FixedCheckpointError>;
    fn restore_fixed_timeline(
        &mut self,
        snapshot: &FixedTimelineSnapshot,
    ) -> Result<(), FixedCheckpointError>;
}

impl DevRuntimeDriver for RuntimeInstance {
    fn test_simulation(&mut self) -> Option<&mut RuntimeInstance> {
        Some(self)
    }
    fn world(&self) -> &World {
        self.world()
    }
    fn with_driver_scope<R>(
        &mut self,
        operation: impl FnOnce(&mut RuntimeDriverScope<'_>) -> R,
    ) -> Result<RuntimeScopeOutcome<R>, RuntimeScopeError> {
        self.with_driver_scope(operation)
    }
    fn request_control(&mut self, control: RuntimeControl) -> RuntimeControlRequestResult {
        self.request_control(control)
    }
    fn control_status(&self, ticket: RuntimeControlTicket) -> Option<RuntimeControlStatus> {
        self.control_status(ticket)
    }
    fn rollback_admission(&self) -> RollbackAdmission {
        self.rollback_admission()
    }
    fn capture_fixed_timeline(&self) -> Result<FixedTimelineSnapshot, FixedCheckpointError> {
        self.capture_fixed_timeline()
    }
    fn restore_fixed_timeline(
        &mut self,
        snapshot: &FixedTimelineSnapshot,
    ) -> Result<(), FixedCheckpointError> {
        self.restore_fixed_timeline(snapshot)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationLease {
    pub id: u64,
    pub client_id: String,
}

struct PendingControl {
    sequence: u64,
    ticket: RuntimeControlTicket,
    action: RuntimeControl,
    remaining_ticks: u32,
}

/// Drives NDC1 at host boundaries. Only the authenticated supervisor can request a lease.
/// Call [Self::shutdown] before detaching from a runtime that can outlive this host.
pub struct DevRuntimeHost {
    perf: nara_dev_protocol::dev_channel::PerfPublisher,
    stepped: bool,
    channel: Option<DevChannelClient>,
    readiness: SessionReadiness,
    last_reported: Option<SessionReadiness>,
    pre_content_frame: Option<u64>,
    presentation_failed: bool,
    lease: Option<MutationLease>,
    next_lease: u64,
    pending: Option<PendingControl>,
    session_epoch: u64,
    control_gen: u64,
    checkpoints: BTreeMap<u64, SessionCheckpoint>,
    next_checkpoint_id: u64,
    run: Option<ActiveRun>,
    sync: Option<(u64, u64)>,
    sync_wake_sent: bool,
    synthetic: crate::bindings::input::State,
    replay_order: (u64, u32),
    pending_events: VecDeque<DevChannelFrame>,
    disconnect: Option<DisconnectCleanup>,
    drain_cursor: usize,
    pending_bytes: usize,
    dropped_bytes: u64,
    runtime_dropped_events: u64,
    rpc_replies: VecDeque<DevChannelFrame>,
    replies: VecDeque<(u64, DevControlEvent)>,
}

struct SessionCheckpoint {
    timeline: FixedTimelineSnapshot,
    replay_order: (u64, u32),
    label: Option<String>,
}
#[derive(Default)]
struct DisconnectCleanup {
    stop: Option<RuntimeControlTicket>,
    released: bool,
    stopped: bool,
    last_failure: Option<String>,
}
impl DevRuntimeHost {
    pub fn connect_from_env(mode: DevLaunchMode) -> io::Result<Self> {
        Ok(Self::with_epoch(
            mode,
            DevChannelClient::connect_from_env()?,
            new_session_epoch()?,
        ))
    }

    pub fn new(mode: DevLaunchMode, channel: Option<DevChannelClient>) -> Self {
        Self::with_epoch(mode, channel, new_session_epoch().unwrap_or_default())
    }
    fn with_epoch(
        mode: DevLaunchMode,
        channel: Option<DevChannelClient>,
        session_epoch: u64,
    ) -> Self {
        Self {
            channel,
            readiness: SessionReadiness::starting(mode),
            last_reported: None,
            pre_content_frame: None,
            presentation_failed: false,
            lease: None,
            next_lease: 1,
            pending: None,
            session_epoch,
            perf: Default::default(),
            stepped: false,
            control_gen: 0,
            checkpoints: BTreeMap::new(),
            next_checkpoint_id: 1,
            run: None,
            sync: None,
            sync_wake_sent: false,
            synthetic: Default::default(),
            replay_order: (0, 0),
            pending_events: VecDeque::new(),
            disconnect: None,
            drain_cursor: 0,
            pending_bytes: 0,
            dropped_bytes: 0,
            runtime_dropped_events: 0,
            rpc_replies: VecDeque::new(),
            replies: VecDeque::new(),
        }
    }

    pub const fn readiness(&self) -> SessionReadiness {
        self.readiness
    }
    pub const fn mutation_lease(&self) -> Option<&MutationLease> {
        self.lease.as_ref()
    }

    pub fn stepping_fixed(&self) -> bool {
        self.run.as_ref().is_some_and(ActiveRun::fixed)
            || self
                .pending
                .as_ref()
                .is_some_and(|pending| pending.action == RuntimeControl::StepFixedTick)
    }

    /// Observes the initialized app and polls bounded batches without waiting for network I/O.
    pub fn poll_commands(&mut self, runtime: &mut impl DevRuntimeDriver) -> io::Result<()> {
        // Window drivers poll once more on exit. Do not start new work during retirement.
        if self.run.is_some()
            && runtime
                .world()
                .get_resource::<nara_app::AppExitRequests>()
                .and_then(nara_app::AppExitRequests::requested)
                .is_some()
        {
            return self.shutdown(runtime);
        }
        let outcome = self.poll_session(runtime);
        if outcome.is_err() {
            self.shutdown(runtime)?;
        }
        outcome
    }

    fn poll_session(&mut self, runtime: &mut impl DevRuntimeDriver) -> io::Result<()> {
        self.observe(runtime.world());
        if self.channel.is_none() {
            self.retry_disconnect(runtime);
            return Ok(());
        }
        if self.session_epoch == 0 {
            self.session_epoch = new_session_epoch()?;
        }
        let result = self.poll_connected(runtime);
        if let Err(error) = &result
            && matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::TimedOut
                    | io::ErrorKind::InvalidData
                    | io::ErrorKind::NotConnected
            )
        {
            self.channel = None;
            self.disconnect = Some(DisconnectCleanup::default());
            self.lease = None;
            self.pending = None;
            self.replies.clear();
            self.rpc_replies.clear();
            self.discard_pending_events();
            self.perf = Default::default();
            self.sync = None;
            self.retry_disconnect(runtime);
            if error.kind() == io::ErrorKind::TimedOut {
                return result;
            }
            return Ok(());
        }
        result
    }

    pub fn disconnect_failure(&self) -> Option<&str> {
        self.disconnect.as_ref()?.last_failure.as_deref()
    }
    pub fn checkpoint_label(&self, id: u64) -> Option<&str> {
        self.checkpoints.get(&id)?.label.as_deref()
    }
    pub fn dropped_event_bytes(&self) -> u64 {
        self.dropped_bytes
    }
    fn retry_disconnect(&mut self, rt: &mut impl DevRuntimeDriver) {
        let Some(mut cleanup) = self.disconnect.take() else {
            return;
        };
        if !cleanup.released {
            if let Some(run) = self.run.take()
                && run.teardown(rt).is_err()
            {
                self.run = Some(run);
                cleanup.last_failure = Some("run teardown unavailable".into());
            }
            cleanup.released =
                self.run.is_none() && rpc::scoped(rt, |w| self.synthetic.release(w)).is_ok();
        }
        if !cleanup.stopped {
            if cleanup.stop.is_none() {
                match rt.request_control(RuntimeControl::Stop) {
                    RuntimeControlRequestResult::Accepted(t) => cleanup.stop = Some(t),
                    RuntimeControlRequestResult::Rejected(e) => {
                        cleanup.last_failure = Some(format!("stop rejected: {e:?}"))
                    }
                }
            }
            if let Some(ticket) = cleanup.stop {
                match rt.control_status(ticket) {
                    Some(RuntimeControlStatus::Applied) => cleanup.stopped = true,
                    Some(RuntimeControlStatus::Pending) => (),
                    other => {
                        cleanup.stop = None;
                        cleanup.last_failure = Some(format!("stop failed: {other:?}"));
                    }
                }
            }
        }
        if !cleanup.stopped || !cleanup.released {
            self.disconnect = Some(cleanup);
        }
    }
    fn connected_channel(&self) -> io::Result<&DevChannelClient> {
        self.channel
            .as_ref()
            .ok_or_else(|| io::ErrorKind::NotConnected.into())
    }

    fn poll_connected(&mut self, runtime: &mut impl DevRuntimeDriver) -> io::Result<()> {
        // Queue final outcomes even under backpressure. A stopped runner only flushes
        // after this poll, and a later release cannot invalidate an applied ticket.
        self.complete_control(runtime);
        if self.synthetic.stale_ime(runtime.world()) {
            rpc::scoped(runtime, |w| self.synthetic.reconcile_ime(w))
                .map_err(|_| io::Error::other("could not revoke stale composition"))?;
        }
        if !self.send_replies()? {
            return Ok(());
        }
        if self.last_reported != Some(self.readiness) {
            self.last_reported = Some(self.readiness);
            self.replies
                .push_back((0, DevControlEvent::Readiness(self.readiness)));
        }
        for _ in 0..8 {
            let Some(frame) = self.connected_channel()?.try_recv_control()? else {
                break;
            };
            if frame.kind == DevFrameKind::Request {
                let event = match DevControlRequest::from_frame(&frame) {
                    Ok(request) => self.handle(runtime, frame.sequence, request),
                    Err(error) => Some(rejection(error.to_string())),
                };
                if let Some(event) = event {
                    self.replies.push_back((frame.sequence, event));
                }
            }
        }
        self.send_replies()?;
        self.poll_rpc(runtime)?;
        if let Some(channel) = &self.channel {
            self.perf.flush(channel.sender())?;
        }
        // Bootstrap consumers expect readiness before the first telemetry event.
        if !self.readiness.is_ready() {
            return Ok(());
        }
        let Ok(stamp) = self.stamp(runtime.world()) else {
            return Ok(());
        };
        let Some(channel) = &self.channel else {
            return Ok(());
        };

        let base = nara_dev_protocol::dev_channel::DevTelemetrySample {
            frame_index: stamp.frame_index,
            fixed_tick: stamp.fixed_tick,
            paused: stamp.paused,
            frame_dt_ms: runtime
                .world()
                .get_resource::<nara_app::RealTime>()
                .map_or(0., |t| t.delta.as_secs_f32() * 1000.),
        };
        self.perf.publish(
            channel.sender(),
            base,
            std::mem::take(&mut self.stepped),
            || {
                runtime
                    .world()
                    .get_resource::<nara_app::RuntimeTelemetry>()
                    .map(|t| t.capture())
            },
        )
    }

    fn observe(&mut self, world: &World) {
        self.readiness.simulation_ready = true;
        let providers = world.get_resource::<DevRuntimeProviders>();
        let ran_frame = world
            .get_resource::<RuntimeFrameStatus>()
            .is_some_and(|status| status.frame > 0);
        self.readiness.content_ready = ran_frame
            && providers.is_none_or(|providers| {
                providers.observations.iter().all(|provider| {
                    observe_safely(|| Ok(provider.content_ready(world))).unwrap_or(false)
                })
            });
        let presented = observe_safely(|| {
            Ok(providers
                .and_then(|providers| providers.output.as_ref())
                .and_then(|driver| driver.presented_frame(world)))
        });
        self.presentation_failed = presented.is_err();
        let presented = presented.unwrap_or(None);
        if !self.readiness.content_ready && presented.is_some() {
            self.pre_content_frame = presented;
        }
        self.readiness.first_output_ready = self.readiness.content_ready
            && self.readiness.output_applicable
            && presented.is_some()
            && presented != self.pre_content_frame;
    }

    fn handle(
        &mut self,
        runtime: &mut impl DevRuntimeDriver,
        sequence: u64,
        request: DevControlRequest,
    ) -> Option<DevControlEvent> {
        use DevControlCommand as Command;
        match request.command {
            Command::QueryReadiness => return Some(DevControlEvent::Readiness(self.readiness)),
            Command::AcquireLease { client_id } => return Some(self.acquire(client_id)),
            Command::ReleaseLease { lease_id } => return Some(self.release(runtime, lease_id)),
            _ if self.lease.as_ref().map(|lease| lease.id) != request.lease_id
                || request.lease_id.is_none() =>
            {
                return Some(rejection("an active mutation lease is required"));
            }
            _ => {}
        }
        let (action, remaining_ticks) = match request.command {
            Command::Pause => (RuntimeControl::Pause, 0),
            Command::Resume => (RuntimeControl::Resume, 0),
            Command::Stop => (RuntimeControl::Stop, 0),
            Command::StepHostFrame => (RuntimeControl::StepHostFrame, 0),
            Command::StepFixed { ticks } => (RuntimeControl::StepFixedTick, ticks - 1),
            _ => unreachable!("observation and lease commands are handled above"),
        };
        if matches!(action, RuntimeControl::Pause | RuntimeControl::Stop) {
            let interrupted = self.run.is_some();
            self.interrupt_run(runtime);
            if self.run.is_some() && action == RuntimeControl::Pause {
                return Some(rejection("run cleanup failed"));
            }
            if interrupted
                && action == RuntimeControl::Pause
                && runtime
                    .world()
                    .get_resource::<nara_app::RuntimeTimeSettings>()
                    .is_some_and(|s| s.explicit_paused())
            {
                self.control_gen += 1;
                return Some(DevControlEvent::Paused);
            }
            if action == RuntimeControl::Stop
                && let Some((seq, _)) = self.sync.take()
            {
                self.respond(seq, rpc::error("interrupted", "runtime stopping"));
            }
            if action == RuntimeControl::Pause
                && let Some(pending) = &mut self.pending
                && pending.action == RuntimeControl::StepFixedTick
            {
                pending.remaining_ticks = 0;
            }
        } else if self.run.is_some() {
            return Some(rejection("another run is pending"));
        }
        if self.pending.is_some() && action != RuntimeControl::Stop {
            return Some(rejection("another runtime control is pending"));
        }
        match runtime.request_control(action) {
            RuntimeControlRequestResult::Accepted(ticket) => {
                self.control_gen += 1;
                if let Some(prior) = self.pending.replace(PendingControl {
                    sequence,
                    ticket,
                    action,
                    remaining_ticks,
                }) {
                    self.replies
                        .push_back((prior.sequence, rejection("superseded by stop")));
                }
                None
            }
            RuntimeControlRequestResult::Rejected(reason) => Some(rejection(format!("{reason:?}"))),
        }
    }

    fn acquire(&mut self, client_id: String) -> DevControlEvent {
        if let Some(lease) = &self.lease {
            if lease.client_id == client_id {
                return DevControlEvent::LeaseGranted { lease_id: lease.id };
            }
            return rejection("mutation lease is already held");
        }
        let lease_id = self.next_lease;
        let Some(next) = lease_id.checked_add(1) else {
            return rejection("mutation lease identifiers exhausted");
        };
        self.next_lease = next;
        self.lease = Some(MutationLease {
            id: lease_id,
            client_id,
        });
        DevControlEvent::LeaseGranted { lease_id }
    }

    fn release(&mut self, runtime: &mut impl DevRuntimeDriver, lease_id: u64) -> DevControlEvent {
        if self.lease.as_ref().is_none_or(|lease| lease.id != lease_id) {
            return rejection("mutation lease has been revoked or does not belong to the caller");
        }
        if self.pending.is_some() || self.run.is_some() || self.sync.is_some() {
            return rejection("cannot release a mutation lease while a control is pending");
        }
        if rpc::scoped(runtime, |w| self.synthetic.release(w)).is_err() {
            return rejection("cannot release synthetic input");
        }
        self.lease = None;
        DevControlEvent::LeaseRevoked {
            reason: "released by client".into(),
        }
    }

    fn complete_control(&mut self, runtime: &mut impl DevRuntimeDriver) {
        let Some(mut pending) = self.pending.take() else {
            return;
        };
        let event = match runtime.control_status(pending.ticket) {
            Some(RuntimeControlStatus::Pending) => {
                self.pending = Some(pending);
                return;
            }
            Some(RuntimeControlStatus::Applied) if pending.remaining_ticks > 0 => {
                match runtime.request_control(pending.action) {
                    RuntimeControlRequestResult::Accepted(ticket) => {
                        pending.ticket = ticket;
                        pending.remaining_ticks -= 1;
                        self.control_gen += 1;
                        self.pending = Some(pending);
                        return;
                    }
                    RuntimeControlRequestResult::Rejected(reason) => {
                        rejection(format!("{reason:?}"))
                    }
                }
            }
            Some(RuntimeControlStatus::Applied) => match pending.action {
                RuntimeControl::Pause => DevControlEvent::Paused,
                RuntimeControl::Resume if rpc::paused(runtime.world()) => {
                    DevControlEvent::ResumedPolicyPaused
                }
                RuntimeControl::Resume => DevControlEvent::Running,
                RuntimeControl::StepFixedTick | RuntimeControl::StepHostFrame => {
                    self.stepped = true;
                    DevControlEvent::Stepped
                }
                RuntimeControl::Stop => {
                    if self.lease.take().is_some() {
                        let _ = rpc::scoped(runtime, |w| self.synthetic.release(w));
                        self.replies.push_back((
                            0,
                            DevControlEvent::LeaseRevoked {
                                reason: "runtime stopped".into(),
                            },
                        ));
                    }
                    DevControlEvent::Stopped
                }
                RuntimeControl::RetryClose => unreachable!("retry close is driver-owned"),
            },
            status => rejection(format!("runtime control did not complete: {status:?}")),
        };
        self.replies.push_back((pending.sequence, event));
    }

    fn send_replies(&mut self) -> io::Result<bool> {
        let Some(channel) = &self.channel else {
            return Ok(true);
        };
        while let Some((sequence, event)) = self.replies.front() {
            match channel
                .sender()
                .send_frame(event.clone().into_frame(*sequence))
            {
                Ok(_) => {
                    self.replies.pop_front();
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) => return Err(error),
            }
        }
        Ok(true)
    }

    /// Makes a bounded attempt to deliver the final control reply before dropping the connection.
    pub fn flush(&mut self, timeout: Duration) -> io::Result<()> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(io::ErrorKind::InvalidInput)?;
        loop {
            if (self.perf.has_details() || !self.replies.is_empty() || !self.rpc_replies.is_empty())
                && Instant::now() >= deadline
            {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let drained = self.send_replies()? && self.send_rpc()?;
            if drained {
                self.send_events()?;
            }
            let Some(channel) = &self.channel else {
                return Ok(());
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            self.perf.flush(channel.sender())?;
            channel.flush(remaining)?;
            if drained
                && !self.perf.has_details()
                && (self.pending_events.is_empty() || Instant::now() >= deadline)
            {
                self.discard_pending_events();
                return Ok(());
            }
        }
    }
}

// Only isolate read-only observation callbacks. A failed mutation may have changed
// the world and must follow the runtime's fault and retirement path.
fn observe_safely<T>(observe: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(observe))
        .map_err(|_| "observation provider panicked".to_owned())?
}

fn rejection(reason: impl Into<String>) -> DevControlEvent {
    DevControlEvent::Rejected {
        reason: reason.into(),
    }
}

#[test]
fn pending_step_owns_lease_until_its_actual_outcome_is_reported() {
    use nara_app::{App, CoreStage, RuntimeTimeSettings};
    use nara_dev_protocol::dev_channel::DevControlCommand as Command;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let mut app = App::new();
    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_paused(true);
    let count = Arc::new(AtomicUsize::new(0));
    let ticks = count.clone();
    app.add_systems(CoreStage::FixedUpdate, move || {
        ticks.fetch_add(1, Ordering::Relaxed);
    })
    .unwrap();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let mut host = DevRuntimeHost::new(DevLaunchMode::Headless, None);
    let acquire = |client: &str| DevControlRequest {
        command: Command::AcquireLease {
            client_id: client.into(),
        },
        lease_id: None,
    };
    let Some(DevControlEvent::LeaseGranted { lease_id }) =
        host.handle(&mut runtime, 1, acquire("A"))
    else {
        panic!("missing lease")
    };
    let release = DevControlRequest {
        command: Command::ReleaseLease { lease_id },
        lease_id: None,
    };
    let step = DevControlRequest {
        command: Command::StepFixed { ticks: 1 },
        lease_id: Some(lease_id),
    };
    assert_eq!(host.handle(&mut runtime, 2, step), None);
    assert!(matches!(
        host.handle(&mut runtime, 3, release.clone()),
        Some(DevControlEvent::Rejected { .. })
    ));
    assert!(matches!(
        host.handle(&mut runtime, 4, acquire("B")),
        Some(DevControlEvent::Rejected { .. })
    ));
    assert_eq!(count.load(Ordering::Relaxed), 0);
    runtime.drive(Duration::ZERO).unwrap();
    host.complete_control(&mut runtime);
    assert_eq!(
        host.replies.pop_front(),
        Some((2, DevControlEvent::Stepped))
    );
    assert!(matches!(
        host.handle(&mut runtime, 5, release),
        Some(DevControlEvent::LeaseRevoked { .. })
    ));
    assert!(matches!(
        host.handle(&mut runtime, 6, acquire("B")),
        Some(DevControlEvent::LeaseGranted { .. })
    ));
    runtime.drive(Duration::ZERO).unwrap();
    assert_eq!(count.load(Ordering::Relaxed), 1);
    runtime.finish().unwrap();
}

#[test]
fn flush_reports_undelivered_replies_and_drains_multiple_control_queues() {
    use nara_dev_protocol::dev_channel::DevChannelHost;
    let mut peer = DevChannelHost::bind().unwrap();
    let mut bootstrap = Vec::new();
    peer.write_bootstrap(&mut bootstrap).unwrap();
    let client = DevChannelClient::connect(peer.address(), bootstrap.as_slice()).unwrap();
    let mut host = DevRuntimeHost::new(DevLaunchMode::Headless, Some(client));
    host.replies
        .extend((1..=32).map(|id| (id, DevControlEvent::Stepped)));
    assert_eq!(
        host.flush(Duration::ZERO).unwrap_err().kind(),
        io::ErrorKind::TimedOut
    );
    host.flush(Duration::from_secs(2)).unwrap();
    assert!(host.replies.is_empty());
    let deadline = Instant::now() + Duration::from_secs(2);
    for id in 1..=32 {
        loop {
            if let Some(frame) = peer.try_recv().unwrap() {
                assert_eq!(frame.sequence, id);
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
    }
}

#[test]
fn resume_ack_preserves_policy_pause() {
    use nara_app::{App, PauseOwnerId, PauseReason, PauseReasonSet, RuntimeTimeSettings};
    let mut app = App::new();
    app.world_mut()
        .unwrap()
        .resource_mut::<PauseReasonSet>()
        .acquire(PauseReason::PlatformOverlay, PauseOwnerId(1));
    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let mut host = DevRuntimeHost::new(DevLaunchMode::Headless, None);
    let Some(DevControlEvent::LeaseGranted { lease_id }) = host.handle(
        &mut runtime,
        1,
        DevControlRequest {
            command: DevControlCommand::AcquireLease {
                client_id: "profiler".into(),
            },
            lease_id: None,
        },
    ) else {
        panic!("missing lease")
    };
    for (seq, command, ack) in [
        (2, DevControlCommand::Pause, DevControlEvent::Paused),
        (
            3,
            DevControlCommand::Resume,
            DevControlEvent::ResumedPolicyPaused,
        ),
    ] {
        assert_eq!(
            host.handle(
                &mut runtime,
                seq,
                DevControlRequest {
                    command,
                    lease_id: Some(lease_id)
                }
            ),
            None
        );
        runtime.drive(Duration::ZERO).unwrap();
        host.complete_control(&mut runtime);
        assert_eq!(host.replies.pop_front(), Some((seq, ack)));
    }
    let settings = runtime.world().resource::<RuntimeTimeSettings>();
    assert!(settings.paused());
    assert!(!settings.explicit_paused());
    runtime.finish().unwrap();
}

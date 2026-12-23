use std::{collections::VecDeque, io, time::Duration};

use nara_app::{
    RuntimeControl, RuntimeControlRequestResult, RuntimeControlStatus, RuntimeControlTicket,
    RuntimeFrameStatus, RuntimeInstance,
};
use nara_dev_protocol::dev_channel::{
    DevChannelClient, DevControlCommand, DevControlEvent, DevControlRequest, DevFrameKind,
};
use nara_ecs::World;

use crate::{DevLaunchMode, DevRuntimeProviders, SessionReadiness};

/// The runtime boundary needed by both app-owned and window-owned event loops.
pub trait DevRuntimeDriver {
    fn world(&self) -> &World;
    fn request_control(&mut self, control: RuntimeControl) -> RuntimeControlRequestResult;
    fn control_status(&self, ticket: RuntimeControlTicket) -> Option<RuntimeControlStatus>;
}

impl DevRuntimeDriver for RuntimeInstance {
    fn world(&self) -> &World {
        self.world()
    }
    fn request_control(&mut self, control: RuntimeControl) -> RuntimeControlRequestResult {
        self.request_control(control)
    }
    fn control_status(&self, ticket: RuntimeControlTicket) -> Option<RuntimeControlStatus> {
        self.control_status(ticket)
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
    revoked: bool,
}

/// Drives NDC1 at host boundaries. Only the authenticated supervisor can request a lease.
pub struct DevRuntimeHost {
    channel: Option<DevChannelClient>,
    readiness: SessionReadiness,
    last_reported: Option<SessionReadiness>,
    lease: Option<MutationLease>,
    next_lease: u64,
    pending: Option<PendingControl>,
    replies: VecDeque<(u64, DevControlEvent)>,
}

impl DevRuntimeHost {
    pub fn connect_from_env(mode: DevLaunchMode) -> io::Result<Self> {
        Ok(Self::new(mode, DevChannelClient::connect_from_env()?))
    }

    pub fn new(mode: DevLaunchMode, channel: Option<DevChannelClient>) -> Self {
        Self {
            channel,
            readiness: SessionReadiness::starting(mode),
            last_reported: None,
            lease: None,
            next_lease: 1,
            pending: None,
            replies: VecDeque::new(),
        }
    }

    pub const fn readiness(&self) -> SessionReadiness {
        self.readiness
    }
    pub const fn mutation_lease(&self) -> Option<&MutationLease> {
        self.lease.as_ref()
    }

    /// Observes the initialized app and polls bounded batches without waiting for network I/O.
    pub fn poll_commands(&mut self, runtime: &mut impl DevRuntimeDriver) -> io::Result<()> {
        self.observe(runtime.world());
        if self.channel.is_none() {
            return Ok(());
        }
        let result = self.poll_connected(runtime);
        if let Err(error) = &result
            && matches!(
                error.kind(),
                io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::NotConnected
            )
        {
            self.channel = None;
            self.lease = None;
            self.pending = None;
            self.replies.clear();
            let _ = runtime.request_control(RuntimeControl::Stop);
            return Ok(());
        }
        result
    }

    fn poll_connected(&mut self, runtime: &mut impl DevRuntimeDriver) -> io::Result<()> {
        if !self.send_replies()? {
            return Ok(());
        }
        if self.last_reported != Some(self.readiness) {
            self.last_reported = Some(self.readiness);
            self.replies
                .push_back((0, DevControlEvent::Readiness(self.readiness)));
        }
        for _ in 0..8 {
            let Some(frame) = self.channel.as_ref().unwrap().try_recv_control()? else {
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
        self.complete_control(runtime);
        self.send_replies()?;
        Ok(())
    }

    fn observe(&mut self, world: &World) {
        self.readiness.simulation_ready = true;
        let providers = world.get_resource::<DevRuntimeProviders>();
        let ran_frame = world
            .get_resource::<RuntimeFrameStatus>()
            .is_some_and(|status| status.frame > 0);
        self.readiness.content_ready |= ran_frame
            && providers.is_none_or(|providers| {
                providers
                    .observations
                    .iter()
                    .all(|provider| provider.content_ready(world))
            });
        self.readiness.first_output_ready |= self.readiness.output_applicable
            && providers
                .and_then(|providers| providers.output.as_ref())
                .is_some_and(|driver| driver.first_output_ready(world));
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
            Command::ReleaseLease { lease_id } => return Some(self.release(lease_id)),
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
        if self.pending.is_some() && action != RuntimeControl::Stop {
            return Some(rejection("another runtime control is pending"));
        }
        match runtime.request_control(action) {
            RuntimeControlRequestResult::Accepted(ticket) => {
                if let Some(prior) = self.pending.replace(PendingControl {
                    sequence,
                    ticket,
                    action,
                    remaining_ticks,
                    revoked: false,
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
        if self.lease.is_some() {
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

    fn release(&mut self, lease_id: u64) -> DevControlEvent {
        if self.lease.as_ref().is_none_or(|lease| lease.id != lease_id) {
            return rejection("mutation lease has been revoked or does not belong to the caller");
        }
        self.lease = None;
        if let Some(pending) = self.pending.as_mut()
            && pending.action != RuntimeControl::Stop
        {
            pending.revoked = true;
        }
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
            _ if pending.revoked => rejection("mutation lease was revoked"),
            Some(RuntimeControlStatus::Applied) if pending.remaining_ticks > 0 => {
                match runtime.request_control(pending.action) {
                    RuntimeControlRequestResult::Accepted(ticket) => {
                        pending.ticket = ticket;
                        pending.remaining_ticks -= 1;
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
                RuntimeControl::Resume => DevControlEvent::Running,
                RuntimeControl::StepFixedTick | RuntimeControl::StepHostFrame => {
                    DevControlEvent::Stepped
                }
                RuntimeControl::Stop => {
                    if self.lease.take().is_some() {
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
        if let Some(channel) = &self.channel {
            channel.flush(timeout)?;
            self.send_replies()?;
            if let Some(channel) = &self.channel {
                channel.flush(timeout)?;
            }
        }
        Ok(())
    }
}

fn rejection(reason: impl Into<String>) -> DevControlEvent {
    DevControlEvent::Rejected {
        reason: reason.into(),
    }
}

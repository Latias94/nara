//! Desktop game-side control for editor-supervised Play.

use std::{
    error::Error,
    io, thread,
    time::{Duration, Instant},
};

use nara_app::{
    App, FixedTime, RealTime, RuntimeControl, RuntimeControlRequestResult, RuntimeControlStatus,
    RuntimeControlTicket, RuntimeDriverScope, RuntimeInstance, RuntimeScopeError,
    RuntimeScopeOutcome, RuntimeState,
};
use nara_dev_protocol::dev_channel::{DevChannelClient, TOPIC_BRIDGE, TOPIC_CONTROL};
pub use nara_dev_protocol::dev_channel::{
    DevChannelFrame, DevChannelSender, DevControlCommand, DevControlEvent, DevFrameEncoding,
    DevFrameKind, DevTelemetrySample,
};
use nara_ecs::World;

use super::{
    WinitControlFlow, WinitPresentationDriver, WinitRunProgress, WinitRunner, WinitSession,
};

mod bridge;
use bridge::BridgeDispatch;
pub use bridge::{LiveBoundary, LiveBridgePlugin, LiveSamplePhase};

pub(super) struct BridgeState {
    pub(super) phase: LiveSamplePhase,
    control_gen: u64,
    pub(super) control_ticket: Option<RuntimeControlTicket>,
}

impl Default for BridgeState {
    fn default() -> Self {
        Self {
            phase: LiveSamplePhase::PreFixed,
            control_gen: 0,
            control_ticket: None,
        }
    }
}

impl super::WinitApp {
    pub(super) fn bridge_fixed_tick(&self) -> u64 {
        self.runtime
            .world()
            .get_resource::<nara_app::FixedTime>()
            .map_or(0, nara_app::FixedTime::tick)
    }

    pub(super) fn sync_bridge_control(&mut self) {
        if let Some(ticket) = self.bridge.control_ticket {
            match self.runtime.control_status(ticket) {
                Some(RuntimeControlStatus::Pending) => {}
                Some(RuntimeControlStatus::Applied) => {
                    self.bridge.control_gen += 1;
                    self.bridge.control_ticket = None;
                }
                _ => self.bridge.control_ticket = None,
            }
        }
    }
}

impl WinitSession {
    fn bridge_phase(&self) -> LiveSamplePhase {
        self.app
            .as_ref()
            .map_or(LiveSamplePhase::PreFixed, |app| app.bridge.phase)
    }

    fn bridge_control(&mut self) -> (u64, bool) {
        let app = self.app.as_mut().expect("live session owns its Runtime");
        app.sync_bridge_control();
        (app.bridge.control_gen, app.bridge.control_ticket.is_some())
    }

    fn with_bridge_scope<R>(
        &mut self,
        operation: impl FnOnce(&mut RuntimeDriverScope<'_>) -> R,
    ) -> Result<RuntimeScopeOutcome<R>, RuntimeScopeError> {
        let app = self.app.as_mut().expect("live session owns its Runtime");
        if app.shutdown.is_started() {
            return Err(RuntimeScopeError::Unavailable {
                state: app.runtime.state(),
            });
        }
        app.runtime.with_driver_scope(operation)
    }

    fn bridge_world_changed(&mut self) {
        self.app
            .as_mut()
            .expect("live session owns its Runtime")
            .request_frame();
    }
}

const FINAL_REPLY_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, thiserror::Error)]
#[error(transparent)]
struct ChannelError(#[from] io::Error);

/// Game-owned readiness, maintenance, and topic handling for supervised Play.
pub trait SupervisedPlayHooks {
    /// Called after every live poll, including while the runtime is paused.
    fn on_running(&mut self, _session: &mut WinitSession) -> Result<(), Box<dyn Error>> {
        Ok(())
    }

    /// Controls when the session announces readiness and starts accepting requests.
    fn is_ready(&mut self, _world: &World) -> bool {
        true
    }

    /// Called once immediately before announcing readiness.
    fn on_ready(&mut self, _world: &World) {}

    /// Returns whether the hook handled a non-control frame at the live session boundary.
    fn on_channel_frame(
        &mut self,
        _session: &mut WinitSession,
        _frame: DevChannelFrame,
        _responder: &DevChannelSender,
    ) -> Result<bool, Box<dyn Error>> {
        Ok(false)
    }
}

/// Runs a desktop session with optional authenticated Play controls and live topic dispatch.
pub fn run_supervised_play(
    app: App,
    presentation: Box<dyn WinitPresentationDriver>,
    mut hooks: impl SupervisedPlayHooks,
) -> Result<(), Box<dyn Error>> {
    let channel = DevChannelClient::connect_from_env()?;
    let runtime = RuntimeInstance::start(app)?;
    let mut session = WinitRunner::default().start_with_presentation_on(
        runtime,
        presentation,
        Duration::from_secs(5),
        None,
    );
    let mut protocol = PlayProtocol::new(channel.as_ref());
    let result = loop {
        let progress = session.poll(Duration::from_millis(16));
        if let Err(error) = protocol.advance(&mut session, progress, &mut hooks) {
            session.request_close();
            session.execute();
            break Err(error);
        }
        if matches!(
            progress,
            WinitRunProgress::Retired | WinitRunProgress::Incomplete
        ) {
            break Ok(());
        }
    };
    let retired = session
        .into_retired()
        .map_err(|_| "could not finish retiring the desktop window")?;
    result?;
    retired.result?;
    Ok(())
}

struct PendingControl {
    command: DevControlCommand,
    sequence: u64,
    ticket: RuntimeControlTicket,
}

struct PlayProtocol<'channel> {
    channel: Option<&'channel DevChannelClient>,
    ready: bool,
    bridge_opened: bool,
    pending: Option<PendingControl>,
    reply: Option<(u64, DevControlEvent)>,
    perf: nara_dev_protocol::dev_channel::PerfPublisher,
    bridge: BridgeDispatch,
}

impl<'channel> PlayProtocol<'channel> {
    fn new(channel: Option<&'channel DevChannelClient>) -> Self {
        Self {
            channel,
            ready: false,
            bridge_opened: false,
            pending: None,
            reply: None,
            perf: Default::default(),
            bridge: BridgeDispatch::default(),
        }
    }

    fn advance(
        &mut self,
        session: &mut WinitSession,
        progress: WinitRunProgress,
        hooks: &mut impl SupervisedPlayHooks,
    ) -> Result<(), Box<dyn Error>> {
        match self.service_boundary(session, progress, hooks) {
            Err(error)
                if error
                    .downcast_ref::<ChannelError>()
                    .is_some_and(|error| disconnected(&error.0)) =>
            {
                self.channel = None;
                self.pending = None;
                self.reply = None;
                session.request_close();
                Ok(())
            }
            result => result,
        }
    }

    fn service_boundary(
        &mut self,
        session: &mut WinitSession,
        progress: WinitRunProgress,
        hooks: &mut impl SupervisedPlayHooks,
    ) -> Result<(), Box<dyn Error>> {
        self.complete_control(session, progress)?;
        let stepped = self.send_reply(progress)?;
        if let Some(channel) = self.channel {
            self.bridge.flush(channel.sender())?;
        }
        if self.reply.is_some() || progress != WinitRunProgress::Running {
            return Ok(());
        }
        if self.channel.is_some() {
            if !self.bridge_opened {
                self.bridge.open(session)?;
                self.bridge_opened = true;
            }
            self.bridge.observe(session)?;
        }
        hooks.on_running(session)?;
        if self.pending.is_some() {
            return Ok(());
        }
        if !self.ready && hooks.is_ready(session.runtime().world()) {
            hooks.on_ready(session.runtime().world());
            if self.channel.is_some() {
                self.reply = Some((0, DevControlEvent::Ready));
            }
            self.ready = true;
            if self.reply.is_some() {
                self.send_reply(progress)?;
                if self.reply.is_some() {
                    return Ok(());
                }
            }
        }
        let Some(channel) = self.channel else {
            return Ok(());
        };
        if self.ready {
            self.perf
                .flush(channel.sender())
                .map_err(ChannelError::from)?;
            report_telemetry(session.runtime(), channel.sender(), &mut self.perf, stepped)
                .map_err(ChannelError::from)?;
        }
        for _ in 0..8 {
            let (_, control_pending) = session.bridge_control();
            let frame = if control_pending || self.bridge.is_full() {
                channel.try_recv_control()
            } else {
                channel.try_recv()
            }
            .map_err(ChannelError::from)?;
            let Some(frame) = frame else {
                break;
            };
            if frame.topic == TOPIC_CONTROL {
                if frame.kind == DevFrameKind::Request {
                    self.request_control(session, &frame);
                    self.send_reply(progress)?;
                    break;
                }
            } else if self.ready {
                if frame.topic == nara_dev_protocol::dev_channel::DETAIL_TOPIC {
                    self.perf.request(&frame, || {
                        session
                            .runtime()
                            .world()
                            .get_resource::<nara_app::RuntimeTelemetry>()
                            .map(|t| t.capture())
                    });
                } else if self.bridge.handles(&frame) {
                    self.bridge.dispatch(session, frame, channel.sender())?;
                } else if frame.topic == TOPIC_BRIDGE && frame.kind == DevFrameKind::Request {
                    let unavailable = bridge::BridgeReplyError::Unavailable.ack(&frame);
                    if !hooks.on_channel_frame(session, frame, channel.sender())? {
                        self.bridge.queue(unavailable, channel.sender())?;
                    }
                } else {
                    hooks.on_channel_frame(session, frame, channel.sender())?;
                }
            }
        }
        Ok(())
    }

    fn request_control(&mut self, session: &mut WinitSession, frame: &DevChannelFrame) {
        let rejection = match DevControlCommand::from_frame(frame) {
            Err(error) => error.to_string(),
            Ok(_) if !self.ready => "the game is not ready".into(),
            Ok(_) if self.pending.is_some() => "another control is pending".into(),
            Ok(command) => {
                match runtime_control(&command).map(|control| session.request_control(control)) {
                    Some(RuntimeControlRequestResult::Accepted(ticket)) => {
                        self.pending = Some(PendingControl {
                            command,
                            sequence: frame.sequence,
                            ticket,
                        });
                        return;
                    }
                    Some(RuntimeControlRequestResult::Rejected(reason)) => format!("{reason:?}"),
                    None => "this Play runner does not support dev-session takeover".into(),
                }
            }
        };
        self.reply = Some((
            frame.sequence,
            DevControlEvent::Rejected { reason: rejection },
        ));
    }

    fn complete_control(
        &mut self,
        session: &mut WinitSession,
        progress: WinitRunProgress,
    ) -> Result<(), Box<dyn Error>> {
        let Some(pending) = &self.pending else {
            return Ok(());
        };
        if self.reply.is_some() {
            return Ok(());
        }
        let event = match session.control_status(pending.ticket) {
            Some(RuntimeControlStatus::Pending) => return Ok(()),
            Some(RuntimeControlStatus::Applied) => match &pending.command {
                DevControlCommand::Pause => {
                    if progress == WinitRunProgress::Running {
                        session.set_control_flow(WinitControlFlow::Wait)?;
                    }
                    DevControlEvent::Paused
                }
                DevControlCommand::Resume => {
                    if progress == WinitRunProgress::Running {
                        session.set_control_flow(WinitControlFlow::Poll)?;
                    }
                    if session
                        .runtime()
                        .world()
                        .get_resource::<nara_app::RuntimeTimeSettings>()
                        .is_some_and(|s| s.paused())
                    {
                        DevControlEvent::ResumedPolicyPaused
                    } else {
                        DevControlEvent::Running
                    }
                }
                DevControlCommand::StepFixed { ticks: 1 } => DevControlEvent::Stepped,
                DevControlCommand::Stop => DevControlEvent::Stopped,
                _ => unreachable!("only admitted Play controls have tickets"),
            },
            status => DevControlEvent::Rejected {
                reason: format!("runtime control did not complete: {status:?}"),
            },
        };
        self.reply = Some((pending.sequence, event));
        self.pending = None;
        Ok(())
    }

    fn send_reply(&mut self, progress: WinitRunProgress) -> Result<bool, ChannelError> {
        let Some(channel) = self.channel else {
            return Ok(false);
        };
        let retiring = matches!(
            progress,
            WinitRunProgress::Retired | WinitRunProgress::Incomplete
        );
        let deadline = Instant::now() + FINAL_REPLY_TIMEOUT;
        loop {
            match send_pending_reply(&mut self.reply, |frame| channel.sender().send_frame(frame))? {
                Some(event) => {
                    if event == DevControlEvent::Stopped {
                        channel.flush(deadline.saturating_duration_since(Instant::now()))?;
                    }
                    return Ok(event == DevControlEvent::Stepped);
                }
                None if self.reply.is_none() || !retiring => return Ok(false),
                None if Instant::now() >= deadline => {
                    return Err(ChannelError(io::ErrorKind::TimedOut.into()));
                }
                None => thread::sleep(Duration::from_millis(1)),
            }
        }
    }
}

fn send_pending_reply(
    reply: &mut Option<(u64, DevControlEvent)>,
    send: impl FnOnce(DevChannelFrame) -> io::Result<u64>,
) -> io::Result<Option<DevControlEvent>> {
    let Some((sequence, event)) = reply.as_ref() else {
        return Ok(None);
    };
    match send(event.clone().into_frame(*sequence)) {
        Ok(_) => Ok(reply.take().map(|(_, event)| event)),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error),
    }
}

fn runtime_control(command: &DevControlCommand) -> Option<RuntimeControl> {
    Some(match command {
        DevControlCommand::Pause => RuntimeControl::Pause,
        DevControlCommand::Resume => RuntimeControl::Resume,
        DevControlCommand::StepFixed { ticks: 1 } => RuntimeControl::StepFixedTick,
        DevControlCommand::Stop => RuntimeControl::Stop,
        _ => return None,
    })
}

fn report_telemetry(
    runtime: &RuntimeInstance,
    sender: &DevChannelSender,
    perf: &mut nara_dev_protocol::dev_channel::PerfPublisher,
    step: bool,
) -> io::Result<()> {
    let world = runtime.world();
    let real = world
        .get_resource::<RealTime>()
        .copied()
        .unwrap_or_default();
    let sample = DevTelemetrySample {
        frame_index: real.frame,
        fixed_tick: world.get_resource::<FixedTime>().map_or(0, FixedTime::tick),
        paused: runtime.state() == RuntimeState::Paused,
        frame_dt_ms: real.delta.as_secs_f32() * 1_000.0,
    };
    perf.publish(sender, sample, step, || {
        world
            .get_resource::<nara_app::RuntimeTelemetry>()
            .map(|t| t.capture())
    })
}

fn disconnected(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
    )
}

#[cfg(test)]
#[path = "../../tests/unit/winit/supervised.rs"]
mod tests;

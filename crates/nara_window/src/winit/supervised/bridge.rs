use nara_app::{Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_dev_protocol::dev_channel::{
    DevFrameEncoding, MAX_DEV_PAYLOAD_BYTES, TOPIC_BRIDGE, new_session_epoch,
};
use nara_ecs::Resource;

use super::*;
use std::collections::VecDeque;

const MAX_PENDING_ACKS: usize = 4;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum LiveSamplePhase {
    #[default]
    PreFixed,
    PostFixed,
    Paused,
    PostPresent,
}

/// The authoritative stamp supplied by the native runner, not by the requesting peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveBoundary {
    pub session_epoch: u64,
    pub control_gen: u64,
    pub fixed_tick: u64,
    pub sample_phase: LiveSamplePhase,
}

type OpenBridge = fn(&mut World, u64) -> Result<(), Box<dyn Error>>;
type HandleBridge = fn(
    &mut World,
    LiveBoundary,
    DevFrameEncoding,
    &[u8],
) -> Result<(Vec<u8>, bool), Box<dyn Error>>;

/// Opts supervised runners into a game-owned bridge endpoint without granting any world access.
/// The Nara facade supplies the scene implementation.
#[derive(Clone, Copy, Resource)]
pub struct LiveBridgePlugin {
    open: OpenBridge,
    handle: HandleBridge,
    observe: Option<fn(&mut World)>,
}

impl LiveBridgePlugin {
    pub const fn new(open: OpenBridge, handle: HandleBridge) -> Self {
        Self {
            open,
            handle,
            observe: None,
        }
    }

    pub const fn with_observer(mut self, observe: fn(&mut World)) -> Self {
        self.observe = Some(observe);
        self
    }
}

impl Plugin for LiveBridgePlugin {
    fn declaration() -> &'static PluginDeclaration {
        static DECLARATION: PluginDeclaration =
            PluginDeclaration::new(PluginId::new("nara.live-bridge"), PluginCategory::Runtime);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.insert_resource(*self)?;
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct BridgeDispatch {
    endpoint: Option<(LiveBridgePlugin, u64)>,
    pending: VecDeque<DevChannelFrame>,
}

impl BridgeDispatch {
    pub(super) fn open(&mut self, session: &mut WinitSession) -> Result<(), Box<dyn Error>> {
        if let Some(plugin) = session
            .runtime()
            .world()
            .get_resource::<LiveBridgePlugin>()
            .copied()
        {
            let epoch = new_session_epoch()?;
            let outcome = session.with_bridge_scope(|scope| {
                scope.with_world_mut(|world| (plugin.open)(world, epoch))
            })?;
            if let Some(fault) = outcome.post_operation_fault {
                return Err(super::super::runtime_fault_error(&fault).into());
            }
            outcome.output?;
            self.endpoint = Some((plugin, epoch));
        }
        Ok(())
    }

    pub(super) fn handles(&self, frame: &DevChannelFrame) -> bool {
        self.endpoint.is_some() && frame.topic == TOPIC_BRIDGE
    }

    pub(super) fn observe(&self, session: &mut WinitSession) -> Result<(), Box<dyn Error>> {
        if let Some(observe) = self.endpoint.and_then(|(endpoint, _)| endpoint.observe) {
            let outcome = session.with_bridge_scope(|scope| scope.with_world_mut(observe))?;
            if let Some(fault) = outcome.post_operation_fault {
                return Err(super::super::runtime_fault_error(&fault).into());
            }
        }
        Ok(())
    }

    pub(super) fn dispatch(
        &mut self,
        session: &mut WinitSession,
        frame: DevChannelFrame,
        responder: &DevChannelSender,
    ) -> Result<(), Box<dyn Error>> {
        let Some((endpoint, session_epoch)) = self.endpoint else {
            return Ok(());
        };
        if frame.kind != DevFrameKind::Request {
            return Ok(());
        }
        let (control_gen, pending) = session.bridge_control();
        debug_assert!(!pending);
        let sample_phase = session.bridge_phase();
        let outcome = session.with_bridge_scope(|scope| {
            let paused = scope.state() == RuntimeState::Paused;
            scope.with_world_mut(|world| {
                let stamp = LiveBoundary {
                    session_epoch,
                    control_gen,
                    fixed_tick: world.get_resource::<FixedTime>().map_or(0, FixedTime::tick),
                    sample_phase: if paused {
                        LiveSamplePhase::Paused
                    } else {
                        sample_phase
                    },
                };
                (endpoint.handle)(world, stamp, frame.encoding, &frame.payload)
            })
        })?;
        let reply = match outcome.output {
            Ok((response, mutated)) => {
                if mutated && outcome.post_operation_fault.is_none() {
                    session.bridge_world_changed();
                }
                if response.len() <= MAX_DEV_PAYLOAD_BYTES {
                    DevChannelFrame::ack(frame.sequence, frame.topic, frame.encoding, response)
                } else {
                    BridgeReplyError::ResponseUnavailable.ack(&frame)
                }
            }
            Err(_) => BridgeReplyError::Endpoint.ack(&frame),
        };
        self.queue(reply, responder)?;
        if let Some(fault) = outcome.post_operation_fault {
            return Err(super::super::runtime_fault_error(&fault).into());
        }
        Ok(())
    }

    pub(super) fn is_full(&self) -> bool {
        self.pending.len() == MAX_PENDING_ACKS
    }

    pub(super) fn queue(
        &mut self,
        reply: DevChannelFrame,
        responder: &DevChannelSender,
    ) -> Result<(), ChannelError> {
        debug_assert!(!self.is_full());
        self.pending.push_back(reply);
        self.flush(responder)
    }

    pub(super) fn flush(&mut self, responder: &DevChannelSender) -> Result<(), ChannelError> {
        self.flush_with(|reply| responder.send_frame(reply.clone()))
    }

    fn flush_with(
        &mut self,
        mut send: impl FnMut(&DevChannelFrame) -> io::Result<u64>,
    ) -> Result<(), ChannelError> {
        while let Some(reply) = self.pending.front() {
            match send(reply) {
                Ok(_) => {
                    self.pending.pop_front();
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }
}

pub(super) enum BridgeReplyError {
    Unavailable,
    ResponseUnavailable,
    Endpoint,
}

impl BridgeReplyError {
    pub(super) fn ack(self, frame: &DevChannelFrame) -> DevChannelFrame {
        let (json, discriminant) = match self {
            Self::Unavailable => (br#"{"error":"bridge_unavailable"}"#.as_slice(), 10),
            Self::ResponseUnavailable => (br#"{"error":"response_unavailable"}"#.as_slice(), 9),
            Self::Endpoint => (br#"{"error":"endpoint_error"}"#.as_slice(), 11),
        };
        let payload = match frame.encoding {
            DevFrameEncoding::Json => json.to_vec(),
            DevFrameEncoding::Binary => vec![4, discriminant],
        };
        DevChannelFrame::ack(frame.sequence, frame.topic.clone(), frame.encoding, payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn would_block_preserves_order_and_does_not_discard_acknowledgments() {
        let mut dispatch = BridgeDispatch::default();
        for sequence in 1..=MAX_PENDING_ACKS as u64 {
            dispatch.pending.push_back(DevChannelFrame::ack(
                sequence,
                TOPIC_BRIDGE,
                DevFrameEncoding::Binary,
                vec![42],
            ));
        }
        assert!(dispatch.is_full());
        dispatch
            .flush_with(|_| Err(io::ErrorKind::WouldBlock.into()))
            .unwrap();
        assert!(dispatch.is_full());
        let mut delivered = Vec::new();
        dispatch
            .flush_with(|reply| {
                assert_eq!(reply.payload, [42]);
                delivered.push(reply.sequence);
                Ok(reply.sequence)
            })
            .unwrap();
        assert_eq!(delivered, [1, 2, 3, 4]);
        assert!(dispatch.pending.is_empty());
    }
}

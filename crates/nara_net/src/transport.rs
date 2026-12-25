//! A queue interface for one connected peer.

use crate::NetError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetChannel {
    /// Delivers each accepted packet once, in send order.
    ReliableOrdered,
    /// Delivers newer packets and may discard lost, duplicate, or overtaken packets.
    UnreliableSequenced,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransportPacket {
    pub channel: NetChannel,
    pub bytes: Vec<u8>,
}

pub trait NetTransport {
    /// Maximum packet payload, excluding transport framing.
    fn max_packet_bytes(&self) -> usize {
        crate::NetDecodeLimits::default().max_packet_bytes
    }

    fn send(&mut self, packet: TransportPacket) -> Result<(), NetError>;
    fn recv(&mut self) -> Option<TransportPacket>;
}

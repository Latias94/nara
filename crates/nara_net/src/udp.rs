//! Non-blocking, address-based UDP links. Hosts must pump idle links with poll().
//! Each packet fits in one datagram. Payload limits exclude the 20-byte header.
//! The protocol provides delivery semantics only. Session identity and authentication
//! belong to the application. Recreate both ends when starting a new session.
use crate::{
    NetError,
    transport::{NetChannel, NetTransport, TransportPacket},
};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    io,
    net::{SocketAddr, ToSocketAddrs, UdpSocket},
    time::{Duration, Instant},
};

const HEADER: usize = 20;
const MAX_DATAGRAM: usize = 65_507;
const RELIABLE: u8 = 1;
const SEQUENCED: u8 = 2;
const ACK_ONLY: u8 = 4;

#[derive(Clone, Copy, Debug)]
pub struct UdpConfig {
    pub max_payload_bytes: usize,
    pub retransmit_interval: Duration,
    pub max_unacked_packets: usize,
    /// Per-link limit on ready packets and, separately, out-of-order packets.
    pub max_recv_queue: usize,
    pub peer_timeout: Duration,
    pub max_peers: usize,
}

impl Default for UdpConfig {
    fn default() -> Self {
        Self {
            max_payload_bytes: 1200,
            retransmit_interval: Duration::from_millis(50),
            max_unacked_packets: 256,
            max_recv_queue: 256,
            peer_timeout: Duration::from_secs(10),
            max_peers: 64,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct UdpTransportStats {
    pub packets_sent: u64,
    pub packets_received: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub retransmits: u64,
    /// Reliable payloads still retained for retransmission.
    pub pending_reliable: usize,
    pub dropped_malformed: u64,
    pub dropped_stale: u64,
    pub rtt_ms_ema: Option<f32>,
}

// All integers are little-endian. ack covers the contiguous reliable prefix,
// bit i selectively acknowledges ack + 1 + i. Both channels start at seq 1.
struct Datagram<'a> {
    kind: u8,
    seq: u32,
    ack: u32,
    ack_bits: u32,
    payload: &'a [u8],
}

impl<'a> Datagram<'a> {
    fn parse(bytes: &'a [u8], limit: usize) -> Option<Self> {
        let (head, payload) = bytes.split_at_checked(HEADER)?;
        let kind = head[5];
        let seq = u32::from_le_bytes(head[6..10].try_into().ok()?);
        if &head[..5] != b"NUDP\x01"
            || !matches!(kind, RELIABLE | SEQUENCED | ACK_ONLY)
            || (kind == ACK_ONLY && (seq != 0 || !payload.is_empty()))
            || payload.len() > limit
            || payload.len() != u16::from_le_bytes([head[18], head[19]]) as usize
        {
            return None;
        }
        Some(Self {
            kind,
            seq,
            ack: u32::from_le_bytes(head[10..14].try_into().ok()?),
            ack_bits: u32::from_le_bytes(head[14..18].try_into().ok()?),
            payload,
        })
    }

    fn encode_into(&self, bytes: &mut [u8]) {
        bytes[..5].copy_from_slice(b"NUDP\x01");
        bytes[5] = self.kind;
        bytes[6..10].copy_from_slice(&self.seq.to_le_bytes());
        bytes[10..14].copy_from_slice(&self.ack.to_le_bytes());
        bytes[14..18].copy_from_slice(&self.ack_bits.to_le_bytes());
        bytes[18..HEADER].copy_from_slice(&(self.payload.len() as u16).to_le_bytes());
        bytes[HEADER..].copy_from_slice(self.payload);
    }

    #[cfg(test)]
    fn encode(&self) -> Vec<u8> {
        let mut bytes = vec![0; HEADER + self.payload.len()];
        self.encode_into(&mut bytes);
        bytes
    }
}

fn newer(seq: u32, previous: u32) -> bool {
    (seq.wrapping_sub(previous) as i32) > 0
}

struct Pending {
    bytes: Vec<u8>,
    sent: Instant,
    retried: bool,
}

struct PeerLinkState {
    config: UdpConfig,
    peer: SocketAddr,
    last_seen: Instant,
    stats: UdpTransportStats,
    reliable_sent: u32,
    sequenced_sent: u32,
    unacked: BTreeMap<u32, Pending>,
    reliable_received: u32,
    sequenced_received: u32,
    reordered: HashMap<u32, Vec<u8>>,
    ready: VecDeque<TransportPacket>,
    ack_due: bool,
}

impl PeerLinkState {
    fn new(peer: SocketAddr, config: UdpConfig) -> Self {
        Self {
            peer,
            config,
            last_seen: Instant::now(),
            stats: UdpTransportStats::default(),
            reliable_sent: 0,
            sequenced_sent: 0,
            unacked: BTreeMap::new(),
            reliable_received: 0,
            sequenced_received: 0,
            reordered: HashMap::new(),
            ready: VecDeque::new(),
            ack_due: false,
        }
    }

    fn stats(&self) -> UdpTransportStats {
        UdpTransportStats {
            pending_reliable: self.unacked.len(),
            ..self.stats
        }
    }

    fn ack_bits(&self) -> u32 {
        let mut bits = 0;
        for seq in self.reordered.keys() {
            let distance = seq.wrapping_sub(self.reliable_received);
            if (1..=32).contains(&distance) {
                bits |= 1 << (distance - 1);
            }
        }
        bits
    }

    fn send(&mut self, socket: &UdpSocket, packet: TransportPacket) -> Result<(), NetError> {
        let limit = self.config.max_payload_bytes;
        if packet.bytes.len() > limit {
            return Err(NetError::BudgetExceeded {
                kind: "UDP payload",
                actual: packet.bytes.len(),
                limit,
            });
        }
        let (kind, seq) = match packet.channel {
            NetChannel::ReliableOrdered => {
                let limit = self.config.max_unacked_packets;
                if self.unacked.len() >= limit {
                    return Err(NetError::BudgetExceeded {
                        kind: "UDP unacknowledged packets",
                        actual: self.unacked.len() + 1,
                        limit,
                    });
                }
                (RELIABLE, self.reliable_sent.wrapping_add(1))
            }
            NetChannel::UnreliableSequenced => (SEQUENCED, self.sequenced_sent.wrapping_add(1)),
        };
        let datagram = Datagram {
            kind,
            seq,
            ack: self.reliable_received,
            ack_bits: self.ack_bits(),
            payload: &packet.bytes,
        };
        transmit(socket, self.peer, &mut self.stats, datagram)?;
        self.ack_due = false;
        if kind == RELIABLE {
            self.reliable_sent = seq;
            self.unacked.insert(
                seq,
                Pending {
                    bytes: packet.bytes,
                    sent: Instant::now(),
                    retried: false,
                },
            );
        } else {
            self.sequenced_sent = seq;
        }
        Ok(())
    }

    fn acknowledge(&mut self, ack: u32, bits: u32, now: Instant) {
        if ack != self.reliable_sent && !newer(self.reliable_sent, ack) {
            return;
        }
        self.unacked.retain(|&seq, entry| {
            let distance = seq.wrapping_sub(ack);
            let cumulative = seq == ack || newer(ack, seq);
            let selective = (1..=32).contains(&distance) && bits & (1 << (distance - 1)) != 0;
            if !cumulative && !selective {
                return true;
            }
            // A retransmitted packet has no unambiguous RTT sample.
            if !entry.retried {
                let sample = now.duration_since(entry.sent).as_secs_f32() * 1000.0;
                let ema = &mut self.stats.rtt_ms_ema;
                *ema = Some(ema.map_or(sample, |old| old + (sample - old) * 0.125));
            }
            false
        });
    }

    fn receive(&mut self, d: Datagram<'_>) {
        self.stats.packets_received += 1;
        self.stats.bytes_received += (HEADER + d.payload.len()) as u64;
        self.last_seen = Instant::now();
        self.acknowledge(d.ack, d.ack_bits, self.last_seen);
        let limit = self.config.max_recv_queue;
        match d.kind {
            ACK_ONLY => return,
            SEQUENCED => {
                if newer(d.seq, self.sequenced_received) && self.ready.len() < limit {
                    self.sequenced_received = d.seq;
                    self.ready.push_back(TransportPacket {
                        channel: NetChannel::UnreliableSequenced,
                        bytes: d.payload.to_vec(),
                    });
                    return;
                }
            }
            _ => {
                self.ack_due = true;
                let distance = d.seq.wrapping_sub(self.reliable_received);
                if distance == 1 && self.ready.len() < limit {
                    self.deliver(d.payload.to_vec());
                    self.promote();
                    return;
                }
                if distance > 1
                    && distance as usize <= limit
                    && let std::collections::hash_map::Entry::Vacant(slot) =
                        self.reordered.entry(d.seq)
                {
                    slot.insert(d.payload.to_vec());
                    return;
                }
            }
        }
        self.stats.dropped_stale += 1;
    }

    fn deliver(&mut self, bytes: Vec<u8>) {
        self.reliable_received = self.reliable_received.wrapping_add(1);
        self.ready.push_back(TransportPacket {
            channel: NetChannel::ReliableOrdered,
            bytes,
        });
        self.ack_due = true;
    }

    fn promote(&mut self) {
        while self.ready.len() < self.config.max_recv_queue {
            let Some(bytes) = self
                .reordered
                .remove(&self.reliable_received.wrapping_add(1))
            else {
                break;
            };
            self.deliver(bytes);
        }
    }

    fn recv(&mut self) -> Option<TransportPacket> {
        let packet = self.ready.pop_front()?;
        self.promote();
        Some(packet)
    }

    fn flush(&mut self, socket: &UdpSocket, now: Instant) -> io::Result<()> {
        let ack = self.reliable_received;
        let ack_bits = self.ack_bits();
        for (&seq, entry) in &mut self.unacked {
            if now.duration_since(entry.sent) >= self.config.retransmit_interval {
                transmit(
                    socket,
                    self.peer,
                    &mut self.stats,
                    Datagram {
                        kind: RELIABLE,
                        seq,
                        ack,
                        ack_bits,
                        payload: &entry.bytes,
                    },
                )?;
                self.stats.retransmits += 1;
                entry.sent = now;
                entry.retried = true;
                self.ack_due = false;
            }
        }
        if self.ack_due {
            transmit(
                socket,
                self.peer,
                &mut self.stats,
                Datagram {
                    kind: ACK_ONLY,
                    seq: 0,
                    ack,
                    ack_bits,
                    payload: &[],
                },
            )?;
            self.ack_due = false;
        }
        Ok(())
    }
}

fn transmit(
    socket: &UdpSocket,
    peer: SocketAddr,
    stats: &mut UdpTransportStats,
    d: Datagram<'_>,
) -> io::Result<()> {
    // Keep ordinary MTU-sized data and acknowledgements on the stack.
    let mut inline = [0; HEADER + 1200];
    let mut large;
    let size = HEADER + d.payload.len();
    let bytes = if let Some(buf) = inline.get_mut(..size) {
        buf
    } else {
        large = vec![0; size];
        &mut large
    };
    d.encode_into(bytes);
    let len = socket.send_to(bytes, peer)?;
    stats.packets_sent += 1;
    stats.bytes_sent += len as u64;
    Ok(())
}

struct Endpoint {
    socket: UdpSocket,
    scratch: Vec<u8>,
    config: UdpConfig,
}

impl Endpoint {
    fn new(socket: UdpSocket, config: UdpConfig) -> Result<Self, NetError> {
        if config.max_payload_bytes > MAX_DATAGRAM - HEADER
            || config.max_recv_queue == 0
            || config.max_recv_queue > i32::MAX as usize
            || config.max_unacked_packets > i32::MAX as usize
        {
            return Err(NetError::InvalidConfig(
                "invalid UDP payload or window size",
            ));
        }
        socket.set_nonblocking(true)?;
        // Receive whole datagrams, including oversized ones. Truncating to the configured
        // limit could turn trailing garbage into a valid packet or a Winsock error.
        Ok(Self {
            socket,
            config,
            scratch: vec![0; u16::MAX as usize],
        })
    }

    fn drain(
        &mut self,
        mut receive: impl FnMut(SocketAddr, Option<Datagram<'_>>),
    ) -> io::Result<()> {
        // Bound work even when traffic never stops.
        for _ in 0..1024 {
            match self.socket.recv_from(&mut self.scratch) {
                Ok((n, peer)) => receive(
                    peer,
                    Datagram::parse(&self.scratch[..n], self.config.max_payload_bytes),
                ),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::ConnectionReset
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// A single remote address. Both NetTransport operations pump I/O automatically.
pub struct UdpPeerTransport {
    endpoint: Endpoint,
    link: PeerLinkState,
}

impl UdpPeerTransport {
    pub fn bind(
        local: impl ToSocketAddrs,
        remote: SocketAddr,
        config: UdpConfig,
    ) -> Result<Self, NetError> {
        Self::from_socket(UdpSocket::bind(local)?, remote, config)
    }

    /// Take ownership of a pre-bound, unconnected socket after exchanging local addresses.
    pub fn from_socket(
        socket: UdpSocket,
        remote: SocketAddr,
        config: UdpConfig,
    ) -> Result<Self, NetError> {
        Ok(Self {
            endpoint: Endpoint::new(socket, config)?,
            link: PeerLinkState::new(remote, config),
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.endpoint.socket.local_addr()
    }

    pub fn peer_addr(&self) -> SocketAddr {
        self.link.peer
    }

    pub fn stats(&self) -> UdpTransportStats {
        self.link.stats()
    }

    /// Call explicitly on idle frames and to surface receive errors (recv returns only Option).
    pub fn poll(&mut self) -> Result<(), NetError> {
        self.endpoint.drain(|peer, d| {
            if peer == self.link.peer {
                if let Some(d) = d {
                    self.link.receive(d);
                } else {
                    self.link.stats.dropped_malformed += 1;
                }
            }
        })?;
        self.link
            .flush(&self.endpoint.socket, Instant::now())
            .map_err(Into::into)
    }
}

impl NetTransport for UdpPeerTransport {
    fn max_packet_bytes(&self) -> usize {
        self.link.config.max_payload_bytes
    }

    fn send(&mut self, packet: TransportPacket) -> Result<(), NetError> {
        self.poll()?;
        self.link.send(&self.endpoint.socket, packet)
    }

    fn recv(&mut self) -> Option<TransportPacket> {
        let _ = self.poll();
        self.link.recv()
    }
}

/// One socket with independent delivery windows per address. Poll before draining recv().
pub struct UdpServerHub {
    endpoint: Endpoint,
    links: BTreeMap<SocketAddr, PeerLinkState>,
    ready: VecDeque<SocketAddr>,
}

impl UdpServerHub {
    pub fn bind(local: impl ToSocketAddrs, config: UdpConfig) -> Result<Self, NetError> {
        Ok(Self {
            endpoint: Endpoint::new(UdpSocket::bind(local)?, config)?,
            links: BTreeMap::new(),
            ready: VecDeque::new(),
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.endpoint.socket.local_addr()
    }

    pub fn connected_peers(&self) -> impl ExactSizeIterator<Item = SocketAddr> + '_ {
        self.links.keys().copied()
    }

    pub fn peer_stats(&self, peer: SocketAddr) -> Option<UdpTransportStats> {
        self.links.get(&peer).map(PeerLinkState::stats)
    }

    pub fn poll(&mut self) -> Result<(), NetError> {
        let config = self.endpoint.config;
        self.endpoint.drain(|peer, d| {
            let Some(d) = d else {
                if let Some(link) = self.links.get_mut(&peer) {
                    link.stats.dropped_malformed += 1;
                }
                return;
            };
            let full = self.links.len() >= config.max_peers;
            let link = match self.links.entry(peer) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry)
                    if !full && d.kind != ACK_ONLY =>
                {
                    entry.insert(PeerLinkState::new(peer, config))
                }
                _ => return,
            };
            let empty = link.ready.is_empty();
            link.receive(d);
            if empty && !link.ready.is_empty() {
                self.ready.push_back(peer);
            }
        })?;
        let now = Instant::now();
        let socket = &self.endpoint.socket;
        Self::flush_peers(self.links.values_mut(), |link| link.flush(socket, now))
    }

    fn flush_peers<'a>(
        links: impl Iterator<Item = &'a mut PeerLinkState>,
        mut flush: impl FnMut(&mut PeerLinkState) -> io::Result<()>,
    ) -> Result<(), NetError> {
        use io::ErrorKind::*;
        let mut failure = None;
        for link in links {
            // Failed sends leave retransmit timestamps and pending ACKs intact for the next poll.
            if let Err(error) = flush(link) {
                match error.kind() {
                    WouldBlock | Interrupted | TimedOut | NetworkUnreachable | HostUnreachable
                    | NetworkDown | ConnectionRefused | ConnectionReset | AddrNotAvailable => (),
                    _ => {
                        failure.get_or_insert(error);
                    }
                }
            }
        }
        failure.map_or(Ok(()), |error| Err(error.into()))
    }

    /// Replies are restricted to admitted peers. Unknown addresses cannot consume send buffers.
    pub fn send_to(&mut self, peer: SocketAddr, packet: TransportPacket) -> Result<(), NetError> {
        self.links
            .get_mut(&peer)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "unknown UDP peer"))?
            .send(&self.endpoint.socket, packet)
    }

    /// Round-robin delivery across ready peers.
    pub fn recv(&mut self) -> Option<(SocketAddr, TransportPacket)> {
        let peer = self.ready.pop_front()?;
        let link = self.links.get_mut(&peer)?;
        let packet = link.recv()?;
        if !link.ready.is_empty() {
            self.ready.push_back(peer);
        }
        Some((peer, packet))
    }

    /// Forget inactive sessions, including queued data. Returns the number of evictions.
    pub fn evict_idle_peers(&mut self) -> usize {
        let count = self.links.len();
        let now = Instant::now();
        self.links.retain(|_, link| {
            now.duration_since(link.last_seen) < self.endpoint.config.peer_timeout
        });
        self.ready.retain(|peer| self.links.contains_key(peer));
        count - self.links.len()
    }
}

#[cfg(test)]
#[path = "../tests/unit/udp.rs"]
mod tests;

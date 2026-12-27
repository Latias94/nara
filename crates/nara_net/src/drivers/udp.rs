//! Authenticated non-blocking UDP. The endpoint is also a room driver.
use super::*;
use crate::NetError;
use reelback_core::*;
pub use reelback_udp::{UdpClientDriver, UdpConfig, UdpPsk, UdpServerDriver};
use std::net::{SocketAddr, ToSocketAddrs};

pub struct UdpEndpoint<D> {
    driver: D,
    bulk: ChunkedBulkReceiver,
    limits: BulkTransferLimits,
    blocked: u64,
}
pub type NaraUdpServer<A> = UdpEndpoint<UdpServerDriver<A>>;
pub type NaraUdpClient = UdpEndpoint<UdpClientDriver>;
impl<A: AuthHook> NaraUdpServer<A> {
    pub fn bind(
        addr: impl ToSocketAddrs,
        psk: UdpPsk,
        auth: A,
        config: UdpConfig,
        now: Timestamp,
        limits: BulkTransferLimits,
    ) -> std::io::Result<Self> {
        Ok(Self::wrap(
            UdpServerDriver::bind(addr, psk, auth, config, now)?,
            limits,
        ))
    }
    pub fn active_sessions(&self) -> usize {
        self.driver.active_session_count()
    }
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.driver.local_addr()
    }
}
impl NaraUdpClient {
    /// Driver-local handle for registration before the handshake completes.
    /// Wait for `TransportEvent::Connected` before sending.
    pub fn session_id(&self) -> SessionId {
        self.driver.session_id()
    }

    pub fn connect(
        addr: SocketAddr,
        psk: UdpPsk,
        auth: Vec<u8>,
        config: UdpConfig,
        now: Timestamp,
        limits: BulkTransferLimits,
    ) -> std::io::Result<Self> {
        Ok(Self::wrap(
            UdpClientDriver::connect(addr, psk, auth, config, now)?,
            limits,
        ))
    }
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.driver.local_addr()
    }
}
impl<D: TransportDriver> UdpEndpoint<D> {
    fn wrap(driver: D, limits: BulkTransferLimits) -> Self {
        Self {
            driver,
            limits,
            bulk: ChunkedBulkReceiver::new(limits),
            blocked: 0,
        }
    }
    pub fn backpressure_count(&self) -> u64 {
        self.blocked
    }
    /// Bytes reserved for incomplete snapshots, across all peers or one session.
    pub fn bulk_in_flight_bytes(&self, session: Option<SessionId>) -> usize {
        self.bulk.in_flight(session)
    }
    pub fn chunks<'a>(
        &self,
        peer: SessionId,
        anchor: BulkAnchor,
        bytes: &'a [u8],
    ) -> Result<ChunkedBulkSender<'a>, NetError> {
        ChunkedBulkSender::new(
            anchor,
            bytes,
            self.payload_limits(peer)
                .ok_or(NetError::Malformed("retired session"))?,
            self.limits,
        )
    }
    pub fn cancel_bulk(&mut self, session: SessionId, id: u64) -> bool {
        self.bulk.cancel(session, id)
    }
    /// Enqueue one piece per call so gameplay can interleave. On rejection
    /// the iterator retains exactly the bytes the transport refused.
    pub fn send_next_chunk(
        &mut self,
        session: SessionId,
        parts: &mut std::iter::Peekable<ChunkedBulkSender<'_>>,
    ) -> Result<bool, SendError> {
        let Some(payload) = parts.peek_mut() else {
            return Ok(false);
        };
        let message = OutboundMessage::reliable_bulk(std::mem::take(payload));
        if let Err(rejected) = self.try_send(session, message) {
            *payload = rejected.message.payload;
            return Err(rejected.error);
        }
        parts.next();
        Ok(true)
    }
    pub fn receive_chunk(&mut self, m: &InboundMessage) -> Result<Option<BulkSnapshot>, NetError> {
        if m.lane != Lane::ReliableBulk {
            return Err(NetError::Malformed("wrong lane"));
        }
        let limits = self
            .payload_limits(m.session)
            .ok_or(NetError::Malformed("retired session"))?;
        self.bulk
            .receive(m.session, m.received_at, limits, &m.payload)
    }
}
impl<D: TransportDriver> TransportDriver for UdpEndpoint<D> {
    fn poll(
        &mut self,
        now: Timestamp,
        events: &mut Vec<TransportEvent>,
        budget: PollBudget,
    ) -> PollOutcome {
        let start = events.len();
        let result = self.driver.poll(now, events, budget);
        self.bulk.expire(now);
        for e in &events[start..] {
            if let TransportEvent::Disconnected { session, .. } = e {
                self.bulk.retire(*session)
            }
        }
        result
    }
    fn try_send(&mut self, s: SessionId, m: OutboundMessage) -> Result<(), RejectedMessage> {
        self.driver.try_send(s, m).inspect_err(|r| {
            if r.error == SendError::WouldBlock {
                self.blocked = self.blocked.saturating_add(1)
            }
        })
    }
    fn disconnect(&mut self, s: SessionId, r: DisconnectReason) {
        self.bulk.retire(s);
        self.driver.disconnect(s, r)
    }
    fn payload_limits(&self, s: SessionId) -> Option<PayloadLimits> {
        self.driver.payload_limits(s)
    }
    fn capabilities(&self, s: SessionId) -> Option<TransportCapabilities> {
        self.driver.capabilities(s)
    }
    fn telemetry(&self, s: SessionId) -> Option<TransportTelemetry> {
        self.driver.telemetry(s)
    }
    fn flush(&mut self, t: Timestamp) {
        self.driver.flush(t)
    }
}
#[cfg(test)]
#[path = "../../tests/unit/udp.rs"]
mod behavior;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    fn pump(d: &mut impl TransportDriver, now: Timestamp) -> Vec<TransportEvent> {
        let mut events = vec![];
        let _ = d.poll(now, &mut events, PollBudget::default());
        d.flush(now);
        events
    }
    fn server() -> NaraUdpServer<impl AuthHook> {
        NaraUdpServer::bind(
            (std::net::Ipv4Addr::LOCALHOST, 0),
            UdpPsk::new([4; 32]),
            |payload: &[u8]| {
                if payload == b"ticket" {
                    Ok(PeerId(3))
                } else {
                    Err(1)
                }
            },
            UdpConfig::default(),
            Timestamp(0),
            Default::default(),
        )
        .unwrap()
    }
    fn client(addr: SocketAddr, k: u8) -> NaraUdpClient {
        NaraUdpClient::connect(
            addr,
            UdpPsk::new([k; 32]),
            b"ticket".to_vec(),
            UdpConfig::default(),
            Timestamp(0),
            Default::default(),
        )
        .unwrap()
    }
    #[test]
    fn wrong_key_never_connects() {
        let mut s = server();
        let mut c = client(s.local_addr().unwrap(), 5);
        for i in 0..80 {
            let t = Timestamp::from_millis(i * 100);
            for e in pump(&mut c, t).into_iter().chain(pump(&mut s, t)) {
                assert!(!matches!(e, TransportEvent::Connected { .. }))
            }
        }
        assert_eq!(s.active_sessions(), 0)
    }
    #[test]
    fn authenticated_loopback() {
        let mut s = server();
        let addr = s.local_addr().unwrap();
        let mut c = client(addr, 4);
        let started = Instant::now();
        let data = vec![53; 350 * 1024];
        let mut parts = None;
        let mut peer = None;
        let mut got = [false; 3];
        let mut closing = false;
        let mut retired = false;
        loop {
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "{got:?} {peer:?} {closing}"
            );
            let t = Timestamp(started.elapsed().as_micros() as u64);
            for e in pump(&mut s, t) {
                match e {
                    TransportEvent::Connected { peer_id, .. } => {
                        assert_eq!(peer_id, Some(PeerId(3)))
                    }
                    TransportEvent::Message(m) => match m.lane {
                        Lane::ReliableBulk => {
                            if let Some(x) = s.receive_chunk(&m).unwrap() {
                                assert_eq!(x.bytes, data);
                                got[2] = true
                            }
                        }
                        Lane::ReliableOrdered => {
                            assert_eq!(m.payload, b"control");
                            got[1] = true
                        }
                        Lane::UnreliableFast => {
                            assert_eq!(m.payload, b"input");
                            got[0] = true
                        }
                    },
                    TransportEvent::Disconnected { .. } => retired = true,
                    _ => {}
                }
            }
            for e in pump(&mut c, t) {
                if let TransportEvent::Connected { session, .. } = e {
                    peer = Some(session);
                    parts = Some(
                        c.chunks(
                            session,
                            BulkAnchor {
                                transfer_id: 9,
                                basis: Default::default(),
                                frame: BeforeFrame(6),
                            },
                            &data,
                        )
                        .unwrap()
                        .peekable(),
                    );
                    for (lane, payload) in [
                        (Lane::UnreliableFast, b"input".to_vec()),
                        (Lane::ReliableOrdered, b"control".to_vec()),
                    ] {
                        c.try_send(
                            session,
                            OutboundMessage {
                                lane,
                                payload,
                                deadline: None,
                                is_replaceable_snapshot: false,
                            },
                        )
                        .unwrap()
                    }
                }
            }
            if let (Some(id), Some(parts)) = (peer, parts.as_mut()) {
                if let Err(e) = c.send_next_chunk(id, parts) {
                    assert_eq!(e, SendError::WouldBlock)
                }
                if got == [true; 3] && !closing {
                    c.disconnect(id, DisconnectReason::LocalClose(1));
                    closing = true
                }
            }
            if retired {
                assert!(closing);
                assert_eq!(s.active_sessions(), 0);
                break;
            }
            std::thread::yield_now();
        }
        drop(c);
        drop(s);
        std::net::UdpSocket::bind(addr).unwrap();
    }
}

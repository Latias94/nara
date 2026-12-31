//! Authenticated non-blocking UDP. The endpoint is also a room driver.
use super::*;
use reelback_core::*;
pub use reelback_udp::{
    UdpClientDriver, UdpConfig, UdpPsk, UdpPublicKey, UdpServerDriver, UdpServerKeypair,
};
use std::net::{SocketAddr, ToSocketAddrs};

pub type NaraUdpServer<A> = FramedEndpoint<UdpServerDriver<A>>;
pub type NaraUdpClient = FramedEndpoint<ClientAsDriver<UdpClientDriver>>;
impl<A: AuthHook> NaraUdpServer<A> {
    pub fn bind(
        addr: impl ToSocketAddrs,
        keypair: UdpServerKeypair,
        psk: UdpPsk,
        auth: A,
        config: UdpConfig,
        now: Timestamp,
        limits: BulkTransferLimits,
    ) -> std::io::Result<Self> {
        Ok(Self::wrap(
            UdpServerDriver::bind(addr, keypair, psk, auth, config, now)?,
            limits,
        ))
    }
    pub fn public_key(&self) -> UdpPublicKey {
        self.driver.public_key()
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
        server_key: UdpPublicKey,
        psk: UdpPsk,
        auth: Vec<u8>,
        config: UdpConfig,
        now: Timestamp,
        limits: BulkTransferLimits,
    ) -> std::io::Result<Self> {
        Ok(Self::wrap(
            ClientAsDriver::new(UdpClientDriver::connect(
                addr, server_key, psk, auth, config, now,
            )?),
            limits,
        ))
    }
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.driver.inner().local_addr()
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
            UdpServerKeypair::generate().unwrap(),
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
    fn client(addr: SocketAddr, key: UdpPublicKey, k: u8) -> NaraUdpClient {
        NaraUdpClient::connect(
            addr,
            key,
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
        let mut c = client(s.local_addr().unwrap(), s.public_key(), 5);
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
        let mut c = client(addr, s.public_key(), 4);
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
                        lane @ (Lane::UnreliableLatest
                        | Lane::ReliableUnordered
                        | Lane::ReliableOrderedGameplay) => panic!("unexpected lane {lane:?}"),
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
                                payload: payload.into(),
                                deadline: None,
                            },
                            t,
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

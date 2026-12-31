//! Deterministic datagram loss and reordering against the same Reelback cores as
//! the native socket tests. All assertions operate on public events and telemetry.
use super::*;
use reelback_udp::{ReliableLaneConfig, UdpClientCore, UdpPeerAddr, UdpServerCore};

const HOST: UdpPeerAddr = UdpPeerAddr::Virtual(1000);
const START: Timestamp = Timestamp::ZERO;
const RETRY: Timestamp = Timestamp::from_millis(200);
type Server = FramedEndpoint<UdpServerCore<fn(&[u8]) -> Result<PeerId, u16>>>;

fn config() -> UdpConfig {
    UdpConfig {
        keepalive_interval_us: 0,
        reliable: ReliableLaneConfig {
            delayed_ack_us: 0,
            max_queued_messages: 3,
            fast_resend_threshold: 8,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn server(config: UdpConfig) -> Server {
    fn authenticate(ticket: &[u8]) -> Result<PeerId, u16> {
        match ticket {
            &[id] if id != 0 => Ok(PeerId(u32::from(id))),
            _ => Err(401),
        }
    }
    Server::wrap(
        UdpServerCore::new(
            UdpServerKeypair::from_secret_bytes([7; 32]),
            UdpPsk::new([4; 32]),
            [5; 32],
            authenticate,
            config,
            START,
        ),
        Default::default(),
    )
}

fn poll(driver: &mut impl TransportDriver, now: Timestamp) -> Vec<TransportEvent> {
    let mut events = Vec::new();
    let outcome = driver.poll(now, &mut events, PollBudget::default());
    assert!(!outcome.has_pending_work);
    events
}

struct Peer {
    addr: UdpPeerAddr,
    remote: SessionId,
    client: FramedEndpoint<ClientAsDriver<UdpClientCore>>,
}

impl Peer {
    fn join(
        s: &mut Server,
        id: u8,
        cfg: UdpConfig,
        now: Timestamp,
    ) -> Result<Self, DisconnectReason> {
        let addr = UdpPeerAddr::Virtual(u64::from(id));
        let core = UdpClientCore::new(
            HOST,
            UdpServerKeypair::from_secret_bytes([7; 32]).public_key(),
            UdpPsk::new([4; 32]),
            [id; 32],
            vec![id],
            cfg,
            now,
        )
        .unwrap();
        let mut client = FramedEndpoint::wrap(ClientAsDriver::new(core), Default::default());
        // Hello, cookie response, and key confirmation each take one round trip.
        for _ in 0..3 {
            let packet = client.driver.inner_mut().pop_outbound().unwrap();
            assert_eq!(packet.peer, HOST);
            s.driver.receive_datagram(addr, &packet.payload, now);
            let response = s.driver.pop_outbound().unwrap();
            assert_eq!(response.peer, addr);
            client
                .driver
                .inner_mut()
                .receive_datagram(HOST, &response.payload, now);
        }
        match poll(&mut client, now).as_slice() {
            [TransportEvent::Disconnected { reason, .. }] => return Err(*reason),
            [
                TransportEvent::Connected {
                    session,
                    capabilities,
                    ..
                },
            ] => {
                assert_eq!(*session, client.driver.session_id());
                assert!(capabilities.encrypted);
            }
            other => panic!("unexpected client events {other:?}"),
        }
        let events = poll(s, now);
        let [
            TransportEvent::Connected {
                session, peer_id, ..
            },
        ] = events.as_slice()
        else {
            panic!("unexpected server events {events:?}");
        };
        assert_eq!(*peer_id, Some(PeerId(u32::from(id))));
        Ok(Self {
            addr,
            remote: *session,
            client,
        })
    }

    fn local(&self) -> SessionId {
        self.client.driver.session_id()
    }

    fn send(&mut self, msg: OutboundMessage, now: Timestamp) -> Vec<u8> {
        self.client.try_send(self.local(), msg, now).unwrap();
        self.client.flush(now);
        let packet = self.client.driver.inner_mut().pop_outbound().unwrap();
        assert!(self.client.driver.inner_mut().pop_outbound().is_none());
        packet.payload
    }

    fn ordered(&self) -> LaneTelemetry {
        self.client.telemetry(self.local(), START).unwrap().lanes[Lane::ReliableOrdered.index()]
    }

    fn receive_acks(&mut self, s: &mut Server, now: Timestamp) {
        while let Some(packet) = s.driver.pop_outbound() {
            assert_eq!(packet.peer, self.addr);
            self.client
                .driver
                .inner_mut()
                .receive_datagram(HOST, &packet.payload, now);
        }
        assert!(poll(&mut self.client, now).is_empty());
    }
}

fn delivered(s: &mut Server, peer: &Peer, lane: Lane, now: Timestamp) -> Vec<u8> {
    poll(s, now)
        .into_iter()
        .map(|event| {
            let TransportEvent::Message(m) = event else {
                panic!("unexpected event {event:?}")
            };
            assert_eq!((m.session, m.lane), (peer.remote, lane));
            assert_eq!(m.payload.len(), 1);
            m.payload[0]
        })
        .collect()
}

#[test]
fn missing_first_packet_retransmits_and_selective_acks_retire_the_rest() {
    let mut s = server(config());
    let mut p = Peer::join(&mut s, 1, config(), START).unwrap();
    let [_, second, third] =
        [1, 2, 3].map(|i| p.send(OutboundMessage::reliable_ordered(vec![i]), START));
    let blocked = p
        .client
        .try_send(p.local(), OutboundMessage::reliable_ordered(vec![4]), START)
        .unwrap_err();
    assert_eq!(blocked.error, SendError::WouldBlock);
    assert_eq!(blocked.message.payload, [4]);
    assert_eq!(p.client.backpressure_count(), 1);
    for packet in [second, third] {
        s.driver.receive_datagram(p.addr, &packet, START);
    }
    assert!(poll(&mut s, START).is_empty());
    p.receive_acks(&mut s, Timestamp::from_millis(1));
    assert_eq!(p.ordered().unacked_bytes, Some(1));
    assert_eq!(p.ordered().software_retransmits, 0);
    p.client.flush(RETRY);
    assert!(p.ordered().software_retransmits > 0);
    let retry = p.client.driver.inner_mut().pop_outbound().unwrap();
    s.driver.receive_datagram(p.addr, &retry.payload, RETRY);
    assert_eq!(
        delivered(&mut s, &p, Lane::ReliableOrdered, RETRY),
        [1, 2, 3]
    );
    // Lose the return ACK. A fresh encrypted retransmission must be ACKed again.
    assert!(!s.driver.drain_outbound().is_empty());
    let later = Timestamp::from_millis(2500);
    p.client.flush(later);
    let repeated = p.client.driver.inner_mut().pop_outbound().unwrap();
    s.driver.receive_datagram(p.addr, &repeated.payload, later);
    assert!(poll(&mut s, later).is_empty());
    p.receive_acks(&mut s, later);
    assert_eq!(p.ordered().queued_messages, 0);
    assert!(
        p.client
            .telemetry(p.local(), RETRY)
            .unwrap()
            .smoothed_rtt_us
            .is_some()
    );
}

#[test]
fn fast_lane_rejects_stale_duplicates_and_other_addresses_but_keeps_late_inputs() {
    let mut s = server(config());
    let mut p = Peer::join(&mut s, 1, config(), START).unwrap();
    let mut send = |i| p.send(OutboundMessage::fast_input(vec![i], None), START);
    let stale = send(0);
    for i in 1..64 {
        send(i);
    }
    let late = send(64);
    let first = send(65);
    let last = send(66);
    s.driver.receive_datagram(HOST, &last, START);
    for packet in [&first, &first, &stale, &late, &last] {
        s.driver.receive_datagram(p.addr, packet, START);
    }
    assert_eq!(
        delivered(&mut s, &p, Lane::UnreliableFast, START),
        [65, 64, 66]
    );
}

#[test]
fn malformed_headers_truncation_and_oversize_are_rejected() {
    let mut s = server(config());
    let mut p = Peer::join(&mut s, 1, config(), START).unwrap();
    let good = p.send(OutboundMessage::reliable_ordered(vec![7]), START);
    let before = s.telemetry(p.remote, START).unwrap().rx_bytes;
    for len in [0, 1, reelback_udp::DATA_HEADER_BYTES - 1, good.len() - 1] {
        s.driver.receive_datagram(p.addr, &good[..len], START);
    }
    for i in [0, 1, good.len() - 1] {
        let mut invalid = good.clone();
        invalid[i] ^= 0xff;
        s.driver.receive_datagram(p.addr, &invalid, START);
    }
    let mut oversized = good.clone();
    oversized.resize(config().max_datagram_bytes + 1, 0);
    s.driver.receive_datagram(p.addr, &oversized, START);
    assert!(poll(&mut s, START).is_empty());
    assert_eq!(s.telemetry(p.remote, START).unwrap().rx_bytes, before);
    s.driver.receive_datagram(p.addr, &good, START);
    assert_eq!(delivered(&mut s, &p, Lane::ReliableOrdered, START), [7]);
}

#[test]
fn ordered_window_pressure_never_acks_discarded_payloads_across_application_wrap() {
    let mut cfg = config();
    cfg.reliable.max_ordered_window = 1;
    let mut s = server(cfg);
    let mut p = Peer::join(&mut s, 1, config(), START).unwrap();
    // Reelback closes exhausted transport sequences. Application counters can wrap.
    let [first, second] = [u32::MAX, 0].map(|n| {
        p.send(
            OutboundMessage::reliable_ordered(n.to_le_bytes().to_vec()),
            START,
        )
    });
    s.driver.receive_datagram(p.addr, &second, START);
    assert!(poll(&mut s, START).is_empty());
    p.receive_acks(&mut s, START);
    assert_eq!(p.ordered().queued_messages, 2);
    s.driver.receive_datagram(p.addr, &first, START);
    let mut events = poll(&mut s, START);
    p.receive_acks(&mut s, START);
    assert_eq!(p.ordered().queued_messages, 1);
    p.client.flush(RETRY);
    let retry = p.client.driver.inner_mut().pop_outbound().unwrap();
    s.driver.receive_datagram(p.addr, &retry.payload, RETRY);
    events.extend(poll(&mut s, RETRY));
    let values: Vec<_> = events
        .into_iter()
        .map(|e| {
            let TransportEvent::Message(m) = e else {
                panic!("unexpected event {e:?}")
            };
            u32::from_le_bytes(m.payload.as_slice().try_into().unwrap())
        })
        .collect();
    assert_eq!(values, [u32::MAX, 0]);
    p.receive_acks(&mut s, RETRY);
    assert_eq!(p.ordered().queued_messages, 0);
}

#[test]
fn server_isolates_peers_caps_admission_and_evicts_only_idle_sessions() {
    let mut s = server(UdpConfig {
        max_sessions: 2,
        idle_timeout_us: 100_000,
        ..config()
    });
    assert!(matches!(
        Peer::join(&mut s, 0, config(), START),
        Err(DisconnectReason::AuthRejected(AuthRejectReason::Custom(
            401
        )))
    ));
    let a = Peer::join(&mut s, 1, config(), START).unwrap();
    let mut b = Peer::join(&mut s, 2, config(), START).unwrap();
    assert!(matches!(
        Peer::join(&mut s, 3, config(), START),
        Err(DisconnectReason::ServerFull)
    ));
    let halfway = Timestamp::from_millis(50);
    let input = b.send(OutboundMessage::fast_input(vec![2], None), halfway);
    s.driver.receive_datagram(b.addr, &input, halfway);
    assert_eq!(delivered(&mut s, &b, Lane::UnreliableFast, halfway), [2]);
    let now = Timestamp::from_millis(100);
    assert!(
        matches!(poll(&mut s, now).as_slice(), [TransportEvent::Disconnected { session, reason: DisconnectReason::TimedOut }] if *session == a.remote)
    );
    let c = Peer::join(&mut s, 4, config(), now).unwrap();
    assert_ne!(a.remote, c.remote);
    assert_eq!(s.driver.active_session_count(), 2);
    assert!(s.telemetry(b.remote, now).is_some());
    assert_eq!(
        s.try_send(a.remote, OutboundMessage::reliable_ordered(vec![9]), now)
            .unwrap_err()
            .error,
        SendError::NotConnected
    );
}

#[test]
fn udp_advertises_and_enforces_negotiated_payload_budgets() {
    for mtu in [1200, 512] {
        let cfg = UdpConfig {
            max_datagram_bytes: mtu,
            max_reliable_message: 2048,
            ..config()
        };
        let expected = cfg.payload_limits();
        let mut s = server(config());
        let mut p = Peer::join(&mut s, 1, cfg, START).unwrap();
        assert_eq!(p.client.payload_limits(p.local()), Some(expected));
        assert_eq!(s.payload_limits(p.remote), Some(expected));
        let fast = expected.max_unreliable_payload;
        assert_eq!(
            p.send(OutboundMessage::fast_input(vec![1; fast], None), START)
                .len(),
            mtu
        );
        for (message, maximum) in [
            (OutboundMessage::fast_input(vec![1; fast + 1], None), fast),
            (OutboundMessage::reliable_ordered(vec![1; 2049]), 2048),
            (OutboundMessage::reliable_bulk(vec![1; 2049]), 2048),
        ] {
            let rejection = s.try_send(p.remote, message, START).unwrap_err();
            assert_eq!(
                rejection.error,
                SendError::TooLarge {
                    actual: maximum + 1,
                    maximum
                }
            );
        }
        assert_eq!(s.backpressure_count(), 0);
    }
}

#[test]
fn stalled_peer_keeps_pending_delivery_without_starving_healthy_peer() {
    let mut cfg = config();
    cfg.reliable.max_queued_messages = 1;
    // Isolate queue backpressure from pacing at a single virtual instant.
    cfg.congestion.enabled = false;
    let mut s = server(cfg);
    let mut slow = Peer::join(&mut s, 1, config(), START).unwrap();
    let mut healthy = Peer::join(&mut s, 2, config(), START).unwrap();
    let snapshot = vec![3; 6000];
    let anchor = BulkAnchor {
        transfer_id: 1,
        basis: Default::default(),
        frame: BeforeFrame(2),
    };
    let mut chunks = s.chunks(slow.remote, anchor, &snapshot).unwrap().peekable();
    assert_eq!(
        s.send_next_chunk(slow.remote, &mut chunks),
        Ok(BulkSendStatus::Sent)
    );
    let pending = chunks.peek().unwrap().clone();
    assert_eq!(
        s.send_next_chunk(slow.remote, &mut chunks),
        Err(SendError::WouldBlock)
    );
    assert_eq!(chunks.peek(), Some(&pending));
    s.try_send(
        healthy.remote,
        OutboundMessage::reliable_ordered(vec![8]),
        START,
    )
    .unwrap();
    s.flush(START);
    let mut withheld = Vec::new();
    for packet in s.driver.drain_outbound() {
        if packet.peer == slow.addr {
            withheld.push(packet);
        } else {
            assert_eq!(packet.peer, healthy.addr);
            healthy
                .client
                .driver
                .inner_mut()
                .receive_datagram(HOST, &packet.payload, START);
        }
    }
    assert!(
        matches!(poll(&mut healthy.client, START).as_slice(), [TransportEvent::Message(m)] if m.payload == [8])
    );
    for packet in healthy.client.driver.inner_mut().drain_outbound() {
        s.driver
            .receive_datagram(healthy.addr, &packet.payload, START);
    }
    assert_eq!(
        s.telemetry(healthy.remote, START).unwrap().lanes[Lane::ReliableOrdered.index()]
            .queued_messages,
        0
    );
    assert_eq!(
        s.telemetry(slow.remote, START).unwrap().lanes[Lane::ReliableBulk.index()].queued_messages,
        1
    );
    for packet in withheld {
        slow.client
            .driver
            .inner_mut()
            .receive_datagram(HOST, &packet.payload, START);
    }
    for event in poll(&mut slow.client, START) {
        let TransportEvent::Message(m) = event else {
            panic!("unexpected event {event:?}")
        };
        assert!(slow.client.receive_chunk(&m).unwrap().is_none());
    }
    assert_eq!(slow.client.bulk_in_flight_bytes(None), snapshot.len());
    for packet in slow.client.driver.inner_mut().drain_outbound() {
        s.driver.receive_datagram(slow.addr, &packet.payload, START);
    }
    assert_eq!(
        s.send_next_chunk(slow.remote, &mut chunks),
        Ok(BulkSendStatus::Completed)
    );
    assert_eq!(
        s.send_next_chunk(slow.remote, &mut chunks),
        Ok(BulkSendStatus::UnknownTransfer)
    );
    slow.client
        .disconnect(slow.local(), DisconnectReason::LocalClose(0));
    assert_eq!(slow.client.bulk_in_flight_bytes(None), 0);
}

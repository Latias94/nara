#![cfg(all(feature = "net-udp", not(target_family = "wasm")))]

use super::{Bench, Instant, benchmark, measure_allocs};
use nara_net::{
    drivers::{NaraUdpClient, NaraUdpServer, UdpConfig, UdpPsk, UdpServerKeypair},
    reelback_core::{
        DisconnectReason, Lane, LaneTelemetry, OutboundMessage, PeerId, PollBudget, SendError,
        SessionId, Timestamp, TransportDriver, TransportEvent,
    },
};
use std::{net::Ipv4Addr, time::Duration};

const CLIENTS: usize = 32;
const BURST: usize = 3;
const BYTES: usize = 48;
const KEY: [u8; 32] = [0x35; 32];
type Server = NaraUdpServer<fn(&[u8]) -> Result<PeerId, u16>>;

fn authenticate(ticket: &[u8]) -> Result<PeerId, u16> {
    match ticket {
        &[id] if (1..=CLIENTS).contains(&usize::from(id)) => Ok(PeerId(u32::from(id))),
        _ => Err(401),
    }
}

fn config() -> UdpConfig {
    let mut cfg = UdpConfig {
        max_sessions: CLIENTS,
        max_pending_per_ip: CLIENTS,
        ..Default::default()
    };
    cfg.reliable.max_queued_messages = BURST;
    cfg.reliable.delayed_ack_us = 0;
    cfg
}

fn until(now: &mut Timestamp, mut done: impl FnMut(Timestamp) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        *now = now.saturating_add_micros(1_000);
        if done(*now) {
            break;
        }
        assert!(Instant::now() < deadline, "UDP loopback did not settle");
        std::thread::yield_now();
    }
}

fn poll<'a>(
    driver: &mut impl TransportDriver,
    now: Timestamp,
    events: &'a mut Vec<TransportEvent>,
) -> std::vec::Drain<'a, TransportEvent> {
    let outcome = driver.poll(now, events, PollBudget::default());
    assert_eq!(outcome.blocked_event_min_bytes, None);
    events.drain(..)
}

fn ordered(driver: &impl TransportDriver, id: SessionId, now: Timestamp) -> LaneTelemetry {
    driver.telemetry(id, now).unwrap().lanes[Lane::ReliableOrdered.index()]
}

fn payload(index: usize, sequence: usize) -> [u8; BYTES] {
    let mut bytes = [sequence as u8; BYTES];
    bytes[0] = index as u8;
    bytes
}

struct Peer {
    client: NaraUdpClient,
    remote: Option<SessionId>,
    ready: bool,
}

impl Peer {
    fn remote(&self) -> SessionId {
        self.remote.expect("authenticated peer")
    }
}

fn connect(hub: &mut Server, now: &mut Timestamp, events: &mut Vec<TransportEvent>) -> Vec<Peer> {
    let addr = hub.local_addr().unwrap();
    let mut peers: Vec<_> = (1..=CLIENTS)
        .map(|id| Peer {
            client: NaraUdpClient::connect(
                addr,
                hub.public_key(),
                UdpPsk::new(KEY),
                vec![id as u8],
                config(),
                *now,
                Default::default(),
            )
            .unwrap(),
            remote: None,
            ready: false,
        })
        .collect();
    until(now, |t| {
        for event in poll(hub, t, events) {
            match event {
                TransportEvent::Connected {
                    session,
                    peer_id: Some(PeerId(id)),
                    capabilities,
                    ..
                } => {
                    assert!(capabilities.encrypted);
                    assert!(peers[id as usize - 1].remote.replace(session).is_none());
                }
                other => panic!("server handshake {other:?}"),
            }
        }
        for peer in &mut peers {
            for event in poll(&mut peer.client, t, events) {
                let TransportEvent::Connected {
                    session,
                    capabilities,
                    ..
                } = event
                else {
                    panic!("client handshake {event:?}");
                };
                assert_eq!(session, peer.client.session_id());
                assert!(capabilities.encrypted && !peer.ready);
                peer.ready = true;
            }
        }
        peers.iter().all(|p| p.ready && p.remote.is_some())
    });
    assert_eq!(hub.active_sessions(), CLIENTS);
    peers
}

fn exchange(
    hub: &mut Server,
    peers: &mut [Peer],
    now: &mut Timestamp,
    events: &mut Vec<TransportEvent>,
) {
    for (i, peer) in peers.iter_mut().enumerate() {
        let id = peer.client.session_id();
        for seq in 0..BURST {
            peer.client
                .try_send(
                    id,
                    OutboundMessage::reliable_ordered(payload(i, seq).to_vec()),
                    *now,
                )
                .unwrap();
        }
        peer.client.flush(*now);
    }
    let mut requests = [0; CLIENTS];
    let mut replies = [0; CLIENTS];
    until(now, |t| {
        for event in poll(hub, t, events) {
            let TransportEvent::Message(m) = event else {
                panic!("server exchange {event:?}")
            };
            let i = usize::from(m.payload[0]);
            assert_eq!(m.session, peers[i].remote());
            assert_eq!(m.lane, Lane::ReliableOrdered);
            assert_eq!(m.payload, payload(i, requests[i]));
            requests[i] += 1;
            hub.try_send(m.session, OutboundMessage::reliable_ordered(m.payload), t)
                .unwrap();
        }
        hub.flush(t);
        for (i, peer) in peers.iter_mut().enumerate() {
            for event in poll(&mut peer.client, t, events) {
                let TransportEvent::Message(m) = event else {
                    panic!("client exchange {event:?}")
                };
                assert_eq!(m.session, peer.client.session_id());
                assert_eq!(m.lane, Lane::ReliableOrdered);
                assert_eq!(m.payload, payload(i, replies[i]));
                replies[i] += 1;
            }
        }
        replies == [BURST; CLIENTS]
            && peers.iter().all(|p| {
                ordered(hub, p.remote(), t).queued_messages == 0
                    && ordered(&p.client, p.client.session_id(), t).queued_messages == 0
            })
    });
    assert_eq!(requests, [BURST; CLIENTS]);
    assert_eq!(hub.active_sessions(), CLIENTS);
}

fn stall_one_peer(
    hub: &mut Server,
    peers: &mut [Peer],
    now: &mut Timestamp,
    events: &mut Vec<TransportEvent>,
) {
    let slow = peers[0].remote();
    let before = hub.backpressure_count();
    let previous_retries = ordered(hub, slow, *now).software_retransmits;
    for seq in 0..BURST {
        hub.try_send(
            slow,
            OutboundMessage::reliable_ordered(payload(0, seq).to_vec()),
            *now,
        )
        .unwrap();
    }
    let rejected = hub
        .try_send(
            slow,
            OutboundMessage::reliable_ordered(payload(0, BURST).to_vec()),
            *now,
        )
        .unwrap_err();
    assert_eq!(rejected.error, SendError::WouldBlock);
    assert_eq!(hub.backpressure_count(), before + 1);
    for (i, p) in peers.iter().enumerate().skip(1) {
        hub.try_send(
            p.remote(),
            OutboundMessage::reliable_ordered(payload(i, 0).to_vec()),
            *now,
        )
        .unwrap();
    }
    hub.flush(*now);
    // Withhold the first client's poll, including its ACKs, until every other
    // session has made progress. Drive timers without sleeping the test thread.
    let mut received = [0; CLIENTS];
    until(now, |t| {
        assert!(poll(hub, t, events).next().is_none());
        for (i, p) in peers.iter_mut().enumerate().skip(1) {
            for event in poll(&mut p.client, t, events) {
                let TransportEvent::Message(m) = event else {
                    panic!("healthy peer {event:?}")
                };
                assert_eq!(m.payload, payload(i, 0));
                received[i] += 1;
            }
        }
        received[1..] == [1; CLIENTS - 1]
            && peers[1..]
                .iter()
                .all(|p| ordered(hub, p.remote(), t).queued_messages == 0)
    });
    assert_eq!(ordered(hub, slow, *now).queued_messages, BURST);
    *now = now.saturating_add_micros(config().reliable.max_rto_us);
    hub.flush(*now);
    assert!(ordered(hub, slow, *now).software_retransmits > previous_retries);
    let mut retry = Some(rejected.message);
    until(now, |t| {
        for event in poll(&mut peers[0].client, t, events) {
            let TransportEvent::Message(m) = event else {
                panic!("recovering peer {event:?}")
            };
            assert_eq!(m.payload, payload(0, received[0]));
            received[0] += 1;
        }
        assert!(poll(hub, t, events).next().is_none());
        if ordered(hub, slow, t).queued_messages == 0
            && let Some(message) = retry.take()
        {
            hub.try_send(slow, message, t).unwrap();
        }
        received[0] == BURST + 1 && ordered(hub, slow, t).queued_messages == 0
    });
}

#[test]
fn udp() {
    benchmark(workload);
}

fn workload(bench: &mut Bench) {
    let mut now = Timestamp::ZERO;
    let mut hub = Server::bind(
        (Ipv4Addr::LOCALHOST, 0),
        UdpServerKeypair::generate().unwrap(),
        UdpPsk::new(KEY),
        authenticate,
        config(),
        now,
        Default::default(),
    )
    .unwrap();
    let mut events = Vec::with_capacity(CLIENTS * BURST);
    let mut run = |measure: Option<&mut Bench>| {
        let mut peers = connect(&mut hub, &mut now, &mut events);
        for _ in 0..2 {
            exchange(&mut hub, &mut peers, &mut now, &mut events);
        }
        if let Some(bench) = measure {
            const TICKS: usize = 5;
            // Windows loopback measured 32 allocations and 15,040 bytes per
            // client/round. Allow for extra polls when datagrams arrive late.
            let mut round = || exchange(&mut hub, &mut peers, &mut now, &mut events);
            if bench.timing {
                round();
            } else {
                let sample = measure_allocs(&mut round);
                assert!(sample.alloc_bytes <= CLIENTS * 24 * 1024, "{sample:?}");
                assert_eq!(sample.live_bytes_delta, 0);
            }
            bench.steady("udp", TICKS, TICKS * CLIENTS * 48, 0, round);
            bench.counters(&[("clients", CLIENTS), ("echoes_per_tick", CLIENTS * BURST)]);
        }
        stall_one_peer(&mut hub, &mut peers, &mut now, &mut events);
        // Reclaim all slots while they still have reliable data outstanding.
        for p in &peers {
            hub.try_send(
                p.remote(),
                OutboundMessage::reliable_ordered(vec![4; BYTES]),
                now,
            )
            .unwrap();
        }
        hub.flush(now);
        for p in &peers {
            assert_eq!(ordered(&hub, p.remote(), now).unacked_bytes, Some(BYTES));
            hub.disconnect(p.remote(), DisconnectReason::LocalClose(1));
            assert!(hub.telemetry(p.remote(), now).is_none());
        }
        assert_eq!(hub.active_sessions(), 0);
        assert_eq!(hub.bulk_in_flight_bytes(None), 0);
        let mut retired = 0;
        for event in poll(&mut hub, now, &mut events) {
            assert!(matches!(
                event,
                TransportEvent::Disconnected {
                    reason: DisconnectReason::LocalClose(1),
                    ..
                }
            ));
            retired += 1;
        }
        assert_eq!(retired, CLIENTS);
    };
    run(Some(bench));
    bench.soak("udp", 3, || run(None));
}

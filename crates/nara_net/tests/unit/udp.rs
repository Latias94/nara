use super::*;
use NetChannel::{ReliableOrdered, UnreliableSequenced};
const LOCAL: &str = "127.0.0.1:0";
fn packet(channel: NetChannel, value: u8) -> TransportPacket {
    TransportPacket {
        channel,
        bytes: vec![value],
    }
}

fn until(mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "UDP loopback deadline exceeded");
        std::thread::yield_now();
    }
}

fn raw_pair(config: UdpConfig) -> (UdpSocket, UdpPeerTransport) {
    let raw = UdpSocket::bind(LOCAL).unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let peer = UdpPeerTransport::bind(LOCAL, raw.local_addr().unwrap(), config).unwrap();
    raw.connect(peer.local_addr().unwrap()).unwrap();
    (raw, peer)
}

fn data(kind: u8, seq: u32) -> Vec<u8> {
    Datagram {
        kind,
        seq,
        ack: 0,
        ack_bits: 0,
        payload: &[seq as u8],
    }
    .encode()
}

#[test]
fn missing_first_packet_retransmits_and_selective_acks_retire_the_rest() {
    let config = UdpConfig {
        max_unacked_packets: 3,
        retransmit_interval: Duration::from_secs(60),
        ..Default::default()
    };
    let receiver = UdpSocket::bind(LOCAL).unwrap();
    receiver
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut a = UdpPeerTransport::bind(LOCAL, receiver.local_addr().unwrap(), config).unwrap();
    for i in 1..=3 {
        a.send(packet(ReliableOrdered, i)).unwrap();
    }
    assert!(matches!(
        a.send(packet(ReliableOrdered, 4)),
        Err(NetError::BudgetExceeded { .. })
    ));
    let mut buf = [0; 64];
    let (n, _) = receiver.recv_from(&mut buf).unwrap();
    assert_eq!(Datagram::parse(&buf[..n], 1).unwrap().seq, 1);
    let mut b = UdpPeerTransport::from_socket(receiver, a.local_addr().unwrap(), config).unwrap();
    until(|| {
        assert!(b.recv().is_none());
        a.poll().unwrap();
        a.link.unacked.len() == 1
    });
    assert_eq!(b.link.ack_bits(), 0b110);
    assert!(a.stats().rtt_ms_ema.is_some());
    let due = a.link.unacked[&1].sent + config.retransmit_interval;
    a.link
        .flush(&a.endpoint.socket, due - Duration::from_nanos(1))
        .unwrap();
    assert_eq!(a.stats().retransmits, 0);
    a.link.flush(&a.endpoint.socket, due).unwrap();
    assert_eq!(a.stats().retransmits, 1);
    for i in 1..=3 {
        until(|| {
            b.recv().is_some_and(|p| {
                assert_eq!(p, packet(ReliableOrdered, i));
                true
            })
        });
    }
    until(|| {
        a.poll().unwrap();
        a.link.unacked.is_empty()
    });
    // An ACK lost on the return path must be repeated without redelivery.
    a.endpoint
        .socket
        .send_to(&data(RELIABLE, 1), b.local_addr().unwrap())
        .unwrap();
    let sent = b.stats().packets_sent;
    until(|| {
        assert!(b.recv().is_none());
        b.stats().packets_sent > sent
    });
    assert_eq!(b.stats().dropped_stale, 1);
}

#[test]
fn sequenced_ignores_stale_duplicates_and_other_addresses() {
    let (raw, mut peer) = raw_pair(UdpConfig::default());
    UdpSocket::bind(LOCAL)
        .unwrap()
        .send_to(&data(SEQUENCED, 99), peer.local_addr().unwrap())
        .unwrap();
    for seq in [4, 4, 2, 5] {
        raw.send(&data(SEQUENCED, seq)).unwrap();
    }
    until(|| {
        peer.poll().unwrap();
        peer.stats().packets_received == 4
    });
    assert_eq!(peer.recv(), Some(packet(UnreliableSequenced, 4)));
    assert_eq!(peer.recv(), Some(packet(UnreliableSequenced, 5)));
    assert!(peer.recv().is_none());
    assert_eq!(peer.stats().dropped_stale, 2);
}

#[test]
fn malformed_headers_truncation_and_oversize_are_rejected() {
    let (raw, mut peer) = raw_pair(UdpConfig {
        max_payload_bytes: 1,
        ..Default::default()
    });
    let good = data(RELIABLE, 1);
    let mut bad = vec![
        vec![],
        good[..HEADER - 1].to_vec(),
        good[..HEADER].to_vec(),
        [good.clone(), vec![0; 2000]].concat(),
    ];
    for offset in [0, 4, 5, 18] {
        let mut bytes = good.clone();
        bytes[offset] = 99;
        bad.push(bytes);
    }
    bad.push(data(ACK_ONLY, 1));
    let mut large = good.clone();
    large.push(1);
    large[18] = 2;
    bad.push(large);
    for bytes in &bad {
        raw.send(bytes).unwrap();
    }
    until(|| {
        assert!(peer.recv().is_none());
        peer.stats().dropped_malformed == bad.len() as u64
    });
    assert!(matches!(
        peer.send(TransportPacket {
            channel: ReliableOrdered,
            bytes: vec![1, 2]
        }),
        Err(NetError::BudgetExceeded { .. })
    ));
    raw.send(&good).unwrap();
    until(|| peer.recv() == Some(packet(ReliableOrdered, 1)));
}

#[test]
fn reliable_queue_pressure_never_acks_discarded_payloads_and_sequence_wraps() {
    let (raw, mut peer) = raw_pair(UdpConfig {
        max_recv_queue: 1,
        ..Default::default()
    });
    peer.link.reliable_received = u32::MAX - 1;
    for seq in [u32::MAX, 0] {
        raw.send(&data(RELIABLE, seq)).unwrap();
    }
    until(|| {
        peer.poll().unwrap();
        peer.stats().packets_received == 2
    });
    assert_eq!(peer.link.reliable_received, u32::MAX);
    assert_eq!(peer.recv(), Some(packet(ReliableOrdered, 255)));
    raw.send(&data(RELIABLE, 0)).unwrap();
    until(|| peer.recv() == Some(packet(ReliableOrdered, 0)));
}

#[test]
fn hub_isolates_peers_caps_admission_and_evicts_only_idle_links() {
    let config = UdpConfig {
        max_peers: 2,
        ..Default::default()
    };
    let mut hub = UdpServerHub::bind(LOCAL, config).unwrap();
    let server = hub.local_addr().unwrap();
    let client = || UdpPeerTransport::bind(LOCAL, server, config).unwrap();
    let (mut a, mut b, mut c) = (client(), client(), client());
    let (addr_a, addr_b, addr_c) = (
        a.local_addr().unwrap(),
        b.local_addr().unwrap(),
        c.local_addr().unwrap(),
    );
    c.endpoint.socket.send_to(b"bad", server).unwrap();
    a.send(packet(ReliableOrdered, 1)).unwrap();
    b.send(packet(ReliableOrdered, 2)).unwrap();
    until(|| {
        hub.poll().unwrap();
        hub.connected_peers().len() == 2
    });
    c.send(packet(UnreliableSequenced, 3)).unwrap();
    b.send(packet(UnreliableSequenced, 4)).unwrap();
    until(|| {
        hub.poll().unwrap();
        hub.peer_stats(addr_b).unwrap().packets_received == 2
    });
    assert!(hub.peer_stats(addr_c).is_none());
    assert!(hub.send_to(addr_c, packet(ReliableOrdered, 5)).is_err());
    let mut received = Vec::new();
    while let Some((peer, p)) = hub.recv() {
        received.push(p.bytes[0]);
        hub.send_to(peer, p).unwrap();
    }
    received.sort_unstable();
    assert_eq!(received, [1, 2, 4]);
    until(|| a.recv() == Some(packet(ReliableOrdered, 1)));
    until(|| b.recv() == Some(packet(ReliableOrdered, 2)));
    until(|| b.recv() == Some(packet(UnreliableSequenced, 4)));
    until(|| {
        hub.poll().unwrap();
        hub.links.values().all(|l| l.unacked.is_empty())
    });
    hub.links.get_mut(&addr_a).unwrap().last_seen -= config.peer_timeout;
    assert_eq!(hub.evict_idle_peers(), 1);
    assert_eq!(hub.connected_peers().collect::<Vec<_>>(), [addr_b]);
    c.send(packet(UnreliableSequenced, 6)).unwrap();
    until(|| {
        hub.poll().unwrap();
        hub.recv() == Some((addr_c, packet(UnreliableSequenced, 6)))
    });
}

#[test]
fn udp_advertises_its_configured_payload_budget() {
    for limit in [1200, 512] {
        let (_, peer) = raw_pair(UdpConfig {
            max_payload_bytes: limit,
            ..Default::default()
        });
        assert_eq!(peer.max_packet_bytes(), limit);
    }
}

#[test]
fn stalled_peer_keeps_pending_ack_without_starving_healthy_peer() {
    let mut hub = UdpServerHub::bind(LOCAL, UdpConfig::default()).unwrap();
    let sockets = [(); 2].map(|_| UdpSocket::bind(LOCAL).unwrap());
    for socket in &sockets {
        let addr = socket.local_addr().unwrap();
        hub.links
            .insert(addr, PeerLinkState::new(addr, UdpConfig::default()));
    }
    let blocked = hub.connected_peers().next().unwrap();
    for error in [io::ErrorKind::WouldBlock, io::ErrorKind::HostUnreachable] {
        for link in hub.links.values_mut() {
            link.ack_due = true;
        }
        UdpServerHub::flush_peers(hub.links.values_mut(), |link| {
            if link.peer == blocked {
                return Err(error.into());
            }
            link.flush(&hub.endpoint.socket, Instant::now())
        })
        .unwrap();
        for link in hub.links.values() {
            assert_eq!(link.ack_due, link.peer == blocked);
        }
        hub.poll().unwrap();
        assert!(hub.links.values().all(|link| !link.ack_due));
    }
}

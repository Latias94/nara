use super::*;
use nara_net::prelude::*;
use std::{
    net::{Ipv4Addr, UdpSocket},
    time::Duration,
};

const LOCAL: (Ipv4Addr, u16) = (Ipv4Addr::LOCALHOST, 0);

fn until(mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "loopback did not settle");
        std::thread::yield_now();
    }
}

fn packet(i: u8) -> TransportPacket {
    TransportPacket {
        channel: NetChannel::ReliableOrdered,
        bytes: vec![i; 48],
    }
}

fn exchange(hub: &mut UdpServerHub, clients: &mut [UdpPeerTransport]) {
    for client in clients {
        let addr = client.local_addr().unwrap();
        for i in 0..3 {
            client.send(packet(i)).unwrap();
        }
        let mut next = 0;
        until(|| {
            hub.poll().unwrap();
            while let Some((from, p)) = hub.recv() {
                assert_eq!(from, addr);
                assert_eq!(p.bytes, [next; 48]);
                hub.send_to(from, p).unwrap();
                next += 1;
            }
            next == 3
        });
        let mut next = 0;
        until(|| {
            while let Some(p) = client.recv() {
                assert_eq!(p.bytes, [next; 48]);
                next += 1;
            }
            hub.poll().unwrap();
            next == 3
                && hub.peer_stats(addr).unwrap().pending_reliable == 0
                && client.stats().pending_reliable == 0
        });
    }
    assert_eq!(hub.connected_peers().len(), 32);
}

#[test]
fn udp() {
    benchmark(workload);
}

fn workload(bench: &mut Bench) {
    let config = UdpConfig {
        peer_timeout: Duration::ZERO,
        max_peers: 32,
        retransmit_interval: Duration::from_millis(500),
        ..Default::default()
    };
    let mut hub = UdpServerHub::bind(LOCAL, config).unwrap();
    let addr = hub.local_addr().unwrap();
    let mut run = |measure: Option<&mut Bench>| {
        let socket = UdpSocket::bind(LOCAL).unwrap();
        let mut clients =
            vec![UdpPeerTransport::from_socket(socket.try_clone().unwrap(), addr, config).unwrap()];
        clients.extend((1..32).map(|_| UdpPeerTransport::bind(LOCAL, addr, config).unwrap()));
        exchange(&mut hub, &mut clients);
        exchange(&mut hub, &mut clients);
        let check_retransmit = measure.as_ref().is_some_and(|b| !b.timing);
        if let Some(bench) = measure {
            // One sender and two receiving payloads per echoed packet.
            bench.steady("udp", 5, 5 * 32 * 3 * 3, 0, || {
                exchange(&mut hub, &mut clients)
            });
        }
        if check_retransmit {
            let peer = socket.local_addr().unwrap();
            let client = &mut clients[0];
            // Consume the first datagram before the transport can see it.
            hub.send_to(peer, packet(1)).unwrap();
            let mut buf = [0; 128];
            until(|| match socket.recv(&mut buf) {
                Ok(n) => {
                    assert_eq!(&buf[n - 48..n], &[1; 48]);
                    true
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => false,
                Err(e) => panic!("{e}"),
            });
            for i in 2..=3 {
                hub.send_to(peer, packet(i)).unwrap();
            }
            until(|| {
                assert!(client.recv().is_none());
                hub.poll().unwrap();
                hub.peer_stats(peer).unwrap().pending_reliable == 1
            });
            std::thread::sleep(config.retransmit_interval);
            for i in 1..=3 {
                until(|| {
                    hub.poll().unwrap();
                    client.recv().is_some_and(|p| {
                        assert_eq!(p.bytes, [i; 48]);
                        true
                    })
                });
            }
            until(|| {
                hub.poll().unwrap();
                hub.peer_stats(peer).unwrap().pending_reliable == 0
            });
            assert_eq!(hub.peer_stats(peer).unwrap().retransmits, 1);
        }
        for client in &clients {
            let peer = client.local_addr().unwrap();
            assert_eq!(client.stats().pending_reliable, 0);
            assert_eq!(hub.peer_stats(peer).unwrap().pending_reliable, 0);
        }
        // Retire links with real outstanding data, before the clients acknowledge it.
        for client in &clients {
            let peer = client.local_addr().unwrap();
            hub.send_to(peer, packet(4)).unwrap();
            assert_eq!(hub.peer_stats(peer).unwrap().pending_reliable, 1);
        }
        assert_eq!(hub.evict_idle_peers(), 32);
        for client in &clients {
            assert!(hub.peer_stats(client.local_addr().unwrap()).is_none());
        }
        assert_eq!(hub.connected_peers().len(), 0);
        assert!(hub.recv().is_none());
    };
    run(Some(bench));
    bench.soak("udp", 3, || run(None));
}

use nara_net::{drivers::*, reelback_core::*};
use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::runtime::Handle;

fn auth(ticket: &[u8]) -> Result<PeerId, u16> {
    (ticket == b"arena").then_some(PeerId(7)).ok_or(401)
}
fn addr() -> SocketAddr {
    (Ipv4Addr::LOCALHOST, 0).into()
}
#[cfg(feature = "ws")]
fn ws(ticket: &[u8]) -> (FramedEndpoint<impl TransportDriver>, NaraWsClient) {
    let rt = Handle::current();
    let cfg = WebSocketConfig {
        per_lane_queue_capacity: 4,
        ..WebSocketConfig::wan_fallback()
    };
    let server = NaraWsServer::bind(addr(), auth, cfg, &rt, Default::default()).unwrap();
    let client = NaraWsClient::connect(
        format!("ws://{}/", server.local_addr()),
        ticket.to_vec(),
        cfg,
        &rt,
        Default::default(),
    )
    .unwrap();
    (server, client)
}
#[cfg(feature = "webtransport")]
fn wt(bad_pin: bool) -> (FramedEndpoint<impl TransportDriver>, NaraWebTransportClient) {
    let rt = Handle::current();
    let identity = SelfSignedIdentity::build_dev_lan(["localhost", "127.0.0.1"], 12).unwrap();
    let cfg = WebTransportConfig {
        bulk_stream_pool_size: 4,
        ..Default::default()
    };
    let server =
        NaraWebTransportServer::bind(addr(), &identity, auth, cfg, &rt, Default::default())
            .unwrap();
    let mut pin = server.cert_sha256();
    assert_eq!(pin, identity.cert_sha256());
    if bad_pin {
        pin[0] ^= 1;
    }
    let client = NaraWebTransportClient::connect(
        format!("https://{}/", server.local_addr()),
        ClientTlsConfig::ServerCertificateHashes(vec![pin]),
        b"arena".to_vec(),
        cfg,
        &rt,
        Default::default(),
    )
    .unwrap();
    (server, client)
}
fn pump(d: &mut impl TransportDriver, now: Timestamp) -> Vec<TransportEvent> {
    let mut events = vec![];
    let _ = d.poll(now, &mut events, Default::default());
    d.flush(now);
    events
}
fn time(start: Instant) -> Timestamp {
    assert!(
        start.elapsed() < Duration::from_secs(15),
        "loopback timed out"
    );
    Timestamp(start.elapsed().as_micros() as u64)
}
async fn rejected(
    (mut server, mut client): (impl TransportDriver, impl TransportDriver),
) -> DisconnectReason {
    let start = Instant::now();
    loop {
        let now = time(start);
        for e in pump(&mut server, now) {
            assert!(!matches!(e, TransportEvent::Connected { .. }));
        }
        for e in pump(&mut client, now) {
            assert!(!matches!(e, TransportEvent::Connected { .. }));
            if let TransportEvent::Disconnected { reason, .. } = e {
                return reason;
            }
        }
        tokio::task::yield_now().await;
    }
}
async fn exchange(
    (mut server, mut client): (
        FramedEndpoint<impl TransportDriver>,
        FramedEndpoint<impl TransportDriver>,
    ),
    pressure: bool,
    reorder: bool,
) {
    let data: Arc<[u8]> = (0..if pressure { 2_100_000 } else { 370_000 })
        .map(|i| (i % 251) as u8)
        .collect();
    let anchor = BulkAnchor {
        transfer_id: 1,
        basis: Default::default(),
        frame: BeforeFrame(7),
    };
    let start = Instant::now();
    let mut session = None;
    let mut held = None;
    let mut inverted = false;
    let mut authenticated = false;
    let mut inputs = 0;
    let mut sent = 0;
    let mut bulk_complete = false;
    let mut ordered = false;
    let mut done = false;
    loop {
        let now = time(start);
        for e in pump(&mut client, now) {
            match e {
                TransportEvent::Connected { session: id, .. } => {
                    session = Some(id);
                    client.queue_bulk(id, anchor, data.clone()).unwrap();
                    client
                        .try_send(
                            id,
                            OutboundMessage::reliable_ordered(b"control".to_vec()),
                            now,
                        )
                        .unwrap();
                }
                TransportEvent::Disconnected { reason, .. } => panic!("{reason:?}"),
                _ => {}
            }
        }
        if let Some(id) = session {
            for _ in 0..if pressure { 8 } else { 1 } {
                if bulk_complete {
                    break;
                }
                match client.send_queued_chunk(id, 1) {
                    Ok(BulkSendStatus::Sent) => {}
                    Ok(BulkSendStatus::Completed) => bulk_complete = true,
                    Err(SendError::WouldBlock) => break,
                    other => panic!("{other:?}"),
                }
            }
            if sent < if pressure { 16 } else { 1 } {
                match client.try_send(id, OutboundMessage::fast_input(vec![sent], None), now) {
                    Ok(()) => sent += 1,
                    Err(e) => assert_eq!(e.error, SendError::WouldBlock),
                }
            }
            client.flush(now);
        }
        for e in pump(&mut server, now) {
            match e {
                TransportEvent::Connected { peer_id, .. } => {
                    assert_eq!(peer_id, Some(PeerId(7)));
                    authenticated = true;
                }
                TransportEvent::Disconnected { reason, .. } => panic!("{reason:?}"),
                TransportEvent::Message(m) => match m.lane {
                    lane @ (Lane::UnreliableLatest
                    | Lane::ReliableUnordered
                    | Lane::ReliableOrderedGameplay) => panic!("unexpected lane {lane:?}"),
                    Lane::ReliableOrdered => {
                        assert_eq!(m.payload, b"control");
                        ordered = true;
                    }
                    Lane::UnreliableFast => {
                        assert_eq!(m.payload, [inputs]);
                        inputs += 1;
                    }
                    Lane::ReliableBulk => {
                        // Defer the first actual stream message to force an inversion even on localhost.
                        if reorder && !inverted && held.is_none() {
                            held = Some(m);
                            continue;
                        }
                        let mut result = server.receive_chunk(&m).unwrap();
                        if let Some(first) = held.take() {
                            inverted = true;
                            assert!(result.is_none());
                            result = server.receive_chunk(&first).unwrap();
                        }
                        if let Some(snapshot) = result {
                            if pressure {
                                assert!(inputs >= 2, "fast lane starved");
                            }
                            assert_eq!(snapshot.anchor, anchor);
                            assert_eq!(snapshot.bytes, data.as_ref());
                            done = true;
                        }
                    }
                },
                _ => {}
            }
        }
        if authenticated && ordered && inputs > 0 && done {
            return;
        }
        tokio::task::yield_now().await;
    }
}
#[cfg(feature = "ws")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wss_accepts_configuration_and_sends_tls_client_hello() {
    use std::io::Read;
    let listener = std::net::TcpListener::bind(addr()).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut client = NaraWsClient::connect(
        format!("wss://{}/", listener.local_addr().unwrap()),
        b"arena".to_vec(),
        WebSocketConfig::wan_fallback(),
        &Handle::current(),
        Default::default(),
    )
    .expect("WSS configuration must be accepted with bundled trust roots");
    let start = Instant::now();
    let mut stream = loop {
        pump(&mut client, time(start));
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => tokio::task::yield_now().await,
            Err(e) => panic!("loopback accept failed: {e}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut header = [0; 5];
    stream.read_exact(&mut header).unwrap();
    assert_eq!(&header[..2], &[22, 3], "expected a TLS handshake record");
    let mut record = vec![0; u16::from_be_bytes([header[3], header[4]]) as usize];
    stream.read_exact(&mut record).unwrap();
    assert_eq!(record[0], 1, "expected ClientHello");
    assert_eq!(
        u32::from_be_bytes([0, record[1], record[2], record[3]]) as usize,
        record.len() - 4
    );
}
#[cfg(feature = "ws")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_authenticated_loopback_three_lanes() {
    exchange(ws(b"arena"), false, false).await;
}
#[cfg(feature = "ws")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_rejected_auth_never_enters_room() {
    assert_eq!(
        rejected(ws(b"bad")).await,
        DisconnectReason::AuthRejected(AuthRejectReason::Custom(401))
    );
}
#[cfg(feature = "ws")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_bulk_pressure_preserves_input_progress() {
    exchange(ws(b"arena"), true, false).await;
}
#[cfg(feature = "webtransport")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wt_authenticated_loopback_three_lanes() {
    exchange(wt(false), false, false).await;
}
#[cfg(feature = "webtransport")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wt_certificate_pin_mismatch_rejected() {
    assert!(matches!(
        rejected(wt(true)).await,
        DisconnectReason::TransportFault(_)
    ));
}
#[cfg(feature = "webtransport")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wt_bulk_reassembly_survives_stream_reordering() {
    exchange(wt(false), false, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn framed_disconnect_releases_all_reservations() {
    #[cfg(feature = "ws")]
    let (mut s, mut c) = ws(b"arena");
    #[cfg(not(feature = "ws"))]
    let (mut s, mut c) = wt(false);
    fn partial<D: TransportDriver>(
        driver: &mut FramedEndpoint<D>,
        data: &Arc<[u8]>,
        now: Timestamp,
    ) -> bool {
        for event in pump(driver, now) {
            match event {
                TransportEvent::Connected { session, .. } => {
                    let anchor = BulkAnchor {
                        transfer_id: 1,
                        basis: Default::default(),
                        frame: BeforeFrame(1),
                    };
                    driver.queue_bulk(session, anchor, data.clone()).unwrap();
                    assert_eq!(
                        driver.send_queued_chunk(session, 1),
                        Ok(BulkSendStatus::Sent)
                    );
                    driver.flush(now);
                }
                TransportEvent::Message(m) => assert!(driver.receive_chunk(&m).unwrap().is_none()),
                TransportEvent::Disconnected { .. } => return true,
                _ => {}
            }
        }
        false
    }
    let data: Arc<[u8]> = vec![5; 400_000].into();
    let start = Instant::now();
    let mut closing = false;
    loop {
        let now = time(start);
        partial(&mut c, &data, now);
        if partial(&mut s, &data, now) {
            assert!(closing);
            assert_eq!(s.bulk_in_flight_bytes(None) + s.queued_bulk_bytes(None), 0);
            assert_eq!(Arc::strong_count(&data), 1);
            return;
        }
        if !closing && c.bulk_in_flight_bytes(None) > 0 && s.bulk_in_flight_bytes(None) > 0 {
            assert_eq!(Arc::strong_count(&data), 3);
            c.disconnect(c.session_id(), DisconnectReason::LocalClose(1));
            assert_eq!(c.bulk_in_flight_bytes(None) + c.queued_bulk_bytes(None), 0);
            closing = true;
        }
        tokio::task::yield_now().await;
    }
}

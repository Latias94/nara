use nara_net::{drivers::*, reelback_core::*};
use std::sync::Arc;

fn anchor(id: u64) -> BulkAnchor {
    BulkAnchor {
        transfer_id: id,
        basis: ChecksumBasis {
            token: 2,
            origin_frame: BeforeFrame(3),
        },
        frame: BeforeFrame(4),
    }
}
fn path() -> PayloadLimits {
    PayloadLimits {
        max_reliable_message: 86,
        ..Default::default()
    }
}
fn parts(id: u64) -> Vec<Vec<u8>> {
    ChunkedBulkSender::new(anchor(id), b"abc", path(), Default::default())
        .unwrap()
        .collect()
}
#[test]
fn nbk1_golden_and_owned_parity() {
    let expected = parts(1);
    let mut header = b"NBK1".to_vec();
    for x in [1u64, 2, 3, 4] {
        header.extend(x.to_le_bytes());
    }
    header.extend([3, 0, 0, 0, 2, 0, 0, 0, 2, 0, 0, 0]);
    let digest = blake3::hash(&[header.as_slice(), b"abc"].concat());
    header.extend(digest.as_bytes());
    assert_eq!(
        expected,
        [
            [header.as_slice(), &[0, 0, 0, 0], b"ab"].concat(),
            [header.as_slice(), &[1, 0, 0, 0], b"c"].concat()
        ]
    );
    assert_eq!(
        OwnedBulkSender::new(
            anchor(1),
            Arc::from(&b"abc"[..]),
            path(),
            Default::default()
        )
        .unwrap()
        .collect::<Vec<_>>(),
        expected
    );
}
#[test]
fn truncation_duplicates_reordering_and_checksum_are_atomic() {
    let mut rx = ChunkedBulkReceiver::new(Default::default());
    let peer = SessionId::new(1, 1);
    let now = Timestamp(1);
    let p = parts(1);
    for len in 0..p[0].len() {
        assert!(rx.receive(peer, now, path(), &p[0][..len]).is_err());
    }
    assert_eq!(rx.in_flight(None), 0);
    for _ in 0..2 {
        assert!(rx.receive(peer, now, path(), &p[1]).unwrap().is_none());
    }
    let mut conflict = p[1].clone();
    conflict[84] ^= 1;
    assert!(rx.receive(peer, now, path(), &conflict).is_err());
    assert_eq!(
        rx.receive(peer, now, path(), &p[0]).unwrap().unwrap().bytes,
        b"abc"
    );
    assert!(rx.receive(peer, now, path(), &p[0]).unwrap().is_none());
    let mut bad = parts(2);
    bad[0][84] ^= 1;
    assert!(rx.receive(peer, now, path(), &bad[0]).unwrap().is_none());
    assert!(rx.receive(peer, now, path(), &bad[1]).is_err());
    assert_eq!(rx.in_flight(None), 0);
}
#[test]
fn quotas_generation_and_timeout_non_resurrection() {
    let limits = BulkTransferLimits {
        transfer_bytes: 3,
        peer_bytes: 3,
        global_bytes: 6,
        timeout_micros: 10,
        max_transfers: 3,
    };
    let mut rx = ChunkedBulkReceiver::new(limits);
    let [a, b, c] = [1, 2, 3].map(|g| SessionId::new(1, g));
    let p = parts(1);
    assert!(ChunkedBulkSender::new(anchor(1), b"abcd", path(), limits).is_err());
    rx.receive(a, Timestamp(0), path(), &p[0]).unwrap();
    assert!(rx.receive(a, Timestamp(1), path(), &parts(2)[0]).is_err());
    rx.receive(b, Timestamp(1), path(), &p[1]).unwrap();
    assert!(rx.receive(c, Timestamp(2), path(), &p[0]).is_err());
    assert_eq!(rx.in_flight(None), 6);
    assert_eq!(rx.expire(Timestamp(10)), vec![(a, 1)]);
    assert_eq!(
        rx.receive(b, Timestamp(10), path(), &p[0])
            .unwrap()
            .unwrap()
            .bytes,
        b"abc"
    );
    for now in [10, 21, 500] {
        for part in &p {
            assert!(
                rx.receive(a, Timestamp(now), path(), part)
                    .unwrap()
                    .is_none()
            );
        }
    }
    assert_eq!(rx.in_flight(None), 0);
}
#[test]
fn delayed_first_chunk_survives_other_sessions_completions() {
    let mut rx = ChunkedBulkReceiver::new(BulkTransferLimits {
        max_transfers: 2,
        ..Default::default()
    });
    let [a, b] = [1, 2].map(|i| SessionId::new(i, 1));
    for (peer, id) in [(a, 2), (b, 1), (b, 2), (a, 1)] {
        let p = parts(id);
        assert!(
            rx.receive(peer, Timestamp(0), path(), &p[0])
                .unwrap()
                .is_none()
        );
        let snapshot = rx
            .receive(peer, Timestamp(0), path(), &p[1])
            .unwrap()
            .unwrap();
        assert_eq!((snapshot.session, snapshot.anchor), (peer, anchor(id)));
        assert_eq!(snapshot.bytes, b"abc");
    }
    for id in 1..=2 {
        assert!(
            rx.receive(a, Timestamp(1), path(), &parts(id)[0])
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(rx.in_flight(None), 0);
}
fn poll(d: &mut impl TransportDriver) -> Vec<TransportEvent> {
    let mut events = vec![];
    let _ = d.poll(Timestamp(0), &mut events, Default::default());
    events
}
#[test]
fn would_block_retries_identical_bytes_and_cancel_releases_arc() {
    let mut server = InMemoryServerDriver::new(
        InMemoryConfig {
            limits: path(),
            max_pending_messages: 1,
            ..Default::default()
        },
        SequentialAuthHook::default(),
    );
    let c = ClientAsDriver::new(server.connect_local_client(vec![]));
    let id = c.session_id();
    let mut c = FramedEndpoint::wrap(
        c,
        BulkTransferLimits {
            peer_bytes: 3,
            ..Default::default()
        },
    );
    poll(&mut server);
    poll(&mut c);
    let bytes: Arc<[u8]> = Arc::from(&b"abc"[..]);
    c.queue_bulk(id, anchor(1), bytes.clone()).unwrap();
    assert!(c.queue_bulk(id, anchor(2), bytes.clone()).is_err());
    assert_eq!(c.send_queued_chunk(id, 1), Ok(BulkSendStatus::Sent));
    for _ in 0..2 {
        assert_eq!(c.send_queued_chunk(id, 1), Err(SendError::WouldBlock));
    }
    let p = parts(1);
    for (i, part) in p.iter().enumerate() {
        if i > 0 {
            assert_eq!(c.send_queued_chunk(id, 1), Ok(BulkSendStatus::Completed));
        }
        assert!(
            matches!(poll(&mut server).as_slice(),[TransportEvent::Message(m)] if m.payload==*part)
        );
    }
    assert_eq!(c.backpressure_count(), 2);
    assert_eq!(c.queued_bulk_bytes(None), 0);
    c.queue_bulk(id, anchor(2), bytes.clone()).unwrap();
    assert!(c.cancel_send(id, 2));
    assert_eq!(Arc::strong_count(&bytes), 1);
    c.queue_bulk(id, anchor(3), bytes.clone()).unwrap();
    let _ = c.poll(
        Timestamp(c.bulk_limits().timeout_micros),
        &mut vec![],
        Default::default(),
    );
    assert_eq!(Arc::strong_count(&bytes), 1);
    assert_eq!(c.send_queued_chunk(id, 3), Ok(BulkSendStatus::Expired));
    assert_eq!(
        c.send_queued_chunk(id, 3),
        Ok(BulkSendStatus::UnknownTransfer)
    );
}

#[test]
fn closed_transfers_release_the_last_slot_without_resurrection() {
    let mut rx = ChunkedBulkReceiver::new(BulkTransferLimits {
        max_transfers: 1,
        timeout_micros: 5,
        ..Default::default()
    });
    let peer = SessionId::new(1, 1);
    let first = parts(1);
    rx.receive(peer, Timestamp(0), path(), &first[0]).unwrap();
    assert!(
        rx.receive(peer, Timestamp(0), path(), &parts(2)[0])
            .is_err()
    );
    assert!(rx.cancel(peer, 1));
    rx.receive(peer, Timestamp(1), path(), &parts(2)[0])
        .unwrap();
    assert_eq!(rx.expire(Timestamp(6)), vec![(peer, 2)]);
    let third = parts(3);
    rx.receive(peer, Timestamp(6), path(), &third[0]).unwrap();
    assert!(
        rx.receive(peer, Timestamp(7), path(), &third[1])
            .unwrap()
            .is_some()
    );
    for id in 1..=3 {
        for p in parts(id) {
            assert!(
                rx.receive(peer, Timestamp(100), path(), &p)
                    .unwrap()
                    .is_none()
            );
        }
    }
    assert_eq!(rx.in_flight(None), 0);
}

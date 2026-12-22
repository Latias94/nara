use std::{
    fs,
    io::{Read as _, Write as _},
    sync::mpsc::{self, RecvTimeoutError},
    thread,
};

use nara_core::{Quat, Vec3};

use super::super::{
    EditorIpcHandshake, EditorIpcHandshakeAck, MAX_PROPOSAL_ID_BYTES, ProposalOpWire,
    ProposalStateWire, SubmitProposalWire,
};
use super::*;

fn bind(root: &Path, boot_epoch: u64) -> ControlTransport {
    ControlTransport::bind(root, root, boot_epoch).unwrap()
}

fn wire(server: &ControlTransport, root: &Path) -> Stream {
    let directory = discovery::open_directory(root, false).unwrap();
    Stream::connect(&directory, server.record(), Instant::now() + AUTH_TIMEOUT).unwrap()
}

fn ping(request_id: u64) -> EditorControlEnvelope {
    EditorControlEnvelope {
        request_id,
        request: EditorControlRequest::Ping,
    }
}

fn send(stream: &mut Stream, value: &impl serde::Serialize) {
    let deadline = Instant::now() + AUTH_TIMEOUT;
    transmit(
        stream,
        &mut FrameWriter::encode(value, AUTH_FRAME_BYTES).unwrap(),
        deadline,
    )
    .unwrap();
}

fn proposal() -> SubmitProposalWire {
    SubmitProposalWire {
        proposal_id: "test proposal".into(),
        document_id: "13299ef7-45b8-46c8-9c5e-0afe10539ae2".parse().unwrap(),
        base_scene_rev: "a".repeat(64),
        expected_entity_revs: Default::default(),
        spatial_read_revs: Default::default(),
        ops: vec![ProposalOpWire::SetTransform {
            entity: "eacc9233-14de-434b-b8ba-96a74e659710".parse().unwrap(),
            translation: Vec3::new(1.0, -2.0, 3.0),
            rotation: Quat::from_rotation_z(0.5),
            scale: Vec3::new(-1.0, 2.0, 0.5),
        }],
        verify_badges: None,
        summary: Some(String::new()),
    }
}

fn submit(request_id: u64, proposal: SubmitProposalWire) -> EditorControlEnvelope {
    EditorControlEnvelope {
        request_id,
        request: EditorControlRequest::SubmitProposal { proposal },
    }
}

fn accept_handshake(server: &ControlTransport) -> Stream {
    let deadline = Instant::now() + AUTH_TIMEOUT;
    let mut stream = loop {
        match server.listener.accept() {
            Ok(stream) => break stream,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline);
                thread::park_timeout(Duration::from_millis(1));
            }
            Err(error) => panic!("accept failed: {error}"),
        }
    };
    let hello: EditorIpcHandshake = receive(&mut stream, AUTH_FRAME_BYTES, deadline).unwrap();
    assert_eq!(hello.protocol_version, 2);
    server.publication.info.verify_handshake(&hello).unwrap();
    stream
}

fn poll_until(server: &mut ControlTransport, condition: impl Fn(&ControlTransport) -> bool) {
    let deadline = Instant::now() + AUTH_TIMEOUT;
    while !condition(server) {
        assert!(
            Instant::now() < deadline,
            "transport did not reach expected state"
        );
        assert!(server.drain().is_empty());
        // The transport advances on explicit polls, including under a native event loop.
        if !condition(server) {
            thread::park_timeout(Duration::from_millis(1));
        }
    }
}

struct PartialNonblocking<'a>(&'a [u8]);

impl io::Read for PartialNonblocking<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.0.is_empty() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let count = buf.len().min(self.0.len());
        buf[..count].copy_from_slice(&self.0[..count]);
        self.0 = &self.0[count..];
        Ok(count)
    }
}

#[test]
fn discovery_is_replaced_atomically_and_old_owner_cannot_remove_it() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let first = bind(root, 40);
    let first_endpoint = first.record().clone();
    let path = discovery_path(root, root).unwrap();
    let directory = discovery::open_directory(root, false).unwrap();
    let mut old_file = directory
        .open_file(path.file_name().unwrap().to_str().unwrap())
        .unwrap();

    assert_eq!(first.discovery_path(), path);
    assert_eq!(
        first_endpoint.workspace_hash,
        workspace_hash(&root.join(".")).unwrap()
    );
    let second = bind(root, 41);
    assert_eq!(second.discovery_path(), path);
    assert_ne!(first_endpoint.owner_nonce, second.record().owner_nonce);
    let mut old_contents = Vec::new();
    old_file.read_to_end(&mut old_contents).unwrap();
    let old_info: Discovery = serde_json::from_slice(&old_contents).unwrap();
    assert_eq!(old_info.endpoint, first_endpoint);
    drop(old_file);
    drop(first);

    let published = discovery::read(&directory, &second.record().workspace_hash).unwrap();
    assert_eq!(&published.endpoint, second.record());
    assert_ne!(
        old_info.client_half_token_hex,
        published.client_half_token_hex
    );
    assert_ne!(
        old_info.server_half_token_hex,
        published.server_half_token_hex
    );
    drop(second);
    assert_eq!(
        fs::metadata(path).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
}

#[test]
fn restart_advances_a_crashed_publishers_epoch_and_rejects_stale_races() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let crashed = bind(root, 41);
    let path = crashed.discovery_path().to_owned();
    let bytes = fs::read(&path).unwrap();
    drop(crashed);
    let directory = discovery::open_directory(root, false).unwrap();
    directory
        .create_file(path.file_name().unwrap().to_str().unwrap())
        .unwrap()
        .write_all(&bytes)
        .unwrap();
    let fresh = ControlTransport::bind_next(root, root).unwrap();
    assert_eq!(fresh.record().boot_epoch, 42);
    assert_eq!(
        ControlTransport::bind(root, root, 41)
            .map(drop)
            .unwrap_err()
            .code,
        EditorIpcErrorCode::Conflict
    );
    assert_eq!(
        DiscoveredEndpoint::discover(root, root).unwrap().record(),
        fresh.record()
    );
    drop(fresh);
    assert_eq!(
        ControlTransport::bind_next(root, root)
            .unwrap()
            .record()
            .boot_epoch,
        43
    );
}

#[test]
fn failed_directory_sync_removes_the_replaced_record_before_unlock() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let old = bind(root, 7);
    let error =
        ControlTransport::bind_publisher(root, root, 8, Publication::publish_with_failed_sync)
            .map(drop)
            .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("injected directory sync failure")
    );
    assert!(!old.discovery_path().exists());
    let replacement = bind(root, 9);
    drop(old);
    assert_eq!(
        DiscoveredEndpoint::discover(root, root).unwrap().record(),
        replacement.record()
    );
}

#[test]
fn older_boot_epoch_cannot_replace_the_published_endpoint() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let newest = bind(root, 41);
    let path = newest.discovery_path();
    let record = fs::read(path).unwrap();

    let error = ControlTransport::bind(root, root, 40)
        .map(drop)
        .unwrap_err();
    assert_eq!(error.code, EditorIpcErrorCode::Conflict);
    assert_eq!(fs::read(path).unwrap(), record);
}

#[test]
fn discovery_rejects_v1_and_publication_respects_its_boot_epoch() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = bind(root, 7);
    let path = server.discovery_path();
    let mut record: Discovery = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(record.endpoint.protocol_version, 2);
    assert_eq!(
        DiscoveredEndpoint::discover(root, root).unwrap().record(),
        &record.endpoint
    );
    record.endpoint.protocol_version = 1;
    let v1_record = serde_json::to_vec(&record).unwrap();
    fs::write(path, &v1_record).unwrap();
    assert_eq!(
        DiscoveredEndpoint::discover(root, root)
            .map(drop)
            .unwrap_err()
            .code,
        EditorIpcErrorCode::ProtocolMismatch
    );
    assert_eq!(
        ControlTransport::bind(root, root, 6)
            .map(drop)
            .unwrap_err()
            .code,
        EditorIpcErrorCode::Conflict
    );
    assert_eq!(fs::read(path).unwrap(), v1_record);
    let newer = bind(root, 8);
    let discovered = DiscoveredEndpoint::discover(root, root).unwrap();
    assert_eq!(discovered.record(), newer.record());
    assert_eq!(discovered.record().protocol_version, 2);
    assert_eq!(discovered.record().boot_epoch, 8);
}

#[test]
fn mixed_publishers_are_isolated_in_every_launch_and_shutdown_order() {
    for v1_first in [false, true] {
        for stop_v1_first in [false, true] {
            let workspace = tempfile::tempdir().unwrap();
            let root = workspace.path();
            let start_v1 = || {
                ControlTransport::bind_publisher(root, root, 99, Publication::publish_v1).unwrap()
            };
            let discover = || DiscoveredEndpoint::discover(root, root);
            let assert_current = |server: &ControlTransport| {
                assert_eq!(discover().unwrap().record(), server.record());
                assert_eq!(server.discovery_path(), discovery_path(root, root).unwrap());
            };
            let (v1, v2) = if v1_first {
                let old = start_v1();
                assert_eq!(
                    discover().map(drop).unwrap_err().code,
                    EditorIpcErrorCode::ProtocolMismatch
                );
                (old, bind(root, 10))
            } else {
                let current = bind(root, 10);
                assert_current(&current);
                (start_v1(), current)
            };
            let hash = workspace_hash(root).unwrap();
            assert_eq!(
                v1.discovery_path().file_name().unwrap(),
                format!("{hash}.json").as_str()
            );
            assert_eq!(
                v2.discovery_path().file_name().unwrap(),
                format!("{hash}.v2.json").as_str()
            );
            let old = fs::read(v1.discovery_path()).unwrap();
            assert_current(&v2);
            assert_eq!(
                ControlTransport::bind(root, root, 9)
                    .map(drop)
                    .unwrap_err()
                    .code,
                EditorIpcErrorCode::Conflict
            );
            assert_current(&v2);
            let newer = bind(root, 11);
            drop(v2);
            assert_current(&newer);
            assert_eq!(fs::read(v1.discovery_path()).unwrap(), old);
            if stop_v1_first {
                drop(v1);
                assert_current(&newer);
                drop(newer);
            } else {
                drop(newer);
                assert_eq!(fs::read(v1.discovery_path()).unwrap(), old);
                assert_eq!(
                    discover().map(drop).unwrap_err().code,
                    EditorIpcErrorCode::ProtocolMismatch
                );
                drop(v1);
            }
            assert_eq!(
                discover().map(drop).unwrap_err().code,
                EditorIpcErrorCode::NotFound
            );
        }
    }
}

#[test]
fn malformed_v2_does_not_fall_back_to_a_legacy_record() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let _v1 = ControlTransport::bind_publisher(root, root, 99, Publication::publish_v1).unwrap();
    let v2 = bind(root, 10);
    fs::write(v2.discovery_path(), b"{").unwrap();
    assert_eq!(
        DiscoveredEndpoint::discover(root, root)
            .map(drop)
            .unwrap_err()
            .code,
        EditorIpcErrorCode::InvalidFrame
    );
}

#[test]
fn client_reuses_connection_and_reply_port_echoes_id() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let mut server = bind(root, 27);
    thread::scope(|scope| {
        let (finished, completion) = mpsc::channel();
        let client = scope.spawn(move || {
            let mut client = EditorControlClient::connect(root, root).unwrap();
            for request_id in [5, 97, 100] {
                let reply = client.request(ping(request_id)).unwrap();
                assert_eq!(reply.request_id, request_id);
                assert_eq!(
                    reply.response,
                    EditorControlResponse::Pong {
                        boot_epoch: 27,
                        protocol_version: EDITOR_IPC_PROTOCOL_VERSION,
                    }
                );
            }
            finished.send(()).unwrap();
        });
        let deadline = Instant::now() + FRAME_TIMEOUT;
        let mut seen = Vec::new();
        loop {
            assert!(Instant::now() < deadline);
            for (envelope, port) in server.drain() {
                assert_eq!(envelope.request, EditorControlRequest::Ping);
                seen.push(envelope.request_id);
                port.send(EditorControlResponse::Pong {
                    boot_epoch: server.record().boot_epoch,
                    protocol_version: EDITOR_IPC_PROTOCOL_VERSION,
                });
            }
            match completion.recv_timeout(Duration::from_millis(1)) {
                Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
        client.join().unwrap();
        assert_eq!(seen, [5, 97, 100]);
    });
}

#[test]
fn rejects_wrong_client_version_identity_and_token_without_replying() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let mut server = bind(root, 3);
    for field in [
        "v1",
        "future version",
        "workspace",
        "owner",
        "epoch",
        "token",
    ] {
        let mut stream = wire(&server, root);
        let mut hello = server.publication.info.handshake();
        match field {
            "v1" => hello.protocol_version = 1,
            "future version" => hello.protocol_version += 1,
            "workspace" => hello.workspace_hash.push('0'),
            "owner" => hello.owner_nonce.clear(),
            "epoch" => hello.boot_epoch += 1,
            "token" => hello
                .half_token_hex
                .clone_from(&server.publication.info.server_half_token_hex),
            _ => unreachable!(),
        }
        send(&mut stream, &hello);
        assert!(server.drain().is_empty());
        assert_eq!(server.handshakes.len(), 1);
        poll_until(&mut server, |server| server.handshakes.is_empty());
        stream.set_read_timeout(AUTH_TIMEOUT).unwrap();
        assert_eq!(
            stream.read(&mut [0]).unwrap(),
            0,
            "sent an ack for a bad {field}"
        );
    }
}

#[test]
fn client_rejects_bad_server_acknowledgments() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = bind(root, 7);
    for field in [
        "v1",
        "future version",
        "workspace",
        "owner",
        "epoch",
        "token",
    ] {
        let mut ack = server.publication.info.acknowledgment();
        match field {
            "v1" => ack.protocol_version = 1,
            "future version" => ack.protocol_version += 1,
            "workspace" => ack.workspace_hash.push('0'),
            "owner" => ack.owner_nonce.clear(),
            "epoch" => ack.boot_epoch += 1,
            "token" => ack
                .half_token_hex
                .clone_from(&server.publication.info.client_half_token_hex),
            _ => unreachable!(),
        }
        thread::scope(|scope| {
            let client = scope.spawn(|| EditorControlClient::connect(root, root).map(drop));
            let mut stream = accept_handshake(&server);
            send(&mut stream, &ack);
            let error = client.join().unwrap().unwrap_err();
            let code = if matches!(field, "v1" | "future version") {
                EditorIpcErrorCode::ProtocolMismatch
            } else {
                EditorIpcErrorCode::AuthFailed
            };
            assert_eq!(error.code, code, "accepted a bad {field}");
        });
    }
}

#[test]
fn client_reuses_the_connection_after_rejecting_unsent_proposals() {
    use EditorIpcErrorCode::{InvalidRequest, PayloadTooLarge};

    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = bind(root, 7);
    thread::scope(|scope| {
        let client = scope.spawn(|| {
            let mut client = EditorControlClient::connect(root, root).unwrap();
            assert_eq!(
                client
                    .request_with_timeout(submit(1, proposal()), Duration::ZERO)
                    .unwrap_err()
                    .code,
                InvalidRequest
            );
            for (proposal_id, code) in [
                (String::new(), InvalidRequest),
                ("a".repeat(MAX_PROPOSAL_ID_BYTES + 1), PayloadTooLarge),
            ] {
                let invalid = SubmitProposalWire {
                    proposal_id,
                    ..proposal()
                };
                assert_eq!(client.request(submit(2, invalid)).unwrap_err().code, code);
            }
            for non_finite in [f32::NAN, f32::INFINITY] {
                let mut invalid = proposal();
                let ProposalOpWire::SetTransform { translation, .. } = &mut invalid.ops[0] else {
                    panic!("expected a transform in the fixture");
                };
                translation.x = non_finite;
                assert_eq!(
                    client.request(submit(3, invalid)).unwrap_err().code,
                    InvalidRequest
                );
            }
            let mut invalid = proposal();
            let ProposalOpWire::SetTransform { rotation, .. } = &mut invalid.ops[0] else {
                panic!("expected a transform in the fixture");
            };
            *rotation = Quat::from_xyzw(0.0, 0.0, 0.0, 0.0);
            assert_eq!(
                client.request(submit(3, invalid)).unwrap_err().code,
                InvalidRequest
            );
            let reply = client.request(submit(4, proposal())).unwrap();
            assert_eq!(reply.request_id, 4);
            assert!(matches!(
                reply.response,
                EditorControlResponse::ProposalStatus {
                    state: ProposalStateWire::Pending,
                    ..
                }
            ));
        });
        let mut stream = accept_handshake(&server);
        let ack = server.publication.info.acknowledgment();
        assert_eq!(ack.protocol_version, 2);
        send(&mut stream, &ack);
        let request: EditorControlEnvelope =
            receive(&mut stream, AUTH_FRAME_BYTES, Instant::now() + AUTH_TIMEOUT).unwrap();
        assert_eq!(request, submit(4, proposal()));
        send(
            &mut stream,
            &EditorControlReply {
                request_id: 4,
                response: EditorControlResponse::ProposalStatus {
                    proposal_id: proposal().proposal_id,
                    state: ProposalStateWire::Pending,
                    conflict_entities: Vec::new(),
                    message: None,
                },
            },
        );
        client.join().unwrap();
    });
}

#[test]
fn client_closes_after_a_mismatched_reply_id() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = bind(root, 7);
    for (request, code) in [
        (ping(22), EditorIpcErrorCode::InvalidFrame),
        (submit(22, proposal()), EditorIpcErrorCode::UnknownOutcome),
    ] {
        thread::scope(|scope| {
            let client = scope.spawn(|| {
                let mut client = EditorControlClient::connect(root, root).unwrap();
                assert_eq!(client.request(request.clone()).unwrap_err().code, code);
                assert_eq!(
                    client.request(ping(23)).unwrap_err().code,
                    EditorIpcErrorCode::NotFound
                );
            });
            let mut stream = accept_handshake(&server);
            send(&mut stream, &server.publication.info.acknowledgment());
            let received: EditorControlEnvelope =
                receive(&mut stream, AUTH_FRAME_BYTES, Instant::now() + AUTH_TIMEOUT).unwrap();
            assert_eq!(received, request);
            send(
                &mut stream,
                &EditorControlReply {
                    request_id: 23,
                    response: EditorControlResponse::Pong {
                        boot_epoch: server.record().boot_epoch,
                        protocol_version: EDITOR_IPC_PROTOCOL_VERSION,
                    },
                },
            );
            client.join().unwrap();
        });
    }
}

#[test]
fn client_reports_a_first_write_failure_without_an_unknown_outcome() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = bind(root, 7);
    thread::scope(|scope| {
        let client = scope.spawn(|| {
            let mut client = EditorControlClient::connect(root, root).unwrap();
            let write = std::net::Shutdown::Write;
            match client.stream.as_ref().unwrap() {
                #[cfg(unix)]
                Stream::Unix(stream) => stream.shutdown(write),
                Stream::Tcp(stream) => stream.shutdown(write),
            }
            .unwrap();
            let error = client.request(submit(1, proposal())).unwrap_err();
            assert_eq!(error.code, EditorIpcErrorCode::Internal);
            assert!(client.stream.is_some());
        });
        let mut stream = accept_handshake(&server);
        send(&mut stream, &server.publication.info.acknowledgment());
        client.join().unwrap();
        stream.set_read_timeout(AUTH_TIMEOUT).unwrap();
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
    });
}

#[test]
fn rejects_zero_malformed_and_oversized_request_frames() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let mut server = bind(root, 6);
    let hello = server.publication.info.handshake();
    let too_large = u32::try_from(MAX_EDITOR_IPC_FRAME_BYTES + 1)
        .unwrap()
        .to_le_bytes();
    let invalid_frames = [
        (&[0, 0, 0, 0][..], EditorIpcErrorCode::InvalidFrame),
        (&[1, 0, 0, 0, b'{'][..], EditorIpcErrorCode::InvalidFrame),
        (&too_large[..], EditorIpcErrorCode::PayloadTooLarge),
    ];
    for (malformed, code) in invalid_frames {
        let mut reader = FrameReader::default();
        let mut input = malformed;
        let result = loop {
            match reader.advance::<EditorControlEnvelope>(&mut input, MAX_EDITOR_IPC_FRAME_BYTES) {
                Ok(None) => continue,
                result => break result,
            }
        };
        assert_eq!(result.unwrap_err().code, code);

        let mut stream = wire(&server, root);
        send(&mut stream, &hello);
        poll_until(&mut server, |server| {
            matches!(
                server.peers.front().map(|peer| &peer.phase),
                Some(PeerPhase::Request(_))
            )
        });
        let ack: EditorIpcHandshakeAck =
            receive(&mut stream, AUTH_FRAME_BYTES, Instant::now() + AUTH_TIMEOUT).unwrap();
        assert_eq!(ack, server.publication.info.acknowledgment());

        stream.set_write_timeout(AUTH_TIMEOUT).unwrap();
        stream.write_all(malformed).unwrap();
        poll_until(&mut server, |server| server.peers.is_empty());
    }
}

#[test]
fn bounds_accepts_and_expires_pending_authentication() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let mut server = bind(root, 17);
    let _pending: Vec<_> = (0..MAX_HANDSHAKES).map(|_| wire(&server, root)).collect();

    assert!(server.drain().is_empty());
    assert_eq!(server.handshakes.len(), MAX_ACCEPTS_PER_POLL);
    poll_until(&mut server, |server| {
        server.handshakes.len() == MAX_HANDSHAKES
    });
    assert!(server.peers.is_empty());
    for peer in &mut server.handshakes {
        peer.deadline = Instant::now();
    }
    assert!(server.drain().is_empty());
    assert!(server.handshakes.is_empty());
}

#[test]
fn authenticated_client_can_connect_with_a_full_pending_handshake_pool() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let mut server = bind(root, 17);
    let mut idle: Vec<_> = (0..MAX_HANDSHAKES).map(|_| wire(&server, root)).collect();
    for _ in 0..3 {
        assert!(server.drain().is_empty());
    }
    let mut client = wire(&server, root);
    send(&mut client, &server.publication.info.handshake());
    for _ in 0..5 {
        assert!(server.drain().is_empty());
    }
    let ack: EditorIpcHandshakeAck =
        receive(&mut client, AUTH_FRAME_BYTES, Instant::now() + AUTH_TIMEOUT).unwrap();
    assert_eq!(ack, server.publication.info.acknowledgment());
    idle[0].set_read_timeout(AUTH_TIMEOUT).unwrap();
    assert_eq!(idle[0].read(&mut [0]).unwrap(), 0);
}

#[test]
fn full_client_pool_holds_waiting_handshake_until_a_slot_frees() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let mut server = bind(root, 19);
    let hello = server.publication.info.handshake();

    let mut active = Vec::new();
    for _ in 0..MAX_CLIENTS {
        let mut stream = wire(&server, root);
        send(&mut stream, &hello);
        active.push(stream);
    }
    poll_until(&mut server, |server| {
        server.peers.len() == MAX_CLIENTS
            && server
                .peers
                .iter()
                .all(|peer| matches!(peer.phase, PeerPhase::Request(_)))
    });
    for stream in &mut active {
        let ack: EditorIpcHandshakeAck =
            receive(stream, AUTH_FRAME_BYTES, Instant::now() + AUTH_TIMEOUT).unwrap();
        assert_eq!(ack, server.publication.info.acknowledgment());
    }

    // A 9th client connects while the active pool is full: it stays queued in `handshakes`
    // rather than being verified and silently dropped.
    let mut extra = wire(&server, root);
    send(&mut extra, &hello);
    poll_until(&mut server, |server| server.handshakes.len() == 1);
    assert!(server.drain().is_empty());
    assert_eq!(server.peers.len(), MAX_CLIENTS);
    assert_eq!(server.handshakes.len(), 1);

    // Dropping one active client frees a slot and lets the queued peer promote cleanly.
    active.pop();
    poll_until(&mut server, |server| {
        server.handshakes.is_empty()
            && server.peers.len() == MAX_CLIENTS
            && server
                .peers
                .iter()
                .all(|peer| matches!(peer.phase, PeerPhase::Request(_)))
    });
    let ack: EditorIpcHandshakeAck =
        receive(&mut extra, AUTH_FRAME_BYTES, Instant::now() + AUTH_TIMEOUT).unwrap();
    assert_eq!(ack, server.publication.info.acknowledgment());
}

#[test]
fn oversized_output_frame_is_rejected_without_writing_it() {
    let envelope = EditorControlEnvelope {
        request_id: 4,
        request: EditorControlRequest::GetProposalStatus {
            proposal_id: "a".repeat(MAX_EDITOR_IPC_FRAME_BYTES),
        },
    };
    let error = FrameWriter::encode(&envelope, MAX_EDITOR_IPC_FRAME_BYTES)
        .map(drop)
        .unwrap_err();
    assert_eq!(error.code, EditorIpcErrorCode::PayloadTooLarge);
}

#[cfg(unix)]
#[test]
fn rejects_public_unix_permissions_and_symlinked_records() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let server = bind(root, 1);
    let path = server.discovery_path();
    let directory = path.parent().unwrap();

    fs::set_permissions(directory, fs::Permissions::from_mode(0o755)).unwrap();
    let error = EditorControlClient::connect(root, root)
        .map(drop)
        .unwrap_err();
    assert_eq!(error.code, EditorIpcErrorCode::AuthFailed);
    fs::set_permissions(directory, fs::Permissions::from_mode(0o700)).unwrap();

    fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
    let error = EditorControlClient::connect(root, root)
        .map(drop)
        .unwrap_err();
    assert_eq!(error.code, EditorIpcErrorCode::AuthFailed);
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();

    let original = path.with_extension("original");
    fs::rename(path, &original).unwrap();
    symlink(&original, path).unwrap();
    let error = EditorControlClient::connect(root, root)
        .map(drop)
        .unwrap_err();
    assert_eq!(error.code, EditorIpcErrorCode::AuthFailed);
}

#[cfg(unix)]
#[test]
fn rejects_symlinked_unix_socket_paths_before_connecting() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("control.sock");
    symlink("target.sock", &path).unwrap();
    let error = native::connect_socket(&path, Instant::now() + AUTH_TIMEOUT).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
}

#[test]
fn maximum_frame_drains_in_one_poll_when_ready_and_survives_throttled_delivery() {
    let mut envelope = submit(4, proposal());
    let overhead = serde_json::to_vec(&envelope).unwrap().len();
    let EditorControlRequest::SubmitProposal { proposal } = &mut envelope.request else {
        unreachable!();
    };
    proposal.summary = Some("a".repeat(MAX_EDITOR_IPC_FRAME_BYTES - overhead));
    proposal.validate_bounds().unwrap();
    let body = serde_json::to_vec(&envelope).unwrap();
    assert_eq!(body.len(), MAX_EDITOR_IPC_FRAME_BYTES);
    let prefix = (body.len() as u32).to_le_bytes();

    // Ready 4 MiB frame completes in a single poll without multi-second chunk throttling.
    let start = Instant::now();
    let mut fast_reader = RequestReader::new(start);
    let mut ready = prefix.as_slice().chain(body.as_slice());
    let received = fast_reader.advance(&mut ready, true, start).unwrap();
    assert_eq!(received, Some(envelope.clone()));

    // A stream trickling 64 KiB per 100ms poll still finishes within MAX_FRAME_TIME.
    let mut wire = Vec::with_capacity(prefix.len() + body.len());
    wire.extend_from_slice(&prefix);
    wire.extend_from_slice(&body);
    let mut cursor = 0usize;
    let mut slow_reader = RequestReader::new(start);
    let tick = Duration::from_millis(100);
    for poll in 0..100 {
        let now = start + tick * poll;
        let end = wire.len().min(cursor + 64 * 1024);
        let mut chunk = PartialNonblocking(&wire[cursor..end]);
        cursor = end;
        if let Some(received) = slow_reader.advance(&mut chunk, true, now).unwrap() {
            assert!(now - start > FRAME_TIMEOUT);
            assert_eq!(received, envelope);
            return;
        }
    }
    panic!("the throttled maximum-size request did not finish");
}

#[test]
fn partial_request_expires_on_idle_or_total_deadline() {
    let start = Instant::now();
    let prefix = (1024u32).to_le_bytes();
    let mut idle = RequestReader::new(start);
    assert!(
        idle.advance(&mut PartialNonblocking(&prefix), true, start)
            .unwrap()
            .is_none()
    );
    assert!(
        idle.advance(
            &mut PartialNonblocking(&[]),
            true,
            start + FRAME_TIMEOUT / 2
        )
        .unwrap()
        .is_none()
    );
    assert!(
        idle.advance(&mut PartialNonblocking(&[]), true, start + FRAME_TIMEOUT)
            .is_err()
    );

    let mut trickle = RequestReader::new(start);
    assert!(
        trickle
            .advance(&mut PartialNonblocking(&prefix), true, start)
            .unwrap()
            .is_none()
    );
    let mut now = start + FRAME_TIMEOUT / 2;
    while now < start + MAX_FRAME_TIME {
        assert!(
            trickle
                .advance(&mut PartialNonblocking(&[b' '; 1]), true, now)
                .unwrap()
                .is_none()
        );
        now += FRAME_TIMEOUT / 2;
    }
    assert!(
        trickle
            .advance(&mut PartialNonblocking(&[b' '; 1]), true, now)
            .is_err()
    );
}

use std::{collections::BTreeMap, sync::mpsc, thread, time::Instant};

use nara_dev_protocol::editor_ipc::{
    EditorControlEnvelope, EditorControlRequest, transport::EditorControlClient,
};
use nara_reflect::{
    ComponentFieldPath, ComponentSchemaVersion, ComponentTypeId, RuntimeComponentPermissions,
};
use serde::Deserialize;

use super::*;
use crate::spatial_ai::ProposalWorkspace;

use crate::editor_ipc::EditorControlServer;
use crate::play::{
    FencedWrite, LiveFence, LiveReply, LiveSceneInstanceId, LiveWriteOp, ReliableWriteBatch,
    ReliableWritePayload, UnknownOutcomeReason,
};

mod fixture;
use fixture::{DOCUMENT_ID, PlayFixture};

const TEST_TIMEOUT: Duration = Duration::from_secs(5);
const STAMP: LiveSampleStamp = LiveSampleStamp {
    session_epoch: 37,
    control_gen: 17,
    fixed_tick: 91,
    sample_phase: SamplePhase::PostPresent,
};
fn fixture_capability() -> RuntimeComponentCapability {
    RuntimeComponentCapability {
        component: ComponentTypeId::new("test.Door"),
        schema_version: ComponentSchemaVersion(1),
        permissions: RuntimeComponentPermissions::read_fields([ComponentFieldPath::from_fields([
            "état",
        ])]),
    }
}

fn capabilities_reply(stamp: LiveSampleStamp) -> Vec<u8> {
    #[derive(Serialize)]
    struct Reply {
        capabilities: Capabilities,
    }

    #[derive(Serialize)]
    struct Capabilities {
        protocol_version: u32,
        stamp: LiveSampleStamp,
        scene_revision: u64,
        main_scene: LiveScene,
        startup_document: DocumentId,
        components: [RuntimeComponentCapability; 1],
        registered_actions: [(); 0],
        callable_actions: [(); 0],
        limits: BTreeMap<&'static str, u32>,
        supported_fence_checks: [&'static str; 4],
        idempotency_window_capacity: u32,
        max_reliable_callers: u32,
    }

    runtime_wire::encode_json(&Reply {
        capabilities: Capabilities {
            protocol_version: crate::play::PLAY_BRIDGE_PROTOCOL_VERSION,
            stamp,
            scene_revision: 23,
            main_scene: LiveScene {
                instance: LiveSceneInstanceId(2),
                asset: "4906d681-4226-4752-8428-dabb71f79a5d".parse().unwrap(),
            },
            startup_document: DOCUMENT_ID.parse().unwrap(),
            components: [fixture_capability()],
            registered_actions: [],
            callable_actions: [],
            limits: BTreeMap::from([
                ("max_batch_ops", 256),
                ("max_page_size", 256),
                ("max_bulk_transforms", 4096),
            ]),
            supported_fence_checks: ["session_epoch", "control_gen", "fixed_tick", "sample_phase"],
            idempotency_window_capacity: 256,
            max_reliable_callers: 64,
        },
    })
    .unwrap()
}

fn snapshot(expected: PlayFence, max_bytes: u32) -> PlayRead {
    PlayRead::Snapshot {
        expected,
        max_bytes,
    }
}

fn start(proxy: &mut PlayProxy, play: &mut PlayModeSession, request: PlayRead) {
    assert!(proxy.start(Some(play), request).unwrap().is_none());
}

fn collect(proxy: &mut PlayProxy, play: &mut PlayModeSession) -> EditorControlResponse {
    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        play.poll(|_| {}).unwrap();
        if let Some(response) = proxy.poll(Some(play)) {
            return response;
        }
        assert!(Instant::now() < deadline, "Play sample was not delivered");
        thread::park_timeout(Duration::from_millis(1));
    }
}

fn read(
    proxy: &mut PlayProxy,
    play: &mut PlayModeSession,
    request: PlayRead,
) -> EditorControlResponse {
    start(proxy, play, request);
    collect(proxy, play)
}

fn assert_error(response: EditorControlResponse, expected: EditorIpcErrorCode) {
    assert!(
        matches!(response, EditorControlResponse::Error { code, .. } if code == expected),
        "expected {expected:?}, got {response:?}"
    );
}

fn active_fence(response: EditorControlResponse) -> PlayEpochFence {
    match response {
        EditorControlResponse::PlayStatus {
            active: true,
            fence: Some(fence),
        } => fence,
        other => panic!("expected active Play with a fence, got {other:?}"),
    }
}

#[test]
fn inactive_and_invalid_requests_have_distinct_replies() {
    let mut proxy = PlayProxy::default();
    let inactive = EditorControlResponse::PlayStatus {
        active: false,
        fence: None,
    };
    assert_eq!(
        proxy.start(None, PlayRead::Status).unwrap(),
        Some(inactive.clone())
    );
    for (limit, code) in [
        (0, EditorIpcErrorCode::InvalidRequest),
        (
            MAX_LIVE_SNAPSHOT_BYTES + 1,
            EditorIpcErrorCode::PayloadTooLarge,
        ),
        (MAX_LIVE_SNAPSHOT_BYTES, EditorIpcErrorCode::PlayInactive),
    ] {
        let error = proxy
            .start(None, snapshot(PlayFence::default(), limit))
            .unwrap_err();
        assert_eq!(error.code, code);
    }

    let mut fixture = PlayFixture::ready();
    fixture.reply_to_describe(br#"{"error":"bridge_unavailable"}"#);
    assert_eq!(
        read(&mut proxy, &mut fixture.play, PlayRead::Status),
        inactive
    );
    assert_error(
        read(
            &mut proxy,
            &mut fixture.play,
            snapshot(PlayFence::default(), 1024),
        ),
        EditorIpcErrorCode::PlayInactive,
    );
    fixture.play.stop(|_| {}).unwrap();
}

#[test]
fn snapshot_uses_a_fresh_runtime_stamp_and_keeps_the_ordinary_read_ticket() {
    #[derive(Deserialize)]
    struct Snapshot {
        schema_version: u32,
        scene_revision: u64,
        startup_document: DocumentId,
        startup_scene: LiveScene,
        components: Vec<RuntimeComponentCapability>,
    }

    let mut proxy = PlayProxy::default();
    let mut fixture = PlayFixture::ready();
    fixture.reply_to_describe(&capabilities_reply(STAMP));
    let ticket = fixture
        .play
        .describe_live_capabilities(TEST_TIMEOUT)
        .unwrap();
    let sampled = active_fence(read(&mut proxy, &mut fixture.play, PlayRead::Status));
    assert_ne!(sampled.session_epoch, 0);
    assert_eq!(sampled.control_gen, STAMP.control_gen);
    assert_eq!(sampled.fixed_tick, STAMP.fixed_tick);
    assert_eq!(sampled.sample_phase, PlaySamplePhaseWire::PostPresent);
    let deadline = Instant::now() + TEST_TIMEOUT;
    loop {
        fixture.play.poll(|_| {}).unwrap();
        if let Some(reply) = fixture.play.take_live_reply(ticket) {
            assert!(matches!(reply, Ok(LiveReply::Capabilities(sample)) if sample.stamp == STAMP));
            break;
        }
        assert!(Instant::now() < deadline, "ordinary Play reply was lost");
        thread::park_timeout(Duration::from_millis(1));
    }

    let matching = || PlayFence {
        session_epoch: Some(sampled.session_epoch),
        control_gen: Some(sampled.control_gen),
        fixed_tick: Some(sampled.fixed_tick),
        sample_phase: Some(sampled.sample_phase),
    };
    let response = read(
        &mut proxy,
        &mut fixture.play,
        snapshot(matching(), MAX_LIVE_SNAPSHOT_BYTES),
    );
    let EditorControlResponse::LiveSnapshot {
        fence,
        payload_json,
    } = response
    else {
        panic!("expected a snapshot, got {response:?}");
    };
    assert_eq!(fence, sampled);
    let payload: Snapshot = runtime_wire::decode_json(payload_json.as_bytes()).unwrap();
    assert_eq!(payload.schema_version, 1);
    assert_eq!(payload.scene_revision, 23);
    assert_eq!(payload.startup_document.to_string(), DOCUMENT_ID);
    assert_eq!(payload.startup_scene.instance, LiveSceneInstanceId(2));
    assert_eq!(
        payload.startup_scene.asset.to_string(),
        "4906d681-4226-4752-8428-dabb71f79a5d"
    );
    assert_eq!(payload.components, [fixture_capability()]);

    let byte_length = u32::try_from(payload_json.len()).unwrap();
    assert!(payload_json.chars().count() < payload_json.len());
    assert_error(
        read(
            &mut proxy,
            &mut fixture.play,
            snapshot(matching(), byte_length - 1),
        ),
        EditorIpcErrorCode::PayloadTooLarge,
    );
    assert_eq!(
        read(
            &mut proxy,
            &mut fixture.play,
            snapshot(matching(), byte_length)
        ),
        EditorControlResponse::LiveSnapshot {
            fence,
            payload_json
        }
    );

    for mismatch in [
        PlayFence {
            session_epoch: Some(sampled.session_epoch + 1),
            ..matching()
        },
        PlayFence {
            control_gen: Some(sampled.control_gen + 1),
            ..matching()
        },
        PlayFence {
            fixed_tick: Some(sampled.fixed_tick + 1),
            ..matching()
        },
        PlayFence {
            sample_phase: Some(PlaySamplePhaseWire::Paused),
            ..matching()
        },
    ] {
        assert_error(
            read(
                &mut proxy,
                &mut fixture.play,
                snapshot(mismatch, byte_length),
            ),
            EditorIpcErrorCode::FenceMismatch,
        );
    }
    let bumped = LiveSampleStamp {
        session_epoch: STAMP.session_epoch + 1,
        ..STAMP
    };
    fixture.reply_to_describe(&capabilities_reply(bumped));
    assert_error(
        read(
            &mut proxy,
            &mut fixture.play,
            snapshot(matching(), byte_length),
        ),
        EditorIpcErrorCode::FenceMismatch,
    );
    fixture.play.stop(|_| {}).unwrap();
}

#[test]
fn buffered_capabilities_after_exit_only_confirm_the_snapshot() {
    use crate::play::{PlayError, PlayState};

    for request in [PlayRead::Status, snapshot(PlayFence::default(), 1024)] {
        let is_status = matches!(request, PlayRead::Status);
        let mut proxy = PlayProxy::default();
        let mut fixture = PlayFixture::ready();
        fixture.reply_to_describe(&capabilities_reply(STAMP));
        start(&mut proxy, &mut fixture.play, request);

        // Buffer the reply in the session before allowing the helper to exit. The
        // proxy must only consume it after observing the process exit below.
        let deadline = Instant::now() + TEST_TIMEOUT;
        let mut buffered = false;
        while !buffered {
            fixture
                .play
                .poll_channel_frames(|frame| {
                    buffered |= frame.topic == nara_dev_protocol::dev_channel::TOPIC_BRIDGE;
                })
                .unwrap();
            assert!(Instant::now() < deadline);
            thread::park_timeout(Duration::from_millis(1));
        }
        fixture.exit_after_reply();
        loop {
            match fixture.play.poll(|_| {}) {
                Ok(PlayState::Exited(status)) => {
                    assert_eq!(status.code(), Some(23));
                    break;
                }
                Ok(_) | Err(PlayError::ChannelDisconnected) => {}
                result => panic!("unexpected Play state: {result:?}"),
            }
            assert!(Instant::now() < deadline);
            thread::park_timeout(Duration::from_millis(1));
        }

        let response = proxy.poll(Some(&mut fixture.play)).unwrap();
        if is_status {
            assert_eq!(
                response,
                EditorControlResponse::PlayStatus {
                    active: false,
                    fence: None
                }
            );
        } else {
            assert!(
                matches!(response, EditorControlResponse::LiveSnapshot { fence, .. }
                if fence.fixed_tick == STAMP.fixed_tick),
                "{response:?}"
            );
        }
        assert!(proxy.poll(Some(&mut fixture.play)).is_none());
    }
}

#[test]
fn replacement_completes_the_old_read_once_and_preserves_the_ordinary_write_ticket() {
    let mut proxy = PlayProxy::default();
    let mut previous = PlayFixture::ready();
    previous.silence_bridge();
    start(
        &mut proxy,
        &mut previous.play,
        snapshot(PlayFence::default(), 1024),
    );

    let field = PlayFixture::field();
    let batch = ReliableWriteBatch::new(
        field.stamp.session_epoch,
        9,
        1,
        ReliableWritePayload {
            fence: LiveFence::default(),
            expected_revision: None,
            operations: vec![FencedWrite {
                operation: LiveWriteOp::WriteField {
                    target: field.field.target,
                    component: field.field.component,
                    path: field.field.path,
                    value: field.value,
                },
                expected_value: None,
                expected_field_version: None,
            }],
        },
    )
    .unwrap();
    let ticket = previous
        .play
        .write_live_reliably(&batch, TEST_TIMEOUT)
        .unwrap();

    let mut replacement = PlayFixture::ready();
    let fresh = LiveSampleStamp {
        session_epoch: STAMP.session_epoch + 1,
        ..STAMP
    };
    replacement.reply_to_describe(&capabilities_reply(fresh));
    let mut other_proxy = PlayProxy::default();
    start(&mut other_proxy, &mut replacement.play, PlayRead::Status);
    assert_error(
        proxy.poll(Some(&mut replacement.play)).unwrap(),
        EditorIpcErrorCode::UnknownOutcome,
    );
    assert!(proxy.poll(None).is_none());
    let fence = active_fence(collect(&mut other_proxy, &mut replacement.play));
    assert_eq!(fence.fixed_tick, STAMP.fixed_tick);

    previous.play.shutdown().unwrap();
    previous.play.stop(|_| {}).unwrap();
    assert!(replacement.play.take_live_reply(ticket).is_none());
    assert!(matches!(
        previous.play.take_live_reply(ticket),
        Some(Err(LiveRequestError::UnknownOutcome {
            key,
            request_op_count: 1,
            reason: UnknownOutcomeReason::SessionExited | UnknownOutcomeReason::Disconnected,
        })) if key == batch.key()
    ));
    replacement.play.stop(|_| {}).unwrap();
}

#[test]
fn dropped_proxy_releases_its_slot_for_the_same_session() {
    let mut fixture = PlayFixture::ready();
    fixture.reply_to_describe(&capabilities_reply(STAMP));
    {
        let mut abandoned = PlayProxy::default();
        start(&mut abandoned, &mut fixture.play, PlayRead::Status);
    }
    let mut proxy = PlayProxy::default();
    let fence = active_fence(read(&mut proxy, &mut fixture.play, PlayRead::Status));
    assert_eq!(fence.fixed_tick, STAMP.fixed_tick);
    fixture.play.stop(|_| {}).unwrap();
}

#[test]
fn dropping_play_service_finishes_a_pending_read_with_the_client_still_connected() {
    let root = tempfile::tempdir().unwrap();
    let server = EditorControlServer::bind(root.path(), root.path(), 1).unwrap();
    let discovery = server.discovery_path().to_owned();
    let (wake, ready) = mpsc::channel();
    let inbox = server
        .into_background(move || wake.send(()).unwrap())
        .unwrap();
    let mut fixture = PlayFixture::ready();
    fixture.silence_bridge();
    let mut service = crate::editor_ipc::EditorPlayService::default();
    let mut workspace = ProposalWorkspace::new();
    thread::scope(|scope| {
        let client = scope.spawn(|| {
            let mut client = EditorControlClient::connect(root.path(), root.path()).unwrap();
            let reply = client
                .request(EditorControlEnvelope {
                    request_id: 1,
                    request: EditorControlRequest::GetPlayStatus,
                })
                .unwrap();
            assert_error(reply.response, EditorIpcErrorCode::UnknownOutcome);
            client
        });
        ready.recv_timeout(TEST_TIMEOUT).unwrap();
        assert!(inbox.poll(&mut workspace, |request| {
            service.start(Some(&mut fixture.play), request)
        }));
        drop(service);
        let _connected = client.join().unwrap();
        drop(inbox);
        assert!(!discovery.try_exists().unwrap());
    });
    fixture.play.stop(|_| {}).unwrap();
}

#[test]
fn shutdown_timeout_can_be_retried_after_discovery_lock_contention() {
    let root = tempfile::tempdir().unwrap();
    let server = EditorControlServer::bind(root.path(), root.path(), 1).unwrap();
    let path = server.discovery_path().to_owned();
    let lock_path = path.with_file_name(format!("{}.lock", server.endpoint().workspace_hash));
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(lock_path)
        .unwrap();
    lock.lock().unwrap();
    let mut inbox = server.into_background(|| {}).unwrap();
    assert_eq!(
        inbox
            .shutdown_timeout(Duration::from_millis(125))
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::TimedOut
    );
    drop(lock);
    inbox.shutdown_timeout(TEST_TIMEOUT).unwrap();
    assert!(!path.try_exists().unwrap());
}

#[test]
fn dropping_inbox_does_not_wait_for_a_stalled_or_panicking_wake() {
    for panic in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let server = EditorControlServer::bind(root.path(), root.path(), 1).unwrap();
        let discovery = server.discovery_path().to_owned();
        let (wake, ready) = mpsc::channel();
        let (release, blocked) = mpsc::channel::<()>();
        let inbox = server
            .into_background(move || {
                wake.send(()).unwrap();
                assert!(!panic, "test wake panic");
                let _ = blocked.recv();
            })
            .unwrap();
        thread::scope(|scope| {
            scope.spawn(|| {
                let mut client = EditorControlClient::connect(root.path(), root.path()).unwrap();
                let _ = client.request(EditorControlEnvelope {
                    request_id: 1,
                    request: EditorControlRequest::Ping,
                });
            });
            ready.recv_timeout(TEST_TIMEOUT).unwrap();
            let (done, dropped) = mpsc::channel();
            scope.spawn(move || {
                drop(inbox);
                let _ = done.send(());
            });
            let result = dropped.recv_timeout(Duration::from_secs(2));
            result.expect("drop waited for the wake callback");
            assert!(!discovery.try_exists().unwrap());
            assert!(EditorControlClient::connect(root.path(), root.path()).is_err());
            drop(release);
        });
    }
}

#[test]
fn socket_reads_report_replacement_and_reject_a_previous_play_fence() {
    let root = tempfile::tempdir().unwrap();
    let mut server = EditorControlServer::bind(root.path(), root.path(), 1).unwrap();
    let mut workspace = ProposalWorkspace::new();
    let mut previous = PlayFixture::ready();
    let mut replacement = PlayFixture::ready();
    let reply = capabilities_reply(STAMP);
    previous.reply_to_describe(&reply);
    replacement.reply_to_describe(&reply);

    let (silence, silence_requested) = mpsc::channel();
    let (silenced, bridge_silent) = mpsc::channel();
    thread::scope(|scope| {
        let root = root.path();
        let (finished, completion) = mpsc::channel();
        let client = scope.spawn(move || {
            let mut client = EditorControlClient::connect(root, root).unwrap();
            let mut request = |request_id, request| {
                let reply = client.request(EditorControlEnvelope { request_id, request }).unwrap();
                assert_eq!(reply.request_id, request_id);
                reply.response
            };
            let query = |fence: PlayEpochFence| EditorControlRequest::ReadLiveSnapshot {
                expected_play_epoch: Some(fence.session_epoch),
                expected_control_gen: Some(fence.control_gen),
                expected_fixed_tick: Some(fence.fixed_tick),
                expected_sample_phase: Some(fence.sample_phase),
                max_bytes: 1024,
            };

            let old = active_fence(request(1, EditorControlRequest::GetPlayStatus));
            let original = request(2, query(old));
            assert!(matches!(original, EditorControlResponse::LiveSnapshot { fence, .. } if fence == old));

            silence.send(()).unwrap();
            bridge_silent.recv_timeout(TEST_TIMEOUT).unwrap();
            assert_error(request(3, query(old)), EditorIpcErrorCode::UnknownOutcome);
            assert_error(request(4, query(old)), EditorIpcErrorCode::FenceMismatch);
            let new = active_fence(request(5, EditorControlRequest::GetPlayStatus));
            assert_ne!(old.session_epoch, new.session_epoch);
            assert_eq!(PlayEpochFence { session_epoch: new.session_epoch, ..old }, new);
            let fresh = request(6, query(new));
            assert!(matches!(fresh, EditorControlResponse::LiveSnapshot { fence, .. } if fence == new));
            finished.send(()).unwrap();
        });
        let mut use_replacement = false;
        let deadline = Instant::now() + TEST_TIMEOUT;
        loop {
            if silence_requested.try_recv().is_ok() {
                previous.silence_bridge();
                silenced.send(()).unwrap();
            }
            if !use_replacement && previous.received_silent_request() {
                use_replacement = true;
            }
            let play = if use_replacement {
                &mut replacement.play
            } else {
                &mut previous.play
            };
            play.poll(|_| {}).unwrap();
            server.poll(&mut workspace, Some(play));
            assert!(
                Instant::now() < deadline,
                "the editor control request was not delivered"
            );
            match completion.recv_timeout(Duration::from_millis(1)) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        client.join().unwrap();
    });
    previous.play.stop(|_| {}).unwrap();
    replacement.play.stop(|_| {}).unwrap();
}

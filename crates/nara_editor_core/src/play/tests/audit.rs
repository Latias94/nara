use nara_reflect::{ComponentTypeId, ComponentValue, Schema, runtime_wire::encode_json};
use nara_scene::spatial::Transform3d;
use serde::Serialize;

use super::*;

fn launch_ready() -> (PlayModeSession, std::path::PathBuf) {
    let source = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
    let (mut play, path) = launch_snapshot_helper(&source);
    allow_authenticated_ready(&mut play, &path);
    (play, path)
}

fn wait_for_marker(path: &Path, name: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !path.with_file_name(name).is_file() {
        assert!(Instant::now() < deadline, "missing helper marker {name}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn variant(sample: &LiveFieldSample, path: &str, value: f64) -> LiveFieldSample {
    let mut sample = sample.clone();
    sample.field.path = path.parse().unwrap();
    sample.value = ComponentValue::f64(value).unwrap();
    sample
}

#[test]
fn explicit_stop_drains_a_flushed_field_reply_without_a_preceding_poll() {
    for timeout in [Duration::from_secs(5), Duration::from_nanos(1)] {
        let (mut play, path) = launch_ready();
        let observed = observed_sample();
        let ticket = play
            .read_live_field(
                observed.stamp.session_epoch,
                observed.field.clone(),
                timeout,
            )
            .unwrap();
        wait_for_marker(&path, BRIDGE_FLUSHED);
        let status = play.stop(|_| {}).unwrap();
        let review = play.post_play_review().unwrap();
        assert!(status.success());
        assert!(!review.ended_unexpectedly);
        assert_eq!(review.latest_samples().collect::<Vec<_>>(), [&observed]);
        let reply = play.take_live_reply(ticket).unwrap();
        if timeout < Duration::from_millis(1) {
            assert!(matches!(reply, Err(LiveRequestError::TimedOut)));
        } else {
            assert_eq!(reply.unwrap(), LiveReply::Field(observed));
        }
    }
}

#[test]
fn reads_require_the_bound_epoch_and_bind_when_capabilities_arrive() {
    #[derive(Serialize)]
    #[serde(rename_all = "snake_case")]
    enum Response {
        Capabilities {
            protocol_version: u32,
            stamp: LiveSampleStamp,
            scene_revision: u64,
            main_scene: Scene,
            components: [(); 0],
            startup_document: nara_core::DocumentId,
            registered_actions: [(); 0],
            callable_actions: [(); 0],
            limits: Limits,
            supported_fence_checks: [(); 0],
            idempotency_window_capacity: u32,
            max_reliable_callers: u32,
        },
    }
    #[derive(Serialize)]
    struct Scene {
        instance: LiveSceneInstanceId,
        asset: AssetId,
    }
    #[derive(Serialize)]
    struct Limits {
        max_batch_ops: u32,
        max_page_size: u32,
        max_bulk_transforms: u32,
    }

    let source = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
    let (mut play, path) = launch_snapshot_helper(&source);
    play.snapshot.as_mut().unwrap().baseline = PlayBaselineSnapshot::from_scene(source.clone());
    allow_authenticated_ready(&mut play, &path);
    let observed = observed_sample();
    let timeout = Duration::from_secs(5);
    assert!(matches!(
        play.read_live_field(
            observed.stamp.session_epoch,
            observed.field.clone(),
            timeout
        ),
        Err(LiveRequestError::BaselineUnbound)
    ));
    let capabilities = Response::Capabilities {
        protocol_version: 1,
        stamp: observed.stamp,
        scene_revision: 1,
        main_scene: Scene {
            instance: observed.field.target.instance,
            asset: AssetId::try_from_uuid(source.id.as_uuid()).unwrap(),
        },
        components: [],
        startup_document: source.id,
        registered_actions: [],
        callable_actions: [],
        limits: Limits {
            max_batch_ops: 1,
            max_page_size: 1,
            max_bulk_transforms: 1,
        },
        supported_fence_checks: [],
        idempotency_window_capacity: 1,
        max_reliable_callers: 1,
    };
    fs::write(
        path.with_file_name(BRIDGE_REPLY),
        encode_json(&capabilities).unwrap(),
    )
    .unwrap();
    let ticket = play.describe_live_capabilities(timeout).unwrap();
    assert!(matches!(
        collect_reply(&mut play, ticket).unwrap(),
        LiveReply::Capabilities(_)
    ));
    assert!(matches!(
        play.read_live_field(
            observed.stamp.session_epoch + 1,
            observed.field.clone(),
            timeout
        ),
        Err(LiveRequestError::BaselineEpochMismatch)
    ));
    fs::remove_file(path.with_file_name(BRIDGE_REPLY)).unwrap();
    let ticket = play
        .read_live_field(
            observed.stamp.session_epoch,
            observed.field.clone(),
            timeout,
        )
        .unwrap();
    assert_eq!(
        collect_reply(&mut play, ticket).unwrap(),
        LiveReply::Field(observed.clone())
    );
    play.stop(|_| {}).unwrap();
    assert_eq!(
        play.post_play_review().unwrap().latest_samples().last(),
        Some(&observed)
    );
}

#[test]
fn recording_older_stamps_through_single_and_bulk_calls_keeps_newest_value_and_order() {
    let (mut play, _) = launch_ready();
    let newest = observed_sample();
    let mut older_gen = newest.clone();
    older_gen.stamp.control_gen -= 1;
    older_gen.stamp.fixed_tick += 100;
    older_gen.value = ComponentValue::f64(22.0).unwrap();
    let mut older_tick = older_gen.clone();
    older_tick.stamp.control_gen = newest.stamp.control_gen;
    older_tick.stamp.fixed_tick = newest.stamp.fixed_tick - 1;
    let mut older_phase = older_tick.clone();
    older_phase.stamp.fixed_tick = newest.stamp.fixed_tick;
    older_phase.stamp.sample_phase = SamplePhase::PostFixed;
    let another = variant(&newest, "translation.y", 4.0);
    play.record_live_sample(&newest).unwrap();
    play.record_live_sample(&another).unwrap();
    play.record_live_sample(&older_gen).unwrap();
    play.record_live_samples(&[older_tick, older_phase])
        .unwrap();
    play.stop(|_| {}).unwrap();
    assert_eq!(
        play.post_play_review()
            .unwrap()
            .latest_samples()
            .collect::<Vec<_>>(),
        [&newest, &another]
    );
}

#[test]
fn stop_and_poll_classify_late_shutdown_ack_disconnect_and_crash_consistently() {
    for (crash, stop_directly) in [(false, false), (false, true), (true, false), (true, true)] {
        let (mut play, path) = launch_ready();
        fs::write(path.with_file_name(HOLD_AFTER_STOPPED), []).unwrap();
        if crash {
            fs::write(path.with_file_name(CRASH_AFTER_STOPPED), []).unwrap();
        }
        play.shutdown().unwrap();
        // Force the acknowledgement's ordinary timeout before consuming the flushed frame.
        let snapshot = play.snapshot.as_mut().unwrap();
        let SnapshotReply::Control { deadline, .. } = &mut snapshot.reply else {
            panic!("shutdown pending");
        };
        *deadline = Instant::now();
        assert!(matches!(
            snapshot.check_deadline(),
            Err(PlayError::NoAcknowledgment)
        ));
        wait_for_marker(&path, STOPPED_FLUSHED);
        fs::write(path.with_file_name(ALLOW_EXIT), []).unwrap();
        let status = if stop_directly {
            play.stop(|_| {}).unwrap()
        } else {
            poll_exit(&mut play)
        };
        assert_eq!(status.success(), !crash);
        assert_eq!(play.post_play_review().unwrap().ended_unexpectedly, crash);
    }

    let (mut play, path) = launch_ready();
    play.send_channel_frame(DevChannelFrame::event(
        "test.disconnect",
        DevFrameEncoding::Binary,
        vec![],
    ))
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match play.poll_channel_frames(|_| {}) {
            Err(PlayError::ChannelDisconnected) => break,
            Ok(()) => {}
            result => panic!("unexpected disconnect result {result:?}"),
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    fs::write(path.with_file_name(ALLOW_EXIT), []).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !play.process.leader_exited().unwrap() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    assert!(play.stop(|_| {}).unwrap().success());
    assert!(play.post_play_review().unwrap().ended_unexpectedly);
}

#[test]
fn forced_stop_without_a_shutdown_ack_counts_as_requested() {
    let (mut play, path) = launch_ready();
    fs::write(path.with_file_name(IGNORE_CHANNEL_EOF), []).unwrap();
    assert!(!play.stop(|_| {}).unwrap().success());
    assert!(!play.post_play_review().unwrap().ended_unexpectedly);
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum ReceiptReply {
    Receipt(ReceiptWire),
    OperationStatus { recorded: RecordedWire },
}

#[derive(Serialize)]
struct RecordedWire {
    receipt: ReceiptWire,
}

#[derive(Serialize)]
struct ReceiptWire {
    key: OperationKey,
    stamp: LiveSampleStamp,
    committed_prefix: u32,
    failed_op: Option<FailedWire>,
    unattempted_suffix: u32,
}

#[derive(Serialize)]
struct FailedWire {
    index: u32,
    error: &'static str,
}

#[test]
fn reliable_write_receipts_update_only_committed_samples_including_via_lookup() {
    for (prefix, lookup) in [(3, false), (1, false), (1, true)] {
        let (mut play, path) = launch_ready();
        let x = observed_sample();
        let y = variant(&x, "translation.y", 2.0);
        let z = variant(&x, "z", 3.0);
        play.record_live_samples(&[x.clone(), y.clone(), z.clone()])
            .unwrap();
        let mut receipt_stamp = x.stamp;
        receipt_stamp.fixed_tick += 1;
        let mut w = variant(&x, "rotation.w", 1.0);
        w.field.component = ComponentTypeId::new(Transform3d::COMPONENT_ID);
        play.record_live_sample(&w).unwrap();
        let rotate = variant(&w, "rotation.x", 0.5);
        let updates = [
            variant(&x, "translation.x", 100.0),
            rotate,
            variant(&z, "z", 300.0),
        ];
        let batch = ReliableWriteBatch::new(
            x.stamp.session_epoch,
            1,
            1,
            ReliableWritePayload {
                fence: LiveFence::default(),
                expected_revision: None,
                operations: updates
                    .iter()
                    .map(|sample| FencedWrite {
                        operation: LiveWriteOp::WriteField {
                            target: sample.field.target,
                            component: sample.field.component.clone(),
                            path: sample.field.path.clone(),
                            value: sample.value.clone(),
                        },
                        expected_value: None,
                    })
                    .collect(),
            },
        )
        .unwrap();
        let receipt = ReceiptWire {
            key: batch.key(),
            stamp: receipt_stamp,
            committed_prefix: prefix,
            failed_op: (prefix == 1).then_some(FailedWire {
                index: 1,
                error: "validation",
            }),
            unattempted_suffix: u32::from(prefix == 1),
        };
        let expected_receipt = batch.key();
        let timeout = Duration::from_secs(5);
        let ticket = if lookup {
            fs::write(path.with_file_name(BRIDGE_SILENT), []).unwrap();
            let unresolved = play
                .write_live_reliably(&batch, Duration::from_millis(15))
                .unwrap();
            wait_for_marker(&path, BRIDGE_FLUSHED);
            assert!(
                matches!(collect_reply(&mut play, unresolved), Err(LiveRequestError::UnknownOutcome { key, .. }) if key == expected_receipt)
            );
            fs::remove_file(path.with_file_name(BRIDGE_SILENT)).unwrap();
            let reply = ReceiptReply::OperationStatus {
                recorded: RecordedWire { receipt },
            };
            fs::write(
                path.with_file_name(BRIDGE_REPLY),
                encode_json(&reply).unwrap(),
            )
            .unwrap();
            play.lookup_live_operation_status(batch.key(), batch.operation_count(), timeout)
                .unwrap()
        } else {
            fs::write(
                path.with_file_name(BRIDGE_REPLY),
                encode_json(&ReceiptReply::Receipt(receipt)).unwrap(),
            )
            .unwrap();
            play.write_live_reliably(&batch, timeout).unwrap()
        };
        let result = collect_reply(&mut play, ticket).unwrap();
        match result {
            LiveReply::Receipt(receipt)
            | LiveReply::OperationStatus(OperationStatus::Recorded { receipt }) => {
                assert_eq!(receipt.committed_prefix, prefix);
            }
            other => panic!("expected receipt, got {other:?}"),
        }
        // A delayed pre-write observation must not restore an invalidated quaternion channel.
        play.record_live_sample(&w).unwrap();
        play.stop(|_| {}).unwrap();
        let review = play.post_play_review().unwrap();
        let samples: BTreeMap<_, _> = review
            .latest_samples()
            .map(|sample| (&sample.field, sample))
            .collect();
        assert_eq!(samples[&x.field].value, updates[0].value);
        assert_eq!(samples[&x.field].stamp, receipt_stamp);
        assert_eq!(samples[&y.field], &y);
        if prefix == 3 {
            assert!(!samples.contains_key(&w.field));
            assert_eq!(samples[&z.field].value, updates[2].value);
        } else {
            assert_eq!(samples[&w.field], &w);
            assert_eq!(samples[&z.field], &z);
        }
    }
}

fn collect_reply(
    play: &mut PlayModeSession,
    ticket: LiveRequestTicket,
) -> Result<LiveReply, LiveRequestError> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        play.poll(|_| {}).unwrap();
        if let Some(reply) = play.take_live_reply(ticket) {
            return reply;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
}

fn poll_exit(play: &mut PlayModeSession) -> ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match play.poll(|_| {}) {
            Ok(PlayState::Exited(status)) => return status,
            Ok(_) | Err(PlayError::ChannelDisconnected) => {}
            result => panic!("unexpected exit result {result:?}"),
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
}

use super::*;

#[test]
fn receipt_validation_requires_the_original_count_and_epoch_for_write_and_lookup() {
    let key = OperationKey {
        session_epoch: 37,
        caller_id: 2,
        op_id: 1,
        request_digest: [9; 32],
    };
    let mut receipt = ReliableWriteReceipt {
        key,
        stamp: sample(row().id, 0.0).stamp,
        committed_prefix: 1,
        failed_op: Some(FailedWrite {
            index: 1,
            error: LiveWriteError::ExpectedValueMismatch,
        }),
        unattempted_suffix: 2,
    };
    assert!(valid_receipt(receipt, key, 4));
    assert!(!valid_receipt(receipt, key, 3));
    receipt.stamp.session_epoch += 1;
    assert!(!valid_receipt(receipt, key, 4));
    receipt.stamp.session_epoch = key.session_epoch;
    receipt.failed_op.as_mut().unwrap().index = 2;
    assert!(!valid_receipt(receipt, key, 4));
    receipt.failed_op = None;
    assert!(!valid_receipt(receipt, key, 1));
}

#[test]
fn conflicting_capture_preserves_authoring_and_overwrite_is_undoable() {
    let (baseline, mut session, sample) = local();
    apply(&mut session, &sample, 15.0);
    let before = session.document().scene().clone();
    let Err(CaptureError::Conflict(conflict)) =
        baseline.capture_live_value(&mut session, &sample, CaptureResolution::default())
    else {
        panic!("expected CaptureConflict");
    };
    assert_eq!(
        *conflict,
        CaptureConflict {
            baseline: scalar(10.0),
            live: scalar(12.0),
            authoring: scalar(15.0),
            stamp: sample.stamp,
        }
    );
    assert_eq!(session.document().scene(), &before);
    assert!(
        baseline
            .capture_live_value(&mut session, &sample, CaptureResolution::OverwriteWithLive)
            .unwrap()
    );
    assert!(session.undo().unwrap());
    assert_eq!(session.document().scene(), &before);
    assert!(session.undo().unwrap());
    assert!(!session.can_undo());
}

#[test]
fn timed_out_write_never_consumes_a_late_ack_as_a_new_reply() {
    let key = OperationKey {
        session_epoch: 37,
        caller_id: 2,
        op_id: 1,
        request_digest: [9; 32],
    };
    let mut pending = PendingLiveReply {
        ticket: LiveRequestTicket {
            session: 1,
            sequence: 4,
        },
        deadline: Instant::now(),
        kind: ReplyKind::Write(key, 1),
        result: None,
    };
    pending.receive(
        &DevChannelFrame::ack(3, TOPIC_BRIDGE, DevFrameEncoding::Json, vec![]),
        None,
    );
    assert!(pending.result.is_none());
    pending.receive(
        &DevChannelFrame::ack(4, TOPIC_BRIDGE, DevFrameEncoding::Json, vec![]),
        None,
    );
    assert!(
        matches!(pending.result, Some(Err(LiveRequestError::UnknownOutcome {
            key: found, request_op_count: 1, reason: UnknownOutcomeReason::Timeout,
        })) if found == key)
    );
}

#[test]
fn same_stamp_root_offset_is_applied_once_before_review_and_keep() {
    #[derive(Serialize)]
    #[serde(rename_all = "snake_case")]
    enum Reply {
        Field {
            stamp: LiveSampleStamp,
            field_version: u64,
            spatial_parent: SpatialParent,
            value: ComponentValue,
            translation_origin: Option<[f64; 3]>,
        },
    }
    let mut doc = scene();
    let mut root = row();
    let id = root.id;
    root.set(&Transform::from_xyz(2100., 2., 3.)).unwrap();
    doc.entities.push(root);
    let baseline = PlayBaselineSnapshot::for_instance(doc.clone(), 37, LiveSceneInstanceId(2));
    let mut session = EditorSession::new(EditorDocument::new(doc).unwrap(), registry());
    let read = |x, origin, whole| {
        let mut sample = sample(id, x);
        if whole {
            sample.field.path = "translation".parse().unwrap();
            sample.value = Transform::from_xyz(x as f32, 2., 3.)
                .get_field(&sample.field.path)
                .unwrap();
        }
        let pending = PendingLiveReply {
            ticket: LiveRequestTicket {
                session: 1,
                sequence: 2,
            },
            deadline: Instant::now(),
            kind: ReplyKind::Field {
                session_epoch: 37,
                field: sample.field,
            },
            result: None,
        };
        let reply = nara_reflect::runtime_wire::encode_json(&Reply::Field {
            stamp: sample.stamp,
            value: sample.value,
            field_version: 7,
            spatial_parent: SpatialParent::Root,
            translation_origin: origin,
        })
        .unwrap();
        let LiveReply::Field(sample) = pending.decode(&reply).unwrap() else {
            panic!()
        };
        sample
    };
    let origin = Some([2048., 0., 0.]);
    assert_eq!(read(52., None, false).value, scalar(52.));
    for whole in [true, false] {
        assert_eq!(
            baseline.diff(&session, &read(52., origin, whole)).unwrap(),
            LiveFieldDiff3Way::Unchanged
        );
    }
    for (authored, offset) in [(0.1_f32, 2048_f32), (1., 33554432.)] {
        let runtime = authored - offset;
        let origin = Some([f64::from(offset), 0., 0.]);
        let mut scene = scene();
        let mut root = row();
        root.set(&Transform::from_xyz(authored, 2., 3.)).unwrap();
        scene.entities.push(root);
        let baseline =
            PlayBaselineSnapshot::for_instance(scene.clone(), 37, LiveSceneInstanceId(2));
        let mut editor = EditorSession::new(EditorDocument::new(scene).unwrap(), registry());
        for whole in [false, true] {
            let unchanged = read(f64::from(runtime), origin, whole);
            assert_eq!(
                baseline.diff(&editor, &unchanged).unwrap(),
                LiveFieldDiff3Way::Unchanged
            );
            let review = PostPlayReview::new(baseline.clone(), None, false, [unchanged]).unwrap();
            assert!(review.pending_changes(&editor).unwrap().is_empty());
            assert_eq!(
                review
                    .keep_all(&mut editor, Default::default())
                    .unwrap()
                    .captured_count,
                0
            );
            let edit = read(f64::from(runtime.next_up()), origin, whole);
            assert_eq!(
                baseline.diff(&editor, &edit).unwrap(),
                LiveFieldDiff3Way::LiveOnlyChanged
            );
        }
        let mut vector = read(f64::from(runtime), origin, true);
        let axis = ComponentFieldPath::from_fields(["y"]);
        *vector.value.get_path_mut(&axis).unwrap() = scalar(4.);
        *vector
            .translation
            .as_mut()
            .unwrap()
            .raw_value
            .get_path_mut(&axis)
            .unwrap() = scalar(4.);
        baseline
            .capture_live_batch(&mut editor, &[vector], Default::default())
            .unwrap();
        assert_eq!(
            editor.preview_scene().entities[0]
                .typed::<Transform>()
                .unwrap()
                .unwrap()
                .translation
                .x,
            authored
        );
    }
    let moved = read(53., origin, true);
    let report = baseline
        .capture_live_batch(&mut session, &[moved], BatchCapturePolicy::default())
        .unwrap();
    assert_eq!(report.captured_count, 1);
    assert_eq!(
        session.preview_scene().entities[0]
            .typed::<Transform>()
            .unwrap()
            .unwrap()
            .translation
            .x,
        2101.
    );
}

#[test]
fn authoring_reparent_after_sampling_detaches_the_translation() {
    let mut source = scene();
    let root = row();
    let child = root.id;
    let mut parent = row();
    parent.id = "0193f300-657f-7000-8000-000000000101".parse().unwrap();
    let id = parent.id;
    source.entities.extend([root, parent]);
    let baseline = PlayBaselineSnapshot::for_instance(source.clone(), 37, LiveSceneInstanceId(2));
    let mut editor = EditorSession::new(EditorDocument::new(source).unwrap(), registry());
    let mut live = sample(child, 14.);
    live.translation = Some(Box::new(TranslationSample {
        raw_value: live.value.clone(),
        origin: None,
        spatial_parent: SpatialParent::Root,
    }));
    let review = PostPlayReview::new(baseline, None, false, [live]).unwrap();
    editor
        .apply(EditorCommand::Reparent {
            entities: vec![child],
            parent: Some(id),
        })
        .unwrap();
    let report = review
        .keep_all(&mut editor, BatchCapturePolicy::OverwriteConflicts)
        .unwrap();
    assert_eq!(report.detached.len(), 1);
    assert_eq!(report.captured_count, 0);
}

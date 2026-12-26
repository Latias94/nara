use nara_dev_protocol::dev_channel::{DevChannelFrame, DevFrameEncoding, TOPIC_BRIDGE};
use nara_reflect::{ComponentCapability, ComponentSchema, ComponentSchemaCatalog, Schema};
use nara_scene::{
    authoring::{PrefabInstance, SceneComponent, SceneEntity, builtin_component_schemas},
    spatial::{RenderOrder2d, Transform},
};

use super::{
    protocol::{PLAY_BRIDGE_PROTOCOL_VERSION, valid_receipt},
    *,
};
use crate::play::flatten_snapshot;
use crate::{DocumentWorkspace, EditorCommand, EditorDocument, EditorRegistry, EditorSession};

mod audit;

fn scene() -> SceneDocument {
    SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap())
}

fn row() -> SceneEntity {
    let mut row = SceneEntity::new(
        "e66193e0-2e80-4a44-934a-08330b93cb75".parse().unwrap(),
        "Pilot",
    );
    row.set(&Transform::from_xy(10.0, 0.0)).unwrap();
    row
}

fn registry() -> EditorRegistry {
    EditorRegistry::new(
        builtin_component_schemas().unwrap(),
        ComponentSchemaCatalog::default(),
    )
    .unwrap()
}

fn sample(entity: EntityUuid, value: f64) -> LiveFieldSample {
    LiveFieldSample {
        field_version: None,
        translation: None,
        stamp: LiveSampleStamp {
            session_epoch: 37,
            control_gen: 5,
            fixed_tick: 13,
            sample_phase: SamplePhase::Paused,
        },
        field: LiveFieldAddress {
            target: LiveEntityAddress {
                instance: LiveSceneInstanceId(2),
                entity,
            },
            component: ComponentTypeId::new(Transform::COMPONENT_ID),
            path: "translation.x".parse().unwrap(),
        },
        value: scalar(value),
    }
}

fn scalar(value: f64) -> ComponentValue {
    ComponentValue::f64(value).unwrap()
}

fn apply(session: &mut EditorSession, sample: &LiveFieldSample, value: f64) {
    session
        .apply(EditorCommand::SetField {
            entities: vec![sample.field.target.entity],
            component: sample.field.component.clone(),
            path: sample.field.path.clone(),
            value: scalar(value),
        })
        .unwrap();
}

fn local() -> (PlayBaselineSnapshot, EditorSession, LiveFieldSample) {
    let mut scene = scene();
    let row = row();
    let sample = sample(row.id, 12.0);
    scene.entities.push(row);
    let baseline = PlayBaselineSnapshot::for_instance(scene.clone(), 37, LiveSceneInstanceId(2));
    (
        baseline,
        EditorSession::new(EditorDocument::new(scene).unwrap(), registry()),
        sample,
    )
}

#[test]
fn batch_captures_multiple_fields_components_and_entities_in_one_undo() {
    let (baseline, mut authoring, samples) = multiple_fields();
    let before = authoring.document().scene().clone();
    let mut unchanged = samples[0].clone();
    unchanged.value = scalar(10.0);
    let revision = authoring.revision();
    let report = baseline
        .capture_live_batch(&mut authoring, &[unchanged], BatchCapturePolicy::default())
        .unwrap();
    assert_eq!(report.captured_count, 0);
    assert_eq!(authoring.revision(), revision);
    assert!(!authoring.can_undo());
    let report = baseline
        .capture_live_batch(&mut authoring, &samples, BatchCapturePolicy::default())
        .unwrap();
    assert_eq!(report.captured_count, samples.len());
    for sample in &samples {
        assert_eq!(
            baseline.diff(&authoring, sample).unwrap(),
            LiveFieldDiff3Way::ConvergedSameValue
        );
    }
    let revision = authoring.revision();
    let unchanged = baseline
        .capture_live_batch(&mut authoring, &samples, BatchCapturePolicy::default())
        .unwrap();
    assert_eq!(unchanged.captured_count, 0);
    assert_eq!(authoring.revision(), revision);
    assert!(authoring.undo().unwrap());
    assert_eq!(authoring.document().scene(), &before);
    assert!(!authoring.can_undo());
}

#[test]
fn batch_rejects_a_live_value_that_would_change_in_compact_ron() {
    let (baseline, mut authoring, mut samples) = multiple_fields();
    let before = authoring.document().scene().clone();
    let revision = authoring.revision();
    samples[2].value = scalar(0.100_000_000_000_01);
    assert!(matches!(
        baseline.capture_live_batch(&mut authoring, &samples, BatchCapturePolicy::default()),
        Err(BatchCaptureError::InvalidSample { index: 2, source, .. })
            if matches!(*source, CaptureError::RoundTripMismatch)
    ));
    assert_eq!(authoring.document().scene(), &before);
    assert_eq!(authoring.revision(), revision);
    assert!(!authoring.can_undo());
}

fn multiple_fields() -> (PlayBaselineSnapshot, EditorSession, Vec<LiveFieldSample>) {
    let mut authored = scene();
    let mut first = row();
    first.set(&RenderOrder2d::default()).unwrap();
    let mut second = row();
    second.id = "e66193e0-2e80-4a44-934a-08330b93cb76".parse().unwrap();
    let x = sample(first.id, 12.0);
    let mut y = sample(first.id, 6.0);
    y.field.path = "translation.y".parse().unwrap();
    let mut order = sample(first.id, 2.0);
    order.field.component = ComponentTypeId::new(RenderOrder2d::COMPONENT_ID);
    order.field.path = "sub_order".parse().unwrap();
    let other = sample(second.id, 15.0);
    authored.entities = vec![first, second];
    let baseline = PlayBaselineSnapshot::for_instance(authored.clone(), 37, LiveSceneInstanceId(2));
    let authoring = EditorSession::new(EditorDocument::new(authored).unwrap(), registry());
    (baseline, authoring, vec![x, y, order, other])
}

#[test]
fn batch_rejects_duplicate_or_mismatched_provenance_without_an_edit() {
    let (baseline, mut authoring, mut samples) = multiple_fields();
    let before = authoring.document().scene().clone();
    let revision = authoring.revision();
    let mut duplicate = samples[0].clone();
    duplicate.value = scalar(32.0);
    assert!(matches!(
        baseline.capture_live_batch(&mut authoring, &[samples[0].clone(), duplicate], BatchCapturePolicy::default()),
        Err(BatchCaptureError::DuplicateField { index: 1, field }) if field == samples[0].field
    ));
    samples[2].field.target.instance = LiveSceneInstanceId(3);
    assert!(matches!(
        baseline.capture_live_batch(&mut authoring, &samples, BatchCapturePolicy::OverwriteConflicts),
        Err(BatchCaptureError::InvalidSample { index: 2, source, .. })
            if matches!(*source, CaptureError::ProvenanceMismatch)
    ));
    assert_eq!(authoring.document().scene(), &before);
    assert_eq!(authoring.revision(), revision);
    assert!(!authoring.can_undo());
}

#[test]
fn batch_conflict_policies_report_decisions_and_preserve_a_single_undo() {
    let (baseline, mut authoring, samples) = multiple_fields();
    apply(&mut authoring, &samples[0], 20.0);
    apply(&mut authoring, &samples[1], 30.0);
    let before = authoring.document().scene().clone();
    let revision = authoring.revision();
    let Err(BatchCaptureError::Conflicts(conflicts)) =
        baseline.capture_live_batch(&mut authoring, &samples, BatchCapturePolicy::default())
    else {
        panic!("expected unresolved conflicts");
    };
    assert_eq!(conflicts.len(), 2);
    assert_eq!(conflicts[0].field, samples[0].field);
    assert_eq!(conflicts[0].values.baseline, scalar(10.0));
    assert_eq!(conflicts[0].values.live, scalar(12.0));
    assert_eq!(conflicts[0].values.authoring, scalar(20.0));
    assert_eq!(conflicts[1].field, samples[1].field);
    assert_eq!(authoring.document().scene(), &before);
    assert_eq!(authoring.revision(), revision);

    let mut with_detached = samples.clone();
    with_detached[0].stamp.session_epoch += 1;
    apply(&mut authoring, &samples[3], 21.0);
    assert!(matches!(
        baseline.capture_live_batch(&mut authoring, &with_detached, BatchCapturePolicy::default()),
        Err(BatchCaptureError::Conflicts(found))
            if found.len() == 2 && found[0] == conflicts[1] && found[1].field == samples[3].field
    ));
    assert!(authoring.undo().unwrap());
    let revision = authoring.revision();

    let skipped = baseline
        .capture_live_batch(
            &mut authoring,
            &samples[..2],
            BatchCapturePolicy::SkipConflicts,
        )
        .unwrap();
    assert_eq!(skipped.skipped_conflicts, conflicts);
    assert_eq!(skipped.captured_count, 0);
    assert_eq!(authoring.revision(), revision);

    let incomplete = BatchCapturePolicy::PerField(BTreeMap::from([(
        samples[0].field.clone(),
        CaptureResolution::OverwriteWithLive,
    )]));
    assert!(matches!(
        baseline.capture_live_batch(&mut authoring, &samples, incomplete),
        Err(BatchCaptureError::Conflicts(remaining)) if remaining == conflicts[1..]
    ));
    assert_eq!(authoring.revision(), revision);

    let per_field = BatchCapturePolicy::PerField(BTreeMap::from([
        (
            samples[0].field.clone(),
            CaptureResolution::OverwriteWithLive,
        ),
        (
            samples[1].field.clone(),
            CaptureResolution::PreserveAuthoring,
        ),
    ]));
    for (policy, expected_skipped) in [
        (BatchCapturePolicy::SkipConflicts, &conflicts[..]),
        (BatchCapturePolicy::OverwriteConflicts, &conflicts[..0]),
        (per_field, &conflicts[1..]),
    ] {
        let report = baseline
            .capture_live_batch(&mut authoring, &samples, policy)
            .unwrap();
        assert_eq!(report.skipped_conflicts, expected_skipped);
        assert_eq!(
            report.captured_count,
            samples.len() - expected_skipped.len()
        );
        for sample in &samples {
            let expected = if expected_skipped
                .iter()
                .any(|conflict| conflict.field == sample.field)
            {
                LiveFieldDiff3Way::ConflictBothChanged
            } else {
                LiveFieldDiff3Way::ConvergedSameValue
            };
            assert_eq!(baseline.diff(&authoring, sample).unwrap(), expected);
        }
        assert!(authoring.undo().unwrap());
        assert_eq!(authoring.document().scene(), &before);
    }
    assert!(authoring.undo().unwrap());
    assert!(authoring.undo().unwrap());
    assert!(!authoring.can_undo());
}

#[test]
fn workspace_capture_restores_prefab_overrides_and_preserves_paired_history() {
    let mut prefab = SceneDocument::new("984b4fef-996d-4cfc-b84a-3cd00a0a8209".parse().unwrap());
    let asset = AssetId::try_from_uuid(prefab.id.as_uuid()).unwrap();
    prefab.entities.push(row());
    let mut authored = scene();
    let entity = "e66193e0-2e80-4a44-934a-08330b93cb77".parse().unwrap();
    let mut root = SceneEntity::new(entity, "Instance");
    root.prefab = Some(PrefabInstance::new(asset));
    authored.entities.push(root);

    let mut workspace = DocumentWorkspace::new();
    let source = workspace
        .open_prefab(
            asset,
            EditorSession::new(EditorDocument::new(prefab.clone()).unwrap(), registry()),
        )
        .unwrap();
    let document = workspace
        .open_scene(EditorSession::new(
            EditorDocument::new(authored).unwrap(),
            registry(),
        ))
        .unwrap();
    let x = sample(entity, 14.0);
    let mut y = sample(entity, 7.0);
    y.field.path = "translation.y".parse().unwrap();
    let set = |sample: &LiveFieldSample, value| EditorCommand::SetField {
        entities: vec![entity],
        component: sample.field.component.clone(),
        path: sample.field.path.clone(),
        value: scalar(value),
    };
    workspace.apply(document, set(&y, 4.0)).unwrap();
    let edit = workspace
        .session(document)
        .unwrap()
        .prefab_overrides(entity)
        .pop()
        .unwrap();
    let plan = workspace.prepare_prefab_apply(document, &edit).unwrap();
    workspace.confirm_prefab_apply(plan).unwrap();
    workspace.apply(document, set(&x, 11.0)).unwrap();

    let session = workspace.session(document).unwrap();
    let before = session.document().scene().clone();
    let flat = flatten_snapshot(
        &before,
        session.prefab_sources(),
        session.registry().catalog(),
    )
    .unwrap()
    .unwrap();
    let baseline = PlayBaselineSnapshot::for_instance(flat, 37, LiveSceneInstanceId(2));
    let source_before = workspace
        .session(source)
        .unwrap()
        .document()
        .scene()
        .clone();
    let report = baseline
        .capture_live_batch_in_workspace(
            &mut workspace,
            document,
            &[x.clone(), y.clone()],
            BatchCapturePolicy::default(),
        )
        .unwrap();
    assert_eq!(report.captured_count, 2);
    let session = workspace.session(document).unwrap();
    assert_eq!(session.prefab_overrides(entity).len(), 2);
    assert_eq!(
        baseline.diff(session, &x).unwrap(),
        LiveFieldDiff3Way::ConvergedSameValue
    );
    assert_eq!(
        baseline.diff(session, &y).unwrap(),
        LiveFieldDiff3Way::ConvergedSameValue
    );
    assert_eq!(
        workspace.session(source).unwrap().document().scene(),
        &source_before
    );
    assert!(workspace.undo(document).unwrap());
    assert_eq!(
        workspace.session(document).unwrap().document().scene(),
        &before
    );
    assert!(workspace.undo(document).unwrap());
    assert!(
        workspace
            .session(document)
            .unwrap()
            .prefab_overrides(entity)
            .is_empty()
    );
    assert!(workspace.undo(document).unwrap());
    assert_eq!(
        workspace.session(source).unwrap().document().scene(),
        &prefab
    );
    assert_eq!(
        workspace
            .session(document)
            .unwrap()
            .prefab_overrides(entity)
            .len(),
        1
    );
}

#[test]
fn post_play_review_recomputes_pending_changes_after_capture_undo_and_deletion() {
    let (baseline, mut authoring, samples) = multiple_fields();
    let review = PostPlayReview::new(baseline, None, false, samples.clone()).unwrap();
    assert_eq!(review.pending_changes(&authoring).unwrap().len(), 4);
    let first = &samples[0];
    review
        .baseline
        .capture_live_value(&mut authoring, first, CaptureResolution::default())
        .unwrap();
    assert!(!review.pending_changes(&authoring).unwrap().iter().any(|pending| {
        matches!(pending, PendingLiveChange::Changed { sample, .. } if sample.field == first.field)
    }));
    assert!(authoring.undo().unwrap());
    assert_eq!(review.pending_changes(&authoring).unwrap().len(), 4);

    let deleted = &samples[3];
    authoring
        .apply(EditorCommand::Delete(vec![deleted.field.target.entity]))
        .unwrap();
    let pending = review.pending_changes(&authoring).unwrap();
    let detached = DetachedLiveField {
        field: deleted.field.clone(),
        reason: DetachedLiveReason::MissingAuthoringField,
    };
    assert!(pending.contains(&PendingLiveChange::Detached(detached.clone())));
    assert_eq!(
        pending
            .iter()
            .filter(|change| matches!(change, PendingLiveChange::Changed { .. }))
            .count(),
        3
    );
    let before = authoring.document().scene().clone();
    let report = review
        .keep_all(&mut authoring, BatchCapturePolicy::default())
        .unwrap();
    assert_eq!(report.captured_count, 3);
    assert_eq!(report.detached, [detached]);
    assert!(authoring.undo().unwrap());
    assert_eq!(authoring.document().scene(), &before);
}

#[test]
fn review_keep_scopes_each_commit_one_undo() {
    let (baseline, mut authoring, samples) = multiple_fields();
    let review = PostPlayReview::new(baseline, None, false, samples.clone()).unwrap();
    let entity = samples[0].field.target.entity;
    let component = &samples[0].field.component;
    let s = samples[3].field.clone();
    let before = authoring.document().scene().clone();
    for expected in 1..=4 {
        let policy = BatchCapturePolicy::default();
        let report = match expected {
            1 => review.keep_fields(&mut authoring, std::slice::from_ref(&s), policy),
            2 => review.keep_component(&mut authoring, entity, component, policy),
            3 => review.keep_entity(&mut authoring, entity, policy),
            _ => review.keep_all(&mut authoring, policy),
        }
        .unwrap();
        assert_eq!(report.captured_count, expected);
        let pending = review.pending_changes(&authoring).unwrap();
        let remaining = match expected {
            1 => &samples[..3],
            _ => &samples[expected..],
        };
        assert_eq!(pending.len(), remaining.len());
        for (actual, expected) in pending.iter().zip(remaining) {
            assert!(
                matches!(actual, PendingLiveChange::Changed { sample, .. } if sample == expected)
            );
        }
        assert!(authoring.undo().unwrap());
        assert_eq!(authoring.document().scene(), &before);
        assert!(!authoring.can_undo());
    }
}

#[test]
fn review_cache_updates_existing_addresses_evicts_oldest_and_rejects_wrong_epoch() {
    let (baseline, _, first) = local();
    let at = |index: usize| {
        let mut sample = first.clone();
        sample.field.path = format!("translation[{index}]").parse().unwrap();
        sample
    };
    let mut refreshed = at(0);
    refreshed.value = scalar(30.0);
    let review = PostPlayReview::new(
        baseline.clone(),
        None,
        false,
        (0..LIVE_SAMPLE_CACHE_CAPACITY)
            .map(at)
            .chain([refreshed.clone(), at(LIVE_SAMPLE_CACHE_CAPACITY)]),
    )
    .unwrap();
    assert_eq!(review.latest_samples().len(), LIVE_SAMPLE_CACHE_CAPACITY);
    assert!(review.latest_samples().any(|sample| sample == &refreshed));
    assert!(
        !review
            .latest_samples()
            .any(|sample| sample.field == at(1).field)
    );
    assert_eq!(
        review.latest_samples().last(),
        Some(&at(LIVE_SAMPLE_CACHE_CAPACITY))
    );
    let mut wrong = first;
    wrong.stamp.session_epoch += 1;
    assert!(matches!(
        PostPlayReview::new(baseline, None, false, [wrong]),
        Err(CaptureError::ProvenanceMismatch)
    ));
}

#[test]
fn capability_discovery_binds_a_distinct_entry_asset_and_never_rebinds() {
    let mut source = scene();
    let mut entity = row();
    entity.set(&Transform::default()).unwrap();
    let mut sample = sample(entity.id, 12.0);
    sample.field.component = ComponentTypeId::new(Transform::COMPONENT_ID);
    source.entities.push(entity);
    let mut session = EditorSession::new(EditorDocument::new(source).unwrap(), registry());
    let asset: AssetId = "fa8ab534-212d-46e1-a170-2dc0ed468598".parse().unwrap();
    let mut baseline = PlayBaselineSnapshot::for_launch(
        session.document().scene().clone(),
        session.registry().catalog().clone(),
        Some(asset),
    );
    assert_ne!(asset.as_uuid(), baseline.document_id().as_uuid());
    let mut capabilities = LiveCapabilities {
        protocol_version: PLAY_BRIDGE_PROTOCOL_VERSION,
        stamp: sample.stamp,
        scene_revision: 1,
        main_scene: Some(LiveScene {
            instance: sample.field.target.instance,
            asset: "984b4fef-996d-4cfc-b84a-3cd00a0a8209".parse().unwrap(),
        }),
        startup_document: Some(baseline.document_id()),
        components: Vec::new(),
        registered_actions: Vec::new(),
        callable_actions: Vec::new(),
        limits: LiveBridgeLimits {
            max_batch_ops: 1,
            max_page_size: 1,
            max_bulk_transforms: 1,
        },
        supported_fence_checks: Vec::new(),
        idempotency_window_capacity: 1,
        max_reliable_callers: 1,
    };
    baseline.bind_main_scene(&capabilities);
    assert_eq!(baseline.provenance(sample.field.target.entity), None);
    capabilities.main_scene.as_mut().unwrap().asset = asset;
    for unsupported in [0, 2, 3, 4, 5] {
        capabilities.protocol_version = unsupported;
        baseline.bind_main_scene(&capabilities);
        assert_eq!(baseline.provenance(sample.field.target.entity), None);
    }
    capabilities.protocol_version = PLAY_BRIDGE_PROTOCOL_VERSION;
    baseline.bind_main_scene(&capabilities);
    capabilities.main_scene.as_mut().unwrap().instance = LiveSceneInstanceId(40);
    capabilities.stamp.session_epoch += 1;
    baseline.bind_main_scene(&capabilities);
    assert_eq!(
        baseline.provenance(sample.field.target.entity),
        Some(PlayProvenance {
            session_epoch: sample.stamp.session_epoch,
            target: sample.field.target,
        })
    );
    #[derive(Serialize)]
    #[serde(rename_all = "snake_case")]
    enum ReadReply {
        Field {
            stamp: LiveSampleStamp,
            field_version: u64,
            spatial_parent: SpatialParent,
            value: ComponentValue,
        },
    }
    let pending = PendingLiveReply {
        ticket: LiveRequestTicket {
            session: 1,
            sequence: 2,
        },
        deadline: Instant::now(),
        kind: ReplyKind::Field {
            session_epoch: sample.stamp.session_epoch,
            field: sample.field.clone(),
        },
        result: None,
    };
    let reply = nara_reflect::runtime_wire::encode_json(&ReadReply::Field {
        stamp: sample.stamp,
        field_version: 0,
        spatial_parent: SpatialParent::Root,
        value: sample.value,
    })
    .unwrap();
    let LiveReply::Field(sample) = pending.decode(&reply).unwrap() else {
        panic!("expected a stamped field")
    };
    assert_eq!(baseline.mounted_asset(), Some(asset));
    assert_eq!(
        baseline.diff(&session, &sample).unwrap(),
        LiveFieldDiff3Way::LiveOnlyChanged
    );
    assert!(
        baseline
            .capture_live_value(&mut session, &sample, CaptureResolution::default())
            .unwrap()
    );
}

#[test]
fn compares_all_five_diffs_against_the_immutable_play_start() {
    let (baseline, _, mut sample) = local();
    for (live, authored, diff) in [
        (10.0, 10.0, LiveFieldDiff3Way::Unchanged),
        (12.0, 10.0, LiveFieldDiff3Way::LiveOnlyChanged),
        (10.0, 13.0, LiveFieldDiff3Way::AuthoringOnlyChanged),
        (12.0, 12.0, LiveFieldDiff3Way::ConvergedSameValue),
        (12.0, 13.0, LiveFieldDiff3Way::ConflictBothChanged),
    ] {
        let (_, mut session, _) = local();
        apply(&mut session, &sample, authored);
        sample.value = scalar(live);
        assert_eq!(baseline.diff(&session, &sample).unwrap(), diff);
    }
}

#[test]
fn captures_the_stamped_local_value_in_one_undoable_edit() {
    let (baseline, mut session, sample) = local();
    assert_eq!(
        baseline.provenance(sample.field.target.entity),
        Some(PlayProvenance {
            session_epoch: sample.stamp.session_epoch,
            target: sample.field.target,
        })
    );
    let mut wrong = sample.clone();
    wrong.stamp.session_epoch += 1;
    assert!(matches!(
        baseline.capture_live_value(&mut session, &wrong, CaptureResolution::default()),
        Err(CaptureError::ProvenanceMismatch)
    ));
    wrong.stamp = sample.stamp;
    wrong.field.target.instance = LiveSceneInstanceId(3);
    assert!(matches!(
        baseline.diff(&session, &wrong),
        Err(CaptureError::ProvenanceMismatch)
    ));
    let before = session.document().scene().clone();
    assert!(
        baseline
            .capture_live_value(&mut session, &sample, CaptureResolution::default())
            .unwrap()
    );
    assert_eq!(
        baseline.diff(&session, &sample).unwrap(),
        LiveFieldDiff3Way::ConvergedSameValue
    );
    assert!(
        !baseline
            .capture_live_value(&mut session, &sample, CaptureResolution::default())
            .unwrap()
    );
    assert!(session.undo().unwrap());
    assert_eq!(session.document().scene(), &before);
    assert!(!session.can_undo());
}

#[test]
fn xy_capture_preserves_geometric_z_quaternion_scale_and_painter_order() {
    use nara_core::{Quat, Vec3};

    let pose = Transform {
        translation: Vec3::new(10.0, 20.0, 30.0),
        rotation: Quat::from_rotation_y(0.7),
        scale: Vec3::new(-2.0, 3.0, 4.0),
    };
    let order = RenderOrder2d {
        sub_order: 6.0,
        ..Default::default()
    };
    let mut authored = scene();
    let mut entity = row();
    entity.set(&pose).unwrap();
    entity.set(&order).unwrap();
    let mut horizontal = sample(entity.id, 12.0);
    horizontal.field.path = "translation.x".parse().unwrap();
    let mut vertical = horizontal.clone();
    vertical.field.path = "translation.y".parse().unwrap();
    vertical.value = scalar(24.0);
    authored.entities.push(entity);
    let baseline = PlayBaselineSnapshot::for_instance(authored.clone(), 37, LiveSceneInstanceId(2));
    let mut session =
        EditorSession::new(EditorDocument::new(authored.clone()).unwrap(), registry());
    let result = baseline
        .capture_live_batch(
            &mut session,
            &[horizontal, vertical],
            BatchCapturePolicy::default(),
        )
        .unwrap();
    assert_eq!(result.captured_count, 2);
    let changed = &session.document().scene().entities[0];
    assert_eq!(
        changed.typed::<Transform>().unwrap(),
        Some(Transform {
            translation: Vec3::new(12.0, 24.0, 30.0),
            ..pose
        })
    );
    assert_eq!(changed.typed::<RenderOrder2d>().unwrap(), Some(order));
    let schemas = session.registry().catalog();
    let reopened = SceneDocument::parse_with(
        &session
            .document()
            .scene()
            .to_ron_with(schemas.components())
            .unwrap(),
        schemas.components(),
    )
    .unwrap();
    assert_eq!(
        reopened.entities[0].typed::<Transform>().unwrap(),
        changed.typed::<Transform>().unwrap()
    );
    assert!(session.undo().unwrap());
    assert_eq!(session.document().scene(), &authored);
    assert!(!session.can_undo());
}

#[test]
fn capture_creates_an_instance_override_and_does_not_edit_the_source_prefab() {
    let mut authored = scene();
    let mut prefab = SceneDocument::new("984b4fef-996d-4cfc-b84a-3cd00a0a8209".parse().unwrap());
    let asset = AssetId::try_from_uuid(prefab.id.as_uuid()).unwrap();
    prefab.entities.push(row());
    let instance = "e66193e0-2e80-4a44-934a-08330b93cb77".parse().unwrap();
    let mut root = SceneEntity::new(instance, "Instance");
    root.prefab = Some(PrefabInstance::new(asset));
    authored.entities.push(root);
    let prefabs = BTreeMap::from([(asset, prefab)]);
    let editor_registry = registry();
    let captured = flatten_snapshot(&authored, &prefabs, editor_registry.catalog())
        .unwrap()
        .unwrap();
    let baseline = PlayBaselineSnapshot::for_instance(captured, 37, LiveSceneInstanceId(2));
    let mut session = EditorSession::new(EditorDocument::new(authored).unwrap(), editor_registry);
    session.set_prefabs(prefabs).unwrap();
    let sample = sample(instance, 14.0);
    assert!(
        baseline
            .capture_live_value(&mut session, &sample, CaptureResolution::default())
            .unwrap()
    );
    let mount = session.document().scene().entities[0]
        .prefab
        .as_ref()
        .unwrap();
    assert_eq!(mount.overrides.len(), 1);
    assert_eq!(
        baseline.diff(&session, &sample).unwrap(),
        LiveFieldDiff3Way::ConvergedSameValue
    );
    assert!(session.undo().unwrap());
    let mount = session.document().scene().entities[0]
        .prefab
        .as_ref()
        .unwrap();
    assert!(mount.overrides.is_empty());
    assert_eq!(
        baseline.diff(&session, &sample).unwrap(),
        LiveFieldDiff3Way::LiveOnlyChanged
    );
    assert!(!session.can_undo());

    let authored = session.document().scene().clone();
    let mut replaced = authored;
    let other: AssetId = "408ba119-f52c-4b1f-a47d-7caa17bd208e".parse().unwrap();
    replaced.entities[0].prefab = Some(PrefabInstance::new(other));
    let other_source = session.prefab_sources()[&asset].clone();
    let mut replaced = EditorSession::new(EditorDocument::new(replaced).unwrap(), registry());
    replaced
        .set_prefabs(BTreeMap::from([(other, other_source)]))
        .unwrap();
    assert!(matches!(
        baseline.capture_live_value(&mut replaced, &sample, CaptureResolution::OverwriteWithLive),
        Err(CaptureError::ProvenanceMismatch)
    ));
    assert!(!replaced.can_undo());
}

#[test]
fn capture_rejects_an_unsaveable_path_reference_before_changing_authoring_or_undo() {
    use nara_core::source::AssetRef;
    use nara_reflect::{
        AssetReferenceDemand, ComponentCapability, ComponentFieldId, ComponentFieldSchema,
        ComponentSchemaVersion, ComponentValueShape, encode_asset_reference_value,
    };

    let component = ComponentTypeId::new("test.asset-link");
    let path: ComponentFieldPath = "source".parse().unwrap();
    let version = ComponentSchemaVersion::ONE;
    let schema = ComponentSchema::new(component.clone(), "AssetLink", version)
        .with_capabilities([ComponentCapability::Edit])
        .with_fields([ComponentFieldSchema::required(
            ComponentFieldId::new("source"),
            "source",
            path.clone(),
            ComponentValueShape::asset_ref(AssetReferenceDemand::Immediate),
        )
        .with_capabilities([ComponentCapability::AssetRef, ComponentCapability::Edit])]);
    let registry = EditorRegistry::new(
        builtin_component_schemas().unwrap(),
        ComponentSchemaCatalog::from_components(vec![schema]).unwrap(),
    )
    .unwrap();
    let mut scene = scene();
    let mut entity = row();
    let mut live = sample(entity.id, 0.0);
    live.field.component = component.clone();
    live.field.path = path;
    let asset = "fa8ab534-212d-46e1-a170-2dc0ed468598".parse().unwrap();
    entity.components.insert(
        component,
        SceneComponent::known(
            version,
            ComponentValue::map([("source", ComponentValue::AssetReference(asset))]),
        ),
    );
    scene.entities.push(entity);
    let baseline = PlayBaselineSnapshot::for_instance(scene.clone(), 37, LiveSceneInstanceId(2));
    let mut authoring = EditorSession::new(EditorDocument::new(scene).unwrap(), registry);
    let before = authoring.document().scene().clone();
    live.value = encode_asset_reference_value(&AssetRef::path("untracked.png").unwrap()).unwrap();
    let result = baseline.capture_live_value(&mut authoring, &live, CaptureResolution::default());
    assert!(
        matches!(
            result,
            Err(CaptureError::Editor(EditorError::NonCompactAssetReference(
                _
            )))
        ),
        "{result:?}"
    );
    assert_eq!(authoring.document().scene(), &before);
    assert!(!authoring.can_undo());

    let x = sample(live.field.target.entity, 14.0);
    let mut y = sample(live.field.target.entity, 5.0);
    y.field.path = "translation.y".parse().unwrap();
    let revision = authoring.revision();
    let result =
        baseline.capture_live_batch(&mut authoring, &[x, y, live], BatchCapturePolicy::default());
    assert!(
        matches!(result, Err(BatchCaptureError::InvalidSample { index: 2, source, .. })
        if matches!(*source, CaptureError::Editor(EditorError::NonCompactAssetReference(_))))
    );
    assert_eq!(authoring.document().scene(), &before);
    assert_eq!(authoring.revision(), revision);
    assert!(!authoring.can_undo());
}

#[test]
fn compares_in_the_compact_float_domain_but_undo_keeps_the_authored_value() {
    let (_, session, mut live) = local();
    let mut authored = session.document().scene().clone();
    let original = 0.100_000_000_000_01;
    *authored.entities[0]
        .components
        .get_mut(&live.field.component)
        .unwrap()
        .value_mut()
        .unwrap()
        .get_path_mut(&live.field.path)
        .unwrap() = scalar(original);
    live.value = scalar(f64::from(original as f32));
    let baseline = PlayBaselineSnapshot::for_instance(authored.clone(), 37, LiveSceneInstanceId(2));
    let mut session =
        EditorSession::new(EditorDocument::new(authored.clone()).unwrap(), registry());
    assert_eq!(
        baseline.diff(&session, &live).unwrap(),
        LiveFieldDiff3Way::Unchanged
    );
    live.value = scalar(2.0);
    assert!(
        baseline
            .capture_live_value(&mut session, &live, CaptureResolution::default())
            .unwrap()
    );
    assert!(session.undo().unwrap());
    assert_eq!(session.document().scene(), &authored);
}

#[test]
fn captures_an_omitted_nested_default_and_undo_restores_its_absence() {
    use nara_reflect::{
        ComponentFieldId, ComponentFieldSchema, ComponentSchemaVersion, ComponentValueKind,
    };

    let component = ComponentTypeId::new("test.optional-settings");
    let path: ComponentFieldPath = "group.amount".parse().unwrap();
    let version = ComponentSchemaVersion::ONE;
    let schema = ComponentSchema::new(component.clone(), "OptionalSettings", version)
        .with_capabilities([ComponentCapability::Edit])
        .with_fields(["amount", "rate"].map(|name| {
            ComponentFieldSchema::optional_with_default(
                ComponentFieldId::new(name),
                name,
                format!("group.{name}").parse().unwrap(),
                ComponentValueKind::F64,
                scalar(1.0),
            )
            .with_capability(ComponentCapability::Edit)
        }));
    let registry = EditorRegistry::new(
        builtin_component_schemas().unwrap(),
        ComponentSchemaCatalog::from_components([schema]).unwrap(),
    )
    .unwrap();
    let mut authored = scene();
    let mut entity = row();
    let mut live = sample(entity.id, 1.0);
    live.field.component = component.clone();
    live.field.path = path;
    entity.components.insert(
        component,
        SceneComponent::known(version, ComponentValue::Map(BTreeMap::new())),
    );
    authored.entities.push(entity);
    let baseline = PlayBaselineSnapshot::for_instance(authored.clone(), 37, LiveSceneInstanceId(2));
    let mut editor = EditorSession::new(EditorDocument::new(authored.clone()).unwrap(), registry);
    assert_eq!(
        baseline.diff(&editor, &live).unwrap(),
        LiveFieldDiff3Way::Unchanged
    );
    live.value = scalar(2.0);
    assert!(
        baseline
            .capture_live_value(&mut editor, &live, CaptureResolution::default())
            .unwrap()
    );
    assert!(editor.undo().unwrap());
    assert_eq!(editor.document().scene(), &authored);

    let mut other = live.clone();
    other.field.path = "group.rate".parse().unwrap();
    other.value = scalar(3.0);
    let samples = [live, other];
    assert_eq!(
        baseline
            .capture_live_batch(&mut editor, &samples, BatchCapturePolicy::default())
            .unwrap()
            .captured_count,
        2
    );
    for sample in &samples {
        assert_eq!(
            baseline.diff(&editor, sample).unwrap(),
            LiveFieldDiff3Way::ConvergedSameValue
        );
    }
    assert!(editor.undo().unwrap());
    assert_eq!(editor.document().scene(), &authored);
    assert!(!editor.can_undo());
}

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

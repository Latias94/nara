use nara_reflect::{ComponentSchemaCatalog, Schema};
use nara_scene::{
    authoring::{PrefabInstance, SceneEntity, builtin_component_schemas},
    spatial::{Transform2d, Transform3d},
};

use super::*;
use crate::{EditorDocument, EditorRegistry};

fn scene() -> SceneDocument {
    SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap())
}

fn row() -> SceneEntity {
    let mut row = SceneEntity::new(
        "e66193e0-2e80-4a44-934a-08330b93cb75".parse().unwrap(),
        "Pilot",
    );
    row.set(&Transform2d::from_xy(10.0, 0.0)).unwrap();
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
            component: ComponentTypeId::new(Transform2d::COMPONENT_ID),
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
fn capability_discovery_binds_a_distinct_entry_asset_and_never_rebinds() {
    let mut source = scene();
    let mut entity = row();
    entity.set(&Transform3d::default()).unwrap();
    let mut sample = sample(entity.id, 12.0);
    sample.field.component = ComponentTypeId::new(Transform3d::COMPONENT_ID);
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
        protocol_version: PROTOCOL_VERSION,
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
    use nara_asset::AssetRef;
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
        .with_fields([ComponentFieldSchema::optional_with_default(
            ComponentFieldId::new("amount"),
            "amount",
            path.clone(),
            ComponentValueKind::F64,
            scalar(1.0),
        )
        .with_capability(ComponentCapability::Edit)]);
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
    pending.receive(&DevChannelFrame::ack(
        3,
        TOPIC_BRIDGE,
        DevFrameEncoding::Json,
        vec![],
    ));
    assert!(pending.result.is_none());
    pending.receive(&DevChannelFrame::ack(
        4,
        TOPIC_BRIDGE,
        DevFrameEncoding::Json,
        vec![],
    ));
    assert!(
        matches!(pending.result, Some(Err(LiveRequestError::UnknownOutcome {
            key: found, request_op_count: 1, reason: UnknownOutcomeReason::Timeout,
        })) if found == key)
    );
}

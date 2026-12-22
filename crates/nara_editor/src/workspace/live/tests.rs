use super::*;
use crate::inspector::InspectorPanel;
use fret_data::DataStore;
use nara_editor_play::play::{LiveSampleStamp, LiveSceneInstanceId, SamplePhase};
use nara_reflect::{
    ComponentCapability, ComponentFieldId, ComponentSchema, ComponentSchemaVersion,
    ComponentValueKind, ComponentValueShape,
};

fn bind(ws: &mut Workspace, entity: EntityUuid) -> LiveFieldSample {
    let baseline = PlayBaselineSnapshot::for_instance_with_schemas(
        ws.session().preview_scene().clone(),
        ws.session().registry().catalog().clone(),
        9,
        LiveSceneInstanceId(1),
    );
    let target = baseline.provenance(entity).unwrap().target;
    ws.live.baseline = Some(baseline);
    LiveFieldSample {
        field_version: None,
        translation: None,
        stamp: LiveSampleStamp {
            session_epoch: 9,
            control_gen: 1,
            fixed_tick: 2,
            sample_phase: SamplePhase::Paused,
        },
        field: LiveFieldAddress {
            target,
            component: ComponentTypeId::new("nara.Transform"),
            path: "rotation".parse().unwrap(),
        },
        value: crate::workspace::rotation_value(1.25),
    }
}

fn edit(ws: &mut Workspace, sample: &LiveFieldSample, value: ComponentValue) {
    assert!(ws.apply(EditorCommand::SetField {
        entities: vec![sample.field.target.entity],
        component: sample.field.component.clone(),
        path: sample.field.path.clone(),
        value,
    }));
}

fn status(ws: &Workspace, sample: &LiveFieldSample) -> &'static str {
    let (_, current) = ws
        .live
        .baseline
        .as_ref()
        .unwrap()
        .compared_values(ws.session(), sample)
        .unwrap();
    ws.live_field_label(&field_key(sample), Some(&current))
}

#[test]
fn failed_keep_marks_only_conflicts_and_rechecks_after_sampling_and_history() {
    let (_project, mut ws) = crate::workspace::fixture();
    let first = ws.create(Vec2::ZERO, None, None).unwrap();
    let other = ws.create(Vec2::ONE, None, None).unwrap();
    let a = bind(&mut ws, first);
    let mut b = a.clone();
    b.field.target.entity = other;
    let clear = BTreeMap::new();
    for sample in [&a, &b] {
        assert!(ws.observe_field(sample.clone(), &clear).unwrap());
    }
    edit(&mut ws, &a, crate::workspace::rotation_value(0.5));
    assert!(!ws.keep_live_all());
    assert_eq!(status(&ws, &a), "Rejected");
    assert_eq!(status(&ws, &b), "Live");
    let writes = BTreeMap::from([(a.field.path.clone(), LiveWriteState::Pending)]);
    ws.observe_field(a.clone(), &writes).unwrap();
    assert_eq!(status(&ws, &a), "Pending");
    ws.observe_field(a.clone(), &clear).unwrap();
    assert_eq!(status(&ws, &a), "Rejected");
    let mut advanced = a.clone();
    advanced.value = crate::workspace::rotation_value(1.75);
    ws.observe_field(advanced, &clear).unwrap();
    assert_eq!(status(&ws, &a), "Rejected");
    ws.observe_field(a.clone(), &clear).unwrap();
    assert!(ws.undo());
    assert_eq!(status(&ws, &a), "Live");
    assert!(ws.redo());
    assert_eq!(status(&ws, &a), "Rejected");
    edit(&mut ws, &a, a.value.clone());
    assert_eq!(status(&ws, &a), "Modified");
    ws.observe_field(a.clone(), &clear).unwrap();
    assert!(!ws.live_deltas.contains_key(&field_key(&a)));
    ws.observe_field(b.clone(), &writes).unwrap();
    assert!(ws.keep_live_all());
    assert_eq!(status(&ws, &b), "Pending");
    ws.observe_field(b.clone(), &clear).unwrap();
    assert_eq!(status(&ws, &b), "Kept");
}

fn record_sample(ws: &mut Workspace) -> LiveFieldSample {
    let entity = ws.create(Vec2::ZERO, None, None).unwrap();
    let component = ComponentTypeId::new("test.Controller");
    let scalar = ComponentValueShape::scalar(ComponentValueKind::I64);
    let root =
        ComponentValueShape::record([("gain".into(), scalar.clone()), ("limit".into(), scalar)]);
    let schema = ComponentSchema::new(component.clone(), "Controller", ComponentSchemaVersion::ONE)
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)
        .with_fields([ComponentFieldSchema::required(
            ComponentFieldId::new("settings"),
            "Settings",
            ComponentFieldPath::from_fields(["settings"]),
            root,
        )
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)]);
    let registry = EditorRegistry::new(
        builtin_component_schemas().unwrap(),
        ComponentSchemaCatalog::from_components([schema]).unwrap(),
    )
    .unwrap();
    ws.documents.set_registry_all(registry).unwrap();
    let settings = |gain, limit| {
        ComponentValue::map([
            ("gain", ComponentValue::I64(gain)),
            ("limit", ComponentValue::I64(limit)),
        ])
    };
    assert!(ws.apply(EditorCommand::SetComponent {
        entities: vec![entity],
        component: component.clone(),
        value: SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([("settings", settings(1, 2))])
        ),
    }));
    ws.select([entity]);
    let mut sample = bind(ws, entity);
    sample.field.component = component;
    sample.field.path = "settings".parse().unwrap();
    sample.value = settings(3, 4);
    sample
}

#[test]
fn record_sample_receipts_diffs_and_keep_follow_the_inspectors_leaf_paths() {
    let (_project, mut ws) = crate::workspace::fixture();
    let sample = record_sample(&mut ws);
    let mut store = DataStore::new();
    let mut panel = InspectorPanel::default();
    InspectorPanel::seed(&mut store);
    let row = |panel: &mut InspectorPanel, store: &mut DataStore, ws: &Workspace, member: &str| {
        panel.sync(store, ws, false, true);
        let id = format!("test.Controller::settings.{member}");
        let item = store
            .get(store.find_path("nara.inspector.rows").unwrap())
            .unwrap()
            .as_list()
            .unwrap()
            .iter()
            .filter_map(|item| item.as_object())
            .find(|item| item["id"].as_str() == Some(id.as_str()))
            .unwrap();
        (
            item["field_state"].as_str().unwrap().to_owned(),
            item["has_live_diff"].as_bool().unwrap(),
        )
    };
    let writes = BTreeMap::from([
        ("settings.gain".parse().unwrap(), LiveWriteState::Pending),
        ("settings.limit".parse().unwrap(), LiveWriteState::Rejected),
    ]);
    ws.observe_field(sample.clone(), &writes).unwrap();
    assert_eq!(
        row(&mut panel, &mut store, &ws, "gain"),
        ("Pending".into(), true)
    );
    assert_eq!(
        row(&mut panel, &mut store, &ws, "limit"),
        ("Rejected".into(), true)
    );
    ws.observe_field(sample.clone(), &BTreeMap::new()).unwrap();
    assert_eq!(
        row(&mut panel, &mut store, &ws, "gain"),
        ("Live".into(), true)
    );
    let review = PostPlayReview::new(
        ws.live.baseline.clone().unwrap(),
        None,
        false,
        [sample.clone()],
    )
    .unwrap();
    ws.review_live(review);
    assert_eq!(ws.live_deltas.len(), 2);
    assert!(panel.keep_live_row("test.Controller::settings.gain", &mut ws));
    assert_eq!(
        row(&mut panel, &mut store, &ws, "gain"),
        ("Kept".into(), false)
    );
    assert_eq!(
        row(&mut panel, &mut store, &ws, "limit"),
        ("Live".into(), true)
    );
    let mut leaf = sample.clone();
    leaf.field.path = "settings.gain".parse().unwrap();
    edit(&mut ws, &leaf, ComponentValue::I64(7));
    assert_eq!(
        row(&mut panel, &mut store, &ws, "gain"),
        ("Modified".into(), false)
    );
    assert!(panel.keep_live_row("test.Controller::settings.limit", &mut ws));
    assert_eq!(status(&ws, &leaf), "Modified");
}

#[test]
fn feedback_is_bounded_and_discarded_at_stop_and_review_clear() {
    let (_project, mut ws) = crate::workspace::fixture();
    let id = ws.create(Vec2::ZERO, None, None).unwrap();
    let mut sample = bind(&mut ws, id);
    sample.value = crate::workspace::rotation_value(0.);
    ws.observe_field(sample.clone(), &BTreeMap::new()).unwrap();
    assert!(ws.live.feedback.entries.is_empty());
    assert_eq!(
        ws.live_baseline_value(&field_key(&sample)),
        Some(&sample.value)
    );
    for i in 0..=MAX_FEEDBACK_FIELDS {
        sample.field.path = ComponentFieldPath::from_fields([format!("entry{i}")]);
        ws.live
            .feedback
            .update(&sample, Some(LiveWriteState::Pending), false);
    }
    assert_eq!(ws.live.feedback.entries.len(), MAX_FEEDBACK_FIELDS);
    for i in 0..4 {
        sample.field.path = ComponentFieldPath::from_fields([format!("large{i}")]);
        sample.value = ComponentValue::String("x".repeat(MAX_FEEDBACK_BYTES / 2));
        ws.live.feedback.update(&sample, None, true);
        assert!(ws.live.feedback.bytes <= MAX_FEEDBACK_BYTES);
    }
    assert_eq!(ws.live.feedback.entries.len(), 1);
    ws.finish_live();
    assert!(ws.live.feedback.entries.is_empty() && ws.live.baseline.is_none());
    crate::workspace::stage_post_play_review(&mut ws, id);
    assert!(ws.keep_live_all());
    assert!(!ws.live.feedback.entries.is_empty());
    ws.dismiss_post_play();
    assert_eq!(ws.live.feedback.bytes, 0);
    assert!(ws.live.feedback.entries.is_empty() && ws.live.baseline.is_none());
}

#[test]
fn keep_all_never_splices_quaternion_hemispheres() {
    use nara_reflect::SchemaValue;
    let (_project, mut ws) = crate::workspace::fixture();
    let id = ws.create(Vec2::ZERO, None, None).unwrap();
    let sample = bind(&mut ws, id);
    let a = std::f32::consts::FRAC_1_SQRT_2;
    let initial = nara_core::Quat::from_xyzw(0., 0., a, a);
    let live = nara_core::Quat::from_xyzw(0., 0., -a, a);
    edit(&mut ws, &sample, initial.encode().unwrap());
    let mut sample = bind(&mut ws, id);
    sample.value = live.encode().unwrap();
    ws.observe_field(sample.clone(), &BTreeMap::new()).unwrap();
    assert_eq!(ws.live_deltas.len(), 1);
    assert!(ws.live_deltas.contains_key(&field_key(&sample)));
    edit(&mut ws, &sample, (-live).encode().unwrap());
    assert!(ws.keep_live_all());
    let current = ws
        .live
        .baseline
        .as_ref()
        .unwrap()
        .compared_values(ws.session(), &sample)
        .unwrap()
        .1;
    assert_eq!(current, (-live).encode().unwrap());
    ws.observe_field(sample, &BTreeMap::new()).unwrap();
    assert!(ws.live_deltas.is_empty());
}

#[test]
fn concrete_grants_sample_only_valid_uncovered_paths() {
    let (_project, ws) = crate::workspace::fixture();
    let schema = ws
        .session()
        .registry()
        .schema(&ComponentTypeId::new("nara.Transform"))
        .unwrap();
    for (grants, expected) in [
        (vec!["translation.x"], vec!["translation.x"]),
        (
            vec!["translation.y", "translation.z", "translation.w"],
            vec!["translation.y", "translation.z"],
        ),
        (vec!["translation.x", "translation"], vec!["translation"]),
    ] {
        let scope = FieldScope::AllowList(grants.into_iter().map(|p| p.parse().unwrap()).collect());
        assert_eq!(
            readable_paths(schema, &scope)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            expected
        );
    }
}

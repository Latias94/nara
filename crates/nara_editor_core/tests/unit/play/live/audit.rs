use nara_reflect::{
    ComponentFieldId, ComponentFieldSchema, ComponentSchemaVersion, ComponentShapeMember,
    ComponentValueKind, ComponentValueShape,
};

use super::*;

#[test]
fn batch_rejects_ancestor_paths_in_both_orders_before_diffing_unchanged_children() {
    let (baseline, mut authoring, mut child) = local();
    child.value = scalar(10.0);
    let mut parent = child.clone();
    parent.field.path = "translation".parse().unwrap();
    parent.value =
        ComponentValue::map([("x", scalar(30.0)), ("y", scalar(0.0)), ("z", scalar(0.0))]);
    let before = authoring.document().scene().clone();
    let revision = authoring.revision();
    assert_eq!(
        baseline.diff(&authoring, &child).unwrap(),
        LiveFieldDiff3Way::Unchanged
    );

    for samples in [
        [parent.clone(), child.clone()],
        [child.clone(), parent.clone()],
    ] {
        assert!(matches!(
            baseline.capture_live_batch(&mut authoring, &samples, BatchCapturePolicy::default()),
            Err(BatchCaptureError::OverlappingFields(overlap))
                if overlap.ancestor == parent.field && overlap.descendant == child.field
        ));
        assert_eq!(authoring.document().scene(), &before);
        assert_eq!(authoring.revision(), revision);
        assert!(!authoring.can_undo());
    }
}

fn with_schema(schema: ComponentSchema) -> EditorRegistry {
    EditorRegistry::new(
        builtin_component_schemas().unwrap(),
        ComponentSchemaCatalog::from_components([schema]).unwrap(),
    )
    .unwrap()
}

fn component_schema(id: &str, version: ComponentSchemaVersion) -> ComponentSchema {
    ComponentSchema::new(ComponentTypeId::new(id), "Settings", version)
        .with_capabilities([ComponentCapability::Edit])
}

fn default_field(path: &str, id: &str, default: f64, editable: bool) -> ComponentFieldSchema {
    let field = ComponentFieldSchema::optional_with_default(
        ComponentFieldId::new(id),
        id,
        path.parse().unwrap(),
        ComponentValueKind::F64,
        scalar(default),
    );
    if editable {
        field.with_capability(ComponentCapability::Edit)
    } else {
        field
    }
}

fn settings_scene(schema: &ComponentSchema, value: ComponentValue) -> SceneDocument {
    let mut source = scene();
    let mut entity = row();
    entity.components.insert(
        schema.id().clone(),
        SceneComponent::known(schema.version(), value),
    );
    source.entities.push(entity);
    source
}

fn settings_sample(
    source: &SceneDocument,
    schema: &ComponentSchema,
    path: &str,
    value: ComponentValue,
) -> LiveFieldSample {
    let mut observed = sample(source.entities[0].id, 0.0);
    observed.field.component = schema.id().clone();
    observed.field.path = path.parse().unwrap();
    observed.value = value;
    observed
}

fn startup(source: SceneDocument, registry: &EditorRegistry) -> PlayBaselineSnapshot {
    PlayBaselineSnapshot::for_instance_with_schemas(
        source,
        registry.catalog().clone(),
        37,
        LiveSceneInstanceId(2),
    )
}

#[test]
fn comparison_uses_launch_and_reloaded_schema_defaults_independently() {
    let schema = component_schema("test.reload-default", ComponentSchemaVersion::ONE);
    let before = schema
        .clone()
        .with_fields([default_field("amount", "amount", 1.0, true)]);
    let after = schema.with_fields([default_field("amount", "amount", 2.0, true)]);
    let source = settings_scene(&before, ComponentValue::Map(BTreeMap::new()));
    let sample = settings_sample(&source, &before, "amount", scalar(3.0));
    let original_registry = with_schema(before);
    let baseline = startup(source.clone(), &original_registry);
    let encoded = source
        .to_ron_with(original_registry.catalog().components())
        .unwrap();
    let reloaded_registry = with_schema(after);
    let reloaded =
        SceneDocument::parse_with(&encoded, reloaded_registry.catalog().components()).unwrap();
    let mut authoring =
        EditorSession::new(EditorDocument::new(reloaded).unwrap(), reloaded_registry);
    assert_eq!(
        baseline.diff(&authoring, &sample).unwrap(),
        LiveFieldDiff3Way::ConflictBothChanged
    );
    assert!(matches!(
        baseline.capture_live_batch(&mut authoring, &[sample], BatchCapturePolicy::default()),
        Err(BatchCaptureError::Conflicts(conflicts)) if conflicts.len() == 1
            && conflicts[0].values.baseline == scalar(1.0)
            && conflicts[0].values.authoring == scalar(2.0)
            && conflicts[0].values.live == scalar(3.0)
    ));
}

#[test]
fn skipping_conflicts_cannot_hide_invalid_samples() {
    let schema = component_schema("test.validate-before-skip", ComponentSchemaVersion::ONE)
        .with_fields([
            default_field("amount", "amount", 1.0, true),
            default_field("id", "id", 1.0, false),
        ]);
    let source = settings_scene(
        &schema,
        ComponentValue::map([("amount", scalar(1.0)), ("id", scalar(1.0))]),
    );
    let clean = sample(source.entities[0].id, 9.0);
    for (path, value) in [
        ("amount", ComponentValue::String("wrong type".into())),
        ("id", scalar(3.0)),
        ("amount", scalar(0.100_000_000_000_01)),
    ] {
        let invalid = settings_sample(&source, &schema, path, value);
        let index = usize::from(path == "id");
        let mut current = source.clone();
        let record = current.entities[0].components.get_mut(schema.id()).unwrap();
        record
            .value_mut()
            .unwrap()
            .set_path(&invalid.field.path, scalar(2.0))
            .unwrap();
        let registry = with_schema(schema.clone());
        // The third case uses a built-in f32 field to exercise the compact numeric domain.
        let (clean, invalid) =
            if path == "amount" && matches!(invalid.value, ComponentValue::F64(_)) {
                let mut clean = clean.clone();
                clean.field.path = "translation.y".parse().unwrap();
                let mut invalid = sample(clean.field.target.entity, 0.100_000_000_000_01);
                invalid.field.path = "translation.x".parse().unwrap();
                current.entities[0]
                    .set(&Transform::from_xy(2.0, 0.0))
                    .unwrap();
                (clean, invalid)
            } else {
                (clean.clone(), invalid)
            };
        let baseline = startup(source.clone(), &registry);
        let mut authoring =
            EditorSession::new(EditorDocument::new(current.clone()).unwrap(), registry);
        let revision = authoring.revision();
        let policies = [
            BatchCapturePolicy::SkipConflicts,
            BatchCapturePolicy::PerField(BTreeMap::from([(
                invalid.field.clone(),
                CaptureResolution::PreserveAuthoring,
            )])),
        ];
        for policy in policies {
            let result = baseline.capture_live_batch(
                &mut authoring,
                &[clean.clone(), invalid.clone()],
                policy,
            );
            let Err(BatchCaptureError::InvalidSample {
                index: 1, source, ..
            }) = result
            else {
                panic!("expected invalid sample, got {result:?}");
            };
            if index == 1 {
                assert!(matches!(
                    *source,
                    CaptureError::Editor(EditorError::ReadOnlyField(_))
                ));
            }
            assert_eq!(authoring.document().scene(), &current);
            assert_eq!(authoring.revision(), revision);
            assert!(!authoring.can_undo());
        }
    }
}

#[test]
fn local_keyed_list_key_swaps_validate_the_final_component_in_either_order() {
    let schema = component_schema("test.key-swap", ComponentSchemaVersion::ONE).with_fields([
        ComponentFieldSchema::required(
            ComponentFieldId::new("items"),
            "Items",
            "items".parse().unwrap(),
            ComponentValueShape::keyed_list(
                ComponentValueShape::record_members([ComponentShapeMember::new(
                    "id",
                    ComponentValueKind::String,
                )
                .with_id(ComponentFieldId::new("id"))]),
                ComponentFieldId::new("id"),
            ),
        )
        .with_capability(ComponentCapability::Edit),
    ]);
    let text = |s: &str| ComponentValue::String(s.into());
    let items = ["A", "B"].map(|id| ComponentValue::map([("id", text(id))]));
    let source = settings_scene(
        &schema,
        ComponentValue::map([("items", ComponentValue::List(items.into()))]),
    );
    let left = settings_sample(&source, &schema, "items[0].id", text("B"));
    let right = settings_sample(&source, &schema, "items[1].id", text("A"));
    let registry = with_schema(schema);
    let baseline = startup(source.clone(), &registry);
    let mut authoring = EditorSession::new(EditorDocument::new(source.clone()).unwrap(), registry);

    for samples in [[left.clone(), right.clone()], [right, left]] {
        let report = baseline
            .capture_live_batch(&mut authoring, &samples, BatchCapturePolicy::default())
            .unwrap();
        assert_eq!(report.captured_count, 2);
        for sample in &samples {
            assert_eq!(
                baseline.diff(&authoring, sample).unwrap(),
                LiveFieldDiff3Way::ConvergedSameValue
            );
        }
        assert!(authoring.undo().unwrap());
        assert_eq!(authoring.document().scene(), &source);
        assert!(!authoring.can_undo());
    }
}

#[test]
fn capturing_nested_default_leaves_read_only_siblings_implicit() {
    let schema =
        component_schema("test.sparse-default", ComponentSchemaVersion::ONE).with_fields([
            default_field("group.amount", "amount", 1.0, true),
            default_field("group.id", "id", 9.0, false),
        ]);
    let source = settings_scene(&schema, ComponentValue::Map(BTreeMap::new()));
    let observed = settings_sample(&source, &schema, "group.amount", scalar(3.0));
    let registry = with_schema(schema);
    let baseline = startup(source.clone(), &registry);
    let mut authoring = EditorSession::new(EditorDocument::new(source.clone()).unwrap(), registry);
    assert_eq!(
        baseline
            .capture_live_batch(
                &mut authoring,
                std::slice::from_ref(&observed),
                BatchCapturePolicy::default()
            )
            .unwrap()
            .captured_count,
        1
    );
    let stored = authoring.document().scene().entities[0].components[&observed.field.component]
        .value()
        .unwrap();
    assert_eq!(
        stored,
        &ComponentValue::map([("group", ComponentValue::map([("amount", scalar(3.0))]))])
    );
    assert!(authoring.undo().unwrap());
    assert_eq!(authoring.document().scene(), &source);
}

#[test]
fn strict_review_selection_rejects_missing_and_duplicate_items_and_reports_convergence_in_order() {
    let (baseline, mut authoring, samples) = multiple_fields();
    let review = PostPlayReview::new(baseline, None, false, samples[..3].iter().cloned()).unwrap();
    let fields: Vec<_> = samples.iter().map(|s| s.field.clone()).collect();
    let revision = authoring.revision();
    assert!(
        matches!(review.keep_fields(&mut authoring, &[fields[0].clone(), fields[3].clone()], BatchCapturePolicy::default()),
        Err(BatchCaptureError::MissingSample { index: 1, field }) if field == fields[3])
    );
    assert!(
        matches!(review.keep_fields(&mut authoring, &[fields[0].clone(), fields[0].clone()], BatchCapturePolicy::default()),
        Err(BatchCaptureError::DuplicateField { index: 1, field }) if field == fields[0])
    );
    assert_eq!(authoring.revision(), revision);
    assert!(!authoring.can_undo());
    review
        .keep_fields(&mut authoring, &fields[..2], BatchCapturePolicy::default())
        .unwrap();
    authoring
        .apply(EditorCommand::RemoveComponent {
            entities: vec![fields[2].target.entity],
            component: fields[2].component.clone(),
        })
        .unwrap();
    let selection = [fields[1].clone(), fields[2].clone(), fields[0].clone()];
    let revision = authoring.revision();
    let report = review
        .keep_fields(&mut authoring, &selection, BatchCapturePolicy::default())
        .unwrap();
    assert_eq!(report.converged, [fields[1].clone(), fields[0].clone()]);
    assert_eq!(
        report.detached,
        [DetachedLiveField {
            field: fields[2].clone(),
            reason: DetachedLiveReason::MissingAuthoringField
        }]
    );
    assert_eq!(report.captured_count, 0);
    assert_eq!(authoring.revision(), revision);
}

#[test]
fn an_unresolved_mount_leaves_local_review_capture_and_undo_available() {
    let (baseline, _, local) = local();
    let mut source = baseline.scene;
    let mut prefab = SceneDocument::new("984b4fef-996d-4cfc-b84a-3cd00a0a8209".parse().unwrap());
    prefab.entities.push(row());
    let asset = AssetId::try_from_uuid(prefab.id.as_uuid()).unwrap();
    let mount_id = "e66193e0-2e80-4a44-934a-08330b93cb77".parse().unwrap();
    let mut mount = SceneEntity::new(mount_id, "Mount");
    mount.prefab = Some(PrefabInstance::new(asset));
    source.entities.push(mount);
    let registry = registry();
    let flat = flatten_snapshot(
        &source,
        &BTreeMap::from([(asset, prefab)]),
        registry.catalog(),
    )
    .unwrap()
    .unwrap();
    let baseline = startup(flat, &registry);
    let inherited = sample(mount_id, 15.0);
    let review =
        PostPlayReview::new(baseline, None, false, [inherited.clone(), local.clone()]).unwrap();
    let mut authoring = EditorSession::new(EditorDocument::new(source.clone()).unwrap(), registry);
    let detached = DetachedLiveField {
        field: inherited.field,
        reason: DetachedLiveReason::UnresolvedPrefab,
    };
    let changes = review.pending_changes(&authoring).unwrap();
    assert_eq!(changes[0], PendingLiveChange::Detached(detached.clone()));
    assert!(matches!(&changes[1], PendingLiveChange::Changed { sample, .. } if sample == &local));
    let report = review
        .keep_all(&mut authoring, BatchCapturePolicy::default())
        .unwrap();
    assert_eq!(report.captured_count, 1);
    assert_eq!(report.detached, [detached]);
    assert!(authoring.undo().unwrap());
    assert_eq!(authoring.document().scene(), &source);
    assert!(authoring.redo().unwrap());
}

#[test]
fn migrated_schemas_and_removed_fields_are_stale_without_losing_other_changes() {
    let before = component_schema("test.schema-migration", ComponentSchemaVersion::ONE)
        .with_fields([default_field("amount", "amount", 1.0, true)]);
    let source = settings_scene(&before, ComponentValue::Map(BTreeMap::new()));
    let observed = settings_sample(&source, &before, "amount", scalar(3.0));
    let kept = sample(source.entities[0].id, 14.0);
    let baseline = startup(source, &with_schema(before));
    let review =
        PostPlayReview::new(baseline, None, false, [observed.clone(), kept.clone()]).unwrap();
    for version in [
        ComponentSchemaVersion::ONE,
        ComponentSchemaVersion::new(2).unwrap(),
    ] {
        let after = component_schema("test.schema-migration", version)
            .with_fields([default_field("replacement", "replacement", 0.0, true)]);
        let source = settings_scene(&after, ComponentValue::Map(BTreeMap::new()));
        let mut authoring =
            EditorSession::new(EditorDocument::new(source).unwrap(), with_schema(after));
        let detached = DetachedLiveField {
            field: observed.field.clone(),
            reason: DetachedLiveReason::StaleSchema,
        };
        let changes = review.pending_changes(&authoring).unwrap();
        assert_eq!(changes[0], PendingLiveChange::Detached(detached.clone()));
        assert!(
            matches!(&changes[1], PendingLiveChange::Changed { sample, .. } if sample == &kept)
        );
        let report = review
            .keep_all(&mut authoring, BatchCapturePolicy::default())
            .unwrap();
        assert_eq!(report.captured_count, 1);
        assert_eq!(report.detached, [detached]);
        assert!(authoring.undo().unwrap());
    }
}

#[test]
fn review_comparisons_reuse_indexed_compact_records_across_fields() {
    let (baseline, authoring, samples) = multiple_fields();
    let mut comparison = CaptureComparison::new(&baseline, &authoring).unwrap();
    assert_eq!(comparison.current_values.rows.len(), 2);
    assert_eq!(comparison.snapshot_values.rows.len(), 2);
    for sample in [&samples[0], &samples[1], &samples[0]] {
        comparison.values(sample).unwrap();
    }
    let entity = samples[0].field.target.entity;
    for scene in [&comparison.snapshot_values, &comparison.current_values] {
        assert_eq!(scene.values.len(), 1);
        assert_eq!(scene.values[&entity].len(), 1);
        assert!(scene.values[&entity].contains_key(&samples[0].field.component));
    }
}

#[test]
fn constructing_review_does_not_refresh_eviction_order_for_older_samples() {
    let (baseline, _, first) = local();
    let at = |index| {
        let mut observed = first.clone();
        observed.field.path = format!("translation[{index}]").parse().unwrap();
        observed
    };
    let mut older = at(0);
    older.stamp.fixed_tick -= 1;
    older.value = scalar(123.0);
    let mut equal = at(1);
    equal.value = scalar(321.0);
    let review = PostPlayReview::new(
        baseline,
        None,
        false,
        (0..LIVE_SAMPLE_CACHE_CAPACITY).map(at).chain([
            older,
            equal.clone(),
            at(LIVE_SAMPLE_CACHE_CAPACITY),
        ]),
    )
    .unwrap();
    assert_eq!(review.latest_samples().len(), LIVE_SAMPLE_CACHE_CAPACITY);
    assert!(
        !review
            .latest_samples()
            .any(|sample| sample.field == at(0).field)
    );
    assert_eq!(
        review.latest_samples().nth(LIVE_SAMPLE_CACHE_CAPACITY - 2),
        Some(&equal)
    );
}

#[test]
fn prefab_origins_resolves_variant_root_for_mounted_variant_and_variant_document() {
    use nara_core::AssetId;
    use nara_scene::authoring::prefab::PrefabVariant;

    let base_asset: AssetId = "11111111-2222-4333-8444-000000000001".parse().unwrap();
    let variant_asset: AssetId = "11111111-2222-4333-8444-000000000002".parse().unwrap();

    // Base prefab owns root entity `base_root` with Transform at x = 10.
    let mut base_doc = SceneDocument::new("22222222-2222-4333-8444-000000000001".parse().unwrap());
    let base_root = row();
    let base_root_id = base_root.id;
    base_doc.entities.push(base_root);

    // Variant prefab has NO `entities` of its own; its root comes from `base_prefab`!
    let mut variant_doc =
        SceneDocument::new("22222222-2222-4333-8444-000000000002".parse().unwrap());
    let mut variant = PrefabVariant::new(base_asset);
    let mut added_child = SceneEntity::new(
        "e66193e0-2e80-4a44-934a-08330b93cb99".parse().unwrap(),
        "AddedWeapon",
    );
    added_child.parent = Some(base_root_id);
    added_child.set(&Transform::from_xy(3.0, 0.0)).unwrap();
    let added_child_id = added_child.id;
    variant.added_children.push(added_child);
    variant_doc.variant = Some(variant);

    let prefabs = BTreeMap::from([
        (base_asset, base_doc.clone()),
        (variant_asset, variant_doc.clone()),
    ]);
    let reg = registry();

    // 1. Scene mounting the PrefabVariant resolves both mount root and added child origins cleanly!
    let mut host_scene = scene();
    let mount_id: EntityUuid = "e66193e0-2e80-4a44-934a-08330b93cb88".parse().unwrap();
    let mut mount = SceneEntity::new(mount_id, "BossMount");
    mount.prefab = Some(PrefabInstance::new(variant_asset));
    host_scene.entities.push(mount);

    let mut authoring = EditorSession::new(
        EditorDocument::new(host_scene.clone()).unwrap(),
        reg.clone(),
    );
    authoring.set_prefabs(prefabs.clone()).unwrap();
    let captured_host = flatten_snapshot(&host_scene, &prefabs, reg.catalog())
        .unwrap()
        .unwrap();
    let baseline = PlayBaselineSnapshot::for_instance_with_schemas(
        captured_host,
        reg.catalog().clone(),
        37,
        LiveSceneInstanceId(2),
    );
    let expanded_child = authoring
        .preview_scene()
        .entities
        .iter()
        .find(|e| e.name == "AddedWeapon")
        .unwrap()
        .id;

    let live_root = sample(mount_id, 25.0);
    let live_child = sample(expanded_child, 9.0);
    assert_eq!(
        baseline.diff(&authoring, &live_root).unwrap(),
        LiveFieldDiff3Way::LiveOnlyChanged
    );
    assert_eq!(
        baseline.diff(&authoring, &live_child).unwrap(),
        LiveFieldDiff3Way::LiveOnlyChanged
    );
    let report = baseline
        .capture_live_batch(
            &mut authoring,
            &[live_root, live_child],
            BatchCapturePolicy::default(),
        )
        .unwrap();
    assert_eq!(report.captured_count, 2);

    // 2. Variant document opened directly as the authoring root also resolves its prefab origins
    //    without ProvenanceMismatch!
    let mut variant_authoring = EditorSession::new(
        EditorDocument::new(variant_doc.clone()).unwrap(),
        reg.clone(),
    );
    variant_authoring.set_prefabs(prefabs.clone()).unwrap();
    let captured_variant = flatten_snapshot(&variant_doc, &prefabs, reg.catalog())
        .unwrap()
        .unwrap();
    let variant_baseline = PlayBaselineSnapshot::for_instance_with_schemas(
        captured_variant,
        reg.catalog().clone(),
        37,
        LiveSceneInstanceId(2),
    );
    let variant_root_sample = sample(base_root_id, 18.0);
    let variant_child_sample = sample(added_child_id, 7.0);
    assert_eq!(
        variant_baseline
            .diff(&variant_authoring, &variant_root_sample)
            .unwrap(),
        LiveFieldDiff3Way::LiveOnlyChanged
    );
    assert_eq!(
        variant_baseline
            .diff(&variant_authoring, &variant_child_sample)
            .unwrap(),
        LiveFieldDiff3Way::LiveOnlyChanged
    );
}

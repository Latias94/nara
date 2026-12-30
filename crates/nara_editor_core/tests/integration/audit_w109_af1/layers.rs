use super::*;

#[test]
fn a_p1_10_subitems_2_3_5_delegated_root_sibling_ref_guard_and_revert_to_layer_assets_collider() {
    let reg = audit_registry();

    // --- Sub-item (2): Delegated root inside variant (`child == root` when `row.prefab.is_some()`) ---
    let inner_asset = asset(40);
    let delegated_asset = asset(41);
    let var_asset = asset(42);

    let mut inner = SceneDocument::new(doc_id(40));
    let inner_root = SceneEntity::new(ent(40), "InnerRoot");
    let mut inner_child = SceneEntity::new(ent(41), "InnerChild");
    inner_child.parent = Some(ent(40));
    inner_child
        .components
        .insert(stats_comp(), stats_record(10, 5, None));
    inner.entities = vec![inner_root, inner_child];

    // `delegated` has its ROOT mounting `inner_asset`!
    let mut delegated = SceneDocument::new(doc_id(41));
    let mut del_root = SceneEntity::new(ent(42), "DelegatedRoot");
    del_root.prefab = Some(PrefabInstance::new(inner_asset));
    delegated.entities.push(del_root);

    // `var_doc` inherits `delegated_asset` and overrides `child:<del_root>/<inner_child>/game.Stats.vital.hp = 99`!
    let mut var_doc = SceneDocument::new(doc_id(42));
    let mut var = PrefabVariant::new(delegated_asset);
    var.overrides.insert(
        format!("child:{}/{}/game.Stats.vital.hp", ent(42), ent(41)),
        RawRon::from_ron("99").unwrap(),
    );
    var_doc.variant = Some(var);

    let mut ws = DocumentWorkspace::new();
    let inner_tab = ws
        .open_prefab(inner_asset, open_session(inner, &reg))
        .unwrap();
    let del_tab = ws
        .open_prefab(delegated_asset, open_session(delegated, &reg))
        .unwrap();
    let _var_tab = ws
        .open_prefab(var_asset, open_session(var_doc, &reg))
        .unwrap();
    let _ = del_tab;

    // Scene mounts `var_asset`; edit expanded child and apply to RootBase (`inner_asset`)!
    let mut host = SceneDocument::new(doc_id(43));
    let mut host_mount = SceneEntity::new(ent(43), "HostMount");
    host_mount.prefab = Some(PrefabInstance::new(var_asset));
    host.entities.push(host_mount);
    let host_tab = ws.open_scene(open_session(host, &reg)).unwrap();
    let expanded_inner_child = ws
        .session(host_tab)
        .unwrap()
        .preview_scene()
        .entities
        .iter()
        .find(|e| e.name == "InnerChild")
        .unwrap()
        .id;
    ws.apply(
        host_tab,
        EditorCommand::SetField {
            entities: vec![expanded_inner_child],
            component: stats_comp(),
            path: ComponentFieldPath::from_fields(["vital", "hp"]),
            value: ComponentValue::U64(777),
        },
    )
    .unwrap();
    let edit = ws
        .session(host_tab)
        .unwrap()
        .prefab_overrides(expanded_inner_child)
        .pop()
        .unwrap();
    let plan = ws
        .prepare_prefab_apply_to_layer(host_tab, &edit, PrefabLayerTarget::RootBase)
        .unwrap();
    ws.confirm_prefab_apply(plan).unwrap();
    let inner_hp = ws
        .session(inner_tab)
        .unwrap()
        .preview_scene()
        .entities
        .iter()
        .find(|e| e.id == ent(41))
        .unwrap()
        .components[&stats_comp()]
        .value()
        .unwrap()
        .read_path(&"vital.hp".parse().unwrap())
        .unwrap();
    assert_eq!(inner_hp, ComponentValue::U64(777));

    // --- Sub-item (3): Sibling-mount generated child EntityRef rejected with PrefabReferenceScope ---
    let sib_prefab_asset = asset(45);
    let mut sib_prefab = SceneDocument::new(doc_id(45));
    let mut sib_root = SceneEntity::new(ent(45), "SibRoot");
    sib_root.components.insert(
        link_comp(),
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([("target", ComponentValue::Null)]),
        ),
    );
    let mut sib_child = SceneEntity::new(ent(46), "SibChild");
    sib_child.parent = Some(ent(45));
    sib_prefab.entities = vec![sib_root, sib_child];

    let mut sib_ws = DocumentWorkspace::new();
    let _sib_tab = sib_ws
        .open_prefab(sib_prefab_asset, open_session(sib_prefab, &reg))
        .unwrap();
    let mut two_mount_scene = SceneDocument::new(doc_id(46));
    let mut m1 = SceneEntity::new(ent(47), "MountA");
    m1.prefab = Some(PrefabInstance::new(sib_prefab_asset));
    let mut m2 = SceneEntity::new(ent(48), "MountB");
    m2.prefab = Some(PrefabInstance::new(sib_prefab_asset));
    two_mount_scene.entities = vec![m1, m2];
    let scene_tab = sib_ws
        .open_scene(open_session(two_mount_scene, &reg))
        .unwrap();
    let mount_b_child = nara_scene::authoring::prefab::child_id(ent(48), ent(46)).unwrap();
    sib_ws
        .apply(
            scene_tab,
            EditorCommand::SetField {
                entities: vec![ent(47)],
                component: link_comp(),
                path: ComponentFieldPath::from_fields(["target"]),
                value: ComponentValue::EntityReference(mount_b_child),
            },
        )
        .unwrap();
    let sib_edit = sib_ws
        .session(scene_tab)
        .unwrap()
        .prefab_overrides(ent(47))
        .pop()
        .unwrap();
    let Err(err) =
        sib_ws.prepare_prefab_apply_to_layer(scene_tab, &sib_edit, PrefabLayerTarget::RootBase)
    else {
        panic!("expected PrefabReferenceScope for sibling-mount generated child");
    };
    assert!(
        matches!(err, EditorError::PrefabReferenceScope(found) if found == mount_b_child),
        "expected PrefabReferenceScope({mount_b_child}), got {err:?}"
    );

    // --- Sub-item (5): RevertPrefabOverrideToLayer copies asset aliases, remaps EntityRef,
    //     and restores target-layer collider geometry cleanly! ---
    let base_rev_asset = asset(50);
    let mid_rev_asset = asset(51);
    let mesh_base = asset(52);
    let mesh_mid = asset(53);
    let icon_base = asset(54);
    let icon_mid = asset(55);

    let mut base_rev = SceneDocument::new(doc_id(50));
    base_rev.assets.insert(
        "base_mesh".into(),
        SceneAssetRecord {
            id: mesh_base,
            hint: VfsPath::new("meshes/base.glb").unwrap(),
        },
    );
    base_rev.assets.insert(
        "base_icon".into(),
        SceneAssetRecord {
            id: icon_base,
            hint: VfsPath::new("icons/base.png").unwrap(),
        },
    );
    let mut br_root = SceneEntity::new(ent(50), "RevBaseRoot");
    br_root
        .components
        .insert(stats_comp(), stats_record(10, 5, Some(icon_base)));
    br_root.components.insert(
        link_comp(),
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([("target", ComponentValue::EntityReference(ent(51)))]),
        ),
    );
    br_root
        .set(&Collider3dSource {
            shape: "sphere".into(),
            radius: 2.5,
            ..Collider3dSource::default()
        })
        .unwrap();
    let mut br_child = SceneEntity::new(ent(51), "RevBaseChild");
    br_child.parent = Some(ent(50));
    base_rev.entities = vec![br_root, br_child];

    // Intermediate variant overrides icon -> icon_mid, link -> ent(50), collider -> Cuboid(4,4,4)!
    let mut mid_rev = SceneDocument::new(doc_id(51));
    mid_rev.assets.insert(
        "mid_mesh".into(),
        SceneAssetRecord {
            id: mesh_mid,
            hint: VfsPath::new("meshes/mid.glb").unwrap(),
        },
    );
    mid_rev.assets.insert(
        "mid_icon".into(),
        SceneAssetRecord {
            id: icon_mid,
            hint: VfsPath::new("icons/mid.png").unwrap(),
        },
    );
    let mut mv = PrefabVariant::new(base_rev_asset);
    mv.overrides.insert(
        "game.Stats.icon".into(),
        RawRon::from_ron("Some(\"@mid_icon\")").unwrap(),
    );
    mv.overrides.insert(
        "game.Link.target".into(),
        RawRon::from_ron(&format!("Some(\"{}\")", ent(50))).unwrap(),
    );
    mv.overrides.insert(
        format!("{}.shape", Collider3dSource::COMPONENT_ID),
        RawRon::from_ron("\"cuboid\"").unwrap(),
    );
    mv.overrides.insert(
        format!("{}.half_extents", Collider3dSource::COMPONENT_ID),
        RawRon::from_ron("(4.0, 4.0, 4.0)").unwrap(),
    );
    mid_rev.variant = Some(mv);

    // Consumer scene mounts `mid_rev_asset` WITHOUT declaring `base_icon`!
    let mut rev_scene = SceneDocument::new(doc_id(52));
    let mut rev_mount = SceneEntity::new(ent(52), "RevMount");
    rev_mount.prefab = Some(PrefabInstance::new(mid_rev_asset));
    rev_scene.entities.push(rev_mount);

    let mut rev_session = open_session(rev_scene, &reg);
    rev_session
        .set_prefabs(BTreeMap::from([
            (base_rev_asset, base_rev),
            (mid_rev_asset, mid_rev),
        ]))
        .unwrap();

    // Override icon -> None, link -> None, collider -> Capsule(radius=9, half_height=3) locally,
    // then RevertPrefabOverrideToLayer(RootBase) on all three!
    rev_session
        .apply(EditorCommand::SetField {
            entities: vec![ent(52)],
            component: stats_comp(),
            path: ComponentFieldPath::from_fields(["icon"]),
            value: ComponentValue::Null,
        })
        .unwrap();
    rev_session
        .apply(EditorCommand::SetField {
            entities: vec![ent(52)],
            component: link_comp(),
            path: ComponentFieldPath::from_fields(["target"]),
            value: ComponentValue::Null,
        })
        .unwrap();
    rev_session
        .apply(EditorCommand::Batch(vec![
            EditorCommand::SetField {
                entities: vec![ent(52)],
                component: ComponentTypeId::new(Collider3dSource::COMPONENT_ID),
                path: ComponentFieldPath::from_fields(["shape"]),
                value: ComponentValue::String("capsule_y".into()),
            },
            EditorCommand::SetField {
                entities: vec![ent(52)],
                component: ComponentTypeId::new(Collider3dSource::COMPONENT_ID),
                path: ComponentFieldPath::from_fields(["radius"]),
                value: ComponentValue::f64(9.0).unwrap(),
            },
        ]))
        .unwrap();

    let overrides = rev_session.prefab_overrides(ent(52));
    let icon_edit = overrides
        .iter()
        .find(|o| o.path().component() == &stats_comp())
        .unwrap()
        .clone();
    let link_edit = overrides
        .iter()
        .find(|o| o.path().component() == &link_comp())
        .unwrap()
        .clone();
    let shape_edit = overrides
        .iter()
        .find(|o| o.includes_geometry())
        .unwrap()
        .clone();

    rev_session
        .apply(EditorCommand::RevertPrefabOverrideToLayer {
            edit: icon_edit,
            target: PrefabLayerTarget::RootBase,
        })
        .unwrap();
    rev_session
        .apply(EditorCommand::RevertPrefabOverrideToLayer {
            edit: link_edit,
            target: PrefabLayerTarget::RootBase,
        })
        .unwrap();
    rev_session
        .apply(EditorCommand::RevertPrefabOverrideToLayer {
            edit: shape_edit,
            target: PrefabLayerTarget::RootBase,
        })
        .unwrap();

    // 1. Asset alias for `icon_base` was copied into consumer scene and resolves to `icon_base`!
    let rev_row = rev_session
        .preview_scene()
        .entities
        .iter()
        .find(|e| e.id == ent(52))
        .unwrap();
    assert_eq!(
        rev_row.components[&stats_comp()]
            .value()
            .unwrap()
            .get("icon"),
        Some(&ComponentValue::AssetReference(icon_base))
    );
    // 2. EntityRef was remapped to expanded derived child `child_id(ent(52), ent(51))`!
    let expected_expanded_child =
        nara_scene::authoring::prefab::child_id(ent(52), ent(51)).unwrap();
    assert_eq!(
        rev_row.components[&link_comp()]
            .value()
            .unwrap()
            .get("target"),
        Some(&ComponentValue::EntityReference(expected_expanded_child))
    );
    // 3. Collider3d shape AND sphere radius=2.5 restored cleanly!
    let restored_collider: Collider3dSource = rev_row.typed().unwrap().unwrap();
    assert_eq!(restored_collider.shape, "sphere");
    assert_eq!(restored_collider.radius, 2.5);
}

// =========================================================================
// [A-P1-11] PlayBaselineSnapshot::field_value & CaptureComparison support
//           [key=...] paths AND detect unresolved PrefabVariant documents
// =========================================================================
#[test]
fn a_p1_11_play_baseline_and_capture_comparison_support_keyed_paths_and_unresolved_variant() {
    let reg = audit_registry();
    let base_asset = asset(60);

    let mut base = SceneDocument::new(doc_id(60));
    let mut root = SceneEntity::new(ent(60), "Base");
    root.components.insert(
        loadout_comp(),
        loadout_record(
            vec![slot("main", "Sword", 10), slot("off", "Shield", 5)],
            0,
            &[],
        ),
    );
    base.entities.push(root);

    let mut var_doc = SceneDocument::new(doc_id(61));
    var_doc.variant = Some(PrefabVariant::new(base_asset));

    let prefabs = BTreeMap::from([(base_asset, base)]);
    let flat = flatten_snapshot(&var_doc, &prefabs, reg.catalog())
        .unwrap()
        .unwrap();
    let baseline = PlayBaselineSnapshot::for_instance_with_schemas(
        flat,
        reg.catalog().clone(),
        1,
        LiveSceneInstanceId(7),
    );

    let key_path = ComponentFieldPath::new([
        ComponentFieldPathSegment::field("slots"),
        ComponentFieldPathSegment::key(ComponentPropertyKey::String("off".into())),
        ComponentFieldPathSegment::field("damage"),
    ]);

    // 1. `PlayBaselineSnapshot::field_value` resolves `[key="off"].damage` -> 5!
    assert_eq!(
        baseline.field_value(ent(60), &loadout_comp(), &key_path),
        Some(&ComponentValue::U64(5))
    );

    // 2. `CaptureComparison::diff` resolves `[key="off"].damage` on resolved variant!
    let mut authoring = open_session(var_doc.clone(), &reg);
    authoring.set_prefabs(prefabs).unwrap();
    let sample = LiveFieldSample {
        field: LiveFieldAddress {
            target: LiveEntityAddress {
                instance: LiveSceneInstanceId(7),
                entity: ent(60),
            },
            component: loadout_comp(),
            path: key_path.clone(),
        },
        field_version: Some(1),
        value: ComponentValue::U64(42),
        translation: None,
        stamp: LiveSampleStamp {
            session_epoch: 1,
            control_gen: 1,
            fixed_tick: 10,
            sample_phase: SamplePhase::Paused,
        },
    };
    assert_eq!(
        baseline.diff(&authoring, &sample).unwrap(),
        LiveFieldDiff3Way::LiveOnlyChanged
    );

    // 3. Unresolved PrefabVariant session (no prefabs loaded) returns `CaptureError::UnresolvedPrefab`!
    let unresolved_authoring = open_session(var_doc, &reg);
    let err = baseline.diff(&unresolved_authoring, &sample).unwrap_err();
    assert!(
        matches!(err, CaptureError::UnresolvedPrefab),
        "expected UnresolvedPrefab for unresolved PrefabVariant, got {err:?}"
    );
}

// =========================================================================
// [A-P1-13] 4-level multi-variant save prerequisites require inner intermediate
//           variant before outer intermediate variant even after base is saved
// =========================================================================
#[test]
fn a_p1_13_four_level_variant_save_order_requires_inner_variant_before_outer_variant() {
    let reg = audit_registry();
    let folder = tempfile::tempdir().unwrap();

    let base_asset = asset(70);
    let inner_asset = asset(71);
    let outer_asset = asset(72);

    let mut ws = DocumentWorkspace::new();
    let open_disk = |scene: SceneDocument, file: &str| {
        let path = folder.path().join(file);
        scene.write_with(&path, reg.catalog().components()).unwrap();
        let doc = EditorDocument::open_with(path, reg.catalog().components()).unwrap();
        EditorSession::new(doc, reg.clone())
    };

    // Level 1: Base (hp = 10)
    let mut base = SceneDocument::new(doc_id(70));
    let mut root = SceneEntity::new(ent(70), "Base");
    root.components
        .insert(stats_comp(), stats_record(10, 5, None));
    base.entities.push(root);
    let base_tab = ws
        .open_prefab(base_asset, open_disk(base, "base.prefab.ron"))
        .unwrap();

    // Level 2: InnerVariant (shadows hp = 30)
    let mut inner = SceneDocument::new(doc_id(71));
    let mut iv = PrefabVariant::new(base_asset);
    iv.overrides.insert(
        "game.Stats.vital.hp".into(),
        RawRon::from_ron("30").unwrap(),
    );
    inner.variant = Some(iv);
    let inner_tab = ws
        .open_prefab(inner_asset, open_disk(inner, "inner.prefab.ron"))
        .unwrap();

    // Level 3: OuterVariant (shadows hp = 60)
    let mut outer = SceneDocument::new(doc_id(72));
    let mut ov = PrefabVariant::new(inner_asset);
    ov.overrides.insert(
        "game.Stats.vital.hp".into(),
        RawRon::from_ron("60").unwrap(),
    );
    outer.variant = Some(ov);
    let outer_tab = ws
        .open_prefab(outer_asset, open_disk(outer, "outer.prefab.ron"))
        .unwrap();

    // Level 4: Scene mounting OuterVariant
    let mut scene = SceneDocument::new(doc_id(73));
    let mut mount = SceneEntity::new(ent(73), "Mount");
    mount.prefab = Some(PrefabInstance::new(outer_asset));
    scene.entities.push(mount);
    let scene_tab = ws.open_scene(open_disk(scene, "level.scene.ron")).unwrap();

    // Override hp = 99 in Scene, then Apply all the way to RootBase (clears Outer, Inner, and Scene!).
    ws.apply(
        scene_tab,
        EditorCommand::SetField {
            entities: vec![ent(73)],
            component: stats_comp(),
            path: ComponentFieldPath::from_fields(["vital", "hp"]),
            value: ComponentValue::U64(99),
        },
    )
    .unwrap();
    let edit = ws
        .session(scene_tab)
        .unwrap()
        .prefab_overrides(ent(73))
        .pop()
        .unwrap();
    let plan = ws
        .prepare_prefab_apply_to_layer(scene_tab, &edit, PrefabLayerTarget::RootBase)
        .unwrap();
    ws.confirm_prefab_apply(plan).unwrap();

    // Save `base_tab` first (now clean on disk with hp = 99), leaving `inner_tab` STILL UNSAVED
    // (on disk `inner.prefab.ron` STILL shadows hp = 30!).
    ws.save(base_tab).unwrap();

    // Attempting to save `outer_tab` ahead of `inner_tab` MUST list `inner_tab` as a prerequisite!
    let prereqs = ws.save_prerequisites(outer_tab).unwrap();
    assert!(
        prereqs.contains(&inner_tab),
        "saving outer intermediate variant ahead of unsaved inner variant must require inner_tab, got {prereqs:?}"
    );
    // Saving in order (inner -> outer -> scene) succeeds cleanly!
    ws.save(inner_tab).unwrap();
    ws.save(outer_tab).unwrap();
    ws.save(scene_tab).unwrap();
}

// =========================================================================
// [A-P2-6] Incremental JSON byte budget pagination in QueryPrefabProvenance
// =========================================================================
#[test]
fn a_p2_6_query_prefab_provenance_paginates_cleanly_under_tight_max_bytes() {
    let reg = audit_registry();
    let base_asset = asset(80);

    let mut base = SceneDocument::new(doc_id(80));
    base.entities.push(SceneEntity::new(ent(80), "Root"));

    let mut scene = SceneDocument::new(doc_id(81));
    for i in 0..40u128 {
        let mut mount = SceneEntity::new(ent(100 + i), format!("Mount{i}"));
        mount.prefab = Some(PrefabInstance::new(base_asset));
        scene.entities.push(mount);
    }

    let mut ws = DocumentWorkspace::new();
    ws.open_prefab(base_asset, open_session(base, &reg))
        .unwrap();
    let scene_tab = ws.open_scene(open_session(scene, &reg)).unwrap();

    let max_bytes = 600u32;
    let mut cursor = 0u32;
    let mut collected = BTreeSet::new();
    let mut pages = 0;
    loop {
        let page = ws
            .query_prefab_provenance(&QueryPrefabProvenanceWire {
                document_id: scene_tab,
                entity: None,
                component: None,
                include_field_provenance: false,
                cursor,
                limit: Some(40),
                max_bytes: Some(max_bytes),
            })
            .unwrap();
        assert!(
            page.encoded_json_bytes() <= max_bytes as usize,
            "page exceeded max_bytes={max_bytes}: {}",
            page.encoded_json_bytes()
        );
        assert!(!page.entities.is_empty());
        for entry in &page.entities {
            assert!(collected.insert(entry.entity));
        }
        pages += 1;
        if let Some(next) = page.next_cursor {
            assert!(page.truncated);
            cursor = next;
        } else {
            assert!(!page.truncated);
            break;
        }
    }
    assert!(
        pages > 1,
        "tight max_bytes should paginate across multiple pages"
    );
    assert_eq!(collected.len(), 40);
}

// =========================================================================
// [A-P2-8] Inspector unwraps ComponentValueShape::Optional(KeyedList)
// =========================================================================
#[test]
fn a_p2_8_inspector_unwraps_optional_keyed_list_for_patch_and_item_field_edits() {
    let reg = audit_registry();
    let mut scene = SceneDocument::new(doc_id(90));
    let mut entity = SceneEntity::new(ent(90), "Actor");
    entity.components.insert(
        loadout_comp(),
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([
                ("slots", ComponentValue::List(Vec::new())),
                (
                    "opt_slots",
                    ComponentValue::List(vec![slot("opt1", "Ring", 3)]),
                ),
                ("flags", ComponentValue::U64(0)),
                ("tags", ComponentValue::List(Vec::new())),
            ]),
        ),
    );
    scene.entities.push(entity);
    let mut session = open_session(scene, &reg);

    let model = InspectorModel::for_session_targets(&session, &[ent(90)]);
    let opt_path = ComponentFieldPath::from_fields(["opt_slots"]);

    // 1. patch_field accepts KeyedList patch on Optional<KeyedList>!
    let mut patch = KeyedListPatch::default();
    patch.insert.push(KeyedListInsert {
        anchor: InsertAnchor::End,
        value: slot("opt2", "Amulet", 9),
    });
    let cmd = model
        .patch_field(&loadout_comp(), &opt_path, InspectorPatch::KeyedList(patch))
        .unwrap();
    session.apply(cmd).unwrap();

    // 2. edit_keyed_list_item_field accepts Optional<KeyedList>!
    let model2 = InspectorModel::for_session_targets(&session, &[ent(90)]);
    let item_cmd = model2
        .edit_keyed_list_item_field(
            &loadout_comp(),
            &opt_path,
            ComponentPropertyKey::String("opt2".into()),
            &ComponentFieldPath::from_fields(["damage"]),
            ComponentValue::U64(44),
        )
        .unwrap();
    session.apply(item_cmd).unwrap();

    let opt_slots = session.preview_scene().entities[0].components[&loadout_comp()]
        .value()
        .unwrap()
        .get("opt_slots")
        .unwrap()
        .as_list()
        .unwrap();
    assert_eq!(opt_slots.len(), 2);
    assert_eq!(opt_slots[1].get("damage"), Some(&ComponentValue::U64(44)));
}

// =========================================================================
// [A-P2-9] Promoting child override to parent override restores child baseline
//          into captured parent baseline (on both PrefabInstance & PrefabVariant)
// =========================================================================
#[test]
fn a_p2_9_promoting_child_override_to_parent_restores_true_unoverridden_parent_baseline() {
    let reg = audit_registry();
    let base_asset = asset(95);

    let mut base = SceneDocument::new(doc_id(95));
    let mut root = SceneEntity::new(ent(95), "Base");
    root.set(&Transform::from_translation(Vec3::new(1.0, 2.0, 3.0)))
        .unwrap();
    base.entities.push(root);

    // 1. Scene PrefabInstance
    let mut scene = SceneDocument::new(doc_id(96));
    let mut mount = SceneEntity::new(ent(96), "Mount");
    mount.prefab = Some(PrefabInstance::new(base_asset));
    scene.entities.push(mount);
    let mut scene_session = open_session(scene, &reg);
    scene_session
        .set_prefabs(BTreeMap::from([(base_asset, base.clone())]))
        .unwrap();

    // Edit child `translation.x = 10.0` (baseline 1.0), then promote to whole `translation = (20, 30, 40)`!
    scene_session
        .apply(EditorCommand::SetField {
            entities: vec![ent(96)],
            component: ComponentTypeId::new(Transform::COMPONENT_ID),
            path: ComponentFieldPath::from_fields(["translation", "x"]),
            value: ComponentValue::f64(10.0).unwrap(),
        })
        .unwrap();
    scene_session
        .apply(EditorCommand::SetField {
            entities: vec![ent(96)],
            component: ComponentTypeId::new(Transform::COMPONENT_ID),
            path: ComponentFieldPath::from_fields(["translation"]),
            value: ComponentValue::map([
                ("x", ComponentValue::f64(20.0).unwrap()),
                ("y", ComponentValue::f64(30.0).unwrap()),
                ("z", ComponentValue::f64(40.0).unwrap()),
            ]),
        })
        .unwrap();
    let inst = scene_session.document().scene().entities[0]
        .prefab
        .as_ref()
        .unwrap();
    let parent_baseline = inst.override_baselines["nara.Transform.translation"]
        .value
        .as_ref()
        .unwrap()
        .as_ron();
    assert!(
        parent_baseline.contains("1.0") && !parent_baseline.contains("10.0"),
        "promoted parent baseline must restore original x=1.0 (not polluted x=10.0), got: {parent_baseline}"
    );

    // 2. Open PrefabVariant
    let mut var_doc = SceneDocument::new(doc_id(97));
    var_doc.variant = Some(PrefabVariant::new(base_asset));
    let mut var_session = open_session(var_doc, &reg);
    var_session
        .set_prefabs(BTreeMap::from([(base_asset, base)]))
        .unwrap();
    var_session
        .apply(EditorCommand::SetField {
            entities: vec![ent(95)],
            component: ComponentTypeId::new(Transform::COMPONENT_ID),
            path: ComponentFieldPath::from_fields(["translation", "x"]),
            value: ComponentValue::f64(10.0).unwrap(),
        })
        .unwrap();
    var_session
        .apply(EditorCommand::SetField {
            entities: vec![ent(95)],
            component: ComponentTypeId::new(Transform::COMPONENT_ID),
            path: ComponentFieldPath::from_fields(["translation"]),
            value: ComponentValue::map([
                ("x", ComponentValue::f64(20.0).unwrap()),
                ("y", ComponentValue::f64(30.0).unwrap()),
                ("z", ComponentValue::f64(40.0).unwrap()),
            ]),
        })
        .unwrap();
    let var = var_session.document().scene().variant.as_ref().unwrap();
    let var_parent_baseline = var.override_baselines["nara.Transform.translation"]
        .value
        .as_ref()
        .unwrap()
        .as_ron();
    assert!(
        var_parent_baseline.contains("1.0") && !var_parent_baseline.contains("10.0"),
        "variant promoted parent baseline must restore original x=1.0 (not polluted x=10.0), got: {var_parent_baseline}"
    );
}

#[test]
fn keyed_list_mount_references_relocate_in_two_instances_after_a_sibling_edit() {
    let mut key = ComponentShapeMember::new("key", ComponentValueKind::String);
    key.id = Some(ComponentFieldId::new("key"));
    let shape = ComponentValueShape::record_members([
        key,
        ComponentShapeMember::new("target", ComponentValueShape::EntityRef),
        ComponentShapeMember::new("weight", ComponentValueKind::U64),
    ]);
    let caps = ComponentCapability::SCENE_AUTHORING;
    let path = ComponentFieldPath::from_fields(["links"]);
    let schema = ComponentSchema::new(link_comp(), "Link", ComponentSchemaVersion::ONE)
        .with_capabilities(caps)
        .with_fields([ComponentFieldSchema::required(
            ComponentFieldId::new("links"),
            "Links",
            path.clone(),
            ComponentValueShape::keyed_list(shape, ComponentFieldId::new("key")),
        )
        .with_capabilities([
            ComponentCapability::Scene,
            ComponentCapability::Inspect,
            ComponentCapability::Edit,
            ComponentCapability::EntityRef,
        ])]);
    let registry = EditorRegistry::new(
        [],
        ComponentSchemaCatalog::from_components([schema]).unwrap(),
    )
    .unwrap();
    let mut inner = SceneDocument::new(doc_id(1));
    let mut child = SceneEntity::new(ent(2), "Child");
    child.parent = Some(ent(1));
    inner.entities = vec![SceneEntity::new(ent(1), "Inner"), child];
    let item = ComponentValue::map([
        ("key", ComponentValue::String("a".into())),
        ("target", ComponentValue::EntityReference(ent(2))),
        ("weight", ComponentValue::U64(1)),
    ]);
    let record = SceneComponent::known(
        ComponentSchemaVersion::ONE,
        ComponentValue::map([("links", ComponentValue::List(vec![item]))]),
    );
    let mut base = SceneDocument::new(doc_id(3));
    base.entities.push(SceneEntity::new(ent(3), "Base"));
    for variant in [false, true] {
        let mut outer = SceneDocument::new(doc_id(4));
        let mut mount = SceneEntity::new(ent(4), "Mount");
        let mut instance = PrefabInstance::new(asset(1));
        instance
            .added_components
            .insert(link_comp(), record.clone());
        mount.prefab = Some(instance);
        mount.parent = Some(ent(3));
        if variant {
            let mut layer = PrefabVariant::new(asset(3));
            layer.added_children.push(mount);
            outer.variant = Some(layer);
        } else {
            outer.entities = vec![base.entities[0].clone(), mount];
        }
        let mut library = BTreeMap::from([(asset(1), inner.clone()), (asset(3), base.clone())]);
        let mut session = open_session(outer, &registry);
        session.set_prefabs(library.clone()).unwrap();
        let mut delta = KeyedListPatch::default();
        delta.patch.insert(
            ComponentPropertyKey::String("a".into()),
            BTreeMap::from([("weight".parse().unwrap(), ComponentValue::U64(2))]),
        );
        session
            .apply(EditorCommand::PatchField {
                entities: vec![ent(4)],
                component: link_comp(),
                path: path.clone(),
                patch: InspectorPatch::KeyedList(delta),
            })
            .unwrap();
        let saved = session.document().scene();
        let row = if let Some(layer) = &saved.variant {
            &layer.added_children[0]
        } else {
            &saved.entities[1]
        };
        let links = &row.prefab.as_ref().unwrap().added_components[&link_comp()];
        let link = |record: &SceneComponent| {
            record
                .value()
                .unwrap()
                .get("links")
                .unwrap()
                .as_list()
                .unwrap()[0]
                .clone()
        };
        assert_eq!(
            link(links).get("target"),
            Some(&ComponentValue::EntityReference(ent(2)))
        );
        library.insert(asset(4), saved.clone());
        let mut scene = SceneDocument::new(doc_id(5));
        for id in [ent(5), ent(6)] {
            let mut root = SceneEntity::new(id, "Instance");
            root.prefab = Some(PrefabInstance::new(asset(4)));
            scene.entities.push(root);
        }
        let mut instances = open_session(scene, &registry);
        instances.set_prefabs(library).unwrap();
        let rows = &instances.preview_scene().entities;
        let mut targets = BTreeSet::new();
        for mount in rows
            .iter()
            .filter(|row| row.components.contains_key(&link_comp()))
        {
            let expected = rows
                .iter()
                .find(|row| row.parent == Some(mount.id))
                .unwrap();
            let item = link(&mount.components[&link_comp()]);
            assert_eq!(item.get("weight"), Some(&ComponentValue::U64(2)));
            assert_eq!(
                item.get("target"),
                Some(&ComponentValue::EntityReference(expected.id))
            );
            targets.insert(expected.id);
        }
        assert_eq!(targets.len(), 2);
    }
}

#[test]
fn inspector_clears_nested_target_after_ancestor_and_descendant_writes() {
    let mut session = mounted_loadout_session();
    let key = ComponentPropertyKey::String("a".into());
    let slots = ComponentFieldPath::from_fields(["slots"]);
    let mods = ComponentValue::List(vec![ComponentValue::map([
        ("sub_id", ComponentValue::String("m".into())),
        ("target", ComponentValue::Null),
    ])]);
    let target: ComponentFieldPath = "mods[0].target".parse().unwrap();
    let patch = KeyedListPatch {
        patch: [(
            key.clone(),
            [
                (ComponentFieldPath::from_fields(["mods"]), mods.clone()),
                (target.clone(), ComponentValue::EntityReference(ent(11))),
            ]
            .into(),
        )]
        .into(),
        ..Default::default()
    };
    session
        .apply(EditorCommand::PatchField {
            entities: vec![ent(11)],
            component: loadout_comp(),
            path: slots.clone(),
            patch: InspectorPatch::KeyedList(patch),
        })
        .unwrap();
    let model = InspectorModel::for_session_targets(&session, &[ent(11)]);
    let command = model
        .edit_keyed_list_item_field(&loadout_comp(), &slots, key, &target, ComponentValue::Null)
        .unwrap();
    session.apply(command).unwrap();
    let value = session.preview_scene().entities[0].components[&loadout_comp()]
        .value()
        .unwrap();
    assert_eq!(
        value.read_path(&"slots[0].mods".parse().unwrap()).unwrap(),
        mods
    );
}

#[test]
fn added_mount_in_variant_owns_inspector_revert_and_apply() {
    let reg = audit_registry();
    let mut base = SceneDocument::new(doc_id(1));
    base.entities.push(SceneEntity::new(ent(1), "Base"));
    let mut source = SceneDocument::new(doc_id(2));
    let mut child = SceneEntity::new(ent(3), "Child");
    child.parent = Some(ent(2));
    child
        .components
        .insert(stats_comp(), stats_record(10, 5, None));
    source.entities = vec![SceneEntity::new(ent(2), "Source"), child];
    let mut derived = SceneDocument::new(doc_id(3));
    let mut variant = PrefabVariant::new(asset(1));
    let mut mount = SceneEntity::new(ent(4), "Added mount");
    mount.parent = Some(ent(1));
    mount.prefab = Some(PrefabInstance::new(asset(2)));
    variant.added_children.push(mount);
    derived.variant = Some(variant);
    let mut ws = DocumentWorkspace::new();
    ws.open_prefab(asset(1), open_session(base, &reg)).unwrap();
    let upstream = ws
        .open_prefab(asset(2), open_session(source, &reg))
        .unwrap();
    let tab = ws
        .open_prefab(asset(3), open_session(derived, &reg))
        .unwrap();
    let id = nara_scene::authoring::prefab::child_id(ent(4), ent(3)).unwrap();
    let edit = || EditorCommand::SetField {
        entities: vec![id],
        component: stats_comp(),
        path: ComponentFieldPath::from_fields(["vital", "hp"]),
        value: ComponentValue::U64(42),
    };
    ws.apply(tab, edit()).unwrap();
    let session = ws.session(tab).unwrap();
    let inspector = InspectorModel::for_session_targets(session, &[id]);
    assert!(
        inspector
            .components
            .iter()
            .flat_map(|c| &c.fields)
            .any(|f| f.state.targets[0].persistent_source
                == Some(PersistentSource::PrefabOverride {
                    prefab_id: asset(2)
                }))
    );
    let field = session.prefab_overrides(id).pop().unwrap();
    assert!(session.can_apply_to_prefab(&field));
    ws.apply(tab, EditorCommand::RevertPrefabOverride(field))
        .unwrap();
    assert!(ws.session(tab).unwrap().prefab_overrides(id).is_empty());
    ws.apply(tab, edit()).unwrap();
    let field = ws.session(tab).unwrap().prefab_overrides(id).pop().unwrap();
    let plan = ws.prepare_prefab_apply(tab, &field).unwrap();
    ws.confirm_prefab_apply(plan).unwrap();
    assert!(ws.session(tab).unwrap().prefab_overrides(id).is_empty());
    let source = ws.session(upstream).unwrap().preview_scene();
    let child = source.entities.iter().find(|e| e.id == ent(3)).unwrap();
    assert_eq!(
        child.components[&stats_comp()]
            .value()
            .unwrap()
            .read_path(&"vital.hp".parse().unwrap())
            .unwrap(),
        ComponentValue::U64(42)
    );

    // Apply in the opposite direction, from a scene into the variant and then
    // past it. The intermediate override must be discoverable and clearable.
    let mut scene = SceneDocument::new(doc_id(4));
    let mut host = SceneEntity::new(ent(5), "Host");
    host.prefab = Some(PrefabInstance::new(asset(3)));
    scene.entities.push(host);
    let host = ws.open_scene(open_session(scene, &reg)).unwrap();
    let child = ws
        .session(host)
        .unwrap()
        .preview_scene()
        .entities
        .iter()
        .find(|e| e.name == "Child")
        .unwrap()
        .id;
    for (hp, layer) in [
        (43, PrefabLayerTarget::Immediate),
        (44, PrefabLayerTarget::RootBase),
    ] {
        ws.apply(
            host,
            EditorCommand::SetField {
                entities: vec![child],
                component: stats_comp(),
                path: ComponentFieldPath::from_fields(["vital", "hp"]),
                value: ComponentValue::U64(hp),
            },
        )
        .unwrap();
        let field = ws
            .session(host)
            .unwrap()
            .prefab_overrides(child)
            .pop()
            .unwrap();
        let plan = ws
            .prepare_prefab_apply_to_layer(host, &field, layer)
            .unwrap();
        ws.confirm_prefab_apply(plan).unwrap();
        let overrides = ws.session(tab).unwrap().prefab_overrides(id);
        assert_eq!(
            overrides.len(),
            usize::from(layer == PrefabLayerTarget::Immediate)
        );
    }
}

#[test]
fn root_base_revert_removes_equivalent_expanded_child_reference() {
    let reg = audit_registry();
    let mut base = SceneDocument::new(doc_id(1));
    let mut root = SceneEntity::new(ent(1), "Base");
    root.components.insert(
        link_comp(),
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([("target", ComponentValue::EntityReference(ent(2)))]),
        ),
    );
    let mut child = SceneEntity::new(ent(2), "Child");
    child.parent = Some(ent(1));
    base.entities = vec![root, child];
    let mut mid = SceneDocument::new(doc_id(2));
    mid.variant = Some(PrefabVariant::new(asset(1)));
    let mut scene = SceneDocument::new(doc_id(3));
    let mut mount = SceneEntity::new(ent(3), "Mount");
    mount.prefab = Some(PrefabInstance::new(asset(2)));
    scene.entities.push(mount);
    let mut session = open_session(scene, &reg);
    session
        .set_prefabs(BTreeMap::from([(asset(1), base), (asset(2), mid)]))
        .unwrap();
    let original = session.document().scene().clone();
    session
        .apply(EditorCommand::SetField {
            entities: vec![ent(3)],
            component: link_comp(),
            path: ComponentFieldPath::from_fields(["target"]),
            value: ComponentValue::Null,
        })
        .unwrap();
    let edit = session.prefab_overrides(ent(3)).pop().unwrap();
    session
        .apply(EditorCommand::RevertPrefabOverrideToLayer {
            edit,
            target: PrefabLayerTarget::RootBase,
        })
        .unwrap();
    assert_eq!(session.document().scene(), &original);
}

#[test]
fn keyed_list_alias_migration_retains_unpatched_baseline() {
    let mut session = mounted_loadout_session();
    session.apply(slot_insertions(1)).unwrap();
    let mut scene = session.document().scene().clone();
    let mount = scene.entities[0].prefab.as_mut().unwrap();
    let key = "game.Loadout.slots";
    let alias = "game.Loadout::slots";
    let original = mount.override_baselines.remove(key).unwrap();
    let patch = mount.keyed_list_patches.remove(key).unwrap();
    mount
        .override_baselines
        .insert(alias.into(), original.clone());
    mount.keyed_list_patches.insert(alias.into(), patch);
    let mut reopened = open_session(scene, &audit_registry());
    reopened
        .set_prefabs(session.prefab_sources().clone())
        .unwrap();
    reopened
        .apply(EditorCommand::PatchField {
            entities: vec![ent(11)],
            component: loadout_comp(),
            path: ComponentFieldPath::from_fields(["slots"]),
            patch: InspectorPatch::KeyedList(KeyedListPatch {
                insert: vec![KeyedListInsert {
                    anchor: InsertAnchor::End,
                    value: slot("more", "Arrow", 2),
                }],
                ..Default::default()
            }),
        })
        .unwrap();
    let mount = reopened.document().scene().entities[0]
        .prefab
        .as_ref()
        .unwrap();
    assert_eq!(
        mount.override_baselines,
        BTreeMap::from([(key.into(), original)])
    );
    assert_eq!(mount.keyed_list_patches.len(), 1);
    assert!(mount.keyed_list_patches.contains_key(key));
}

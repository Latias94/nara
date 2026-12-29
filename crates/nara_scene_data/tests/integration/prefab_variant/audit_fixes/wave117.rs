use super::*;
use nara_scene_data::authoring::prefab::compose_keyed_list_patches;

fn key(id: &str) -> ComponentPropertyKey {
    ComponentPropertyKey::String(id.into())
}
fn list_shape() -> ComponentValueShape {
    ComponentValueShape::keyed_list(item_shape(), ComponentFieldId::new("slot_id"))
}
fn list(ids: &[&str]) -> ComponentValue {
    ComponentValue::List(ids.iter().map(|id| slot(id, id, 1)).collect())
}
fn movement(id: &str, anchor: InsertAnchor) -> KeyedListPatch {
    KeyedListPatch {
        reorder: vec![KeyedListReorder {
            key: key(id),
            anchor,
        }],
        ..Default::default()
    }
}
fn insertion(id: &str, anchor: InsertAnchor) -> KeyedListPatch {
    KeyedListPatch {
        insert: vec![KeyedListInsert {
            value: slot(id, id, 2),
            anchor,
        }],
        ..Default::default()
    }
}
fn check_reconcile(base: &ComponentValue, patch: &KeyedListPatch) {
    let shape = list_shape();
    let reconciled = reconcile_keyed_list_patch(
        entity(1),
        &loadout_component(),
        &ComponentFieldPath::from_fields(["slots"]),
        &shape,
        Some(base),
        base,
        patch,
    );
    assert!(
        !reconciled.report.has_conflicts(),
        "{:?}",
        reconciled.report
    );
    assert_eq!(
        reconciled
            .merged_patch
            .validate_and_apply(base, &shape)
            .unwrap(),
        patch.validate_and_apply(base, &shape).unwrap(),
        "{patch:?}"
    );
}
fn check_pair(base: &ComponentValue, a: &KeyedListPatch, b: &KeyedListPatch) -> ComponentValue {
    let shape = list_shape();
    let intermediate = a.validate_and_apply(base, &shape).unwrap();
    let expected = b.validate_and_apply(&intermediate, &shape).unwrap();
    for (before, after) in [(Some(base), None), (None, Some(&expected))] {
        let merged = compose_keyed_list_patches(a, b, &shape, before, after).unwrap();
        assert_eq!(
            merged.validate_and_apply(base, &shape).unwrap(),
            expected,
            "{a:?} then {b:?}"
        );
        check_reconcile(base, &merged);
    }
    if let Ok(merged) = compose_keyed_list_patches(a, b, &shape, None, None) {
        assert_eq!(merged.validate_and_apply(base, &shape).unwrap(), expected);
    }
    expected
}

#[test]
fn sequential_composition_and_reconcile_matrix() {
    use InsertAnchor::*;
    let ids = ["a", "b", "c"];
    let base = list(&ids);
    let anchors = |id: &str| {
        [Start, End]
            .into_iter()
            .chain(
                ids.into_iter()
                    .filter(move |k| *k != id)
                    .flat_map(|k| [Before(key(k)), After(key(k))]),
            )
            .collect::<Vec<_>>()
    };
    for x in ids {
        for anchor in anchors(x) {
            let a = movement(x, anchor);
            for y in ids {
                for anchor in anchors(y) {
                    let b = movement(y, anchor);
                    check_pair(&base, &a, &b);
                    if x != y {
                        let mut patch = a.clone();
                        patch.reorder.extend(b.reorder);
                        check_reconcile(&base, &patch);
                    }
                }
            }
            for anchor in anchors("x") {
                let mut b = insertion("x", anchor.clone());
                b.insert.extend(insertion("y", anchor.clone()).insert);
                check_pair(&base, &a, &b);
                check_pair(&base, &b, &a);
                check_pair(
                    &base,
                    &insertion("x", anchor.clone()),
                    &insertion("y", anchor),
                );
                b.reorder.extend(a.reorder.clone());
                check_reconcile(&base, &b);
            }
        }
    }
    let a = movement("b", Start);
    let b = insertion("x", Before(key("b")));
    assert_eq!(
        check_pair(&list(&["a", "b"]), &a, &b),
        ComponentValue::List(vec![
            slot("x", "x", 2),
            slot("b", "b", 1),
            slot("a", "a", 1)
        ])
    );
    let rm = KeyedListPatch {
        remove: [key("b")].into(),
        ..Default::default()
    };
    check_pair(&base, &rm, &insertion("b", Start));
    let damage = |v| KeyedListPatch {
        patch: [(
            key("a"),
            [(
                ComponentFieldPath::from_fields(["damage"]),
                ComponentValue::U64(v),
            )]
            .into(),
        )]
        .into(),
        ..Default::default()
    };
    check_pair(&base, &damage(20), &damage(40));
    assert!(
        compose_keyed_list_patches(
            &movement("a", After(key("b"))),
            &rm,
            &list_shape(),
            None,
            None
        )
        .is_err()
    );
}

fn mount_host(ids: &[u128]) -> SceneDocument {
    let mut host = SceneDocument::new(doc_id(99));
    host.entities.push(SceneEntity::new(entity(99), "Root"));
    for id in ids {
        let mut row = SceneEntity::new(entity(*id), "Mount");
        row.parent = Some(entity(99));
        row.prefab = Some(PrefabInstance::new(asset(1)));
        host.entities.push(row);
    }
    host
}

#[test]
fn deleted_template_children_have_independent_resolutions() {
    let schemas = audit_catalog();
    let host = mount_host(&[11, 12]);
    let assets = BTreeMap::new();
    let template = doc_with_slots(1, 1, vec![]);
    let expanded = expand_prefabs(&host, &schemas, |_| Ok::<_, &str>(template.clone())).unwrap();
    let mut variant = PrefabVariant::new(asset(99));
    for id in [11, 12] {
        let path = PrefabOverridePath::new(
            [entity(id), entity(2)],
            loadout_component(),
            "slots[0].damage".parse().unwrap(),
        )
        .unwrap();
        variant.overrides.insert(
            path.canonical_key(&schemas),
            RawRon::from_ron("77").unwrap(),
        );
    }
    let report =
        reconcile_prefab_variant_expanded(doc_id(200), &expanded, &variant, &schemas, &assets);
    let keys = report
        .conflicts()
        .map(|c| {
            assert_eq!(c.reason, PrefabConflictReason::EntityRemovedInBase);
            c.resolution_key()
        })
        .collect::<Vec<_>>();
    assert_eq!(keys.len(), 2);
    assert_ne!(keys[0], keys[1]);
    let sibling =
        reconcile_prefab_variant_expanded(doc_id(201), &expanded, &variant, &schemas, &assets);
    assert!(
        sibling
            .conflicts()
            .all(|c| !keys.contains(&c.resolution_key()))
    );
    let before = variant.clone();
    let mut choices = BTreeMap::from([(keys[0].clone(), PrefabConflictResolution::TakeIncoming)]);
    apply_reconcile_to_variant_expanded(
        doc_id(200),
        &expanded,
        &mut variant,
        &schemas,
        &assets,
        &choices,
    )
    .unwrap_err();
    assert_eq!(variant, before);
    choices.insert(keys[1].clone(), PrefabConflictResolution::TakeIncoming);
    apply_reconcile_to_variant_expanded(
        doc_id(200),
        &expanded,
        &mut variant,
        &schemas,
        &assets,
        &choices,
    )
    .unwrap();
    assert!(variant.overrides.is_empty());
}

#[test]
fn reconcile_validates_overlaps_and_aliases_on_one_component_before_commit() {
    let base = doc_with_slots(1, 1, vec![slot("a", "a", 1), slot("b", "b", 2)]);
    let schemas = audit_catalog();
    let assets = BTreeMap::new();
    let list = PrefabOverridePath::parse("game.Loadout.slots", &schemas).unwrap();
    let address = list.canonical_key(&schemas);
    for case in 0..3 {
        let mut variant = PrefabVariant::new(asset(1));
        variant.overrides.insert(
            "game.Loadout.slots[0].damage".into(),
            RawRon::from_ron("50").unwrap(),
        );
        match case {
            0 => {
                variant.overrides.insert(
                    address.clone(),
                    encode_override_value(
                        &list,
                        &ComponentValue::List(vec![slot("a", "a", 10)]),
                        &schemas,
                        &assets,
                    )
                    .unwrap(),
                );
            }
            1 => {
                variant.overrides.insert(
                    r#"game.Loadout.slots[key="a"].damage"#.into(),
                    RawRon::from_ron("60").unwrap(),
                );
            }
            _ => {
                variant.keyed_list_patches.insert(
                    address.clone(),
                    encode_keyed_list_patch(
                        &list,
                        &address,
                        &movement("b", InsertAnchor::Start),
                        &schemas,
                        &assets,
                    )
                    .unwrap(),
                );
            }
        }
        let report = reconcile_prefab_variant(doc_id(200), &base, &variant, &schemas, &assets);
        assert_eq!(report.conflicts().count(), 2);
        let choices = report
            .conflicts()
            .map(|c| (c.resolution_key(), PrefabConflictResolution::KeepLocal))
            .collect();
        let before = variant.clone();
        apply_reconcile_to_variant(
            doc_id(200),
            &base,
            &mut variant,
            &schemas,
            &assets,
            &choices,
        )
        .unwrap_err();
        assert_eq!(variant, before);
    }
}

#[test]
fn mount_reconcile_checks_joint_key_uniqueness_and_allows_swaps() {
    use nara_scene_data::authoring::prefab::reconcile_prefab_instance;
    let schemas = audit_catalog();
    let assets = BTreeMap::new();
    let base = doc_with_slots(1, 1, vec![slot("a", "a", 1), slot("b", "b", 2)]);
    let host = mount_host(&[11]);
    let expanded = expand_prefabs(&host, &schemas, |_| Ok::<_, &str>(base.clone())).unwrap();
    for (edits, valid) in [
        (vec![(0, "x")], true),
        (vec![(1, "x")], true),
        (vec![(0, "x"), (1, "x")], false),
        (vec![(0, "b"), (1, "a")], true),
    ] {
        let mut mount = PrefabInstance::new(asset(1));
        for (i, id) in edits {
            mount.overrides.insert(
                format!("game.Loadout.slots[{i}].slot_id"),
                RawRon::from_ron(&format!("{id:?}")).unwrap(),
            );
        }
        let report = reconcile_prefab_instance(&expanded, entity(11), &mount, &schemas, &assets);
        let choices = report
            .conflicts()
            .map(|c| (c.resolution_key(), PrefabConflictResolution::KeepLocal))
            .collect();
        let before = mount.clone();
        let result = apply_reconcile_to_instance(
            &expanded,
            entity(11),
            &mut mount,
            &schemas,
            &assets,
            &choices,
        );
        assert_eq!(result.is_ok(), valid, "{result:?}");
        if !valid {
            assert_eq!(mount, before);
        }
    }
}

#[test]
fn high_op_reports_do_not_retain_a_list_per_operation() {
    let n = MAX_KEYED_LIST_PATCH_OPS;
    let payload = "p".repeat(256);
    let base = ComponentValue::List((0..n).map(|i| slot(&i.to_string(), &payload, 1)).collect());
    let patch = KeyedListPatch {
        reorder: (0..n)
            .map(|i| KeyedListReorder {
                key: key(&i.to_string()),
                anchor: InsertAnchor::Start,
            })
            .collect(),
        ..Default::default()
    };
    let field = ComponentFieldPath::from_fields(["slots"]);
    let reconcile = |old| {
        reconcile_keyed_list_patch(
            entity(1),
            &loadout_component(),
            &field,
            &list_shape(),
            old,
            &base,
            &patch,
        )
    };
    let unknown = reconcile(None);
    assert_eq!(unknown.report.conflicts().count(), n);
    assert!(
        unknown
            .report
            .conflicts()
            .all(|c| c.new_base.is_none() && c.reason == PrefabConflictReason::UnknownBase)
    );
    let known = reconcile(Some(&base));
    assert_eq!(known.merged_patch.reorder.len(), n - 1);
    assert!(!known.report.has_conflicts());
}

#[test]
fn standalone_nested_variant_replays_move_then_insert() {
    let schemas = audit_catalog();
    let assets = BTreeMap::new();
    let inner = doc_with_slots(1, 1, vec![slot("a", "a", 1), slot("b", "b", 1)]);
    let host = mount_host(&[11]);
    let make = |id, parent, patch| {
        let mut doc = layer(id, parent);
        let path = PrefabOverridePath::new(
            [entity(11)],
            loadout_component(),
            ComponentFieldPath::from_fields(["slots"]),
        )
        .unwrap();
        let addr = path.canonical_key(&schemas);
        let raw = encode_keyed_list_patch(&path, &addr, &patch, &schemas, &assets).unwrap();
        doc.variant
            .as_mut()
            .unwrap()
            .keyed_list_patches
            .insert(addr, raw);
        doc
    };
    let mid = make(100, 99, movement("b", InsertAnchor::Start));
    let top = make(101, 100, insertion("x", InsertAnchor::Before(key("b"))));
    let resolved = resolve_prefab_variant_chain(asset(101), &top, &schemas, |id| {
        if id == asset(100) {
            Ok(mid.clone())
        } else if id == asset(99) {
            Ok(host.clone())
        } else {
            Err("missing")
        }
    })
    .unwrap();
    let expanded = expand_prefabs(&resolved, &schemas, |_| Ok::<_, &str>(inner.clone())).unwrap();
    let value = expanded.resolve_target(entity(11), &[]).unwrap().components[&loadout_component()]
        .value()
        .unwrap();
    assert_eq!(
        value.get("slots"),
        Some(&ComponentValue::List(vec![
            slot("x", "x", 2),
            slot("b", "b", 1),
            slot("a", "a", 1)
        ]))
    );
}

#[test]
fn nested_index_and_key_aliases_replay_in_layer_order() {
    let mut row = slot("a", "a", 1);
    row.set_path(
        &ComponentFieldPath::from_fields(["mods"]),
        ComponentValue::List(vec![ComponentValue::map([
            ("sub_id", ComponentValue::String("m".into())),
            ("target", ComponentValue::Null),
        ])]),
    )
    .unwrap();
    let base = ComponentValue::List(vec![row]);
    let field = |path: &str, val| KeyedListPatch {
        patch: [(key("a"), [(path.parse().unwrap(), val)].into())].into(),
        ..Default::default()
    };
    let a = field(
        r#"mods[key="m"].target"#,
        ComponentValue::EntityReference(entity(77)),
    );
    let b = field("mods[0].target", ComponentValue::Null);
    assert_eq!(check_pair(&base, &a, &b), base);
    assert!(compose_keyed_list_patches(&a, &b, &list_shape(), None, None).is_err());
    let mut pair = field(
        "mods[0].target",
        ComponentValue::EntityReference(entity(77)),
    );
    pair.patch.get_mut(&key("a")).unwrap().insert(
        r#"mods[key="m"].target"#.parse().unwrap(),
        ComponentValue::Null,
    );
    check_reconcile(&base, &pair);
}

#[test]
fn insert_and_reorder_on_the_same_key_have_independent_decisions() {
    let schemas = audit_catalog();
    let base = doc_with_slots(1, 1, vec![slot("a", "a", 1)]);
    let mut patch = insertion("x", InsertAnchor::End);
    patch.reorder = movement("x", InsertAnchor::Start).reorder;
    let path = PrefabOverridePath::parse("game.Loadout.slots", &schemas).unwrap();
    let address = path.canonical_key(&schemas);
    let assets = BTreeMap::new();
    let mut variant = PrefabVariant::new(asset(1));
    variant.keyed_list_patches.insert(
        address.clone(),
        encode_keyed_list_patch(&path, &address, &patch, &schemas, &assets).unwrap(),
    );
    let report = reconcile_prefab_variant(doc_id(200), &base, &variant, &schemas, &assets);
    let mut iter = report.conflicts();
    let choices = BTreeMap::from([
        (
            iter.next().unwrap().resolution_key(),
            PrefabConflictResolution::KeepLocal,
        ),
        (
            iter.next().unwrap().resolution_key(),
            PrefabConflictResolution::TakeIncoming,
        ),
    ]);
    assert_eq!(choices.len(), 2);
    apply_reconcile_to_variant(
        doc_id(200),
        &base,
        &mut variant,
        &schemas,
        &assets,
        &choices,
    )
    .unwrap();
    let (_, applied) = decode_keyed_list_patch(
        &path,
        &address,
        &variant.keyed_list_patches[&address],
        &schemas,
        &assets,
    )
    .unwrap();
    assert_eq!(applied, insertion("x", InsertAnchor::End));
}

#[test]
fn removing_inherited_subtree_discards_deferred_opaque_edits() {
    use nara_scene_data::authoring::{UnknownComponent, prefab::expand_prefab_variant_for_editor};
    let schemas = audit_catalog();
    let mut base = SceneDocument::new(doc_id(1));
    base.entities.push(SceneEntity::new(entity(1), "Root"));
    let mut child = SceneEntity::new(entity(2), "Child");
    child.parent = Some(entity(1));
    let id = ComponentTypeId::new("game.Opaque");
    child.components.insert(
        id.clone(),
        SceneComponent::Unknown(UnknownComponent {
            type_id: id,
            version: ComponentSchemaVersion::ONE,
            raw: RawRon::from_ron("(x: 1)").unwrap(),
        }),
    );
    base.entities.push(child);
    let mut mid = layer(2, 1);
    mid.variant.as_mut().unwrap().overrides.insert(
        format!("child:{}/game.Opaque.x", entity(2)),
        RawRon::from_ron("2").unwrap(),
    );
    let load = |id| {
        if id == asset(1) {
            Ok(base.clone())
        } else if id == asset(2) {
            Ok(mid.clone())
        } else {
            Err("missing")
        }
    };
    let before = expand_prefab_variant_for_editor(asset(2), &mid, &schemas, load).unwrap();
    assert_eq!(before.deferred_overrides.len(), 1);
    let mut top = layer(3, 2);
    top.variant
        .as_mut()
        .unwrap()
        .removed_children
        .insert(entity(2));
    let after = expand_prefab_variant_for_editor(asset(3), &top, &schemas, load).unwrap();
    assert_eq!(after.document.entities.len(), 1);
    assert!(after.deferred_overrides.is_empty());
}

#[test]
fn removing_an_implicit_after_cursor_requires_order_context() {
    let base = list(&["a", "b"]);
    let inserts = KeyedListPatch {
        insert: [("x", "a"), ("z", "a"), ("y", "x"), ("w", "a")]
            .into_iter()
            .map(|(id, anchor)| KeyedListInsert {
                anchor: InsertAnchor::After(key(anchor)),
                value: slot(id, id, 1),
            })
            .collect(),
        ..Default::default()
    };
    let remove = KeyedListPatch {
        remove: [key("z")].into(),
        ..Default::default()
    };
    assert_eq!(
        check_pair(&base, &inserts, &remove),
        list(&["a", "x", "y", "w", "b"])
    );
    assert!(compose_keyed_list_patches(&inserts, &remove, &list_shape(), None, None).is_err());
}

fn mod_record() -> ComponentValue {
    ComponentValue::map([
        ("sub_id", ComponentValue::String("m".into())),
        ("target", ComponentValue::Null),
    ])
}
fn mods_write() -> KeyedListPatch {
    KeyedListPatch {
        patch: [(
            key("a"),
            [
                (
                    "mods".parse().unwrap(),
                    ComponentValue::List(vec![mod_record()]),
                ),
                (
                    "mods[0].target".parse().unwrap(),
                    ComponentValue::EntityReference(entity(77)),
                ),
            ]
            .into(),
        )]
        .into(),
        ..Default::default()
    }
}
#[test]
fn ancestor_descendant_replay_in_all_snapshot_modes() {
    let a = mods_write();
    let b = KeyedListPatch {
        patch: [(
            key("a"),
            [("mods[0].target".parse().unwrap(), ComponentValue::Null)].into(),
        )]
        .into(),
        ..Default::default()
    };
    let base = list(&["a"]);
    let shape = list_shape();
    let expected = b
        .validate_and_apply(&a.validate_and_apply(&base, &shape).unwrap(), &shape)
        .unwrap();
    for (before, after) in [
        (Some(&base), Some(&expected)),
        (None, Some(&expected)),
        (None, None),
    ] {
        let patch = compose_keyed_list_patches(&a, &b, &shape, before, after).unwrap();
        assert_eq!(patch.patch[&key("a")].len(), 1);
        assert_eq!(patch.validate_and_apply(&base, &shape).unwrap(), expected);
    }
}

#[test]
fn forwarded_variant_field_clears_inherited_descendant() {
    let schemas = audit_catalog();
    let mut host = mount_host(&[11]);
    let addr = "game.Loadout.slots";
    let path = PrefabOverridePath::parse(addr, &schemas).unwrap();
    host.entities[1]
        .prefab
        .as_mut()
        .unwrap()
        .keyed_list_patches
        .insert(
            addr.into(),
            encode_keyed_list_patch(&path, addr, &mods_write(), &schemas, &host.assets).unwrap(),
        );
    let mut top = layer(100, 99);
    let field = PrefabOverridePath::new(
        [entity(11)],
        loadout_component(),
        r#"slots[key="a"].mods[0].target"#.parse().unwrap(),
    )
    .unwrap();
    top.variant.as_mut().unwrap().overrides.insert(
        field.canonical_key(&schemas),
        encode_override_value(&field, &ComponentValue::Null, &schemas, &host.assets).unwrap(),
    );
    let doc =
        resolve_prefab_variant_chain(asset(100), &top, &schemas, |_| Ok::<_, &str>(host.clone()))
            .unwrap();
    let raw = &doc
        .entities
        .iter()
        .find(|e| e.id == entity(11))
        .unwrap()
        .prefab
        .as_ref()
        .unwrap()
        .keyed_list_patches[addr];
    let (_, patch) = decode_keyed_list_patch(&path, addr, raw, &schemas, &doc.assets).unwrap();
    assert_eq!(patch.patch[&key("a")].len(), 1);
    assert_eq!(
        patch.patch[&key("a")][&ComponentFieldPath::from_fields(["mods"])],
        ComponentValue::List(vec![mod_record()])
    );
}

#[test]
fn standalone_nested_insert_survives_outer_reorder_and_matches_expansion() {
    let schemas = audit_catalog();
    let inner = doc_with_slots(1, 1, vec![slot("a", "a", 1), slot("b", "b", 1)]);
    let mut host = mount_host(&[11]);
    let addr = r#"game.Loadout.slots[key="a"].mods"#;
    let path = PrefabOverridePath::parse(addr, &schemas).unwrap();
    let patch = KeyedListPatch {
        insert: vec![KeyedListInsert {
            anchor: InsertAnchor::End,
            value: mod_record(),
        }],
        ..Default::default()
    };
    host.entities[1]
        .prefab
        .as_mut()
        .unwrap()
        .keyed_list_patches
        .insert(
            addr.into(),
            encode_keyed_list_patch(&path, addr, &patch, &schemas, &host.assets).unwrap(),
        );
    let mut top = layer(100, 99);
    let outer = PrefabOverridePath::new(
        [entity(11)],
        loadout_component(),
        ComponentFieldPath::from_fields(["slots"]),
    )
    .unwrap();
    let address = outer.canonical_key(&schemas);
    let raw = encode_keyed_list_patch(
        &outer,
        &address,
        &movement("b", InsertAnchor::Start),
        &schemas,
        &host.assets,
    )
    .unwrap();
    top.variant
        .as_mut()
        .unwrap()
        .keyed_list_patches
        .insert(address, raw);
    let load = |id| {
        if id == asset(99) {
            Ok(host.clone())
        } else if id == asset(1) {
            Ok(inner.clone())
        } else if id == asset(100) {
            Ok(top.clone())
        } else {
            Err("missing")
        }
    };
    assert!(
        resolve_prefab_variant_chain(asset(100), &top, &schemas, |id| if id == asset(99) {
            Ok(host.clone())
        } else {
            Err("missing")
        })
        .is_err()
    );
    let doc = resolve_prefab_variant_chain(asset(100), &top, &schemas, load).unwrap();
    let standalone = expand_prefabs(&doc, &schemas, load).unwrap();
    let mut wrapper = mount_host(&[12]);
    wrapper.entities[1].prefab = Some(PrefabInstance::new(asset(100)));
    let layered = expand_prefabs(&wrapper, &schemas, load).unwrap();
    let a = standalone.resolve_target(entity(11), &[]).unwrap();
    let b = layered.resolve_target(entity(12), &[entity(11)]).unwrap();
    assert_eq!(a.components, b.components);
    assert_eq!(
        a.components[&loadout_component()]
            .value()
            .unwrap()
            .read_path(&"slots[1].mods".parse().unwrap())
            .unwrap(),
        ComponentValue::List(vec![mod_record()])
    );
}

#[test]
fn unknown_base_index_and_key_aliases_have_independent_choices() {
    let schemas = audit_catalog();
    let mut row = slot("a", "a", 1);
    row.set_path(
        &ComponentFieldPath::from_fields(["mods"]),
        ComponentValue::List(vec![mod_record()]),
    )
    .unwrap();
    let base = doc_with_slots(1, 1, vec![row]);
    let addr = "game.Loadout.slots";
    let path = PrefabOverridePath::parse(addr, &schemas).unwrap();
    let mut patch = mods_write();
    let fields = patch.patch.get_mut(&key("a")).unwrap();
    fields.remove(&ComponentFieldPath::from_fields(["mods"]));
    fields.insert(
        r#"mods[key="m"].target"#.parse().unwrap(),
        ComponentValue::Null,
    );
    let mut variant = PrefabVariant::new(asset(1));
    variant.keyed_list_patches.insert(
        addr.into(),
        encode_keyed_list_patch(&path, addr, &patch, &schemas, &base.assets).unwrap(),
    );
    let report = reconcile_prefab_variant(doc_id(2), &base, &variant, &schemas, &base.assets);
    let choices: BTreeMap<_, _> = report
        .conflicts()
        .map(|c| {
            assert_eq!(c.reason, PrefabConflictReason::UnknownBase);
            (
                c.resolution_key(),
                if c.override_value == Some(ComponentValue::EntityReference(entity(77))) {
                    PrefabConflictResolution::KeepLocal
                } else {
                    PrefabConflictResolution::TakeIncoming
                },
            )
        })
        .collect();
    assert_eq!(choices.len(), 2);
    let paths: Vec<_> = report.conflicts().map(|c| &c.path).collect();
    assert_eq!(paths[0], paths[1]);
    apply_reconcile_to_variant(
        doc_id(2),
        &base,
        &mut variant,
        &schemas,
        &base.assets,
        &choices,
    )
    .unwrap();
    let (_, result) = decode_keyed_list_patch(
        &path,
        addr,
        &variant.keyed_list_patches[addr],
        &schemas,
        &base.assets,
    )
    .unwrap();
    assert_eq!(result.op_count(), 1);
    assert_eq!(
        result.patch[&key("a")][&"mods[0].target".parse().unwrap()],
        ComponentValue::EntityReference(entity(77))
    );
}

#[test]
fn same_layer_rename_rejects_final_namespace_overlap() {
    let schemas = audit_catalog();
    let inner = doc_with_slots(1, 1, vec![slot("a", "a", 1), slot("b", "b", 1)]);
    let mut host = mount_host(&[11]);
    let mount = host.entities[1].prefab.as_mut().unwrap();
    for (field, value) in [
        ("[0].slot_id", r#""b""#),
        ("[1].slot_id", r#""a""#),
        ("[1].damage", "30"),
        (r#"[key="a"].damage"#, "40"),
    ] {
        mount.overrides.insert(
            format!("game.Loadout.slots{field}"),
            RawRon::from_ron(value).unwrap(),
        );
    }
    let err = expand_prefabs(&host, &schemas, |_| Ok::<_, &str>(inner.clone())).unwrap_err();
    assert!(format!("{err:?}").contains("OverlappingField"), "{err:?}");
}

#[test]
fn identical_incoming_insert_keeps_local_start() {
    let old = list(&["a", "b"]);
    let shape = list_shape();
    let new = insertion("x", InsertAnchor::End)
        .validate_and_apply(&old, &shape)
        .unwrap();
    let local = insertion("x", InsertAnchor::Start);
    let result = reconcile_keyed_list_patch(
        entity(1),
        &loadout_component(),
        &ComponentFieldPath::from_fields(["slots"]),
        &shape,
        Some(&old),
        &new,
        &local,
    );
    assert!(!result.report.has_conflicts());
    assert_eq!(
        result
            .merged_patch
            .validate_and_apply(&new, &shape)
            .unwrap(),
        local.validate_and_apply(&old, &shape).unwrap()
    );
}

#[test]
fn unknown_base_rejects_duplicate_operations_and_bounds_payloads() {
    let schemas = audit_catalog();
    let addr = "game.Loadout.slots";
    let path = PrefabOverridePath::parse(addr, &schemas).unwrap();
    let assets = BTreeMap::new();
    let mut raw = encode_keyed_list_patch(
        &path,
        addr,
        &insertion("x", InsertAnchor::Start),
        &schemas,
        &assets,
    )
    .unwrap();
    raw.insert
        .resize(MAX_KEYED_LIST_PATCH_OPS, raw.insert[0].clone());
    let decode = |r: &RawKeyedListPatch| decode_keyed_list_patch(&path, addr, r, &schemas, &assets);
    assert!(
        matches!(decode(&raw),Err(PrefabOverrideError::KeyedListPatch(_,e)) if matches!(*e,KeyedListPatchError::DuplicateInsertKey{..}))
    );
    let big = "p".repeat(1024 * 1024);
    let doc = doc_with_slots(1, 1, vec![slot("x", &big, 1)]);
    let mut variant = PrefabVariant::new(asset(1));
    variant.keyed_list_patches.insert(addr.into(), raw.clone());
    let report = reconcile_prefab_variant(doc_id(3), &doc, &variant, &schemas, &assets);
    assert_eq!(report.conflicts().count(), 1);
    assert_eq!(
        report.conflicts().next().unwrap().reason,
        PrefabConflictReason::IncompatibleValueShape
    );
    raw.insert.clear();
    raw.reorder = vec![movement("x", InsertAnchor::Start).reorder[0].clone(); 2];
    assert!(decode(&raw).is_err());
    raw.reorder.pop();
    raw.remove.insert(key("x"));
    assert!(decode(&raw).is_err());

    let base = ComponentValue::List((0..8).map(|i| slot(&i.to_string(), &big, 1)).collect());
    let patch = KeyedListPatch {
        remove: (0..8).map(|i| key(&i.to_string())).collect(),
        ..Default::default()
    };
    let result = reconcile_keyed_list_patch(
        entity(1),
        &loadout_component(),
        path.field(),
        &list_shape(),
        None,
        &base,
        &patch,
    );
    assert_eq!(result.report.conflicts().count(), 8);
    assert!(
        (1..=4).contains(
            &result
                .report
                .conflicts()
                .filter(|c| c.new_base.is_some())
                .count()
        )
    );
}

#[test]
fn shared_insert_preserves_after_cursor_across_unrelated_conflict() {
    let shape = list_shape();
    let old = list(&["a", "b", "c"]);
    let mut local = insertion("x", InsertAnchor::After(key("a")));
    local
        .insert
        .extend(insertion("y", InsertAnchor::After(key("a"))).insert);
    local.remove.insert(key("c"));
    let incoming = ComponentValue::List(vec![
        slot("a", "a", 1),
        slot("b", "b", 1),
        slot("c", "edited", 3),
        slot("x", "x", 2),
    ]);
    let result = reconcile_keyed_list_patch(
        entity(1),
        &loadout_component(),
        &ComponentFieldPath::from_fields(["slots"]),
        &shape,
        Some(&old),
        &incoming,
        &local,
    );
    assert_eq!(result.report.conflicts().count(), 1);
    assert_eq!(
        result
            .merged_patch
            .validate_and_apply(&incoming, &shape)
            .unwrap(),
        local.validate_and_apply(&old, &shape).unwrap()
    );
}

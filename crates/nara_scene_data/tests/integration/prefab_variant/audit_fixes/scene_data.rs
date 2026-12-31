use super::*;
use nara_scene_data::authoring::{
    MigrationDocumentSet, MigrationPlan, MigrationRegistry,
    prefab::{
        PrefabResolverCache, compose_keyed_list_patches,
        expand_prefab_variant_for_editor_with_cache, expand_prefabs_with_cache,
    },
};

fn host() -> SceneDocument {
    let mut doc = SceneDocument::new(doc_id(2));
    let mut row = SceneEntity::new(entity(2), "");
    row.prefab = Some(PrefabInstance::new(asset(1)));
    doc.entities.push(row);
    doc
}
fn insert() -> KeyedListPatch {
    KeyedListPatch {
        insert: vec![KeyedListInsert {
            anchor: InsertAnchor::End,
            value: slot("x", "local", 1),
        }],
        ..Default::default()
    }
}
fn raw(patch: &KeyedListPatch) -> RawKeyedListPatch {
    let catalog = audit_catalog();
    let address = "game.Loadout.slots";
    let path = PrefabOverridePath::parse(address, &catalog).unwrap();
    encode_keyed_list_patch(&path, address, patch, &catalog, &BTreeMap::new()).unwrap()
}
#[test]
fn live_variant_is_request_local_and_disk_hits_replay_dependencies() {
    let schemas = audit_catalog();
    let mut cache = PrefabResolverCache::new();
    let disk = layer(1, 3);
    let load = |id| {
        if id == asset(1) {
            Ok(disk.clone())
        } else if id == asset(3) {
            Ok(doc_with_slots(3, 3, vec![]))
        } else {
            Err("missing")
        }
    };
    let opts = ExpandOptions::default();
    let first =
        expand_prefabs_with_cache(&host(), &schemas, opts, &mut cache, load, |_| {}).unwrap();
    let retained = cache.retained_bytes();
    assert!(retained > 0);
    let mut live = disk.clone();
    live.variant
        .as_mut()
        .unwrap()
        .keyed_list_patches
        .insert("game.Loadout.slots".into(), raw(&insert()));
    let edited = expand_prefab_variant_for_editor_with_cache(
        asset(1),
        &live,
        &schemas,
        opts,
        &mut cache,
        load,
        |_| {},
    )
    .unwrap();
    assert_ne!(
        first.document.entities[0].components,
        edited.document.entities[0].components
    );
    assert_eq!(cache.retained_bytes(), retained);
    let mut deps = Vec::new();
    let hit = expand_prefabs_with_cache(
        &host(),
        &schemas,
        opts,
        &mut cache,
        |_| Err("must hit"),
        |dep| deps.push(dep),
    )
    .unwrap();
    assert_eq!(first.document, hit.document);
    assert_eq!(deps, [asset(1), asset(3)]);
    cache.invalidate(asset(3));
    assert!(cache.is_empty());
    cache.clear();
    assert_eq!(cache.retained_bytes(), 0);
}
#[cfg(feature = "cook")]
#[test]
fn inserted_reference_cleared_in_same_patch_has_no_binding() {
    use nara_scene_data::authoring::prefab::expand_template_with_cache;
    let mut patch = insert();
    patch.insert[0]
        .value
        .set_path(
            &"target".parse().unwrap(),
            ComponentValue::EntityReference(entity(99)),
        )
        .unwrap();
    patch
        .patch
        .entry(ComponentPropertyKey::String("x".into()))
        .or_default()
        .insert("target".parse().unwrap(), ComponentValue::Null);
    let mut live = host();
    live.entities[0]
        .prefab
        .as_mut()
        .unwrap()
        .keyed_list_patches
        .insert("game.Loadout.slots".into(), raw(&patch));
    let mut cache = PrefabResolverCache::new();
    let (root, _, bindings) = expand_template_with_cache(
        asset(2),
        &live,
        &audit_catalog(),
        ExpandOptions::default(),
        &mut cache,
        |_| Ok::<_, &str>(doc_with_slots(1, 1, vec![])),
        |_| {},
    )
    .unwrap();
    assert!(
        bindings
            .entity_fields(root)
            .all(|(_, fields)| fields.is_empty())
    );
    assert_eq!(cache.retained_bytes(), 0);
}
#[test]
fn forwarded_synonyms_report_both_original_addresses() {
    let mut doc = layer(3, 2);
    let edits = doc.variant.as_mut().unwrap();
    let a = "game.Loadout.slots";
    let b = format!("child:{}/game.Loadout::slots", entity(2));
    for k in [a, b.as_str()] {
        edits.keyed_list_patches.insert(k.into(), raw(&insert()));
    }
    let error =
        resolve_prefab_variant_chain(asset(3), &doc, &audit_catalog(), |_| Ok::<_, &str>(host()))
            .unwrap_err();
    let PrefabVariantError::Override { address, source } = error else {
        panic!("{error}")
    };
    let PrefabOverrideError::OverlappingField(other) = *source else {
        panic!("{source}")
    };
    assert_eq!(
        BTreeMap::from([(address, ()), (other, ())]),
        BTreeMap::from([(a.into(), ()), (b, ())])
    );
}
#[test]
fn whole_item_set_replays_independent_keep_local_field() {
    let catalog = audit_catalog();
    let address = "game.Loadout.slots";
    let mut patch = insert();
    let key = ComponentPropertyKey::String("x".into());
    patch
        .patch
        .entry(key.clone())
        .or_default()
        .insert("damage".parse().unwrap(), ComponentValue::U64(22));
    let mut variant = PrefabVariant::new(asset(1));
    variant
        .keyed_list_patches
        .insert(address.into(), raw(&patch));
    let base = doc_with_slots(1, 1, vec![slot("x", "incoming", 7)]);
    let assets = BTreeMap::new();
    let report = reconcile_prefab_variant(doc_id(2), &base, &variant, &catalog, &assets);
    let mut choices = BTreeMap::new();
    for conflict in report.conflicts() {
        let decision = if conflict.override_value == Some(ComponentValue::U64(22)) {
            PrefabConflictResolution::KeepLocal
        } else {
            PrefabConflictResolution::SetValue(slot("x", "chosen", 9))
        };
        choices.insert(conflict.resolution_key(), decision);
    }
    assert_eq!(choices.len(), 2);
    apply_reconcile_to_variant(doc_id(2), &base, &mut variant, &catalog, &assets, &choices)
        .unwrap();
    let path = PrefabOverridePath::parse(address, &catalog).unwrap();
    let (shape, patch) = decode_keyed_list_patch(
        &path,
        address,
        &variant.keyed_list_patches[address],
        &catalog,
        &assets,
    )
    .unwrap();
    let applied = patch
        .validate_and_apply(
            &ComponentValue::List(vec![slot("x", "incoming", 7)]),
            &shape,
        )
        .unwrap();
    assert_eq!(applied, ComponentValue::List(vec![slot("x", "chosen", 22)]));
}
#[test]
fn optional_list_composition_rejects_malformed_inputs_even_if_shadowed() {
    let shape = ComponentValueShape::optional(ComponentValueShape::keyed_list(
        item_shape(),
        ComponentFieldId::new("slot_id"),
    ));
    let mut bad = insert();
    bad.insert.extend(insert().insert);
    let empty = KeyedListPatch::default();
    for (a, b) in [(&bad, &empty), (&empty, &bad)] {
        assert!(matches!(
            compose_keyed_list_patches(a, b, &shape, None, None),
            Err(KeyedListPatchError::DuplicateInsertKey { .. })
        ));
    }
    let mut mutation = KeyedListPatch::default();
    mutation
        .patch
        .entry(ComponentPropertyKey::String("x".into()))
        .or_default()
        .insert(
            "slot_id".parse().unwrap(),
            ComponentValue::String("y".into()),
        );
    assert!(matches!(
        compose_keyed_list_patches(&insert(), &mutation, &shape, None, None),
        Err(KeyedListPatchError::CannotMutateKeyMember { .. })
    ));
    let list = ComponentValue::List(vec![]);
    let result = reconcile_keyed_list_patch(
        entity(1),
        &loadout_component(),
        &"slots".parse().unwrap(),
        &shape,
        Some(&list),
        &list,
        &insert(),
    );
    assert!(!result.report.has_conflicts());
    assert_eq!(result.merged_patch, insert());
}
#[test]
fn migration_moves_sparse_list_and_baseline_or_blocks_both() {
    let old = audit_catalog();
    let mut schema = old.get("game.Loadout").unwrap().clone();
    schema.version = ComponentSchemaVersion(2);
    schema.fields[0].path = "inventory".parse().unwrap();
    let new = ComponentSchemaCatalog::from_components([schema]).unwrap();
    let mut registry = MigrationRegistry::new();
    registry
        .register(loadout_component(), 1, 2, |_, v| Ok(v.clone()))
        .with_field_remap("slots".parse().unwrap(), "inventory".parse().unwrap());
    let mut doc = host();
    let instance = doc.entities[0].prefab.as_mut().unwrap();
    instance
        .keyed_list_patches
        .insert("game.Loadout.slots".into(), raw(&insert()));
    instance.override_baselines.insert(
        "game.Loadout::slots".into(),
        OverrideBaseline {
            value: Some(RawRon::from_ron("[]").unwrap()),
            removed: false,
            schema_version: ComponentSchemaVersion::ONE,
        },
    );
    let mut docs = MigrationDocumentSet {
        documents: vec![doc],
        ..Default::default()
    };
    let mut invalid = docs.clone();
    let plan = MigrationPlan::preview(&docs, &old, &new, &registry);
    assert!(
        plan.blocked_items().is_empty(),
        "{:?}",
        plan.blocked_items()
    );
    plan.apply(&mut docs).unwrap();
    let migrated = docs.documents[0].entities[0].prefab.as_ref().unwrap();
    assert!(
        migrated
            .keyed_list_patches
            .contains_key("game.Loadout.inventory")
    );
    assert_eq!(
        migrated.override_baselines["game.Loadout.inventory"]
            .schema_version
            .get(),
        2
    );
    invalid.documents[0].entities[0]
        .prefab
        .as_mut()
        .unwrap()
        .keyed_list_patches
        .values_mut()
        .next()
        .unwrap()
        .insert
        .extend(raw(&insert()).insert);
    let before = invalid.clone();
    let blocked = MigrationPlan::preview(&invalid, &old, &new, &registry);
    assert!(!blocked.blocked_items().is_empty());
    assert!(blocked.apply(&mut invalid).is_err());
    assert_eq!(before, invalid);
}

#[test]
fn forwarded_patch_moves_an_inherited_baseline_to_the_surviving_spelling() {
    let mut base = host();
    let mount = base.entities[0].prefab.as_mut().unwrap();
    let original = "game.Loadout::slots";
    let baseline = OverrideBaseline {
        value: Some(RawRon::from_ron("[]").unwrap()),
        removed: false,
        schema_version: ComponentSchemaVersion::ONE,
    };
    mount
        .override_baselines
        .insert(original.into(), baseline.clone());
    mount
        .keyed_list_patches
        .insert(original.into(), raw(&insert()));
    let mut doc = layer(3, 2);
    let address = "game.Loadout.slots";
    let mut change = KeyedListPatch::default();
    change
        .patch
        .entry(ComponentPropertyKey::String("x".into()))
        .or_default()
        .insert("damage".parse().unwrap(), ComponentValue::U64(2));
    doc.variant
        .as_mut()
        .unwrap()
        .keyed_list_patches
        .insert(address.into(), raw(&change));
    let result = resolve_prefab_variant_chain(asset(3), &doc, &audit_catalog(), |_| {
        Ok::<_, &str>(base.clone())
    })
    .unwrap();
    let mount = result.entities[0].prefab.as_ref().unwrap();
    assert_eq!(
        mount.override_baselines,
        BTreeMap::from([(address.into(), baseline)])
    );
    assert!(mount.keyed_list_patches.contains_key(address));
}

#[test]
fn mounted_value_preserves_loader_and_cycle_errors() {
    let catalog = audit_catalog();
    let mut base = host();
    let nested = r#"game.Loadout.slots[key="x"].mods"#;
    let path = PrefabOverridePath::parse(nested, &catalog).unwrap();
    let mut local = KeyedListPatch::default();
    local.insert.push(KeyedListInsert {
        anchor: InsertAnchor::End,
        value: ComponentValue::map([
            ("sub_id", ComponentValue::String("mod".into())),
            ("target", ComponentValue::Null),
        ]),
    });
    base.entities[0]
        .prefab
        .as_mut()
        .unwrap()
        .keyed_list_patches
        .insert(
            nested.into(),
            encode_keyed_list_patch(&path, nested, &local, &catalog, &base.assets).unwrap(),
        );
    let mut doc = layer(3, 2);
    let mut movement = KeyedListPatch::default();
    movement.reorder.push(KeyedListReorder {
        key: ComponentPropertyKey::String("x".into()),
        anchor: InsertAnchor::End,
    });
    doc.variant
        .as_mut()
        .unwrap()
        .keyed_list_patches
        .insert("game.Loadout.slots".into(), raw(&movement));
    let resolve = |base: &SceneDocument| {
        resolve_prefab_variant_chain(asset(3), &doc, &catalog, |id| {
            if id == asset(2) {
                Ok(base.clone())
            } else {
                Err("missing nested prefab")
            }
        })
    };
    assert!(matches!(resolve(&base),Err(PrefabVariantError::Load{asset:id,..}) if id==asset(1)));
    base.entities[0].prefab.as_mut().unwrap().asset = asset(3);
    assert!(
        matches!(resolve(&base),Err(PrefabVariantError::Mounted(err)) if err.cycle_edges().is_some_and(|edges|edges.last().is_some_and(|e|e.from==asset(3)&&e.to==asset(3))))
    );
}

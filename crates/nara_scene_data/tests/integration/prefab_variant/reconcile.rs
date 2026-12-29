use nara_reflect::{
    ComponentFieldId, ComponentFieldPath, ComponentFieldSchema, ComponentSchema,
    ComponentSchemaCatalog, ComponentSchemaVersion, ComponentShapeMember, ComponentTypeId,
    ComponentValue, ComponentValueKind, ComponentValueShape,
};
use nara_scene_data::{
    PrefabConflictReason, PrefabOverrideOutcome,
    authoring::{
        PrefabInstance, PrefabOverride, RawRon, SceneComponent, SceneDocument, SceneEntity,
    },
    reconcile_prefab_overrides,
};

use super::{asset, base, entity};

fn health() -> ComponentTypeId {
    ComponentTypeId::new("probe.Health")
}

fn snapshot(hp: u64) -> SceneDocument {
    let mut doc = base();
    for id in [3, 2] {
        let mut child = SceneEntity::new(entity(id), "Child");
        child.parent = Some(entity(1));
        child.components.insert(
            health(),
            SceneComponent::known(
                ComponentSchemaVersion::ONE,
                ComponentValue::map([("hp", ComponentValue::U64(hp))]),
            ),
        );
        doc.entities.push(child);
    }
    doc
}

fn edit(id: u128) -> PrefabOverride {
    PrefabOverride {
        entity: entity(id),
        component: health(),
        path: Some(ComponentFieldPath::from_fields(["hp"])),
        value: ComponentValue::U64(40),
        shape: Some(ComponentValueKind::U64.into()),
    }
}

#[test]
fn local_override_follows_its_uuid_across_reparenting_and_reordering() {
    let old = snapshot(25);
    let mut new = old.clone();
    new.entities[1].parent = Some(entity(2));
    new.entities.reverse();
    let field = ComponentFieldSchema::required(
        ComponentFieldId::new("hp"),
        "hp",
        ComponentFieldPath::from_fields(["hp"]),
        ComponentValueKind::U64,
    );
    let schema =
        ComponentSchema::new(health(), "Health", ComponentSchemaVersion::ONE).with_fields([field]);
    let schemas = ComponentSchemaCatalog::from_components([schema]).unwrap();
    let mut instance = PrefabInstance::new(asset(1));
    instance.overrides.insert(
        format!("child:{}/probe.Health::hp", entity(3)),
        RawRon::from_ron("40").unwrap(),
    );
    let edits =
        PrefabOverride::decode_all(&old, &instance.overrides, &schemas, &old.assets).unwrap();
    assert_eq!(edits, [edit(3)]);
    let report = reconcile_prefab_overrides(&old, &new, &edits);
    assert_eq!(report.preserved().count(), 1);
    assert_eq!(
        report.relocated().next(),
        Some(&PrefabOverrideOutcome::Preserved {
            entity: entity(3),
            component: health(),
            path: edit(3).path,
            relocated_parent: Some((Some(entity(1)), Some(entity(2)))),
        })
    );
    assert!(!report.has_conflicts());
}

#[test]
fn unrelated_edits_preserve_fields_and_matching_replacements_are_redundant() {
    let old = snapshot(25);
    let mut new = snapshot(40);
    new.entities[1].components.insert(
        health(),
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([
                ("hp", ComponentValue::U64(25)),
                ("shield", ComponentValue::Bool(true)),
            ]),
        ),
    );
    let report = reconcile_prefab_overrides(&old, &new, &[edit(3), edit(2)]);
    assert_eq!(
        report,
        reconcile_prefab_overrides(&old, &new, &[edit(2), edit(3)])
    );
    assert_eq!(report.redundant().count(), 1);
    assert_eq!(report.relocated().count(), 0);
    assert_eq!(
        report.outcomes,
        [
            PrefabOverrideOutcome::RedundantWithNewBase {
                entity: entity(2),
                component: health(),
                path: edit(2).path
            },
            PrefabOverrideOutcome::Preserved {
                entity: entity(3),
                component: health(),
                path: edit(3).path,
                relocated_parent: None
            },
        ]
    );
}

#[test]
fn divergent_edits_retain_all_three_values() {
    let report = reconcile_prefab_overrides(&snapshot(25), &snapshot(30), &[edit(2)]);
    assert!(report.has_conflicts());
    let conflict = report.conflicts().next().unwrap();
    assert_eq!(conflict.entity, entity(2));
    assert_eq!(conflict.component, health());
    assert_eq!(conflict.path, edit(2).path);
    assert_eq!(conflict.old_base, Some(ComponentValue::U64(25)));
    assert_eq!(conflict.new_base, Some(ComponentValue::U64(30)));
    assert_eq!(conflict.override_value, Some(ComponentValue::U64(40)));
    assert_eq!(
        conflict.reason,
        PrefabConflictReason::BaseAndOverrideBothModified
    );
    assert!(report.to_string().contains("probe.Health::hp"));
}

#[test]
fn removed_targets_and_changed_shapes_retain_the_override() {
    use PrefabConflictReason::*;
    let old = snapshot(25);
    for reason in [
        EntityRemovedInBase,
        ComponentRemovedInBase,
        FieldRemovedInBase,
        IncompatibleValueShape,
    ] {
        let mut new = old.clone();
        let target = &mut new.entities[1];
        match reason {
            EntityRemovedInBase => {
                new.entities.remove(1);
            }
            ComponentRemovedInBase => target.components.clear(),
            FieldRemovedInBase | IncompatibleValueShape => {
                let name = if reason == FieldRemovedInBase {
                    "other"
                } else {
                    "hp"
                };
                target.components.insert(
                    health(),
                    SceneComponent::known(
                        ComponentSchemaVersion::ONE,
                        ComponentValue::map([(name, ComponentValue::Bool(true))]),
                    ),
                );
            }
            BaseAndOverrideBothModified | UnknownBase => unreachable!(),
        }
        let report = reconcile_prefab_overrides(&old, &new, &[edit(3)]);
        assert_eq!(report.outcomes.len(), 1);
        let conflict = report.conflicts().next().unwrap();
        assert_eq!(conflict.reason, reason);
        assert_eq!(conflict.old_base, Some(ComponentValue::U64(25)));
        assert_eq!(
            conflict.new_base,
            (reason == IncompatibleValueShape).then_some(ComponentValue::Bool(true))
        );
        assert_eq!(conflict.override_value, Some(ComponentValue::U64(40)));
    }
}

#[test]
fn optional_overrides_accept_both_presence_transitions() {
    let shape = ComponentValueShape::optional(
        ComponentValueShape::scalar(ComponentValueKind::U64)
            .with_numeric_domain(nara_reflect::ComponentNumericDomain::U32),
    );
    let field = ComponentFieldSchema::required(
        ComponentFieldId::new("hp"),
        "hp",
        ComponentFieldPath::from_fields(["hp"]),
        shape,
    );
    let schema =
        ComponentSchema::new(health(), "Health", ComponentSchemaVersion::ONE).with_fields([field]);
    let schemas = ComponentSchemaCatalog::from_components([schema]).unwrap();
    for (initial, raw) in [
        (ComponentValue::Null, "Some(42)"),
        (ComponentValue::U64(42), "None"),
    ] {
        let mut doc = base();
        doc.entities[0].components.insert(
            health(),
            SceneComponent::known(
                ComponentSchemaVersion::ONE,
                ComponentValue::map([("hp", initial)]),
            ),
        );
        let overrides = [("probe.Health.hp".into(), RawRon::from_ron(raw).unwrap())].into();
        let edits = PrefabOverride::decode_all(&doc, &overrides, &schemas, &doc.assets).unwrap();
        let report = reconcile_prefab_overrides(&doc, &doc, &edits);
        assert_eq!(report.preserved().count(), 1, "{report}");
    }
}

#[test]
fn signed_zero_is_a_real_override_and_a_real_base_edit() {
    let snapshot = |zero| {
        let mut doc = base();
        doc.entities[0].components.insert(
            health(),
            SceneComponent::known(
                ComponentSchemaVersion::ONE,
                ComponentValue::map([("hp", ComponentValue::f64(zero).unwrap())]),
            ),
        );
        doc
    };
    let mut change = edit(1);
    change.shape = Some(ComponentValueKind::F64.into());
    change.value = ComponentValue::f64(-0.0).unwrap();
    let old = snapshot(0.0);
    let edits = std::slice::from_ref(&change);
    assert_eq!(
        reconcile_prefab_overrides(&old, &old, edits)
            .preserved()
            .count(),
        1
    );
    change.value = ComponentValue::f64(1.0).unwrap();
    let report = reconcile_prefab_overrides(&old, &snapshot(-0.0), &[change]);
    assert_eq!(
        report.conflicts().next().unwrap().reason,
        PrefabConflictReason::BaseAndOverrideBothModified
    );
}

fn loadout_component() -> ComponentTypeId {
    ComponentTypeId::new("game.Loadout")
}

fn loadout_catalog() -> ComponentSchemaCatalog {
    let slot_record = ComponentValueShape::record_members([
        ComponentShapeMember::new("slot_id", ComponentValueKind::String)
            .with_id(ComponentFieldId::new("slot_id")),
        ComponentShapeMember::new("name", ComponentValueKind::String)
            .with_id(ComponentFieldId::new("name")),
        ComponentShapeMember::new("damage", ComponentValueKind::U64)
            .with_id(ComponentFieldId::new("damage")),
    ]);
    let schema = ComponentSchema::new(loadout_component(), "Loadout", ComponentSchemaVersion::ONE)
        .with_fields([ComponentFieldSchema::required(
            ComponentFieldId::new("slots"),
            "Slots",
            ComponentFieldPath::from_fields(["slots"]),
            ComponentValueShape::keyed_list(slot_record, ComponentFieldId::new("slot_id")),
        )]);
    ComponentSchemaCatalog::from_components([schema]).unwrap()
}

fn slot_item(slot_id: &str, name: &str, damage: u64) -> ComponentValue {
    ComponentValue::map([
        ("slot_id", ComponentValue::String(slot_id.into())),
        ("name", ComponentValue::String(name.into())),
        ("damage", ComponentValue::U64(damage)),
    ])
}

fn loadout_doc(items: Vec<ComponentValue>) -> SceneDocument {
    let mut doc = base();
    doc.entities[0].components.insert(
        loadout_component(),
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([("slots", ComponentValue::List(items))]),
        ),
    );
    doc
}

#[test]
fn keyed_list_patch_three_way_auto_merges_across_upstream_insert_at_zero_and_sibling_edit() {
    use nara_reflect::{ComponentPropertyKey, InsertAnchor, KeyedListInsert, KeyedListPatch};
    use nara_scene_data::authoring::prefab::{
        PrefabOverridePath, PrefabVariant, apply_reconcile_to_instance, apply_reconcile_to_variant,
        capture_keyed_list_baseline, encode_keyed_list_patch, expand_prefabs,
        reconcile_prefab_instance, reconcile_prefab_variant, resolve_prefab_variant_chain,
    };
    use std::collections::BTreeMap;

    let schemas = loadout_catalog();
    let old_base = loadout_doc(vec![
        slot_item("main_hand", "Iron Sword", 10),
        slot_item("off_hand", "Wooden Shield", 2),
    ]);

    // Downstream patches main_hand.damage = 25 and inserts a trinket after main_hand.
    let list_path = PrefabOverridePath::new(
        [],
        loadout_component(),
        ComponentFieldPath::from_fields(["slots"]),
    )
    .unwrap();
    let key_addr = list_path.canonical_key(&schemas);
    let mut patch = KeyedListPatch::default();
    patch
        .patch
        .entry(ComponentPropertyKey::String("main_hand".into()))
        .or_default()
        .insert(
            ComponentFieldPath::from_fields(["damage"]),
            ComponentValue::U64(25),
        );
    patch.insert.push(KeyedListInsert {
        anchor: InsertAnchor::After(ComponentPropertyKey::String("main_hand".into())),
        value: slot_item("trinket", "Lucky Charm", 0),
    });
    let raw_patch =
        encode_keyed_list_patch(&list_path, "slot_id", &patch, &schemas, &BTreeMap::new()).unwrap();
    let baseline = capture_keyed_list_baseline(
        &old_base.entities[0],
        &list_path,
        &schemas,
        &BTreeMap::new(),
    )
    .unwrap();

    // Upstream inserts "head" at index 0 AND renames main_hand.name -> "Mythril Sword".
    let new_base = loadout_doc(vec![
        slot_item("head", "Helm", 0),
        slot_item("main_hand", "Mythril Sword", 10),
        slot_item("off_hand", "Wooden Shield", 2),
    ]);

    // 1) Test on PrefabVariant
    let mut variant = PrefabVariant::new(asset(1));
    variant
        .keyed_list_patches
        .insert(key_addr.clone(), raw_patch.clone());
    variant
        .override_baselines
        .insert(key_addr.clone(), baseline.clone());

    let variant_report = reconcile_prefab_variant(
        super::layer(200, 1).id,
        &new_base,
        &variant,
        &schemas,
        &BTreeMap::new(),
    );
    assert!(!variant_report.has_conflicts(), "{variant_report}");
    assert_eq!(variant_report.preserved().count(), 2);
    apply_reconcile_to_variant(
        super::layer(200, 1).id,
        &new_base,
        &mut variant,
        &schemas,
        &BTreeMap::new(),
        &BTreeMap::new(),
    )
    .unwrap();

    let mut variant_doc = super::layer(2, 1);
    variant_doc.variant = Some(variant);
    let resolved = resolve_prefab_variant_chain(asset(2), &variant_doc, &schemas, |_| {
        Ok::<_, &str>(new_base.clone())
    })
    .unwrap();
    let slots = resolved.entities[0].components[&loadout_component()]
        .value()
        .unwrap()
        .get("slots")
        .unwrap();
    assert_eq!(
        slots,
        &ComponentValue::List(vec![
            slot_item("head", "Helm", 0),
            slot_item("main_hand", "Mythril Sword", 25),
            slot_item("trinket", "Lucky Charm", 0),
            slot_item("off_hand", "Wooden Shield", 2),
        ])
    );

    // 2) Test on PrefabInstance
    let mut instance = PrefabInstance::new(asset(1));
    instance
        .keyed_list_patches
        .insert(key_addr.clone(), raw_patch);
    instance.override_baselines.insert(key_addr, baseline);

    let mut unoverridden_scene = super::layer(10, 1);
    unoverridden_scene.variant = None;
    let mut mount = SceneEntity::new(entity(100), "Mount");
    mount.prefab = Some(PrefabInstance::new(asset(1)));
    unoverridden_scene.entities.push(mount);
    let new_parent_expanded = expand_prefabs(&unoverridden_scene, &schemas, |_| {
        Ok::<_, &str>(new_base.clone())
    })
    .unwrap();

    let inst_report = reconcile_prefab_instance(
        &new_parent_expanded,
        entity(100),
        &instance,
        &schemas,
        &BTreeMap::new(),
    );
    assert!(!inst_report.has_conflicts(), "{inst_report}");
    apply_reconcile_to_instance(
        &new_parent_expanded,
        entity(100),
        &mut instance,
        &schemas,
        &BTreeMap::new(),
        &BTreeMap::new(),
    )
    .unwrap();

    let mut scene = super::layer(11, 1);
    scene.variant = None;
    let mut mounted = SceneEntity::new(entity(100), "Mount");
    mounted.prefab = Some(instance);
    scene.entities.push(mounted);
    let expanded = expand_prefabs(&scene, &schemas, |_| Ok::<_, &str>(new_base.clone())).unwrap();
    let inst_slots = expanded.document.entities[0].components[&loadout_component()]
        .value()
        .unwrap()
        .get("slots")
        .unwrap();
    assert_eq!(inst_slots, slots);
}

#[test]
fn missing_baseline_and_concurrent_edits_emit_unknown_base_and_preserve_atomicity() {
    use nara_reflect::{ComponentPropertyKey, KeyedListPatch};
    use nara_scene_data::authoring::{
        UnknownComponent,
        prefab::{
            PrefabConflictResolution, PrefabOverridePath, PrefabVariant,
            apply_reconcile_to_variant, capture_keyed_list_baseline, capture_override_baseline,
            encode_keyed_list_patch, encode_override_value, reconcile_prefab_variant,
        },
    };
    use std::collections::BTreeMap;

    let schemas = loadout_catalog();
    let old_base = loadout_doc(vec![
        slot_item("main_hand", "Iron Sword", 10),
        slot_item("off_hand", "Wooden Shield", 2),
    ]);
    let new_base = loadout_doc(vec![
        slot_item("head", "Helm", 0),
        slot_item("main_hand", "Iron Sword", 18),
        slot_item("off_hand", "Wooden Shield", 2),
    ]);

    let dmg_path = PrefabOverridePath::new(
        [],
        loadout_component(),
        r#"slots[key="main_hand"].damage"#.parse().unwrap(),
    )
    .unwrap();
    let dmg_addr = dmg_path.canonical_key(&schemas);
    let raw_dmg = encode_override_value(
        &dmg_path,
        &ComponentValue::U64(25),
        &schemas,
        &BTreeMap::new(),
    )
    .unwrap();

    // 1) Legacy override with NO baseline MUST emit UnknownBase (never assume current base == old base!)
    let mut legacy = PrefabVariant::new(asset(1));
    legacy.overrides.insert(dmg_addr.clone(), raw_dmg.clone());
    let legacy_report = reconcile_prefab_variant(
        super::layer(200, 1).id,
        &new_base,
        &legacy,
        &schemas,
        &BTreeMap::new(),
    );
    let conflict = legacy_report
        .conflicts()
        .next()
        .expect("UnknownBase conflict");
    assert_eq!(conflict.reason, PrefabConflictReason::UnknownBase);
    assert_eq!(conflict.old_base, None);
    assert_eq!(conflict.new_base, Some(ComponentValue::U64(18)));
    assert_eq!(conflict.override_value, Some(ComponentValue::U64(25)));

    // Unresolved conflict leaves variant untouched on apply_reconcile_to_variant.
    let before_legacy = legacy.clone();
    assert!(
        apply_reconcile_to_variant(
            super::layer(200, 1).id,
            &new_base,
            &mut legacy,
            &schemas,
            &BTreeMap::new(),
            &BTreeMap::new(),
        )
        .is_err()
    );
    assert_eq!(legacy, before_legacy);

    // 2) Concurrent edit on KeyedListPatch emits BaseAndOverrideBothModified.
    let list_path = PrefabOverridePath::new(
        [],
        loadout_component(),
        ComponentFieldPath::from_fields(["slots"]),
    )
    .unwrap();
    let list_addr = list_path.canonical_key(&schemas);
    let mut patch = KeyedListPatch::default();
    patch
        .patch
        .entry(ComponentPropertyKey::String("main_hand".into()))
        .or_default()
        .insert(
            ComponentFieldPath::from_fields(["damage"]),
            ComponentValue::U64(25),
        );
    let raw_patch =
        encode_keyed_list_patch(&list_path, "slot_id", &patch, &schemas, &BTreeMap::new()).unwrap();
    let list_baseline = capture_keyed_list_baseline(
        &old_base.entities[0],
        &list_path,
        &schemas,
        &BTreeMap::new(),
    )
    .unwrap();

    let mut both_variant = PrefabVariant::new(asset(1));
    both_variant
        .keyed_list_patches
        .insert(list_addr.clone(), raw_patch);
    both_variant
        .override_baselines
        .insert(list_addr, list_baseline);
    let both_report = reconcile_prefab_variant(
        super::layer(200, 1).id,
        &new_base,
        &both_variant,
        &schemas,
        &BTreeMap::new(),
    );
    let conflict = both_report
        .conflicts()
        .next()
        .expect("concurrent KeyedListPatch conflict");
    assert_eq!(
        conflict.reason,
        PrefabConflictReason::BaseAndOverrideBothModified
    );
    assert_eq!(conflict.old_base, Some(ComponentValue::U64(10)));
    assert_eq!(conflict.new_base, Some(ComponentValue::U64(18)));
    assert_eq!(conflict.override_value, Some(ComponentValue::U64(25)));

    // 3) Opaque component emits UnknownBase.
    let mut opaque_base = base();
    let opaque_id = ComponentTypeId::new("third_party.Opaque");
    opaque_base.entities[0].components.insert(
        opaque_id.clone(),
        SceneComponent::Unknown(UnknownComponent {
            type_id: opaque_id.clone(),
            version: ComponentSchemaVersion::ONE,
            raw: RawRon::from_ron("(x: 1)").unwrap(),
        }),
    );
    let mut opaque_variant = PrefabVariant::new(asset(1));
    opaque_variant.overrides.insert(
        "third_party.Opaque.x".into(),
        RawRon::from_ron("2").unwrap(),
    );
    let opaque_report = reconcile_prefab_variant(
        super::layer(200, 1).id,
        &opaque_base,
        &opaque_variant,
        &schemas,
        &BTreeMap::new(),
    );
    assert_eq!(
        opaque_report.conflicts().next().unwrap().reason,
        PrefabConflictReason::UnknownBase
    );

    // 4) Redundant override is pruned and resolved conflict advances baseline atomically.
    let redundant_base = loadout_doc(vec![
        slot_item("main_hand", "Iron Sword", 25),
        slot_item("off_hand", "Wooden Shield", 2),
    ]);
    let dmg_baseline =
        capture_override_baseline(&old_base.entities[0], &dmg_path, &schemas, &BTreeMap::new())
            .unwrap();
    let mut with_baseline = PrefabVariant::new(asset(1));
    with_baseline
        .overrides
        .insert(dmg_addr.clone(), raw_dmg.clone());
    with_baseline
        .override_baselines
        .insert(dmg_addr.clone(), dmg_baseline.clone());
    let pruned_report = apply_reconcile_to_variant(
        super::layer(200, 1).id,
        &redundant_base,
        &mut with_baseline,
        &schemas,
        &BTreeMap::new(),
        &BTreeMap::new(),
    )
    .unwrap();
    assert_eq!(pruned_report.redundant().count(), 1);
    assert!(with_baseline.overrides.is_empty());
    assert!(with_baseline.override_baselines.is_empty());

    // Resolving a conflict with KeepLocal advances the baseline to new_base (18).
    let mut resolved_variant = PrefabVariant::new(asset(1));
    resolved_variant.overrides.insert(dmg_addr.clone(), raw_dmg);
    resolved_variant
        .override_baselines
        .insert(dmg_addr.clone(), dmg_baseline);
    let mut resolutions = BTreeMap::new();
    resolutions.insert(
        reconcile_prefab_variant(
            super::layer(200, 1).id,
            &new_base,
            &resolved_variant,
            &schemas,
            &BTreeMap::new(),
        )
        .conflicts()
        .next()
        .unwrap()
        .resolution_key(),
        PrefabConflictResolution::KeepLocal,
    );
    apply_reconcile_to_variant(
        super::layer(200, 1).id,
        &new_base,
        &mut resolved_variant,
        &schemas,
        &BTreeMap::new(),
        &resolutions,
    )
    .unwrap();
    assert_eq!(
        resolved_variant.override_baselines[&dmg_addr]
            .value
            .as_ref()
            .unwrap()
            .as_ron(),
        "18"
    );
}

#[test]
fn overlapping_whole_list_override_and_keyed_list_patch_is_rejected() {
    use nara_reflect::{ComponentPropertyKey, KeyedListPatch};
    use nara_scene_data::authoring::prefab::{
        PrefabError, PrefabOverrideError, PrefabOverridePath, PrefabVariantError,
        encode_keyed_list_patch, encode_override_value, expand_prefabs,
        resolve_prefab_variant_chain,
    };
    use std::collections::BTreeMap;

    let schemas = loadout_catalog();
    let base_doc = loadout_doc(vec![slot_item("main_hand", "Iron Sword", 10)]);
    let list_path = PrefabOverridePath::new(
        [],
        loadout_component(),
        ComponentFieldPath::from_fields(["slots"]),
    )
    .unwrap();
    let addr = list_path.canonical_key(&schemas);
    let whole_list = encode_override_value(
        &list_path,
        &ComponentValue::List(vec![slot_item("main_hand", "Axe", 99)]),
        &schemas,
        &BTreeMap::new(),
    )
    .unwrap();
    let mut patch = KeyedListPatch::default();
    patch
        .patch
        .entry(ComponentPropertyKey::String("main_hand".into()))
        .or_default()
        .insert(
            ComponentFieldPath::from_fields(["damage"]),
            ComponentValue::U64(25),
        );
    let raw_patch =
        encode_keyed_list_patch(&list_path, "slot_id", &patch, &schemas, &BTreeMap::new()).unwrap();

    // 1) Variant rejection
    let mut variant_doc = super::layer(2, 1);
    let variant = variant_doc.variant.as_mut().unwrap();
    variant.overrides.insert(addr.clone(), whole_list.clone());
    variant
        .keyed_list_patches
        .insert(addr.clone(), raw_patch.clone());
    let err = resolve_prefab_variant_chain(asset(2), &variant_doc, &schemas, |_| {
        Ok::<_, &str>(base_doc.clone())
    })
    .unwrap_err();
    assert!(matches!(
        err,
        PrefabVariantError::Override { source, .. }
            if matches!(source.as_ref(), PrefabOverrideError::OverlappingKeyedListPatch { .. })
    ));

    // 2) Instance rejection
    let mut scene = super::layer(3, 1);
    scene.variant = None;
    let mut mount = SceneEntity::new(entity(100), "Mount");
    let mut inst = PrefabInstance::new(asset(1));
    inst.overrides.insert(addr.clone(), whole_list);
    inst.keyed_list_patches.insert(addr, raw_patch);
    mount.prefab = Some(inst);
    scene.entities.push(mount);
    let err = expand_prefabs(&scene, &schemas, |_| Ok::<_, &str>(base_doc.clone())).unwrap_err();
    assert!(matches!(
        err,
        PrefabError::Override {
            source: PrefabOverrideError::OverlappingKeyedListPatch { .. },
            ..
        }
    ));
}

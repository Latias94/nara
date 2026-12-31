use std::collections::BTreeMap;

use nara_core::{DocumentId, vfs::VfsPath};
use nara_reflect::{
    AssetReferenceDemand, ComponentCapability, ComponentFieldId, ComponentFieldPath,
    ComponentFieldPathSegment, ComponentFieldSchema, ComponentPropertyKey, ComponentSchema,
    ComponentSchemaCatalog, ComponentSchemaVersion, ComponentShapeMember, ComponentTypeId,
    ComponentValue, ComponentValueKind, ComponentValueShape, InsertAnchor, KeyedListInsert,
    KeyedListPatch, KeyedListPatchError, KeyedListReorder, MAX_KEYED_LIST_PATCH_OPS,
};
use nara_scene_data::authoring::{
    AuthoringSpatialSnapshot, OverrideBaseline, PrefabInstance, RawKeyedListInsert,
    RawKeyedListPatch, RawRon, SceneAssetRecord, SceneComponent, SceneDocument, SceneEntity,
    prefab::{
        ExpandOptions, PrefabConflictReason, PrefabConflictResolution, PrefabEdgeKind, PrefabError,
        PrefabOverrideError, PrefabOverrideOutcome, PrefabOverridePath, PrefabVariant,
        PrefabVariantError, apply_reconcile_to_instance, apply_reconcile_to_variant,
        apply_reconcile_to_variant_expanded, capture_override_baseline, decode_keyed_list_patch,
        encode_keyed_list_patch, encode_override_value, expand_prefabs,
        expand_prefabs_with_options, reconcile_keyed_list_patch, reconcile_prefab_variant,
        reconcile_prefab_variant_expanded, resolve_prefab_variant_chain,
    },
};

use super::{asset, entity, layer};

fn loadout_component() -> ComponentTypeId {
    ComponentTypeId::new("game.Loadout")
}

fn stats_component() -> ComponentTypeId {
    ComponentTypeId::new("game.Stats")
}

fn link_component() -> ComponentTypeId {
    ComponentTypeId::new("game.Link")
}

fn item_shape() -> ComponentValueShape {
    let mut id_member = ComponentShapeMember::new(
        "slot_id",
        ComponentValueShape::scalar(ComponentValueKind::String),
    );
    id_member.id = Some(ComponentFieldId::new("slot_id"));
    let name_member = ComponentShapeMember::new(
        "name",
        ComponentValueShape::scalar(ComponentValueKind::String),
    );
    let dmg_member = ComponentShapeMember::new(
        "damage",
        ComponentValueShape::scalar(ComponentValueKind::U64),
    );
    let mut sub_key = ComponentShapeMember::new(
        "sub_id",
        ComponentValueShape::scalar(ComponentValueKind::String),
    );
    sub_key.id = Some(ComponentFieldId::new("sub_id"));
    let sub_target = ComponentShapeMember::new(
        "target",
        ComponentValueShape::optional(ComponentValueShape::EntityRef),
    );
    let sub_item = ComponentValueShape::record_members([sub_key, sub_target]);
    let mut sub_list = ComponentShapeMember::new(
        "mods",
        ComponentValueShape::keyed_list(sub_item, ComponentFieldId::new("sub_id")),
    );
    sub_list.default_value = Some(ComponentValue::List(Vec::new()));
    let mut icon = ComponentShapeMember::new(
        "icon",
        ComponentValueShape::optional(ComponentValueShape::asset_ref(
            AssetReferenceDemand::Immediate,
        )),
    );
    icon.default_value = Some(ComponentValue::Null);
    let mut target_ref = ComponentShapeMember::new(
        "target",
        ComponentValueShape::optional(ComponentValueShape::EntityRef),
    );
    target_ref.default_value = Some(ComponentValue::Null);
    ComponentValueShape::record_members([
        id_member,
        name_member,
        dmg_member,
        sub_list,
        icon,
        target_ref,
    ])
}

fn audit_catalog() -> ComponentSchemaCatalog {
    let loadout = ComponentSchema::new(loadout_component(), "Loadout", ComponentSchemaVersion::ONE)
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)
        .with_fields([ComponentFieldSchema::required(
            ComponentFieldId::new("slots"),
            "Slots",
            ComponentFieldPath::from_fields(["slots"]),
            ComponentValueShape::keyed_list(item_shape(), ComponentFieldId::new("slot_id")),
        )
        .with_capabilities([
            ComponentCapability::Scene,
            ComponentCapability::Inspect,
            ComponentCapability::Edit,
            ComponentCapability::AssetRef,
            ComponentCapability::EntityRef,
        ])]);

    let stats_rec = ComponentValueShape::record_members([
        ComponentShapeMember::new("hp", ComponentValueShape::scalar(ComponentValueKind::U64)),
        ComponentShapeMember::new("mp", ComponentValueShape::scalar(ComponentValueKind::U64)),
    ]);
    let stats = ComponentSchema::new(stats_component(), "Stats", ComponentSchemaVersion::ONE)
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)
        .with_fields([
            ComponentFieldSchema::required(
                ComponentFieldId::new("vital"),
                "Vital",
                ComponentFieldPath::from_fields(["vital"]),
                stats_rec,
            )
            .with_capabilities([
                ComponentCapability::Scene,
                ComponentCapability::Inspect,
                ComponentCapability::Edit,
            ]),
            ComponentFieldSchema::optional(
                ComponentFieldId::new("badge"),
                "Badge",
                ComponentFieldPath::from_fields(["badge"]),
                ComponentValueShape::optional(ComponentValueShape::asset_ref(
                    AssetReferenceDemand::Immediate,
                )),
            )
            .with_capabilities([
                ComponentCapability::Scene,
                ComponentCapability::Inspect,
                ComponentCapability::Edit,
                ComponentCapability::AssetRef,
            ]),
        ]);

    let link = ComponentSchema::new(link_component(), "Link", ComponentSchemaVersion::ONE)
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)
        .with_fields([ComponentFieldSchema::optional(
            ComponentFieldId::new("target"),
            "Target",
            ComponentFieldPath::from_fields(["target"]),
            ComponentValueShape::optional(ComponentValueShape::EntityRef),
        )
        .with_capabilities([
            ComponentCapability::Scene,
            ComponentCapability::Inspect,
            ComponentCapability::Edit,
            ComponentCapability::EntityRef,
        ])]);

    ComponentSchemaCatalog::from_components([loadout, stats, link]).unwrap()
}

fn slot(id: &str, name: &str, dmg: u64) -> ComponentValue {
    ComponentValue::map([
        ("slot_id", ComponentValue::String(id.into())),
        ("name", ComponentValue::String(name.into())),
        ("damage", ComponentValue::U64(dmg)),
        ("mods", ComponentValue::List(Vec::new())),
        ("icon", ComponentValue::Null),
        ("target", ComponentValue::Null),
    ])
}

fn doc_id(n: u128) -> DocumentId {
    DocumentId::try_from_uuid(uuid::Uuid::from_u128(n)).unwrap()
}

fn doc_with_slots(id: u128, root_id: u128, items: Vec<ComponentValue>) -> SceneDocument {
    let mut doc = SceneDocument::new(doc_id(id));
    let mut root = SceneEntity::new(entity(root_id), "Root");
    root.components.insert(
        loadout_component(),
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([("slots", ComponentValue::List(items))]),
        ),
    );
    doc.entities.push(root);
    doc
}

// =========================================================================
// [A-P0-3] Reconcile: merged_patch == None, TakeIncoming on insert conflict,
//          list-level TakeIncoming, and emit_unknown_base_for_patch insert/reorder
// =========================================================================
#[test]
fn a_p0_3_reconcile_handles_none_merged_patch_insert_take_incoming_and_unknown_base_insert_reorder()
{
    let schemas = audit_catalog();
    let assets = BTreeMap::new();
    let list_path = PrefabOverridePath::new(
        [],
        loadout_component(),
        ComponentFieldPath::from_fields(["slots"]),
    )
    .unwrap();
    let addr = list_path.canonical_key(&schemas);

    let old_base = doc_with_slots(1, 1, vec![slot("a", "Sword", 10), slot("b", "Shield", 5)]);
    let list_baseline =
        capture_override_baseline(&old_base.entities[0], &list_path, &schemas, &assets).unwrap();

    // Case 1: `eval.merged_patch == None` (component removed in new base)
    let mut base_no_comp =
        SceneDocument::new(DocumentId::try_from_uuid(uuid::Uuid::from_u128(1)).unwrap());
    base_no_comp
        .entities
        .push(SceneEntity::new(entity(1), "Root"));

    let mut patch_rm = KeyedListPatch::default();
    patch_rm
        .remove
        .insert(ComponentPropertyKey::String("b".into()));
    let raw_rm = encode_keyed_list_patch(&list_path, &addr, &patch_rm, &schemas, &assets).unwrap();

    let mut variant_none = PrefabVariant::new(asset(1));
    variant_none
        .keyed_list_patches
        .insert(addr.clone(), raw_rm.clone());
    variant_none
        .override_baselines
        .insert(addr.clone(), list_baseline.clone());

    // KeepLocal MUST fail cleanly when target component is removed in base.
    let mut keep_res = BTreeMap::new();
    keep_res.insert(
        reconcile_prefab_variant(doc_id(200), &base_no_comp, &variant_none, &schemas, &assets)
            .conflicts()
            .next()
            .unwrap()
            .resolution_key(),
        PrefabConflictResolution::KeepLocal,
    );
    assert!(
        apply_reconcile_to_variant(
            doc_id(200),
            &base_no_comp,
            &mut variant_none,
            &schemas,
            &assets,
            &keep_res
        )
        .is_err()
    );
    assert!(variant_none.keyed_list_patches.contains_key(&addr));

    // TakeIncoming MUST remove both the patch AND its baseline!
    let mut take_res = BTreeMap::new();
    take_res.insert(
        reconcile_prefab_variant(doc_id(200), &base_no_comp, &variant_none, &schemas, &assets)
            .conflicts()
            .next()
            .unwrap()
            .resolution_key(),
        PrefabConflictResolution::TakeIncoming,
    );
    apply_reconcile_to_variant(
        doc_id(200),
        &base_no_comp,
        &mut variant_none,
        &schemas,
        &assets,
        &take_res,
    )
    .unwrap();
    assert!(variant_none.keyed_list_patches.is_empty());
    assert!(variant_none.override_baselines.is_empty());

    // Case 2: `TakeIncoming` on an `insert` conflict removes the colliding item from `merged.insert`!
    let new_base_same_key = doc_with_slots(
        1,
        1,
        vec![
            slot("a", "Sword", 10),
            slot("b", "Shield", 5),
            slot("c", "BaseBow", 30),
        ],
    );
    let mut patch_ins = KeyedListPatch::default();
    patch_ins.insert.push(KeyedListInsert {
        anchor: InsertAnchor::End,
        value: slot("c", "LocalBow", 99),
    });
    let raw_ins =
        encode_keyed_list_patch(&list_path, &addr, &patch_ins, &schemas, &assets).unwrap();

    let mut variant_ins = PrefabVariant::new(asset(1));
    variant_ins
        .keyed_list_patches
        .insert(addr.clone(), raw_ins.clone());
    variant_ins
        .override_baselines
        .insert(addr.clone(), list_baseline.clone());

    let mut ins_res = BTreeMap::new();
    ins_res.insert(
        reconcile_prefab_variant(
            doc_id(200),
            &new_base_same_key,
            &variant_ins,
            &schemas,
            &assets,
        )
        .conflicts()
        .next()
        .unwrap()
        .resolution_key(),
        PrefabConflictResolution::TakeIncoming,
    );
    apply_reconcile_to_variant(
        doc_id(200),
        &new_base_same_key,
        &mut variant_ins,
        &schemas,
        &assets,
        &ins_res,
    )
    .unwrap();
    assert!(
        variant_ins.keyed_list_patches.is_empty(),
        "TakeIncoming on insert conflict must remove matching item from merged.insert"
    );
    assert!(variant_ins.override_baselines.is_empty());

    // Case 3: `emit_unknown_base_for_patch` emits per-key UnknownBase conflicts for insert AND reorder!
    let mut patch_ins_reorder = KeyedListPatch::default();
    patch_ins_reorder.insert.push(KeyedListInsert {
        anchor: InsertAnchor::End,
        value: slot("z", "ZStaff", 42),
    });
    patch_ins_reorder.reorder.push(KeyedListReorder {
        key: ComponentPropertyKey::String("b".into()),
        anchor: InsertAnchor::Start,
    });
    let raw_ir =
        encode_keyed_list_patch(&list_path, &addr, &patch_ins_reorder, &schemas, &assets).unwrap();
    let mut variant_unknown = PrefabVariant::new(asset(1));
    variant_unknown
        .keyed_list_patches
        .insert(addr.clone(), raw_ir);
    // No baseline -> UnknownBase!
    let report = apply_reconcile_to_variant(
        doc_id(200),
        &old_base,
        &mut variant_unknown,
        &schemas,
        &assets,
        &BTreeMap::new(),
    )
    .unwrap_err();
    let conflict_paths: Vec<_> = report
        .conflicts()
        .map(|c| (c.reason, c.path.as_ref().map(ToString::to_string)))
        .collect();
    assert!(
        conflict_paths.iter().any(|(r, p)| {
            *r == PrefabConflictReason::UnknownBase && p.as_deref() == Some("slots[key=\"z\"]")
        }),
        "missing UnknownBase for insert: {conflict_paths:?}"
    );
    assert!(
        conflict_paths.iter().any(|(r, p)| {
            *r == PrefabConflictReason::UnknownBase && p.as_deref() == Some("slots[key=\"b\"]")
        }),
        "missing UnknownBase for reorder: {conflict_paths:?}"
    );

    // Case 4: List-level TakeIncoming (empty tail) clears patch & baseline cleanly.
    let mut bad_insert = KeyedListPatch::default();
    bad_insert.insert.push(KeyedListInsert {
        anchor: InsertAnchor::End,
        value: ComponentValue::map([("name", ComponentValue::String("NoKey".into()))]),
    });
    let raw_bad = RawKeyedListPatch {
        insert: vec![RawKeyedListInsert {
            anchor: InsertAnchor::End,
            value: RawRon::from_ron(
                "(name: \"NoKey\", damage: 1, mods: [], icon: None, target: None)",
            )
            .unwrap(),
        }],
        ..Default::default()
    };
    let mut variant_list_conflict = PrefabVariant::new(asset(1));
    variant_list_conflict
        .keyed_list_patches
        .insert(addr.clone(), raw_bad);
    variant_list_conflict
        .override_baselines
        .insert(addr.clone(), list_baseline);
    let list_res = BTreeMap::from([(
        reconcile_prefab_variant(
            doc_id(200),
            &old_base,
            &variant_list_conflict,
            &schemas,
            &assets,
        )
        .conflicts()
        .next()
        .unwrap()
        .resolution_key(),
        PrefabConflictResolution::TakeIncoming,
    )]);
    apply_reconcile_to_variant(
        doc_id(200),
        &old_base,
        &mut variant_list_conflict,
        &schemas,
        &assets,
        &list_res,
    )
    .unwrap();
    assert!(variant_list_conflict.keyed_list_patches.is_empty());
    assert!(variant_list_conflict.override_baselines.is_empty());
}

// =========================================================================
// [A-P1-1] Cook TemplateMountBindings pruning, re-indexing & nested Key resolution
// =========================================================================
#[cfg(feature = "cook")]
#[test]
fn a_p1_1_cook_keyed_list_patch_reindexes_prunes_and_resolves_nested_keys() {
    use nara_scene_data::authoring::prefab::{TemplateEntityBinding, expand_template};

    let schemas = audit_catalog();
    let unresolved_a = entity(901);
    let unresolved_b = entity(902);
    let unresolved_mod = entity(903);

    // Base prefab has two slots: "a" (at index 0, target = unresolved_a) and
    // "b" (at index 1, target = unresolved_b, with a nested keyed list `mods[key="m1"]`).
    let mut base_slot_a = slot("a", "Sword", 10);
    base_slot_a
        .set_path(
            &ComponentFieldPath::from_fields(["target"]),
            ComponentValue::EntityReference(unresolved_a),
        )
        .unwrap();
    let mut base_slot_b = slot("b", "Shield", 5);
    base_slot_b
        .set_path(
            &ComponentFieldPath::from_fields(["target"]),
            ComponentValue::EntityReference(unresolved_b),
        )
        .unwrap();
    base_slot_b
        .set_path(
            &ComponentFieldPath::from_fields(["mods"]),
            ComponentValue::List(vec![ComponentValue::map([
                ("sub_id", ComponentValue::String("m1".into())),
                ("target", ComponentValue::Null),
            ])]),
        )
        .unwrap();
    let base_doc = doc_with_slots(10, 10, vec![base_slot_a, base_slot_b]);

    // Outer template mounts base prefab and applies a KeyedListPatch that:
    // 1. Removes "a" (pruning index 0's binding for unresolved_a!)
    // 2. Leaves "b" surviving at NEW index 0 (re-indexing unresolved_b from slots[1].target -> slots[0].target!)
    // 3. Patches "b" nested `mods[key="m1"].target = unresolved_mod` -> must resolve `Key("m1")` -> `Index(0)`!
    let list_path = PrefabOverridePath::new(
        [],
        loadout_component(),
        ComponentFieldPath::from_fields(["slots"]),
    )
    .unwrap();
    let addr = list_path.canonical_key(&schemas);

    let mut patch = KeyedListPatch::default();
    patch
        .remove
        .insert(ComponentPropertyKey::String("a".into()));
    let nested_mod_path = ComponentFieldPath::new([
        ComponentFieldPathSegment::field("mods"),
        ComponentFieldPathSegment::key(ComponentPropertyKey::String("m1".into())),
        ComponentFieldPathSegment::field("target"),
    ]);
    patch
        .patch
        .entry(ComponentPropertyKey::String("b".into()))
        .or_default()
        .insert(
            nested_mod_path,
            ComponentValue::EntityReference(unresolved_mod),
        );
    let raw_patch =
        encode_keyed_list_patch(&list_path, &addr, &patch, &schemas, &BTreeMap::new()).unwrap();

    let mut outer_doc = SceneDocument::new(doc_id(11));
    let mut mount = SceneEntity::new(entity(11), "OuterRoot");
    let mut inst = PrefabInstance::new(asset(10));
    inst.keyed_list_patches.insert(addr, raw_patch);
    mount.prefab = Some(inst);
    outer_doc.entities.push(mount);

    let (root, _expanded, bindings) = expand_template(asset(11), &outer_doc, &schemas, |id| {
        if id == asset(10) {
            Ok::<_, &str>(base_doc.clone())
        } else {
            Err("missing")
        }
    })
    .unwrap();

    let loadout_bindings = bindings
        .entity_fields(root)
        .find(|(comp, _)| **comp == loadout_component())
        .expect("loadout bindings")
        .1;

    // 1. NO raw Key(...) segments anywhere in cooked TemplateMountBindings!
    for path in loadout_bindings.keys() {
        assert!(
            !path
                .segments()
                .iter()
                .any(|s| matches!(s, ComponentFieldPathSegment::Key(_))),
            "raw Key segment leaked into cooked binding path: {path}"
        );
    }
    // 2. Removed item "a" binding is gone; surviving item "b" re-indexed to slots[0].target!
    assert_eq!(
        loadout_bindings.len(),
        2,
        "bindings: {:?}",
        loadout_bindings.keys().collect::<Vec<_>>()
    );
    assert!(matches!(
        loadout_bindings.get(&"slots[0].target".parse().unwrap()),
        Some(TemplateEntityBinding::Unresolved(id)) if *id == unresolved_b
    ));
    // 3. Nested Key("m1") resolved cleanly to concrete slots[0].mods[0].target!
    assert!(matches!(
        loadout_bindings.get(&"slots[0].mods[0].target".parse().unwrap()),
        Some(TemplateEntityBinding::Unresolved(id)) if *id == unresolved_mod
    ));
}

// =========================================================================
// [A-P1-4] resolve_prefab_variant_chain composes forwarded mount patches &
//          normalizes prefix-overlapping overrides
// =========================================================================
#[test]
fn a_p1_4_variant_chain_composes_forwarded_mount_patches_and_normalizes_overlaps() {
    let schemas = audit_catalog();
    let assets = BTreeMap::new();

    // Inner prefab has slots [a(dmg=10)] and stats {hp: 10, mp: 5}.
    let mut inner = doc_with_slots(20, 20, vec![slot("a", "Sword", 10)]);
    inner.entities[0].components.insert(
        stats_component(),
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([(
                "vital",
                ComponentValue::map([
                    ("hp", ComponentValue::U64(10)),
                    ("mp", ComponentValue::U64(5)),
                ]),
            )]),
        ),
    );

    // Base prefab has root + nested mount `mount_id` mounting `inner` with:
    // - keyed_list_patch patching "a".damage = 25
    // - scalar override `game.Stats.vital.hp = 20`
    let mut base_doc = SceneDocument::new(doc_id(21));
    let root = SceneEntity::new(entity(21), "BaseRoot");
    let mut mount = SceneEntity::new(entity(22), "MountedInner");
    mount.parent = Some(entity(21));
    let mut base_inst = PrefabInstance::new(asset(20));

    let list_path = PrefabOverridePath::new(
        [],
        loadout_component(),
        ComponentFieldPath::from_fields(["slots"]),
    )
    .unwrap();
    let list_addr = list_path.canonical_key(&schemas);
    let mut p1 = KeyedListPatch::default();
    p1.patch
        .entry(ComponentPropertyKey::String("a".into()))
        .or_default()
        .insert(
            ComponentFieldPath::from_fields(["damage"]),
            ComponentValue::U64(25),
        );
    base_inst.keyed_list_patches.insert(
        list_addr.clone(),
        encode_keyed_list_patch(&list_path, &list_addr, &p1, &schemas, &assets).unwrap(),
    );
    base_inst.overrides.insert(
        "game.Stats.vital.hp".into(),
        RawRon::from_ron("20").unwrap(),
    );
    mount.prefab = Some(base_inst);
    base_doc.entities = vec![root, mount];

    // Variant forwards BOTH:
    // - a second keyed_list_patch inserting "b" onto the same nested mount (MUST compose with p1!)
    // - a wider override `game.Stats.vital = (hp: 99, mp: 88)` (MUST clear base's `vital.hp`!)
    let mut var_doc = layer(22, 21);
    let var = var_doc.variant.as_mut().unwrap();
    let fwd_list_path = PrefabOverridePath::new(
        [entity(22)],
        loadout_component(),
        ComponentFieldPath::from_fields(["slots"]),
    )
    .unwrap();
    let fwd_list_addr = fwd_list_path.canonical_key(&schemas);
    let mut p2 = KeyedListPatch::default();
    p2.insert.push(KeyedListInsert {
        anchor: InsertAnchor::End,
        value: slot("b", "Shield", 7),
    });
    var.keyed_list_patches.insert(
        fwd_list_addr.clone(),
        encode_keyed_list_patch(&fwd_list_path, &fwd_list_addr, &p2, &schemas, &assets).unwrap(),
    );
    var.overrides.insert(
        format!("child:{}/game.Stats.vital", entity(22)),
        RawRon::from_ron("(hp: 99, mp: 88)").unwrap(),
    );

    let resolved = resolve_prefab_variant_chain(asset(22), &var_doc, &schemas, |id| {
        if id == asset(21) {
            Ok::<_, &str>(base_doc.clone())
        } else {
            Err("missing")
        }
    })
    .unwrap();

    // Expanding the materialized document MUST succeed with ZERO OverlappingField error
    // AND preserve BOTH p1 ("a".damage == 25) AND p2 ("b" inserted)!
    let expanded = expand_prefabs(&resolved, &schemas, |id| {
        if id == asset(20) {
            Ok::<_, &str>(inner.clone())
        } else {
            Err("missing")
        }
    })
    .unwrap();

    let mounted = expanded
        .document
        .entities
        .iter()
        .find(|e| e.id == entity(22))
        .unwrap();
    let loadout = mounted.components[&loadout_component()].value().unwrap();
    let ComponentValue::List(items) = loadout.get("slots").unwrap() else {
        panic!("expected slots list");
    };
    assert_eq!(
        items.len(),
        2,
        "both base patch and variant insert must survive"
    );
    assert_eq!(
        items[0].get("damage"),
        Some(&ComponentValue::U64(25)),
        "base mount patch on slot 'a' must NOT be overwritten by variant patch"
    );
    assert_eq!(
        items[1].get("slot_id"),
        Some(&ComponentValue::String("b".into()))
    );
    let stats = mounted.components[&stats_component()].value().unwrap();
    assert_eq!(
        stats.read_path(&"vital.hp".parse().unwrap()).unwrap(),
        ComponentValue::U64(99)
    );
    assert_eq!(
        stats.read_path(&"vital.mp".parse().unwrap()).unwrap(),
        ComponentValue::U64(88)
    );
}

// =========================================================================
// [A-P1-5] Forwarded variant overrides on nested mounts inherit base doc.assets
// =========================================================================
#[test]
fn a_p1_5_forwarded_variant_override_uses_inherited_base_asset_aliases() {
    let schemas = audit_catalog();
    let badge_asset = asset(555);

    let mut inner = SceneDocument::new(doc_id(30));
    let mut inner_root = SceneEntity::new(entity(30), "Inner");
    inner_root.components.insert(
        stats_component(),
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([
                (
                    "vital",
                    ComponentValue::map([
                        ("hp", ComponentValue::U64(10)),
                        ("mp", ComponentValue::U64(5)),
                    ]),
                ),
                ("badge", ComponentValue::Null),
            ]),
        ),
    );
    inner.entities.push(inner_root);

    // Base declares alias "hero_badge" and mounts `inner`.
    let mut base_doc = SceneDocument::new(doc_id(31));
    base_doc.assets.insert(
        "hero_badge".into(),
        SceneAssetRecord {
            id: badge_asset,
            hint: VfsPath::new("icons/badge.png").unwrap(),
        },
    );
    let root = SceneEntity::new(entity(31), "BaseRoot");
    let mut mount = SceneEntity::new(entity(32), "Nested");
    mount.parent = Some(entity(31));
    mount.prefab = Some(PrefabInstance::new(asset(30)));
    base_doc.entities = vec![root, mount];

    // Variant does NOT redeclare "hero_badge" in its own `assets` map, yet forwards an override
    // using alias `"hero_badge"` to the nested mount!
    let mut var_doc = layer(32, 31);
    var_doc.variant.as_mut().unwrap().overrides.insert(
        format!("child:{}/game.Stats.badge", entity(32)),
        RawRon::from_ron("Some(\"@hero_badge\")").unwrap(),
    );

    // Mount the variant in a host scene -> exercises `VariantMountLayer` path (materialize = false).
    let mut host = SceneDocument::new(doc_id(33));
    let mut host_mount = SceneEntity::new(entity(33), "HostMount");
    host_mount.prefab = Some(PrefabInstance::new(asset(32)));
    host.entities.push(host_mount);

    let expanded = expand_prefabs(&host, &schemas, |id| match id {
        x if x == asset(30) => Ok::<_, &str>(inner.clone()),
        x if x == asset(31) => Ok(base_doc.clone()),
        x if x == asset(32) => Ok(var_doc.clone()),
        _ => Err("missing"),
    })
    .unwrap();

    let nested = expanded
        .resolve_target(entity(33), &[entity(32)])
        .expect("resolved nested mount");
    let stats = nested.components[&stats_component()].value().unwrap();
    assert_eq!(
        stats.get("badge"),
        Some(&ComponentValue::AssetReference(badge_asset))
    );
}

// =========================================================================
// [A-P1-6] Same-layer Index(i) vs Key(k) aliasing rejected with OverlappingField
// =========================================================================
#[test]
fn a_p1_6_same_layer_index_and_key_aliasing_rejected_in_mount_and_variant() {
    let schemas = audit_catalog();
    let base_doc = doc_with_slots(40, 40, vec![slot("a", "Sword", 10)]);

    // 1. Mount layer
    let mut host = SceneDocument::new(doc_id(41));
    let mut mount = SceneEntity::new(entity(41), "Mount");
    let mut inst = PrefabInstance::new(asset(40));
    inst.overrides.insert(
        "game.Loadout::slots[0].damage".into(),
        RawRon::from_ron("50").unwrap(),
    );
    inst.overrides.insert(
        "game.Loadout::slots[key=\"a\"].damage".into(),
        RawRon::from_ron("60").unwrap(),
    );
    mount.prefab = Some(inst);
    host.entities.push(mount);

    let err = expand_prefabs(&host, &schemas, |_| Ok::<_, &str>(base_doc.clone())).unwrap_err();
    assert!(
        matches!(
            err,
            PrefabError::Override {
                source: PrefabOverrideError::OverlappingField(_),
                ..
            }
        ),
        "expected OverlappingField on mount layer, got {err:?}"
    );

    // 2. Variant layer
    let mut var_doc = layer(42, 40);
    let var = var_doc.variant.as_mut().unwrap();
    var.overrides.insert(
        "game.Loadout::slots[0].damage".into(),
        RawRon::from_ron("50").unwrap(),
    );
    var.overrides.insert(
        "game.Loadout::slots[key=\"a\"].damage".into(),
        RawRon::from_ron("60").unwrap(),
    );
    let var_err = resolve_prefab_variant_chain(asset(42), &var_doc, &schemas, |_| {
        Ok::<_, &str>(base_doc.clone())
    })
    .unwrap_err();
    assert!(
        matches!(
            var_err,
            PrefabVariantError::Override { ref source, .. }
                if matches!(source.as_ref(), PrefabOverrideError::OverlappingField(_))
        ),
        "expected OverlappingField on variant layer, got {var_err:?}"
    );
}

// =========================================================================
// [A-P1-7] reconcile_keyed_list_patch preserves patch targeting newly inserted item
// =========================================================================
#[test]
fn a_p1_7_reconcile_keyed_list_patch_preserves_patch_on_downstream_inserted_item() {
    let list_shape =
        ComponentValueShape::keyed_list(item_shape(), ComponentFieldId::new("slot_id"));
    let old_list = ComponentValue::List(vec![slot("a", "Sword", 10)]);
    let new_list = ComponentValue::List(vec![slot("a", "Sword", 10), slot("b", "BaseAdded", 20)]);

    let mut patch = KeyedListPatch::default();
    patch.insert.push(KeyedListInsert {
        anchor: InsertAnchor::End,
        value: slot("relic", "Relic", 15),
    });
    patch
        .patch
        .entry(ComponentPropertyKey::String("relic".into()))
        .or_default()
        .insert(
            ComponentFieldPath::from_fields(["damage"]),
            ComponentValue::U64(77),
        );

    let result = reconcile_keyed_list_patch(
        entity(1),
        &loadout_component(),
        &ComponentFieldPath::from_fields(["slots"]),
        &list_shape,
        Some(&old_list),
        &new_list,
        &patch,
    );
    assert!(
        !result.report.has_conflicts(),
        "must not emit false conflict on downstream-inserted item patch: {}",
        result.report
    );
    assert_eq!(result.report.preserved().count(), 2);
    assert_eq!(
        result.merged_patch.patch[&ComponentPropertyKey::String("relic".into())]
            [&ComponentFieldPath::from_fields(["damage"])],
        ComponentValue::U64(77)
    );
}

// =========================================================================
// [A-P1-8] reconcile_prefab_variant_expanded handles multi-level child:<mount>/...
// =========================================================================
#[test]
fn a_p1_8_reconcile_prefab_variant_expanded_reconciles_nested_mount_overrides() {
    let schemas = audit_catalog();
    let assets = BTreeMap::new();

    // Nested prefab has root (50) + child (51) with Stats.vital.hp = 10.
    let make_inner = |hp: u64| {
        let mut inner = SceneDocument::new(doc_id(50));
        let root = SceneEntity::new(entity(50), "InnerRoot");
        let mut child = SceneEntity::new(entity(51), "InnerChild");
        child.parent = Some(entity(50));
        child.components.insert(
            stats_component(),
            SceneComponent::known(
                ComponentSchemaVersion::ONE,
                ComponentValue::map([(
                    "vital",
                    ComponentValue::map([
                        ("hp", ComponentValue::U64(hp)),
                        ("mp", ComponentValue::U64(5)),
                    ]),
                )]),
            ),
        );
        inner.entities = vec![root, child];
        inner
    };

    // Base prefab has root (52) + nested mount (53) mounting asset(50).
    let mut base_doc = SceneDocument::new(doc_id(52));
    let base_root = SceneEntity::new(entity(52), "BaseRoot");
    let mut base_mount = SceneEntity::new(entity(53), "InnerMount");
    base_mount.parent = Some(entity(52));
    base_mount.prefab = Some(PrefabInstance::new(asset(50)));
    base_doc.entities = vec![base_root, base_mount];

    let old_expanded =
        expand_prefabs(&base_doc, &schemas, |_| Ok::<_, &str>(make_inner(10))).unwrap();

    // Variant targets `child:<53>/<51>/game.Stats.vital.hp = 99` with baseline 10!
    let ov_path = PrefabOverridePath::new(
        [entity(53), entity(51)],
        stats_component(),
        ComponentFieldPath::from_fields(["vital", "hp"]),
    )
    .unwrap();
    let ov_addr = ov_path.canonical_key(&schemas);
    let target_old = old_expanded
        .resolve_target(entity(53), &[entity(51)])
        .unwrap();
    let baseline = capture_override_baseline(target_old, &ov_path, &schemas, &assets).unwrap();

    let mut variant = PrefabVariant::new(asset(52));
    variant
        .overrides
        .insert(ov_addr.clone(), RawRon::from_ron("99").unwrap());
    variant.override_baselines.insert(ov_addr.clone(), baseline);

    // 1. Unchanged base -> Preserved cleanly (NO false EntityRemovedInBase!).
    let preserved =
        reconcile_prefab_variant_expanded(doc_id(200), &old_expanded, &variant, &schemas, &assets);
    assert!(
        !preserved.has_conflicts(),
        "unexpected conflicts: {preserved}"
    );
    assert_eq!(preserved.preserved().count(), 1);

    // 2. Base changed hp 10 -> 40 -> true BaseAndOverrideBothModified conflict, resolvable with KeepLocal!
    let new_expanded =
        expand_prefabs(&base_doc, &schemas, |_| Ok::<_, &str>(make_inner(40))).unwrap();
    let conflict_report =
        reconcile_prefab_variant_expanded(doc_id(200), &new_expanded, &variant, &schemas, &assets);
    let conflict = conflict_report
        .conflicts()
        .next()
        .expect("expected conflict");
    assert_eq!(
        conflict.reason,
        PrefabConflictReason::BaseAndOverrideBothModified
    );

    let mut resolutions = BTreeMap::new();
    resolutions.insert(
        conflict.resolution_key(),
        PrefabConflictResolution::KeepLocal,
    );
    apply_reconcile_to_variant_expanded(
        doc_id(200),
        &new_expanded,
        &mut variant,
        &schemas,
        &assets,
        &resolutions,
    )
    .unwrap();
    assert_eq!(
        variant.override_baselines[&ov_addr]
            .value
            .as_ref()
            .unwrap()
            .as_ron(),
        "40"
    );
}

// =========================================================================
// [A-P1-12] AuthoringSpatialSnapshot includes keyed_list_patches & override_baselines
// =========================================================================
#[test]
fn a_p1_12_spatial_snapshot_hashes_keyed_list_patches_and_override_baselines() {
    let schemas = audit_catalog();
    let doc_id = doc_id(60);
    let mut doc = SceneDocument::new(doc_id);
    let mut mount = SceneEntity::new(entity(60), "Mount");
    mount.prefab = Some(PrefabInstance::new(asset(60)));
    doc.entities.push(mount);

    let snap0 = AuthoringSpatialSnapshot::from_document_without_prefabs(doc_id, &doc, &schemas);

    // Mutate only `keyed_list_patches`.
    let mut doc_patch = doc.clone();
    let mut raw_patch = RawKeyedListPatch::default();
    raw_patch
        .remove
        .insert(ComponentPropertyKey::String("a".into()));
    doc_patch.entities[0]
        .prefab
        .as_mut()
        .unwrap()
        .keyed_list_patches
        .insert("game.Loadout.slots".into(), raw_patch);
    let snap1 =
        AuthoringSpatialSnapshot::from_document_without_prefabs(doc_id, &doc_patch, &schemas);
    assert_ne!(snap0.entity_rev(entity(60)), snap1.entity_rev(entity(60)));
    assert_ne!(snap0.base_scene_rev, snap1.base_scene_rev);

    // Mutate only `override_baselines`.
    let mut doc_base = doc.clone();
    doc_base.entities[0]
        .prefab
        .as_mut()
        .unwrap()
        .override_baselines
        .insert(
            "game.Loadout.slots".into(),
            OverrideBaseline {
                value: Some(RawRon::from_ron("[]").unwrap()),
                removed: false,
                schema_version: ComponentSchemaVersion::ONE,
            },
        );
    let snap2 =
        AuthoringSpatialSnapshot::from_document_without_prefabs(doc_id, &doc_base, &schemas);
    assert_ne!(snap0.entity_rev(entity(60)), snap2.entity_rev(entity(60)));
    assert_ne!(snap0.base_scene_rev, snap2.base_scene_rev);
}

// =========================================================================
// [A-P2-2] decode_keyed_list_patch enforces MAX_KEYED_LIST_PATCH_OPS at entry
// =========================================================================
#[test]
fn a_p2_2_decode_keyed_list_patch_rejects_over_limit_before_decoding() {
    let schemas = audit_catalog();
    let list_path = PrefabOverridePath::new(
        [],
        loadout_component(),
        ComponentFieldPath::from_fields(["slots"]),
    )
    .unwrap();
    let mut raw = RawKeyedListPatch::default();
    for i in 0..=MAX_KEYED_LIST_PATCH_OPS {
        raw.remove.insert(ComponentPropertyKey::U64(i as u64));
    }
    let err = decode_keyed_list_patch(
        &list_path,
        "game.Loadout.slots",
        &raw,
        &schemas,
        &BTreeMap::new(),
    )
    .unwrap_err();
    assert!(matches!(
        err,
        PrefabOverrideError::KeyedListPatch(_, inner)
            if matches!(
                inner.as_ref(),
                KeyedListPatchError::OperationLimitExceeded {
                    ops,
                    limit: MAX_KEYED_LIST_PATCH_OPS
                } if *ops == MAX_KEYED_LIST_PATCH_OPS + 1
            )
    ));
}

// =========================================================================
// [A-P2-3] ResolvedPrefabTarget.document reports true declaring base DocumentId
// [A-P2-4] Variant KeyedListPatch records per-key field provenance entries
// =========================================================================
#[test]
fn a_p2_3_and_a_p2_4_variant_declaring_document_and_per_key_patch_provenance() {
    let schemas = audit_catalog();
    let assets = BTreeMap::new();

    let base_doc_id = doc_id(70);
    let var_doc_id = doc_id(71);
    let base_doc = doc_with_slots(70, 70, vec![slot("a", "Sword", 10)]);

    let mut var_doc = SceneDocument::new(var_doc_id);
    let mut var = PrefabVariant::new(asset(70));
    let mut added = SceneEntity::new(entity(75), "AddedByVariant");
    added.parent = Some(entity(70));
    var.added_children.push(added);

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
        .entry(ComponentPropertyKey::String("a".into()))
        .or_default()
        .insert(
            ComponentFieldPath::from_fields(["damage"]),
            ComponentValue::U64(88),
        );
    var.keyed_list_patches.insert(
        list_addr.clone(),
        encode_keyed_list_patch(&list_path, &list_addr, &patch, &schemas, &assets).unwrap(),
    );
    var_doc.variant = Some(var);

    let mut host = SceneDocument::new(doc_id(72));
    let mut mount = SceneEntity::new(entity(72), "Mount");
    mount.prefab = Some(PrefabInstance::new(asset(71)));
    host.entities.push(mount);

    let expanded = expand_prefabs_with_options(
        &host,
        &schemas,
        ExpandOptions::default().with_field_provenance(true),
        |id| match id {
            x if x == asset(70) => Ok::<_, &str>(base_doc.clone()),
            x if x == asset(71) => Ok(var_doc.clone()),
            _ => Err("missing"),
        },
    )
    .unwrap();

    // [A-P2-3] Root entity was declared in `base_doc_id`, added child in `var_doc_id`!
    let root_target = expanded.resolve_prefab_target(entity(72), &[]).unwrap();
    assert_eq!(root_target.declaring_asset, Some(asset(70)));
    assert_eq!(root_target.document, base_doc_id);

    let added_target = expanded
        .resolve_prefab_target(entity(72), &[entity(75)])
        .unwrap();
    assert_eq!(added_target.declaring_asset, Some(asset(71)));
    assert_eq!(added_target.document, var_doc_id);

    // [A-P2-4] Per-key `decoded.patch` field provenance recorded for variant layer!
    let prov = expanded.entity_field_provenance(entity(72)).unwrap();
    let loadout_prov = &prov[&loadout_component()];
    let per_key = loadout_prov
        .fields
        .get("slots[key=\"a\"].damage")
        .expect("per-key field provenance entry for variant KeyedListPatch");
    assert!(per_key.iter().any(|c| {
        c.asset == Some(asset(71)) && c.kind == PrefabEdgeKind::Variant && c.overridden
    }));
}

// =========================================================================
// [A-P2-5] SetValue item replacement, baseline.removed -> BaseAndOverrideBothModified,
//          scalar override target applicability check, and orphan baseline pruning
// =========================================================================
#[test]
fn a_p2_5_reconcile_edge_cases_set_value_removed_baseline_applicability_and_orphan_pruning() {
    let schemas = audit_catalog();
    let assets = BTreeMap::new();
    let list_path = PrefabOverridePath::new(
        [],
        loadout_component(),
        ComponentFieldPath::from_fields(["slots"]),
    )
    .unwrap();
    let list_addr = list_path.canonical_key(&schemas);

    let old_base = doc_with_slots(80, 80, vec![slot("a", "Sword", 10), slot("b", "Shield", 5)]);
    let new_base = doc_with_slots(
        80,
        80,
        vec![slot("a", "GreatSword", 20), slot("b", "Shield", 5)],
    );

    // 1. `baseline.removed == true` on keyed_list_patch -> BaseAndOverrideBothModified (NOT UnknownBase!)
    let mut rm_patch = KeyedListPatch::default();
    rm_patch
        .remove
        .insert(ComponentPropertyKey::String("a".into()));
    let raw_rm =
        encode_keyed_list_patch(&list_path, &list_addr, &rm_patch, &schemas, &assets).unwrap();
    let mut var_removed_base = PrefabVariant::new(asset(80));
    var_removed_base
        .keyed_list_patches
        .insert(list_addr.clone(), raw_rm.clone());
    var_removed_base.override_baselines.insert(
        list_addr.clone(),
        OverrideBaseline {
            value: None,
            removed: true,
            schema_version: ComponentSchemaVersion::ONE,
        },
    );
    let err_report = apply_reconcile_to_variant(
        doc_id(200),
        &new_base,
        &mut var_removed_base,
        &schemas,
        &assets,
        &BTreeMap::new(),
    )
    .unwrap_err();
    let conflict = err_report.conflicts().next().unwrap();
    assert_eq!(
        conflict.reason,
        PrefabConflictReason::BaseAndOverrideBothModified
    );

    // 2. `SetValue` with `field_tail.is_empty()` replaces the conflicting item cleanly!
    // Also add an orphan baseline key to verify orphan pruning!
    var_removed_base.override_baselines.insert(
        "game.Stats.vital.hp".into(),
        OverrideBaseline {
            value: Some(RawRon::from_ron("10").unwrap()),
            removed: false,
            schema_version: ComponentSchemaVersion::ONE,
        },
    );
    let mut res = BTreeMap::new();
    res.insert(
        conflict.resolution_key(),
        PrefabConflictResolution::SetValue(slot("a", "ResolvedSword", 55)),
    );
    apply_reconcile_to_variant(
        doc_id(200),
        &new_base,
        &mut var_removed_base,
        &schemas,
        &assets,
        &res,
    )
    .unwrap();
    assert!(
        !var_removed_base
            .override_baselines
            .contains_key("game.Stats.vital.hp"),
        "orphan override_baselines key must be pruned"
    );
    let (_, applied_patch) = decode_keyed_list_patch(
        &list_path,
        &list_addr,
        &var_removed_base.keyed_list_patches[&list_addr],
        &schemas,
        &assets,
    )
    .unwrap();
    let ComponentValue::List(final_items) = applied_patch
        .validate_and_apply(
            new_base.entities[0].components[&loadout_component()]
                .value()
                .unwrap()
                .get("slots")
                .unwrap(),
            &ComponentValueShape::keyed_list(item_shape(), ComponentFieldId::new("slot_id")),
        )
        .unwrap()
    else {
        panic!("expected list");
    };
    assert_eq!(
        final_items[0].get("name"),
        Some(&ComponentValue::String("ResolvedSword".into()))
    );
    assert_eq!(final_items[0].get("damage"), Some(&ComponentValue::U64(55)));

    // 3. Surviving scalar override targeting a removed key fails KeepLocal cleanly!
    let base_without_b = doc_with_slots(80, 80, vec![slot("a", "Sword", 10)]);
    let b_dmg_path = PrefabOverridePath::new(
        [],
        loadout_component(),
        ComponentFieldPath::new([
            ComponentFieldPathSegment::field("slots"),
            ComponentFieldPathSegment::key(ComponentPropertyKey::String("b".into())),
            ComponentFieldPathSegment::field("damage"),
        ]),
    )
    .unwrap();
    let b_dmg_addr = b_dmg_path.canonical_key(&schemas);
    let b_base =
        capture_override_baseline(&old_base.entities[0], &b_dmg_path, &schemas, &assets).unwrap();
    let mut inst = PrefabInstance::new(asset(80));
    inst.overrides.insert(
        b_dmg_addr.clone(),
        encode_override_value(&b_dmg_path, &ComponentValue::U64(99), &schemas, &assets).unwrap(),
    );
    inst.override_baselines.insert(b_dmg_addr.clone(), b_base);

    let mut host = SceneDocument::new(doc_id(81));
    let mut mount = SceneEntity::new(entity(81), "Mount");
    mount.prefab = Some(PrefabInstance::new(asset(80)));
    host.entities.push(mount);
    let expanded_base =
        expand_prefabs(&host, &schemas, |_| Ok::<_, &str>(base_without_b.clone())).unwrap();

    let report_missing = apply_reconcile_to_instance(
        &expanded_base,
        entity(81),
        &mut inst,
        &schemas,
        &assets,
        &BTreeMap::new(),
    )
    .unwrap_err();
    let c = report_missing.conflicts().next().unwrap();
    assert_eq!(c.reason, PrefabConflictReason::FieldRemovedInBase);
    let keep_broken = BTreeMap::from([(c.resolution_key(), PrefabConflictResolution::KeepLocal)]);
    assert!(
        apply_reconcile_to_instance(
            &expanded_base,
            entity(81),
            &mut inst,
            &schemas,
            &assets,
            &keep_broken
        )
        .is_err(),
        "KeepLocal on FieldRemovedInBase scalar override must fail applicability validation"
    );
    assert!(matches!(
        report_missing.outcomes.first(),
        Some(PrefabOverrideOutcome::Conflict(_))
    ));
}

mod scene_data;
mod wave117;

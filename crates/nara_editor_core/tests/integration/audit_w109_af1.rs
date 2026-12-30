use std::collections::{BTreeMap, BTreeSet};

use nara_core::{AssetId, DocumentId, EntityUuid, Vec3, vfs::VfsPath};
use nara_dev_protocol::editor_ipc::{PrefabEdgeKindWire, QueryPrefabProvenanceWire};
use nara_editor_core::{
    DocumentWorkspace, EditorCommand, EditorDocument, EditorError, EditorRegistry, EditorSession,
    InspectorModel, InspectorPatch, PersistentSource, PrefabLayerTarget,
    play::{
        CaptureError, LiveEntityAddress, LiveFieldAddress, LiveFieldDiff3Way, LiveFieldSample,
        LiveSampleStamp, LiveSceneInstanceId, PlayBaselineSnapshot, SamplePhase, flatten_snapshot,
    },
};
use nara_reflect::{
    AssetReferenceDemand, BitmaskPatch, ComponentCapability, ComponentFieldId, ComponentFieldPath,
    ComponentFieldPathSegment, ComponentFieldSchema, ComponentPropertyKey, ComponentSchema,
    ComponentSchemaCatalog, ComponentSchemaVersion, ComponentShapeMember, ComponentTypeId,
    ComponentValue, ComponentValueKind, ComponentValueShape, InsertAnchor, KeyedListInsert,
    KeyedListPatch, Schema, SetPatch,
};
use nara_scene::{
    authoring::{
        PrefabInstance, RawRon, SceneAssetRecord, SceneComponent, SceneDocument, SceneEntity,
        prefab::{PrefabEdgeKind, PrefabVariant},
    },
    components::Collider3dSource,
    spatial::Transform,
};

fn asset(n: u128) -> AssetId {
    format!("a0000000-0000-4000-8000-{n:012x}").parse().unwrap()
}

fn doc_id(n: u128) -> DocumentId {
    format!("d0000000-0000-4000-8000-{n:012x}").parse().unwrap()
}

fn ent(n: u128) -> EntityUuid {
    format!("e0000000-0000-4000-8000-{n:012x}").parse().unwrap()
}

fn loadout_comp() -> ComponentTypeId {
    ComponentTypeId::new("game.Loadout")
}

fn stats_comp() -> ComponentTypeId {
    ComponentTypeId::new("game.Stats")
}

fn link_comp() -> ComponentTypeId {
    ComponentTypeId::new("game.Link")
}

fn slot_item_shape() -> ComponentValueShape {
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
    let mut mods = ComponentShapeMember::new(
        "mods",
        ComponentValueShape::keyed_list(
            ComponentValueShape::record_members([
                sub_key,
                ComponentShapeMember::new(
                    "target",
                    ComponentValueShape::optional(ComponentValueShape::EntityRef),
                ),
            ]),
            ComponentFieldId::new("sub_id"),
        ),
    );
    mods.default_value = Some(ComponentValue::List(vec![]));
    ComponentValueShape::record_members([id_member, name_member, dmg_member, mods])
}

fn slot(id: &str, name: &str, dmg: u64) -> ComponentValue {
    ComponentValue::map([
        ("slot_id", ComponentValue::String(id.into())),
        ("name", ComponentValue::String(name.into())),
        ("damage", ComponentValue::U64(dmg)),
        ("mods", ComponentValue::List(vec![])),
    ])
}

fn audit_registry() -> EditorRegistry {
    let loadout = ComponentSchema::new(loadout_comp(), "Loadout", ComponentSchemaVersion::ONE)
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)
        .with_fields([
            ComponentFieldSchema::required(
                ComponentFieldId::new("slots"),
                "Slots",
                ComponentFieldPath::from_fields(["slots"]),
                ComponentValueShape::keyed_list(
                    slot_item_shape(),
                    ComponentFieldId::new("slot_id"),
                ),
            )
            .with_capabilities([
                ComponentCapability::Scene,
                ComponentCapability::Inspect,
                ComponentCapability::Edit,
                ComponentCapability::EntityRef,
            ]),
            ComponentFieldSchema::optional(
                ComponentFieldId::new("opt_slots"),
                "Optional Slots",
                ComponentFieldPath::from_fields(["opt_slots"]),
                ComponentValueShape::optional(ComponentValueShape::keyed_list(
                    slot_item_shape(),
                    ComponentFieldId::new("slot_id"),
                )),
            )
            .with_capabilities([
                ComponentCapability::Scene,
                ComponentCapability::Inspect,
                ComponentCapability::Edit,
                ComponentCapability::EntityRef,
            ]),
            ComponentFieldSchema::required(
                ComponentFieldId::new("flags"),
                "Flags",
                ComponentFieldPath::from_fields(["flags"]),
                ComponentValueShape::bitmask(8),
            )
            .with_capabilities([
                ComponentCapability::Scene,
                ComponentCapability::Inspect,
                ComponentCapability::Edit,
            ]),
            ComponentFieldSchema::required(
                ComponentFieldId::new("tags"),
                "Tags",
                ComponentFieldPath::from_fields(["tags"]),
                ComponentValueShape::set(ComponentValueShape::scalar(ComponentValueKind::String)),
            )
            .with_capabilities([
                ComponentCapability::Scene,
                ComponentCapability::Inspect,
                ComponentCapability::Edit,
            ]),
        ]);

    let stats_rec = ComponentValueShape::record_members([
        ComponentShapeMember::new("hp", ComponentValueShape::scalar(ComponentValueKind::U64)),
        ComponentShapeMember::new("mp", ComponentValueShape::scalar(ComponentValueKind::U64)),
    ]);
    let stats = ComponentSchema::new(stats_comp(), "Stats", ComponentSchemaVersion::ONE)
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
                ComponentFieldId::new("icon"),
                "Icon",
                ComponentFieldPath::from_fields(["icon"]),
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

    let link = ComponentSchema::new(link_comp(), "Link", ComponentSchemaVersion::ONE)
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

    EditorRegistry::new(
        [
            Transform::type_schema().unwrap(),
            Collider3dSource::type_schema().unwrap(),
        ],
        ComponentSchemaCatalog::from_components([loadout, stats, link]).unwrap(),
    )
    .unwrap()
}

fn loadout_record(slots: Vec<ComponentValue>, flags: u64, tags: &[&str]) -> SceneComponent {
    SceneComponent::known(
        ComponentSchemaVersion::ONE,
        ComponentValue::map([
            ("slots", ComponentValue::List(slots)),
            ("opt_slots", ComponentValue::Null),
            ("flags", ComponentValue::U64(flags)),
            (
                "tags",
                ComponentValue::List(
                    tags.iter()
                        .map(|t| ComponentValue::String((*t).into()))
                        .collect(),
                ),
            ),
        ]),
    )
}

fn stats_record(hp: u64, mp: u64, icon: Option<AssetId>) -> SceneComponent {
    SceneComponent::known(
        ComponentSchemaVersion::ONE,
        ComponentValue::map([
            (
                "vital",
                ComponentValue::map([
                    ("hp", ComponentValue::U64(hp)),
                    ("mp", ComponentValue::U64(mp)),
                ]),
            ),
            (
                "icon",
                icon.map_or(ComponentValue::Null, ComponentValue::AssetReference),
            ),
        ]),
    )
}

fn open_session(scene: SceneDocument, reg: &EditorRegistry) -> EditorSession {
    EditorSession::new(EditorDocument::new(scene).unwrap(), reg.clone())
}

// =========================================================================
// [A-P0-1] PatchField (KeyedList, Bitmask, Set), SetComponent, RemoveComponent
//          against an open PrefabVariant document (root, inherited child, added child)
// =========================================================================
#[test]
fn a_p0_1_variant_document_patch_field_set_component_and_remove_component_never_panic() {
    let reg = audit_registry();

    let mut base = SceneDocument::new(doc_id(1));
    let mut base_root = SceneEntity::new(ent(1), "BaseRoot");
    base_root.components.insert(
        loadout_comp(),
        loadout_record(vec![slot("a", "Sword", 10)], 0b001, &["hero"]),
    );
    base_root
        .components
        .insert(stats_comp(), stats_record(100, 50, None));
    let mut base_child = SceneEntity::new(ent(2), "BaseChild");
    base_child.parent = Some(ent(1));
    base_child.components.insert(
        loadout_comp(),
        loadout_record(vec![slot("c1", "Dagger", 4)], 0b010, &["sidekick"]),
    );
    base.entities = vec![base_root, base_child];

    let mut var_doc = SceneDocument::new(doc_id(2));
    let mut var = PrefabVariant::new(asset(1));
    let mut added = SceneEntity::new(ent(3), "AddedPet");
    added.parent = Some(ent(1));
    added.components.insert(
        loadout_comp(),
        loadout_record(vec![slot("p1", "Fang", 6)], 0b001, &["pet"]),
    );
    var.added_children.push(added);
    var_doc.variant = Some(var);

    let mut session = open_session(var_doc, &reg);
    session
        .set_prefabs(BTreeMap::from([(asset(1), base)]))
        .unwrap();

    // 1. PatchField(KeyedList) on variant root -> stored sparsely in `variant.keyed_list_patches`!
    let mut kl_patch = KeyedListPatch::default();
    kl_patch.insert.push(KeyedListInsert {
        anchor: InsertAnchor::End,
        value: slot("b", "Shield", 5),
    });
    session
        .apply(EditorCommand::PatchField {
            entities: vec![ent(1)],
            component: loadout_comp(),
            path: ComponentFieldPath::from_fields(["slots"]),
            patch: InspectorPatch::KeyedList(kl_patch),
        })
        .unwrap();
    let v = session.document().scene().variant.as_ref().unwrap();
    assert!(
        v.keyed_list_patches.contains_key("game.Loadout.slots"),
        "KeyedList patch on PrefabVariant must store sparsely in variant.keyed_list_patches"
    );
    assert!(!v.overrides.contains_key("game.Loadout.slots"));

    // 2. PatchField(Bitmask) & PatchField(Set) on inherited child!
    session
        .apply(EditorCommand::PatchField {
            entities: vec![ent(2)],
            component: loadout_comp(),
            path: ComponentFieldPath::from_fields(["flags"]),
            patch: InspectorPatch::Bitmask(BitmaskPatch {
                set: 0b100,
                clear: 0,
            }),
        })
        .unwrap();
    session
        .apply(EditorCommand::PatchField {
            entities: vec![ent(2)],
            component: loadout_comp(),
            path: ComponentFieldPath::from_fields(["tags"]),
            patch: InspectorPatch::Set(SetPatch {
                add: vec![ComponentValue::String("elite".into())],
                remove: Vec::new(),
            }),
        })
        .unwrap();

    // 3. PatchField(KeyedList) on `added_children` edits `added_children` directly!
    let mut pet_patch = KeyedListPatch::default();
    pet_patch.insert.push(KeyedListInsert {
        anchor: InsertAnchor::End,
        value: slot("p2", "Claw", 8),
    });
    session
        .apply(EditorCommand::PatchField {
            entities: vec![ent(3)],
            component: loadout_comp(),
            path: ComponentFieldPath::from_fields(["slots"]),
            patch: InspectorPatch::KeyedList(pet_patch),
        })
        .unwrap();
    let pet_row = session
        .preview_scene()
        .entities
        .iter()
        .find(|r| r.id == ent(3))
        .unwrap();
    assert_eq!(
        pet_row.components[&loadout_comp()]
            .value()
            .unwrap()
            .get("slots")
            .unwrap()
            .as_list()
            .unwrap()
            .len(),
        2
    );

    // 4. SetComponent on inherited root updates changed fields via variant overrides without panic!
    session
        .apply(EditorCommand::SetComponent {
            entities: vec![ent(1)],
            component: stats_comp(),
            value: stats_record(250, 50, None),
        })
        .unwrap();
    let root_row = session
        .preview_scene()
        .entities
        .iter()
        .find(|r| r.id == ent(1))
        .unwrap();
    assert_eq!(
        root_row.components[&stats_comp()]
            .value()
            .unwrap()
            .read_path(&"vital.hp".parse().unwrap())
            .unwrap(),
        ComponentValue::U64(250)
    );

    // 5. SetComponent + RemoveComponent on `added_children` adds and removes cleanly!
    session
        .apply(EditorCommand::SetComponent {
            entities: vec![ent(3)],
            component: stats_comp(),
            value: stats_record(40, 10, None),
        })
        .unwrap();
    assert!(
        session
            .preview_scene()
            .entities
            .iter()
            .find(|r| r.id == ent(3))
            .unwrap()
            .components
            .contains_key(&stats_comp())
    );
    session
        .apply(EditorCommand::RemoveComponent {
            entities: vec![ent(3)],
            component: stats_comp(),
        })
        .unwrap();
    assert!(
        !session
            .preview_scene()
            .entities
            .iter()
            .find(|r| r.id == ent(3))
            .unwrap()
            .components
            .contains_key(&stats_comp())
    );

    // 6. RemoveComponent on inherited variant root returns clean typed error (NOT a panic!).
    let err = session
        .apply(EditorCommand::RemoveComponent {
            entities: vec![ent(1)],
            component: stats_comp(),
        })
        .unwrap_err();
    assert!(matches!(err, EditorError::InheritedPrefabChild));
}

// =========================================================================
// [A-P0-2] Chained store_keyed_list_patch (insert -> patch -> remove) AND
//          edit_keyed_list_item_field interleaved with PatchField(KeyedList)
// =========================================================================
fn mounted_loadout_session() -> EditorSession {
    let reg = audit_registry();

    let mut base = SceneDocument::new(doc_id(10));
    let mut root = SceneEntity::new(ent(10), "Base");
    root.components.insert(
        loadout_comp(),
        loadout_record(vec![slot("a", "Sword", 10), slot("b", "Shield", 5)], 0, &[]),
    );
    base.entities.push(root);

    let mut scene = SceneDocument::new(doc_id(11));
    let mut mount = SceneEntity::new(ent(11), "Mount");
    mount.prefab = Some(PrefabInstance::new(asset(10)));
    scene.entities.push(mount);

    let mut session = open_session(scene, &reg);
    session
        .set_prefabs(BTreeMap::from([(asset(10), base)]))
        .unwrap();

    session
}

fn slot_insertions(count: usize) -> EditorCommand {
    EditorCommand::PatchField {
        entities: vec![ent(11)],
        component: loadout_comp(),
        path: ComponentFieldPath::from_fields(["slots"]),
        patch: InspectorPatch::KeyedList(KeyedListPatch {
            insert: (0..count)
                .map(|i| KeyedListInsert {
                    anchor: InsertAnchor::End,
                    value: slot(&format!("new{i}"), "Bow", 1),
                })
                .collect(),
            ..Default::default()
        }),
    }
}

fn assert_unchanged(session: &EditorSession, before: &EditorSession) {
    assert_eq!(session.document().scene(), before.document().scene());
    assert_eq!(session.preview_scene(), before.preview_scene());
    assert_eq!(session.prefab_sources(), before.prefab_sources());
    assert_eq!(session.revision(), before.revision());
    assert_eq!(session.is_dirty(), before.is_dirty());
    assert_eq!(session.history_window(10), before.history_window(10));
    assert_eq!(session.can_undo(), before.can_undo());
    assert_eq!(session.can_redo(), before.can_redo());
}

// Reopen a persisted override. Inspector edits canonicalize indices to keys on write.
fn loadout_with_override(address: &str, value: &str) -> EditorSession {
    let original = mounted_loadout_session();
    let mut scene = original.document().scene().clone();
    let mount = scene.entities[0].prefab.as_mut().unwrap();
    mount
        .overrides
        .insert(address.into(), RawRon::from_ron(value).unwrap());
    mount.override_baselines.insert(
        address.into(),
        nara_scene::authoring::OverrideBaseline {
            value: Some(RawRon::from_ron("5").unwrap()),
            removed: false,
            schema_version: ComponentSchemaVersion::ONE,
        },
    );
    open_session(scene, original.registry())
}

#[test]
fn keyed_list_reload_rejects_unmappable_index_before_absorption() {
    let address = "game.Loadout.slots[1].damage";
    let mut session = loadout_with_override(address, "33");
    let mut sources = mounted_loadout_session().prefab_sources().clone();
    session.set_prefabs(sources.clone()).unwrap();
    let before = session.snapshot_for_background().unwrap();
    sources.get_mut(&asset(10)).unwrap().entities[0]
        .components
        .insert(
            loadout_comp(),
            loadout_record(vec![slot("a", "Sword", 10)], 0, &[]),
        );
    let error = session.set_prefabs(sources).unwrap_err();
    assert!(
        matches!(error, EditorError::Prefab(nara_scene::authoring::prefab::PrefabError::Override { address: ref failed, .. }) if failed == address),
        "{error}"
    );
    assert_unchanged(&session, &before);
    assert!(session.apply(slot_insertions(1)).unwrap());
    let value = session.preview_scene().entities[0].components[&loadout_comp()]
        .value()
        .unwrap();
    assert_eq!(
        value.get("slots").unwrap().as_list().unwrap()[1].get("damage"),
        Some(&ComponentValue::U64(33))
    );
    assert!(session.undo().unwrap());
    assert_eq!(session.document().scene(), before.document().scene());
}

#[test]
fn keyed_list_invalid_child_cannot_be_absorbed_by_an_edit() {
    use nara_scene::authoring::prefab::{PrefabError, PrefabOverrideError};
    let address = r#"game.Loadout.slots[key="b"].damage"#;
    let mut session = loadout_with_override(address, r#""invalid""#);
    let before = session.snapshot_for_background().unwrap();
    let error = session
        .set_prefabs(mounted_loadout_session().prefab_sources().clone())
        .unwrap_err();
    assert!(
        matches!(error, EditorError::Prefab(PrefabError::Override { address: ref failed, source: PrefabOverrideError::Value(_), .. }) if failed == address),
        "{error}"
    );
    assert_unchanged(&session, &before);
    assert!(session.apply(slot_insertions(1)).is_err());
    assert_unchanged(&session, &before);
}

#[test]
fn keyed_list_failed_composition_preserves_child_baseline_and_both_history_directions() {
    use nara_reflect::{KeyedListPatchError, MAX_KEYED_LIST_PATCH_OPS};
    use nara_scene::authoring::prefab::PrefabOverrideError;
    let mut session = mounted_loadout_session();
    let original = session.document().scene().clone();
    let edit = InspectorModel::for_session_targets(&session, &[ent(11)])
        .edit_keyed_list_item_field(
            &loadout_comp(),
            &ComponentFieldPath::from_fields(["slots"]),
            ComponentPropertyKey::String("b".into()),
            &ComponentFieldPath::from_fields(["damage"]),
            ComponentValue::U64(33),
        )
        .unwrap();
    assert!(session.apply(edit).unwrap());
    let mount = session.document().scene().entities[0]
        .prefab
        .as_ref()
        .unwrap();
    let address = r#"game.Loadout.slots[key="b"].damage"#;
    assert!(
        mount.overrides.contains_key(address) && mount.override_baselines.contains_key(address)
    );
    assert!(session.apply(slot_insertions(1)).unwrap());
    let future = session.document().scene().clone();
    assert!(session.undo().unwrap());
    let before = session.snapshot_for_background().unwrap();
    assert!(before.can_undo() && before.can_redo() && before.is_dirty());
    // The incoming delta fits. Only composing it with the child exceeds the cap.
    let error = session
        .apply(slot_insertions(MAX_KEYED_LIST_PATCH_OPS))
        .unwrap_err();
    assert!(
        matches!(&error, EditorError::PrefabOverride(PrefabOverrideError::KeyedListPatch(_, cause))
        if matches!(**cause, KeyedListPatchError::OperationLimitExceeded { ops, limit } if ops == limit + 1 && limit == MAX_KEYED_LIST_PATCH_OPS)),
        "{error}"
    );
    assert_unchanged(&session, &before);
    assert!(session.undo().unwrap());
    assert_eq!(session.document().scene(), &original);
    assert!(session.redo().unwrap());
    assert_eq!(session.document().scene(), before.document().scene());
    assert!(session.redo().unwrap());
    assert_eq!(session.document().scene(), &future);
}

#[test]
fn keyed_list_move_then_insert_uses_the_result_order_after_parent_reload() {
    use nara_reflect::KeyedListReorder;
    let mut session = mounted_loadout_session();
    let command = |patch| EditorCommand::PatchField {
        entities: vec![ent(11)],
        component: loadout_comp(),
        path: ComponentFieldPath::from_fields(["slots"]),
        patch: InspectorPatch::KeyedList(patch),
    };
    let b = ComponentPropertyKey::String("b".into());
    session
        .apply(command(KeyedListPatch {
            reorder: vec![KeyedListReorder {
                key: b.clone(),
                anchor: InsertAnchor::Start,
            }],
            ..Default::default()
        }))
        .unwrap();
    // The stored baseline now lacks the upstream row. It cannot serve as the live base.
    let mut updated = SceneDocument::new(doc_id(10));
    let mut root = SceneEntity::new(ent(10), "Base");
    root.components.insert(
        loadout_comp(),
        loadout_record(
            vec![
                slot("a", "Sword", 10),
                slot("b", "Shield", 5),
                slot("c", "Bow", 3),
            ],
            0,
            &[],
        ),
    );
    updated.entities.push(root);
    session
        .set_prefabs(BTreeMap::from([(asset(10), updated)]))
        .unwrap();
    session
        .apply(command(KeyedListPatch {
            insert: vec![KeyedListInsert {
                value: slot("x", "Potion", 1),
                anchor: InsertAnchor::Before(b),
            }],
            ..Default::default()
        }))
        .unwrap();
    let value = session.preview_scene().entities[0].components[&loadout_comp()]
        .value()
        .unwrap();
    let ids = value
        .get("slots")
        .unwrap()
        .as_list()
        .unwrap()
        .iter()
        .map(|item| item.get("slot_id").unwrap().clone())
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        ["x", "b", "a", "c"].map(|s| ComponentValue::String(s.into()))
    );
}

#[test]
fn a_p0_2_chained_keyed_list_patches_compose_and_interleave_with_item_field_edits() {
    let mut session = mounted_loadout_session();
    // 1. Start with an item field edit (`edit_keyed_list_item_field`) on "a".damage = 33.
    let model = InspectorModel::for_session_targets(&session, &[ent(11)]);
    let item_cmd = model
        .edit_keyed_list_item_field(
            &loadout_comp(),
            &ComponentFieldPath::from_fields(["slots"]),
            ComponentPropertyKey::String("a".into()),
            &ComponentFieldPath::from_fields(["damage"]),
            ComponentValue::U64(33),
        )
        .unwrap();
    session.apply(item_cmd).unwrap();
    assert!(
        session.document().scene().entities[0]
            .prefab
            .as_ref()
            .unwrap()
            .overrides
            .contains_key("game.Loadout.slots[key=\"a\"].damage")
    );

    // 2. Interleave PatchField(KeyedList) inserting "c" -> MUST absorb "a".damage = 33 from
    //    `overrides` into `keyed_list_patches["game.Loadout.slots"]` with zero collision!
    let mut p_insert = KeyedListPatch::default();
    p_insert.insert.push(KeyedListInsert {
        anchor: InsertAnchor::End,
        value: slot("c", "Bow", 15),
    });
    session
        .apply(EditorCommand::PatchField {
            entities: vec![ent(11)],
            component: loadout_comp(),
            path: ComponentFieldPath::from_fields(["slots"]),
            patch: InspectorPatch::KeyedList(p_insert),
        })
        .unwrap();
    let inst = session.document().scene().entities[0]
        .prefab
        .as_ref()
        .unwrap();
    assert!(
        inst.overrides.is_empty(),
        "child [key=...] override must be absorbed into keyed_list_patches, remaining: {:?}",
        inst.overrides
    );
    assert!(inst.keyed_list_patches.contains_key("game.Loadout.slots"));

    // 3. Interleave `edit_keyed_list_item_field` AFTER `PatchField(KeyedList)`: edit "c".damage = 77!
    //    Must fold directly into `keyed_list_patches` instead of creating an overlapping override!
    let model2 = InspectorModel::for_session_targets(&session, &[ent(11)]);
    let item_cmd2 = model2
        .edit_keyed_list_item_field(
            &loadout_comp(),
            &ComponentFieldPath::from_fields(["slots"]),
            ComponentPropertyKey::String("c".into()),
            &ComponentFieldPath::from_fields(["damage"]),
            ComponentValue::U64(77),
        )
        .unwrap();
    session.apply(item_cmd2).unwrap();
    assert!(
        session.document().scene().entities[0]
            .prefab
            .as_ref()
            .unwrap()
            .overrides
            .is_empty()
    );

    // 4. Chain another PatchField(KeyedList) removing "b" -> MUST preserve BOTH "a".damage=33 AND "c"(damage=77)!
    let mut p_rm = KeyedListPatch::default();
    p_rm.remove.insert(ComponentPropertyKey::String("b".into()));
    session
        .apply(EditorCommand::PatchField {
            entities: vec![ent(11)],
            component: loadout_comp(),
            path: ComponentFieldPath::from_fields(["slots"]),
            patch: InspectorPatch::KeyedList(p_rm),
        })
        .unwrap();

    // 5. Chain removing freshly-inserted "c" -> cancels insert cleanly, keeping "a".damage=33 and remove("b")!
    let mut p_rm_c = KeyedListPatch::default();
    p_rm_c
        .remove
        .insert(ComponentPropertyKey::String("c".into()));
    session
        .apply(EditorCommand::PatchField {
            entities: vec![ent(11)],
            component: loadout_comp(),
            path: ComponentFieldPath::from_fields(["slots"]),
            patch: InspectorPatch::KeyedList(p_rm_c),
        })
        .unwrap();

    let final_slots = session.preview_scene().entities[0].components[&loadout_comp()]
        .value()
        .unwrap()
        .get("slots")
        .unwrap()
        .as_list()
        .unwrap();
    assert_eq!(final_slots.len(), 1);
    assert_eq!(
        final_slots[0].get("slot_id"),
        Some(&ComponentValue::String("a".into()))
    );
    assert_eq!(final_slots[0].get("damage"), Some(&ComponentValue::U64(33)));

    // 6. Whole-list overwrite clears `keyed_list_patches` cleanly!
    session
        .apply(EditorCommand::SetField {
            entities: vec![ent(11)],
            component: loadout_comp(),
            path: ComponentFieldPath::from_fields(["slots"]),
            value: ComponentValue::List(vec![slot("only", "Axe", 99)]),
        })
        .unwrap();
    assert!(
        session.document().scene().entities[0]
            .prefab
            .as_ref()
            .unwrap()
            .keyed_list_patches
            .is_empty()
    );
}

// =========================================================================
// [A-P0-4] Open PrefabVariant tab preserves variant provenance in
//          QueryPrefabProvenance (compact & detailed) AND AuthoringSpatialSnapshot
// =========================================================================
#[test]
fn a_p0_4_open_variant_document_reports_provenance_and_spatial_snapshot_chains() {
    let reg = audit_registry();
    let base_asset = asset(20);
    let var_asset = asset(21);

    let mut base = SceneDocument::new(doc_id(20));
    let mut root = SceneEntity::new(ent(20), "BaseRoot");
    root.set(&Transform::IDENTITY).unwrap();
    root.components
        .insert(stats_comp(), stats_record(100, 20, None));
    base.entities.push(root);

    let mut var_doc = SceneDocument::new(doc_id(21));
    let mut var = PrefabVariant::new(base_asset);
    var.overrides.insert(
        "game.Stats.vital.hp".into(),
        RawRon::from_ron("250").unwrap(),
    );
    var_doc.variant = Some(var);

    let mut ws = DocumentWorkspace::new();
    let base_tab = ws
        .open_prefab(base_asset, open_session(base, &reg))
        .unwrap();
    let mut var_session = open_session(var_doc, &reg);
    var_session
        .set_prefabs(ws.session(base_tab).unwrap().prefab_sources().clone())
        .unwrap();
    let var_tab = ws.open_prefab(var_asset, var_session).unwrap();

    // 1. AuthoringSpatialSnapshot on open PrefabVariant tab has variant chain & override_count!
    let snapshot = ws.session(var_tab).unwrap().authoring_snapshot();
    assert!(
        snapshot.prefab_chains.iter().any(|chain| {
            chain.iter().any(|e| {
                e.from == var_asset && e.to == base_asset && e.kind == PrefabEdgeKind::Variant
            })
        }),
        "AuthoringSpatialSnapshot missing variant chain: {:?}",
        snapshot.prefab_chains
    );
    let snap_root = snapshot.entity(ent(20)).expect("root in snapshot");
    assert!(snap_root.prefab_chain_id.is_some());
    assert_eq!(snap_root.override_count, 1);

    // 2. QueryPrefabProvenance compact (`include_field_provenance: false`)
    let compact = ws
        .query_prefab_provenance(&QueryPrefabProvenanceWire {
            document_id: var_tab,
            entity: None,
            component: None,
            include_field_provenance: false,
            cursor: 0,
            limit: Some(16),
            max_bytes: None,
        })
        .unwrap();
    assert_eq!(compact.total_entities, 1);
    assert!(compact.prefab_chains.iter().any(|chain| {
        chain.iter().any(|e| {
            e.from == var_asset && e.to == base_asset && e.kind == PrefabEdgeKindWire::Variant
        })
    }));
    assert_eq!(compact.entities[0].entity, ent(20));
    assert_eq!(compact.entities[0].override_count, 1);
    assert!(compact.entities[0].field_provenance.is_empty());

    // 3. QueryPrefabProvenance detailed (`include_field_provenance: true`)
    let detailed = ws
        .query_prefab_provenance(&QueryPrefabProvenanceWire {
            document_id: var_tab,
            entity: Some(ent(20)),
            component: Some(stats_comp().to_string()),
            include_field_provenance: true,
            cursor: 0,
            limit: Some(16),
            max_bytes: None,
        })
        .unwrap();
    assert_eq!(detailed.entities.len(), 1);
    let stats_prov = detailed.entities[0]
        .field_provenance
        .get("game.Stats")
        .expect("game.Stats provenance");
    let hp_stack = stats_prov
        .fields
        .get("vital.hp")
        .expect("vital.hp layer stack");
    assert!(hp_stack.iter().any(|c| {
        c.asset == Some(var_asset) && c.kind == PrefabEdgeKindWire::Variant && c.overridden
    }));
}

// =========================================================================
// [A-P1-10] All 6 sub-items:
//   (1) Variant parent/child override normalization
//   (2) Delegated root inside variant (`child == root` with `row.prefab.is_some()`)
//   (3) Sibling-mount generated child EntityRef rejected with PrefabReferenceScope
//   (4) RemoveComponent prunes `instance.keyed_list_patches`
//   (5) RevertPrefabOverrideToLayer restores collider geometry, copies aliases & remaps EntityRef
//   (6) Inspector persistent_source marks patched KeyedList & open PrefabVariant fields accurately
// =========================================================================
#[test]
fn a_p1_10_subitems_1_4_6_variant_normalization_remove_prunes_patches_and_inspector_sources() {
    let reg = audit_registry();
    let base_asset = asset(30);

    let mut base = SceneDocument::new(doc_id(30));
    let mut root = SceneEntity::new(ent(30), "Base");
    root.components
        .insert(stats_comp(), stats_record(100, 50, None));
    root.components.insert(
        loadout_comp(),
        loadout_record(vec![slot("a", "Sword", 10)], 0, &[]),
    );
    base.entities.push(root);

    // Sub-item (1) & (6): Open PrefabVariant normalization & Inspector persistent_source!
    let mut var_doc = SceneDocument::new(doc_id(31));
    let mut var = PrefabVariant::new(base_asset);
    let mut added = SceneEntity::new(ent(31), "Added");
    added.parent = Some(ent(30));
    added
        .components
        .insert(stats_comp(), stats_record(15, 5, None));
    var.added_children.push(added);
    var_doc.variant = Some(var);

    let mut var_session = open_session(var_doc, &reg);
    var_session
        .set_prefabs(BTreeMap::from([(base_asset, base.clone())]))
        .unwrap();

    // Write parent `vital`, then child `vital.hp`, then patch `slots` -> zero overlapping errors!
    var_session
        .apply(EditorCommand::SetField {
            entities: vec![ent(30)],
            component: stats_comp(),
            path: ComponentFieldPath::from_fields(["vital"]),
            value: ComponentValue::map([
                ("hp", ComponentValue::U64(120)),
                ("mp", ComponentValue::U64(60)),
            ]),
        })
        .unwrap();
    var_session
        .apply(EditorCommand::SetField {
            entities: vec![ent(30)],
            component: stats_comp(),
            path: ComponentFieldPath::from_fields(["vital", "hp"]),
            value: ComponentValue::U64(135),
        })
        .unwrap();
    let mut kl_patch = KeyedListPatch::default();
    kl_patch.insert.push(KeyedListInsert {
        anchor: InsertAnchor::End,
        value: slot("b", "Bow", 12),
    });
    var_session
        .apply(EditorCommand::PatchField {
            entities: vec![ent(30)],
            component: loadout_comp(),
            path: ComponentFieldPath::from_fields(["slots"]),
            patch: InspectorPatch::KeyedList(kl_patch.clone()),
        })
        .unwrap();

    // Check Inspector persistent_source on open PrefabVariant root:
    // - `vital` & `slots` -> PrefabOverride { prefab_id: base_asset }
    // - `flags` (un-overridden inherited field) -> InheritedFromPrefab { prefab_id: base_asset }
    let root_inspector = InspectorModel::for_session_targets(&var_session, &[ent(30)]);
    let loadout_entry = root_inspector
        .components
        .iter()
        .find(|c| c.id == loadout_comp())
        .unwrap();
    let slots_field = loadout_entry
        .fields
        .iter()
        .find(|f| f.schema.path() == &ComponentFieldPath::from_fields(["slots"]))
        .unwrap();
    assert_eq!(
        slots_field.state.targets[0].persistent_source,
        Some(PersistentSource::PrefabOverride {
            prefab_id: base_asset
        })
    );
    let flags_field = loadout_entry
        .fields
        .iter()
        .find(|f| f.schema.path() == &ComponentFieldPath::from_fields(["flags"]))
        .unwrap();
    assert_eq!(
        flags_field.state.targets[0].persistent_source,
        Some(PersistentSource::InheritedFromPrefab {
            prefab_id: base_asset
        })
    );
    // Added child in variant shows `Authored` (not `InheritedFromPrefab`)!
    let added_inspector = InspectorModel::for_session_targets(&var_session, &[ent(31)]);
    let added_stats = added_inspector
        .components
        .iter()
        .find(|c| c.id == stats_comp())
        .unwrap();
    assert_eq!(
        added_stats.fields[0].state.targets[0].persistent_source,
        Some(PersistentSource::Authored)
    );

    // Sub-item (4) & (6) on scene mount: patched KeyedList marks PrefabOverride, then RemoveComponent prunes it!
    let mut scene = SceneDocument::new(doc_id(32));
    let mut mount = SceneEntity::new(ent(32), "Mount");
    mount.prefab = Some(PrefabInstance::new(base_asset));
    scene.entities.push(mount);
    let mut scene_session = open_session(scene, &reg);
    scene_session
        .set_prefabs(BTreeMap::from([(base_asset, base)]))
        .unwrap();
    scene_session
        .apply(EditorCommand::PatchField {
            entities: vec![ent(32)],
            component: loadout_comp(),
            path: ComponentFieldPath::from_fields(["slots"]),
            patch: InspectorPatch::KeyedList(kl_patch),
        })
        .unwrap();
    let mount_insp = InspectorModel::for_session_targets(&scene_session, &[ent(32)]);
    let mount_slots = mount_insp
        .components
        .iter()
        .find(|c| c.id == loadout_comp())
        .unwrap()
        .fields
        .iter()
        .find(|f| f.schema.path() == &ComponentFieldPath::from_fields(["slots"]))
        .unwrap();
    assert_eq!(
        mount_slots.state.targets[0].persistent_source,
        Some(PersistentSource::PrefabOverride {
            prefab_id: base_asset
        })
    );

    scene_session
        .apply(EditorCommand::RemoveComponent {
            entities: vec![ent(32)],
            component: loadout_comp(),
        })
        .unwrap();
    let inst = scene_session.document().scene().entities[0]
        .prefab
        .as_ref()
        .unwrap();
    assert!(
        inst.keyed_list_patches.is_empty(),
        "RemoveComponent must prune instance.keyed_list_patches"
    );
    assert!(inst.override_baselines.is_empty());
}

mod layers;

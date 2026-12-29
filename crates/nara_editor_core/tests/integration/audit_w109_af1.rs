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

use super::*;
use crate::{
    ComponentFieldId, ComponentFieldSchema, ComponentSchema, ComponentSchemaVersion,
    ComponentShapeMember, ComponentTypeId,
};

fn socket_shape() -> ComponentValueShape {
    let item = ComponentValueShape::Record {
        members: vec![
            ComponentShapeMember::new(
                "slot_id",
                ComponentValueShape::scalar(ComponentValueKind::String),
            )
            .with_id(ComponentFieldId::new("slot_id")),
            ComponentShapeMember::new(
                "damage",
                ComponentValueShape::scalar(ComponentValueKind::I64),
            )
            .with_id(ComponentFieldId::new("damage")),
            ComponentShapeMember::new(
                "label",
                ComponentValueShape::scalar(ComponentValueKind::String),
            )
            .with_id(ComponentFieldId::new("label")),
        ],
    };
    ComponentValueShape::keyed_list(item, ComponentFieldId::new("slot_id"))
}

fn socket_schema() -> ComponentSchema {
    ComponentSchema::new(
        ComponentTypeId::new("test.WeaponRack"),
        "WeaponRack",
        ComponentSchemaVersion::new(1).unwrap(),
    )
    .with_fields([ComponentFieldSchema::required(
        ComponentFieldId::new("slots"),
        "Slots",
        ComponentFieldPath::from_fields(["slots"]),
        socket_shape(),
    )])
}

fn socket_item(id: &str, damage: i64, label: &str) -> ComponentValue {
    ComponentValue::Map(BTreeMap::from([
        ("slot_id".into(), ComponentValue::String(id.into())),
        ("damage".into(), ComponentValue::I64(damage)),
        ("label".into(), ComponentValue::String(label.into())),
    ]))
}

#[test]
fn key_path_segments_round_trip_unambiguously_across_string_i64_u64() {
    let path: ComponentFieldPath =
        r#"slots[key="main_hand"].items[key=42i].tags[key=42u].alt[key=-7i]"#
            .parse()
            .unwrap();
    assert_eq!(
        path.to_string(),
        r#"slots[key="main_hand"].items[key=42i].tags[key=42u].alt[key=-7i]"#
    );
    assert_eq!(
        path.segments(),
        &[
            ComponentFieldPathSegment::field("slots"),
            ComponentFieldPathSegment::key(ComponentPropertyKey::String("main_hand".into())),
            ComponentFieldPathSegment::field("items"),
            ComponentFieldPathSegment::key(ComponentPropertyKey::I64(42)),
            ComponentFieldPathSegment::field("tags"),
            ComponentFieldPathSegment::key(ComponentPropertyKey::U64(42)),
            ComponentFieldPathSegment::field("alt"),
            ComponentFieldPathSegment::key(ComponentPropertyKey::I64(-7)),
        ]
    );
    // Reject untyped integer keys `[key=42]` so I64 and U64 never collide.
    assert!("slots[key=42]".parse::<ComponentFieldPath>().is_err());
    assert!("slots[key=-1u]".parse::<ComponentFieldPath>().is_err());

    #[cfg(feature = "serde")]
    {
        let json = serde_json::to_string(&path).unwrap();
        let decoded: ComponentFieldPath = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, path);
    }
    #[cfg(feature = "postcard")]
    {
        let bytes = postcard::to_stdvec(&path).unwrap();
        let decoded: ComponentFieldPath = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(decoded, path);
    }
}

#[test]
fn schema_aware_path_resolves_and_canonicalizes_keyed_lists() {
    let schema = socket_schema();
    let mut rack = ComponentValue::Map(BTreeMap::from([(
        "slots".into(),
        ComponentValue::List(vec![
            socket_item("off_hand", 10, "Shield"),
            socket_item("main_hand", 25, "Sword"),
        ]),
    )]));

    let key_path: ComponentFieldPath = r#"slots[key="main_hand"].damage"#.parse().unwrap();
    assert!(matches!(
        rack.read_path(&key_path),
        Err(ComponentFieldPathError::KeyRequiresSchema { .. })
    ));
    assert_eq!(
        rack.read_path_with_schema(&key_path, &schema).unwrap(),
        ComponentValue::I64(25)
    );

    let idx_path: ComponentFieldPath = "slots[1].damage".parse().unwrap();
    assert_eq!(
        rack.canonicalize_path_with_schema(&idx_path, &schema)
            .unwrap(),
        key_path
    );

    rack.set_path_with_schema(&key_path, ComponentValue::I64(99), &schema)
        .unwrap();
    assert_eq!(
        rack.read_path_with_schema(&key_path, &schema).unwrap(),
        ComponentValue::I64(99)
    );
}

#[test]
fn empty_groups_are_charged_and_require_an_existing_target() {
    let mut patch = KeyedListPatch::default();
    let empty = ComponentValue::List(Vec::new());
    patch
        .patch
        .insert(ComponentPropertyKey::U64(0), BTreeMap::new());
    assert_eq!(patch.op_count(), 1);
    assert!(matches!(
        patch.validate_and_apply(&empty, &socket_shape()),
        Err(KeyedListPatchError::MissingKey {
            key: ComponentPropertyKey::U64(0)
        })
    ));
    for i in 1..=MAX_KEYED_LIST_PATCH_OPS {
        patch
            .patch
            .insert(ComponentPropertyKey::U64(i as u64), BTreeMap::new());
    }
    assert!(matches!(
        patch.validate_and_apply(&empty, &socket_shape()),
        Err(KeyedListPatchError::OperationLimitExceeded { .. })
    ));
}

#[test]
fn key_only_delete_and_reinsert_composes_as_move_and_empty_group() {
    let key = |s: &str| ComponentPropertyKey::String(s.into());
    let item = |s: &str| {
        ComponentValue::Map(BTreeMap::from([(
            "id".into(),
            ComponentValue::String(s.into()),
        )]))
    };
    let shape = ComponentValueShape::keyed_list(
        ComponentValueShape::Record {
            members: vec![
                ComponentShapeMember::new(
                    "id",
                    ComponentValueShape::scalar(ComponentValueKind::String),
                )
                .with_id(ComponentFieldId::new("id")),
            ],
        },
        ComponentFieldId::new("id"),
    );
    let base = ComponentValue::List(vec![item("A"), item("B")]);
    let remove = KeyedListPatch {
        remove: BTreeSet::from([key("A")]),
        ..Default::default()
    };
    let insert = KeyedListPatch {
        insert: vec![KeyedListInsert {
            value: item("A"),
            anchor: InsertAnchor::End,
        }],
        ..Default::default()
    };
    let intermediate = remove.validate_and_apply(&base, &shape).unwrap();
    let expected = insert.validate_and_apply(&intermediate, &shape).unwrap();
    assert_eq!(expected, ComponentValue::List(vec![item("B"), item("A")]));
    let composed = KeyedListPatch {
        reorder: vec![KeyedListReorder {
            key: key("A"),
            anchor: InsertAnchor::End,
        }],
        patch: BTreeMap::from([(key("A"), BTreeMap::new())]),
        ..Default::default()
    };
    assert_eq!(composed.op_count(), 2);
    assert_eq!(
        composed.validate_and_apply(&base, &shape).unwrap(),
        expected
    );
}

#[test]
fn insert_and_patch_accept_the_same_large_typed_list() {
    let id = ComponentFieldId::new("id");
    let scalar = ComponentValueShape::scalar(ComponentValueKind::U64);
    let shape = ComponentValueShape::keyed_list(
        ComponentValueShape::Record {
            members: vec![
                ComponentShapeMember::new("id", scalar.clone()).with_id(id.clone()),
                ComponentShapeMember::new("data", ComponentValueShape::list(scalar))
                    .with_id(ComponentFieldId::new("data")),
            ],
        },
        id,
    );
    let data = ComponentValue::List((0..17_000).map(ComponentValue::U64).collect());
    let item = |data| ComponentValue::map([("id", ComponentValue::U64(1)), ("data", data)]);
    let insert = KeyedListPatch {
        insert: vec![KeyedListInsert {
            value: item(data.clone()),
            anchor: InsertAnchor::End,
        }],
        ..Default::default()
    };
    let patch = KeyedListPatch {
        patch: BTreeMap::from([(
            ComponentPropertyKey::U64(1),
            BTreeMap::from([(ComponentFieldPath::from_fields(["data"]), data)]),
        )]),
        ..Default::default()
    };
    assert_eq!(
        insert
            .validate_and_apply(&ComponentValue::List(vec![]), &shape)
            .unwrap(),
        patch
            .validate_and_apply(
                &ComponentValue::List(vec![item(ComponentValue::List(vec![]))]),
                &shape
            )
            .unwrap()
    );
}

#[test]
fn nested_batch_resolves_children_once_and_invalidates_replaced_lists() {
    let count = MAX_KEYED_LIST_PATCH_OPS;
    let key = ComponentPropertyKey::String("parent".into());
    let item = ComponentValueShape::Record {
        members: vec![
            ComponentShapeMember::new(
                "id",
                ComponentValueShape::scalar(ComponentValueKind::String),
            )
            .with_id(ComponentFieldId::new("id")),
            ComponentShapeMember::new("children", socket_shape())
                .with_id(ComponentFieldId::new("children")),
        ],
    };
    let shape = ComponentValueShape::keyed_list(item.clone(), ComponentFieldId::new("id"));
    let children = |changed: bool| {
        ComponentValue::List(
            (0..count)
                .map(|i| {
                    socket_item(
                        &format!("s{i}"),
                        if changed { i as i64 } else { 0 },
                        "child",
                    )
                })
                .collect(),
        )
    };
    let parent = |changed| {
        ComponentValue::Map(BTreeMap::from([
            ("id".into(), ComponentValue::String("parent".into())),
            ("children".into(), children(changed)),
        ]))
    };
    let path = |i: usize| {
        format!(r#"children[key="s{i}"].damage"#)
            .parse::<ComponentFieldPath>()
            .unwrap()
    };
    let mut target = parent(false);
    let mut indexes = crate::value::NestedIndexes::default();
    for i in 0..count {
        indexes.resolve_write(&target, &path(i), &item).unwrap();
    }
    assert_eq!(indexes.builds(), 1);
    let (replacement, _) = indexes
        .resolve_write(
            &target,
            &ComponentFieldPath::from_fields(["children"]),
            &item,
        )
        .unwrap();
    target
        .set_path(
            &replacement,
            ComponentValue::List(vec![socket_item("s2", 0, "child")]),
        )
        .unwrap();
    assert_eq!(
        indexes
            .resolve_write(&target, &path(2), &item)
            .unwrap()
            .0
            .to_string(),
        "children[0].damage"
    );
    assert!(indexes.resolve_write(&target, &path(1), &item).is_err());
    let patch = KeyedListPatch {
        patch: BTreeMap::from([(
            key,
            (0..count)
                .map(|i| (path(i), ComponentValue::I64(i as i64)))
                .collect(),
        )]),
        ..Default::default()
    };
    let base = ComponentValue::List(vec![parent(false)]);
    assert_eq!(
        patch.validate_and_apply(&base, &shape).unwrap(),
        ComponentValue::List(vec![parent(true)])
    );
}

#[test]
fn indexed_batch_moves_and_updates_every_item_atomically() {
    let count = MAX_KEYED_LIST_PATCH_OPS / 2;
    let key = |i: usize| ComponentPropertyKey::String(format!("s{i:04}"));
    let original = ComponentValue::List(
        (0..count)
            .map(|i| socket_item(&format!("s{i:04}"), 0, "slot"))
            .collect(),
    );
    let base = original.clone();
    let mut patch = KeyedListPatch::default();
    for i in 0..count {
        patch.reorder.push(KeyedListReorder {
            key: key(i),
            anchor: InsertAnchor::Start,
        });
        patch.patch.insert(
            key(i),
            BTreeMap::from([(
                ComponentFieldPath::from_fields(["damage"]),
                ComponentValue::I64(i as i64),
            )]),
        );
    }
    assert_eq!(patch.op_count(), MAX_KEYED_LIST_PATCH_OPS);
    let result = patch.validate_and_apply(&base, &socket_shape()).unwrap();
    assert_eq!(
        result,
        ComponentValue::List(
            (0..count)
                .rev()
                .map(|i| socket_item(&format!("s{i:04}"), i as i64, "slot"))
                .collect()
        )
    );
    patch.patch.insert(
        key(count - 1),
        BTreeMap::from([(
            ComponentFieldPath::from_fields(["missing"]),
            ComponentValue::I64(0),
        )]),
    );
    assert!(patch.validate_and_apply(&base, &socket_shape()).is_err());
    assert_eq!(base, original);
}

#[test]
fn after_cursors_follow_insertions_but_moves_use_the_actual_anchor() {
    let key = |s: &str| ComponentPropertyKey::String(s.into());
    let list =
        |ids: &[&str]| ComponentValue::List(ids.iter().map(|s| socket_item(s, 0, s)).collect());
    let patch = KeyedListPatch {
        insert: [("x", "a"), ("z", "x"), ("y", "a")]
            .map(|(id, anchor)| KeyedListInsert {
                value: socket_item(id, 0, id),
                anchor: InsertAnchor::After(key(anchor)),
            })
            .into(),
        reorder: ["b", "c"]
            .map(|id| KeyedListReorder {
                key: key(id),
                anchor: InsertAnchor::After(key("a")),
            })
            .into(),
        ..Default::default()
    };
    assert_eq!(
        patch
            .validate_and_apply(&list(&["a", "b", "c"]), &socket_shape())
            .unwrap(),
        list(&["a", "c", "b", "x", "y", "z"])
    );
}

#[cfg(feature = "postcard")]
#[test]
fn sparse_patch_keeps_all_postcard_positions_and_the_following_field() {
    let base = ComponentValue::List(vec![socket_item("a", 1, "A")]);
    let key = ComponentPropertyKey::String("a".into());
    for patch in [
        KeyedListPatch::default(),
        KeyedListPatch {
            remove: BTreeSet::from([key.clone()]),
            ..Default::default()
        },
        KeyedListPatch {
            insert: vec![KeyedListInsert {
                anchor: InsertAnchor::Start,
                value: socket_item("b", 2, "B"),
            }],
            ..Default::default()
        },
        KeyedListPatch {
            reorder: vec![KeyedListReorder {
                key: key.clone(),
                anchor: InsertAnchor::End,
            }],
            ..Default::default()
        },
        KeyedListPatch {
            patch: BTreeMap::from([(
                key,
                BTreeMap::from([(
                    ComponentFieldPath::from_fields(["damage"]),
                    ComponentValue::I64(7),
                )]),
            )]),
            ..Default::default()
        },
    ] {
        let bytes = postcard::to_stdvec(&(&patch, 42u8)).unwrap();
        let (decoded, tail): (KeyedListPatch, u8) = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(tail, 42);
        assert_eq!(decoded, patch);
        assert_eq!(
            decoded.validate_and_apply(&base, &socket_shape()).unwrap(),
            patch.validate_and_apply(&base, &socket_shape()).unwrap()
        );
    }
}

#[cfg(feature = "serde")]
#[test]
fn human_readable_patch_keeps_empty_phases_implicit() {
    let patch = KeyedListPatch::default();
    assert_eq!(serde_json::to_string(&patch).unwrap(), "{}");
    assert_eq!(ron::from_str::<KeyedListPatch>("()").unwrap(), patch);
}

#[test]
fn keyed_list_patch_executes_phases_and_rejects_conflict_matrix() {
    let shape = socket_shape();
    let base = ComponentValue::List(vec![
        socket_item("a", 1, "A"),
        socket_item("b", 2, "B"),
        socket_item("c", 3, "C"),
    ]);

    let patch = KeyedListPatch {
        remove: BTreeSet::from([ComponentPropertyKey::String("b".into())]),
        insert: vec![
            KeyedListInsert {
                anchor: InsertAnchor::After(ComponentPropertyKey::String("a".into())),
                value: socket_item("x", 10, "X"),
            },
            KeyedListInsert {
                anchor: InsertAnchor::After(ComponentPropertyKey::String("a".into())),
                value: socket_item("y", 20, "Y"),
            },
        ],
        reorder: vec![KeyedListReorder {
            key: ComponentPropertyKey::String("c".into()),
            anchor: InsertAnchor::Start,
        }],
        patch: BTreeMap::from([(
            ComponentPropertyKey::String("x".into()),
            BTreeMap::from([(
                ComponentFieldPath::from_fields(["damage"]),
                ComponentValue::I64(77),
            )]),
        )]),
    };
    let applied = patch.validate_and_apply(&base, &shape).unwrap();
    let ComponentValue::List(items) = applied else {
        panic!("expected list");
    };
    let ids: Vec<&str> = items
        .iter()
        .map(|v| v.get("slot_id").unwrap().as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["c", "a", "x", "y"]);
    assert_eq!(items[2].get("damage"), Some(&ComponentValue::I64(77)));

    // Conflict: remove + patch same key.
    let conflict = KeyedListPatch {
        remove: BTreeSet::from([ComponentPropertyKey::String("a".into())]),
        patch: BTreeMap::from([(
            ComponentPropertyKey::String("a".into()),
            BTreeMap::from([(
                ComponentFieldPath::from_fields(["damage"]),
                ComponentValue::I64(5),
            )]),
        )]),
        ..Default::default()
    };
    assert!(matches!(
        conflict.validate_and_apply(&base, &shape),
        Err(KeyedListPatchError::ConflictingKeyOperation { .. })
    ));

    // Conflict: mutating declared key member.
    let mutate_key = KeyedListPatch {
        patch: BTreeMap::from([(
            ComponentPropertyKey::String("a".into()),
            BTreeMap::from([(
                ComponentFieldPath::from_fields(["slot_id"]),
                ComponentValue::String("renamed".into()),
            )]),
        )]),
        ..Default::default()
    };
    assert!(matches!(
        mutate_key.validate_and_apply(&base, &shape),
        Err(KeyedListPatchError::CannotMutateKeyMember { .. })
    ));

    // Conflict: reorder relative to deleted anchor.
    let deleted_anchor = KeyedListPatch {
        remove: BTreeSet::from([ComponentPropertyKey::String("a".into())]),
        reorder: vec![KeyedListReorder {
            key: ComponentPropertyKey::String("b".into()),
            anchor: InsertAnchor::After(ComponentPropertyKey::String("a".into())),
        }],
        ..Default::default()
    };
    assert!(matches!(
        deleted_anchor.validate_and_apply(&base, &shape),
        Err(KeyedListPatchError::MissingAnchor { .. })
    ));

    // Conflict: self-referencing reorder anchor.
    let self_anchor = KeyedListPatch {
        reorder: vec![KeyedListReorder {
            key: ComponentPropertyKey::String("a".into()),
            anchor: InsertAnchor::Before(ComponentPropertyKey::String("a".into())),
        }],
        ..Default::default()
    };
    assert!(matches!(
        self_anchor.validate_and_apply(&base, &shape),
        Err(KeyedListPatchError::SelfReferencingAnchor { .. })
    ));

    // Conflict: removing a key that does not exist fails explicitly with MissingKey.
    let missing_remove = KeyedListPatch {
        remove: BTreeSet::from([ComponentPropertyKey::String("ghost".into())]),
        ..Default::default()
    };
    assert!(matches!(
        missing_remove.validate_and_apply(&base, &shape),
        Err(KeyedListPatchError::MissingKey { .. })
    ));
}

#[test]
fn shape_find_path_kind_key_immutability_and_missing_leaf_patch_work() {
    let schema = socket_schema();
    let valid_key_path: ComponentFieldPath = r#"slots[key="main_hand"].damage"#.parse().unwrap();
    assert!(schema.field_at_path(&valid_key_path).is_some());
    assert_eq!(
        schema.fields()[0]
            .shape()
            .path_kind(&valid_key_path.segments()[1..])
            .unwrap(),
        Some(ComponentValueKind::I64)
    );
    // Key type mismatch (U64 on String-keyed list) must fail path_kind cleanly.
    let wrong_key_path: ComponentFieldPath = "slots[key=42u].damage".parse().unwrap();
    assert!(schema.field_at_path(&wrong_key_path).is_none());

    // set_path_with_schema / replace_path_with_schema / remove_path_with_schema must reject
    // mutating or removing the declared key member via either Key or Index segments.
    let mut rack = ComponentValue::Map(BTreeMap::from([(
        "slots".into(),
        ComponentValue::List(vec![socket_item("main_hand", 25, "Sword")]),
    )]));
    for bad in [r#"slots[key="main_hand"].slot_id"#, "slots[0].slot_id"] {
        let p: ComponentFieldPath = bad.parse().unwrap();
        assert!(matches!(
            rack.set_path_with_schema(&p, ComponentValue::String("renamed".into()), &schema),
            Err(ComponentFieldPathError::CannotMutateKeyMember { .. })
        ));
        assert!(matches!(
            rack.replace_path_with_schema(&p, ComponentValue::String("renamed".into()), &schema),
            Err(ComponentFieldPathError::CannotMutateKeyMember { .. })
        ));
        assert!(matches!(
            rack.remove_path_with_schema(&p, &schema),
            Err(ComponentFieldPathError::CannotMutateKeyMember { .. })
        ));
    }

    // KeyedListPatch Phase 4 allows inserting omitted optional/map leaves AND forbids mutating
    // nested KeyedList key members.
    let nested_item = ComponentValueShape::Record {
        members: vec![
            ComponentShapeMember::new(
                "rune_id",
                ComponentValueShape::scalar(ComponentValueKind::String),
            )
            .with_id(ComponentFieldId::new("rune_id")),
            ComponentShapeMember::new(
                "power",
                ComponentValueShape::scalar(ComponentValueKind::I64),
            )
            .with_id(ComponentFieldId::new("power")),
        ],
    };
    let outer_item = ComponentValueShape::Record {
        members: vec![
            ComponentShapeMember::new(
                "slot_id",
                ComponentValueShape::scalar(ComponentValueKind::String),
            )
            .with_id(ComponentFieldId::new("slot_id")),
            ComponentShapeMember::new(
                "tags",
                ComponentValueShape::map(ComponentValueShape::scalar(ComponentValueKind::String)),
            )
            .with_id(ComponentFieldId::new("tags")),
            ComponentShapeMember::new(
                "runes",
                ComponentValueShape::keyed_list(nested_item, ComponentFieldId::new("rune_id")),
            )
            .with_id(ComponentFieldId::new("runes")),
        ],
    };
    let outer_shape = ComponentValueShape::keyed_list(outer_item, ComponentFieldId::new("slot_id"));
    let base = ComponentValue::List(vec![ComponentValue::Map(BTreeMap::from([
        ("slot_id".into(), ComponentValue::String("main".into())),
        ("tags".into(), ComponentValue::Map(BTreeMap::new())),
        (
            "runes".into(),
            ComponentValue::List(vec![ComponentValue::Map(BTreeMap::from([
                ("rune_id".into(), ComponentValue::String("fire".into())),
                ("power".into(), ComponentValue::I64(5)),
            ]))]),
        ),
    ]))]);
    // New map key inside item succeeds.
    let add_tag = KeyedListPatch {
        patch: BTreeMap::from([(
            ComponentPropertyKey::String("main".into()),
            BTreeMap::from([(
                ComponentFieldPath::from_fields(["tags", "element"]),
                ComponentValue::String("flame".into()),
            )]),
        )]),
        ..Default::default()
    };
    let patched = add_tag.validate_and_apply(&base, &outer_shape).unwrap();
    let ComponentValue::List(items) = &patched else {
        panic!("expected list");
    };
    assert_eq!(
        items[0]
            .read_path(&ComponentFieldPath::from_fields(["tags", "element"]))
            .unwrap(),
        ComponentValue::String("flame".into())
    );
    // Nested KeyedList key-member mutation fails with CannotMutateKeyMember.
    let bad_nested = KeyedListPatch {
        patch: BTreeMap::from([(
            ComponentPropertyKey::String("main".into()),
            BTreeMap::from([(
                r#"runes[key="fire"].rune_id"#.parse().unwrap(),
                ComponentValue::String("ice".into()),
            )]),
        )]),
        ..Default::default()
    };
    assert!(matches!(
        bad_nested.validate_and_apply(&base, &outer_shape),
        Err(KeyedListPatchError::CannotMutateKeyMember { .. })
    ));
}

#[cfg(feature = "serde")]
#[test]
fn duplicate_operations_are_rejected_during_decode() {
    let key = ron::to_string(&ComponentPropertyKey::U64(7)).unwrap();
    let path = ron::to_string(&ComponentFieldPath::from_fields(["damage"])).unwrap();
    let value = ron::to_string(&ComponentValue::I64(42)).unwrap();
    for (data, message) in [
        (format!("(remove:[{key},{key}])"), "duplicate remove key"),
        (
            format!("(patch:{{{key}:{{}},{key}:{{}}}})"),
            "duplicate patch target key",
        ),
        (
            format!("(patch:{{{key}:{{{path}:{value},{path}:{value}}}}})"),
            "duplicate field path",
        ),
    ] {
        let error = ron::from_str::<KeyedListPatch>(&data).unwrap_err();
        assert!(error.to_string().contains(message), "{data}: {error}");
    }
}

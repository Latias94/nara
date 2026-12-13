use super::*;

fn action(root: &RootDraft, shape: &ComponentValueShape, name: &str) -> DraftAction {
    rows(root, shape)
        .into_iter()
        .find_map(|row| match row {
            StructuredRow::Button {
                action,
                name: current,
                ..
            } if current == name => Some(action),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing button {name}"))
}

fn input(root: &RootDraft, shape: &ComponentValueShape, label: &str) -> DraftInput {
    rows(root, shape)
        .into_iter()
        .find_map(|row| match row {
            StructuredRow::Text {
                input,
                label: current,
                ..
            } if current == label => Some(input),
            _ => None,
        })
        .unwrap_or_else(|| panic!("missing input {label}"))
}

fn press(root: &mut RootDraft, shape: &ComponentValueShape, name: &str) {
    let action = action(root, shape, name);
    apply(root, shape, None, &action).unwrap();
}

fn open(shape: &ComponentValueShape, source: Option<&ComponentValue>) -> RootDraft {
    let mut root = RootDraft::default();
    let action = action(&root, shape, "root: Edit value");
    apply(&mut root, shape, source, &action).unwrap();
    root
}

#[test]
fn dynamic_maps_stay_read_only_in_the_generic_inspector() {
    let shape = ComponentValueShape::dynamic_map();
    let source = ComponentValue::map([
        ("enabled", ComponentValue::Bool(true)),
        ("mode", ComponentValue::String("combat".into())),
    ]);
    let mut root = RootDraft::default();
    assert!(matches!(
        rows(&root, &shape).as_slice(),
        [StructuredRow::Label(_)]
    ));
    let open = DraftAction {
        path: DraftPath::default(),
        operation: StructureOperation::Open,
    };
    assert!(apply(&mut root, &shape, Some(&source), &open).is_err());
    assert_eq!(root, RootDraft::default());
    assert!(
        ValueDraft::from_value(&shape, Some(&source))
            .value(&shape)
            .is_err()
    );
    assert!(!value_draft::supported(&ComponentValueShape::optional(
        shape
    )));
}

fn last_child_id(input: &DraftInput) -> u64 {
    match input {
        DraftInput::Value(DraftPath(segments)) => match segments.last() {
            Some(PathSegment::Child { id, .. }) => *id,
            _ => panic!("child input"),
        },
        DraftInput::MapKey { child, .. } => *child,
    }
}

#[test]
fn retired_optional_identity_cannot_target_a_replacement() {
    let shape =
        ComponentValueShape::optional(ComponentValueShape::scalar(ComponentValueKind::String));
    let mut root = open(&shape, Some(&ComponentValue::String("original".to_owned())));
    let original = input(&root, &shape, "root.some");
    press(&mut root, &shape, "root: Some...");
    let retired = input(&root, &shape, "root.new");
    let retired_confirm = action(&root, &shape, "root: Use Some");
    let retired_cancel = action(&root, &shape, "root: Cancel Some");
    set_text(&mut root, &retired, "unconfirmed 原文").unwrap();
    assert!(
        root.node
            .as_ref()
            .unwrap()
            .copy_text()
            .contains("unconfirmed 原文")
    );
    press(&mut root, &shape, "root: Cancel Some");
    press(&mut root, &shape, "root: Some...");
    let replacement = input(&root, &shape, "root.new");
    assert_ne!(last_child_id(&retired), last_child_id(&replacement));
    let before = root.clone();
    assert!(set_text(&mut root, &retired, "stale text").is_err());
    assert_eq!(root, before);
    for stale in [retired_confirm, retired_cancel] {
        assert!(apply(&mut root, &shape, None, &stale).is_err());
        assert_eq!(root, before);
    }
    set_text(&mut root, &replacement, "replacement").unwrap();
    press(&mut root, &shape, "root: Use Some");
    let confirmed = input(&root, &shape, "root.some");
    assert_eq!(last_child_id(&replacement), last_child_id(&confirmed));
    assert_ne!(replacement, confirmed);
    assert_eq!(text(&root, &replacement), None);
    let before = root.clone();
    assert!(set_text(&mut root, &original, "retired original").is_err());
    assert_eq!(root, before);
    assert_eq!(text(&root, &confirmed), Some("replacement"));
    press(&mut root, &shape, "root: Set Null");
    press(&mut root, &shape, "root: Some...");
    press(&mut root, &shape, "root.new: Use empty string");
    press(&mut root, &shape, "root: Use Some");
    let before = root.clone();
    assert!(set_text(&mut root, &confirmed, "retired Some").is_err());
    assert_eq!(root, before);
    assert_eq!(
        root.node.as_ref().unwrap().value(&shape).unwrap(),
        ComponentValue::String(String::new())
    );
}

#[test]
fn unrelated_list_child_identity_survives_removal_and_pending_confirmation() {
    let shape = ComponentValueShape::list(ComponentValueShape::optional(
        ComponentValueShape::scalar(ComponentValueKind::I64),
    ));
    let source = ComponentValue::List(vec![ComponentValue::I64(1), ComponentValue::I64(2)]);
    let mut root = open(&shape, Some(&source));
    let survivor = input(&root, &shape, "root[1].some");
    let remove = action(&root, &shape, "root[0]: Remove item");
    apply(&mut root, &shape, None, &remove).unwrap();
    assert_eq!(input(&root, &shape, "root[0].some"), survivor);
    assert_eq!(text(&root, &survivor), Some("2"));
    let before = root.clone();
    assert!(apply(&mut root, &shape, None, &remove).is_err());
    assert_eq!(root, before);
    press(&mut root, &shape, "root: Add...");
    press(&mut root, &shape, "root.new: Some...");
    let new_some = input(&root, &shape, "root.new.new");
    set_text(&mut root, &new_some, "3").unwrap();
    press(&mut root, &shape, "root.new: Use Some");
    let pending_leaf = input(&root, &shape, "root.new.some");
    let pending_id = match root.node.as_ref().unwrap() {
        ValueDraft::List {
            pending: Some(child),
            ..
        } => child.id,
        _ => panic!("pending list item"),
    };
    press(&mut root, &shape, "root: Add value");
    let ValueDraft::List { items, .. } = root.node.as_ref().unwrap() else {
        panic!("list draft");
    };
    assert_eq!(items[1].id, pending_id);
    assert_eq!(
        last_child_id(&input(&root, &shape, "root[1].some")),
        last_child_id(&new_some)
    );
    assert_eq!(text(&root, &pending_leaf), None);
    assert_eq!(input(&root, &shape, "root[0].some"), survivor);
    set_text(&mut root, &survivor, "-5").unwrap();
    assert_eq!(
        root.node.as_ref().unwrap().value(&shape).unwrap(),
        ComponentValue::List(vec![ComponentValue::I64(-5), ComponentValue::I64(3)])
    );
}

#[test]
fn invalid_pending_children_and_unavailable_actions_are_rejected_atomically() {
    let scalar = ComponentValueShape::scalar(ComponentValueKind::I64);
    for (shape, begin, confirm) in [
        (
            ComponentValueShape::optional(scalar.clone()),
            "root: Some...",
            "root: Use Some",
        ),
        (
            ComponentValueShape::list(scalar.clone()),
            "root: Add...",
            "root: Add value",
        ),
        (
            ComponentValueShape::map(scalar),
            "root: Insert...",
            "root: Insert value",
        ),
    ] {
        let mut root = open(&shape, None);
        press(&mut root, &shape, begin);
        if matches!(shape, ComponentValueShape::Map { .. }) {
            let key = input(&root, &shape, "root.key");
            set_text(&mut root, &key, "key").unwrap();
        }
        let leaf = input(&root, &shape, "root.new");
        let invalid = "not an integer 数字\n+";
        set_text(&mut root, &leaf, invalid).unwrap();
        assert_eq!(text(&root, &leaf), Some(invalid));
        assert!(rows(&root, &shape).iter().any(|row| matches!(row, StructuredRow::Button { name, enabled: false, .. } if name == confirm)));
        let before = root.clone();
        let confirm_action = action(&root, &shape, confirm);
        assert_eq!(
            apply(&mut root, &shape, None, &confirm_action).unwrap_err(),
            "Expected a signed integer"
        );
        assert_eq!(root, before);
        let begin_action = action(&root, &shape, begin);
        assert!(apply(&mut root, &shape, None, &begin_action).is_err());
        assert_eq!(root, before);
        let wrong = DraftAction {
            path: DraftPath::default(),
            operation: StructureOperation::Boolean(true),
        };
        assert!(apply(&mut root, &shape, None, &wrong).is_err());
        assert_eq!(root, before);
        assert!(root.node.as_ref().unwrap().copy_text().contains(invalid));
        set_text(&mut root, &leaf, "7").unwrap();
        apply(&mut root, &shape, None, &confirm_action).unwrap();
        assert!(root.node.as_ref().unwrap().value(&shape).is_ok());
    }
}

#[test]
fn map_keys_and_leaf_text_preserve_bytes_identity_and_duplicate_rejection() {
    let shape = ComponentValueShape::map(ComponentValueShape::scalar(ComponentValueKind::I64));
    let source = ComponentValue::Map([("taken".to_owned(), ComponentValue::I64(1))].into());
    let mut root = open(&shape, Some(&source));
    let original = input(&root, &shape, "root[\"taken\"]");
    press(&mut root, &shape, "root: Insert...");
    let key_input = input(&root, &shape, "root.key");
    let leaf = input(&root, &shape, "root.new");
    assert_eq!(last_child_id(&key_input), last_child_id(&leaf));
    let empty_key = action(&root, &shape, "root: Use empty key");
    apply(&mut root, &shape, None, &empty_key).unwrap();
    assert_eq!(text(&root, &key_input), Some(""));
    let before = root.clone();
    assert!(apply(&mut root, &shape, None, &empty_key).is_err());
    assert_eq!(root, before);
    set_text(&mut root, &key_input, "taken").unwrap();
    set_text(&mut root, &leaf, "invalid 数字\n").unwrap();
    let projected = rows(&root, &shape);
    assert!(projected.iter().any(
        |row| matches!(row, StructuredRow::Label(error) if error == "This key already exists")
    ));
    assert!(projected.iter().any(
        |row| matches!(row, StructuredRow::Label(error) if error == "Expected a signed integer")
    ));
    set_text(&mut root, &leaf, "009").unwrap();
    let confirm = action(&root, &shape, "root: Insert value");
    let before = root.clone();
    assert_eq!(
        apply(&mut root, &shape, None, &confirm).unwrap_err(),
        "This key already exists"
    );
    assert_eq!(root, before);
    let key = "新[.some]\" \nkey";
    set_text(&mut root, &key_input, key).unwrap();
    assert_eq!(text(&root, &key_input), Some(key));
    apply(&mut root, &shape, None, &confirm).unwrap();
    let confirmed = input(&root, &shape, &format!("root[{key:?}]"));
    assert_eq!(last_child_id(&confirmed), last_child_id(&leaf));
    assert_eq!(text(&root, &confirmed), Some("009"));
    assert_eq!(text(&root, &original), Some("1"));
    let value = root.node.as_ref().unwrap().value(&shape).unwrap();
    assert_eq!(value.get(key), Some(&ComponentValue::I64(9)));
    assert_eq!(text(&root, &key_input), None);
    press(&mut root, &shape, "root: Insert...");
    assert_ne!(input(&root, &shape, "root.key"), key_input);
    let before = root.clone();
    assert!(set_text(&mut root, &key_input, "stale key").is_err());
    assert_eq!(root, before);
    assert!(apply(&mut root, &shape, None, &confirm).is_err());
    assert_eq!(root, before);
    press(&mut root, &shape, "root: Cancel entry");
    let invalid = "  invalid 数字\n";
    set_text(&mut root, &confirmed, invalid).unwrap();
    assert_eq!(text(&root, &confirmed), Some(invalid));
    assert!(root.node.as_ref().unwrap().value(&shape).is_err());
    assert!(root.node.as_ref().unwrap().copy_text().contains(invalid));
    assert_eq!(text(&root, &original), Some("1"));
}

#[test]
fn empty_values_and_booleans_require_explicit_actions_without_a_field_footer() {
    for (shape, name, expected) in [
        (
            ComponentValueShape::scalar(ComponentValueKind::String),
            "root: Use empty string",
            ComponentValue::String(String::new()),
        ),
        (
            ComponentValueShape::record([]),
            "root: Use empty record",
            ComponentValue::Map(Default::default()),
        ),
        (
            ComponentValueShape::list(ComponentValueShape::scalar(ComponentValueKind::String)),
            "root: Use empty list",
            ComponentValue::List(Vec::new()),
        ),
        (
            ComponentValueShape::map(ComponentValueShape::scalar(ComponentValueKind::String)),
            "root: Use empty map",
            ComponentValue::Map(Default::default()),
        ),
    ] {
        let closed = RootDraft::default();
        assert!(
            matches!(rows(&closed, &shape).as_slice(), [StructuredRow::Button { label: "Edit value", name, enabled: true, .. }] if name == "root: Edit value")
        );
        let mut root = open(&shape, None);
        assert!(root.node.as_ref().unwrap().value(&shape).is_err());
        let confirm = action(&root, &shape, name);
        apply(&mut root, &shape, None, &confirm).unwrap();
        assert_eq!(root.node.as_ref().unwrap().value(&shape).unwrap(), expected);
        let before = root.clone();
        assert!(apply(&mut root, &shape, None, &confirm).is_err());
        assert_eq!(root, before);
        assert!(!rows(&root, &shape).iter().any(|row| matches!(
            row,
            StructuredRow::Button {
                label: "Apply value" | "Cancel value" | "Discard",
                ..
            }
        )));
    }
    let shape = ComponentValueShape::scalar(ComponentValueKind::Bool);
    let mut root = open(&shape, None);
    assert!(root.node.as_ref().unwrap().value(&shape).is_err());
    for (name, expected) in [("root: true", true), ("root: false", false)] {
        press(&mut root, &shape, name);
        assert_eq!(
            root.node.as_ref().unwrap().value(&shape).unwrap(),
            ComponentValue::Bool(expected)
        );
    }
    let before = root.clone();
    let reopen = DraftAction {
        path: DraftPath::default(),
        operation: StructureOperation::Open,
    };
    assert!(
        apply(
            &mut root,
            &shape,
            Some(&ComponentValue::Bool(true)),
            &reopen
        )
        .is_err()
    );
    assert_eq!(root, before);
    let unsupported = ComponentValueShape::list(ComponentValueShape::record([]));
    let mut closed = RootDraft::default();
    assert!(apply(&mut closed, &unsupported, None, &reopen).is_err());
    assert_eq!(closed, RootDraft::default());
}

#[test]
fn colliding_display_paths_do_not_alias_record_members() {
    let scalar = ComponentValueShape::scalar(ComponentValueKind::I64);
    let shape = ComponentValueShape::record([
        ("a.b".to_owned(), scalar.clone()),
        (
            "a".to_owned(),
            ComponentValueShape::record([("b".to_owned(), scalar)]),
        ),
    ]);
    let mut root = open(&shape, None);
    let inputs: Vec<_> = rows(&root, &shape)
        .into_iter()
        .filter_map(|row| match row {
            StructuredRow::Text { input, label, .. } if label == "root.a.b" => Some(input),
            _ => None,
        })
        .collect();
    assert_eq!(inputs.len(), 2);
    assert_ne!(inputs[0], inputs[1]);
    set_text(&mut root, &inputs[0], "1").unwrap();
    set_text(&mut root, &inputs[1], "2").unwrap();
    let value = root.node.as_ref().unwrap().value(&shape).unwrap();
    assert_eq!(value.get("a.b"), Some(&ComponentValue::I64(1)));
    assert_eq!(
        value.get("a").unwrap().get("b"),
        Some(&ComponentValue::I64(2))
    );
}

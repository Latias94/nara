use ComponentValueShape as Shape;
use StructureOperation as Op;
use ValueDraft as Draft;
use nara_reflect::{ComponentValue, ComponentValueKind, ComponentValueShape};

use crate::value_draft::{self, ChildDraft, DraftKind as Kind, RootDraft, ValueDraft};

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct DraftPath(Vec<PathSegment>);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum PathSegment {
    Member(String),
    Child { id: u64, role: ChildRole },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ChildRole {
    Some,
    PendingSome,
    ListItem,
    PendingListItem,
    MapEntry,
    PendingMapEntry,
}

impl DraftPath {
    fn member(&self, name: &str) -> Self {
        let mut path = self.clone();
        path.0.push(PathSegment::Member(name.to_owned()));
        path
    }

    fn child(&self, child: &ChildDraft, role: ChildRole) -> Self {
        let mut path = self.clone();
        path.0.push(PathSegment::Child { id: child.id, role });
        path
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum DraftInput {
    Value(DraftPath),
    MapKey { parent: DraftPath, child: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DraftAction {
    pub path: DraftPath,
    pub operation: StructureOperation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StructureOperation {
    Open,
    Boolean(bool),
    EmptyString,
    EmptyRecord,
    SetNull,
    BeginSome,
    ConfirmSome,
    CancelSome,
    EmptyList,
    BeginItem,
    ConfirmItem,
    CancelItem,
    RemoveItem(u64),
    EmptyMap,
    BeginEntry,
    ConfirmEntry,
    CancelEntry,
    RemoveEntry(u64),
    EmptyKey,
}

pub enum StructuredRow {
    Label(String),
    Text {
        input: DraftInput,
        label: String,
        text: String,
    },
    Button {
        action: DraftAction,
        label: &'static str,
        name: String,
        enabled: bool,
    },
}

const READ_ONLY: &str = "This field shape is read-only in the generic Inspector";
const DUPLICATE: &str = "This key already exists";

pub fn rows(root: &RootDraft, shape: &ComponentValueShape) -> Vec<StructuredRow> {
    let mut rows = Rows::default();
    let path = DraftPath::default();
    if !value_draft::supported(shape) {
        rows.label(READ_ONLY);
    } else if let Some(node) = &root.node {
        rows.node(&path, "root", node, shape);
    } else {
        rows.button(&path, "root", Op::Open, "Edit value", true);
    }
    rows.0
}

#[derive(Default)]
struct Rows(Vec<StructuredRow>);

impl Rows {
    fn label(&mut self, label: impl Into<String>) {
        self.0.push(StructuredRow::Label(label.into()));
    }

    fn button(
        &mut self,
        path: &DraftPath,
        display: &str,
        operation: Op,
        label: &'static str,
        enabled: bool,
    ) {
        self.0.push(StructuredRow::Button {
            action: DraftAction {
                path: path.clone(),
                operation,
            },
            label,
            name: format!("{display}: {label}"),
            enabled,
        });
    }

    fn node(&mut self, path: &DraftPath, display: &str, node: &ValueDraft, shape: &Shape) {
        let kind = Kind::of(shape);
        match (node, kind) {
            (Draft::Null, Kind::Null) => self.label(format!("{display}: Null")),
            (Draft::Bool(value), Kind::Bool) => {
                self.label(display);
                self.label(value.map_or_else(|| "Choose a boolean".to_owned(), |v| v.to_string()));
                for (value, label) in [(true, "true"), (false, "false")] {
                    self.button(path, display, Op::Boolean(value), label, true);
                }
            }
            (Draft::Text { text, entered }, Kind::Text(kind)) => {
                self.0.push(StructuredRow::Text {
                    input: DraftInput::Value(path.clone()),
                    label: display.to_owned(),
                    text: text.clone(),
                });
                if !entered {
                    self.label("Enter a value before confirming");
                    if kind == ComponentValueKind::String {
                        self.button(path, display, Op::EmptyString, "Use empty string", true);
                    }
                }
            }
            (
                Draft::Record {
                    members: values,
                    confirmed,
                },
                Kind::Record(members),
            ) => {
                self.label(display);
                if !confirmed {
                    self.button(path, display, Op::EmptyRecord, "Use empty record", true);
                }
                for member in members {
                    if let Some((name, child)) =
                        values.iter().find(|(name, _)| name == &member.name)
                    {
                        self.label(name);
                        self.node(
                            &path.member(name),
                            &format!("{display}.{name}"),
                            child,
                            &member.shape,
                        );
                    }
                }
            }
            (
                Draft::Optional {
                    value,
                    pending,
                    chosen,
                },
                Kind::Optional(inner),
            ) => {
                self.label(display);
                self.label(match (value, *chosen) {
                    (Some(_), _) => "Some",
                    (None, true) => "Null",
                    (None, false) => "Choose Null or Some",
                });
                self.button(path, display, Op::SetNull, "Set Null", true);
                self.button(path, display, Op::BeginSome, "Some...", pending.is_none());
                if let Some(child) = value {
                    self.node(
                        &path.child(child, ChildRole::Some),
                        &format!("{display}.some"),
                        &child.node,
                        inner,
                    );
                }
            }
            (
                Draft::List {
                    items,
                    pending,
                    confirmed,
                },
                Kind::List(item),
            ) => {
                self.label(display);
                for (index, child) in items.iter().enumerate() {
                    self.label(format!("Item {index}"));
                    let name = format!("{display}[{index}]");
                    self.node(
                        &path.child(child, ChildRole::ListItem),
                        &name,
                        &child.node,
                        item,
                    );
                    self.button(path, &name, Op::RemoveItem(child.id), "Remove item", true);
                }
                if !confirmed {
                    self.button(path, display, Op::EmptyList, "Use empty list", true);
                }
                self.button(path, display, Op::BeginItem, "Add...", pending.is_none());
            }
            (
                Draft::Map {
                    entries,
                    pending,
                    confirmed,
                },
                Kind::Map(value),
            ) => {
                self.label(display);
                for (key, child) in entries {
                    self.label(key);
                    let name = format!("{display}[{key:?}]");
                    self.node(
                        &path.child(child, ChildRole::MapEntry),
                        &name,
                        &child.node,
                        value,
                    );
                    self.button(path, &name, Op::RemoveEntry(child.id), "Remove entry", true);
                }
                if !confirmed {
                    self.button(path, display, Op::EmptyMap, "Use empty map", true);
                }
                self.button(
                    path,
                    display,
                    Op::BeginEntry,
                    "Insert...",
                    pending.is_none(),
                );
            }
            _ => self.label("The field shape changed; cancel and reopen the draft"),
        }
        if let Some(pending) = Pending::get(node, kind) {
            self.pending(path, display, pending);
        }
    }

    fn pending(&mut self, parent: &DraftPath, display: &str, pending: Pending<'_>) {
        let path = parent.child(pending.child, pending.role);
        let (title, confirm, cancel) = match pending.role {
            ChildRole::PendingSome => (
                "Some value",
                (Op::ConfirmSome, "Use Some"),
                (Op::CancelSome, "Cancel Some"),
            ),
            ChildRole::PendingListItem => (
                "list item",
                (Op::ConfirmItem, "Add value"),
                (Op::CancelItem, "Cancel item"),
            ),
            ChildRole::PendingMapEntry => (
                "map entry",
                (Op::ConfirmEntry, "Insert value"),
                (Op::CancelEntry, "Cancel entry"),
            ),
            _ => return,
        };
        self.label(format!("New {title} (unconfirmed)"));
        if let Some((key, entered)) = pending.key {
            self.0.push(StructuredRow::Text {
                input: DraftInput::MapKey {
                    parent: parent.clone(),
                    child: pending.child.id,
                },
                label: format!("{display}.key"),
                text: key.to_owned(),
            });
            if !entered {
                self.button(&path, display, Op::EmptyKey, "Use empty key", true);
            }
        }
        self.node(
            &path,
            &format!("{display}.new"),
            &pending.child.node,
            pending.shape,
        );
        let admission = pending.validate();
        let enabled = admission.require().is_ok();
        for error in admission.errors() {
            self.label(error);
        }
        self.button(&path, display, confirm.0, confirm.1, enabled);
        self.button(&path, display, cancel.0, cancel.1, true);
    }
}

/// A borrowed child can be checked without retiring its identity or losing invalid text.
struct Pending<'a> {
    role: ChildRole,
    child: &'a ChildDraft,
    shape: &'a Shape,
    key: Option<(&'a str, bool)>,
    duplicate: bool,
}

impl<'a> Pending<'a> {
    fn get(node: &'a ValueDraft, kind: Kind<'a>) -> Option<Self> {
        let (role, child, shape, key, duplicate) = match (node, kind) {
            (ValueDraft::Optional { pending, .. }, Kind::Optional(value)) => (
                ChildRole::PendingSome,
                pending.as_deref()?,
                value,
                None,
                false,
            ),
            (ValueDraft::List { pending, .. }, Kind::List(item)) => (
                ChildRole::PendingListItem,
                pending.as_deref()?,
                item,
                None,
                false,
            ),
            (
                ValueDraft::Map {
                    entries, pending, ..
                },
                Kind::Map(value),
            ) => {
                let (key, entered, child) = pending.as_ref()?;
                (
                    ChildRole::PendingMapEntry,
                    child.as_ref(),
                    value,
                    Some((key.as_str(), *entered)),
                    entries.contains_key(key),
                )
            }
            _ => return None,
        };
        Some(Self {
            role,
            child,
            shape,
            key,
            duplicate,
        })
    }

    fn validate(&self) -> Admission {
        Admission {
            missing_key: matches!(self.key, Some((_, false))),
            invalid: self.child.node.value(self.shape).err(),
            duplicate: self.duplicate,
        }
    }
}

struct Admission {
    missing_key: bool,
    invalid: Option<String>,
    duplicate: bool,
}

impl Admission {
    fn errors(&self) -> impl Iterator<Item = &str> {
        self.invalid
            .as_deref()
            .into_iter()
            .chain(self.duplicate.then_some(DUPLICATE))
    }

    fn require(&self) -> Result<(), &str> {
        // The preview offers an explicit empty-key control and shows all other errors.
        // On confirmation a missing key takes precedence over the child and duplicate.
        if self.missing_key {
            return Err("Enter a key explicitly");
        }
        self.errors().next().map_or(Ok(()), Err)
    }
}

pub fn apply(
    root: &mut RootDraft,
    shape: &ComponentValueShape,
    source: Option<&ComponentValue>,
    action: &DraftAction,
) -> Result<(), String> {
    if !value_draft::supported(shape) {
        return Err(READ_ONLY.to_owned());
    }
    let operation = action.operation;
    let path = action.path.0.as_slice();
    if operation == Op::Open {
        if !path.is_empty() || root.node.is_some() {
            return Err(unavailable());
        }
        root.node = Some(ValueDraft::from_value(shape, source));
        return Ok(());
    }
    let (segments, target) = match operation {
        Op::ConfirmSome
        | Op::CancelSome
        | Op::ConfirmItem
        | Op::CancelItem
        | Op::ConfirmEntry
        | Op::CancelEntry
        | Op::EmptyKey => {
            let [parent @ .., PathSegment::Child { id, role }] = path else {
                return Err(unavailable());
            };
            (parent, Some((*id, *role)))
        }
        _ => (path, None),
    };
    let shape = shape_at(shape, segments).ok_or_else(unavailable)?;
    let node = node_mut(root, segments).ok_or_else(unavailable)?;
    let kind = Kind::of(shape);
    if let Some((id, role)) = target {
        let pending = Pending::get(node, kind)
            .filter(|p| p.child.id == id && p.role == role)
            .ok_or_else(unavailable)?;
        match (role, operation) {
            (ChildRole::PendingSome, Op::ConfirmSome)
            | (ChildRole::PendingListItem, Op::ConfirmItem)
            | (ChildRole::PendingMapEntry, Op::ConfirmEntry) => pending.validate().require()?,
            (ChildRole::PendingSome, Op::CancelSome)
            | (ChildRole::PendingListItem, Op::CancelItem)
            | (ChildRole::PendingMapEntry, Op::CancelEntry | Op::EmptyKey) => {}
            _ => return Err(unavailable()),
        }
    }
    let begin = |shape: &Shape| Box::new(ChildDraft::new(ValueDraft::new(shape)));
    match (node, kind, operation) {
        (Draft::Bool(value), Kind::Bool, Op::Boolean(next)) => *value = Some(next),
        (
            Draft::Text {
                entered: confirmed, ..
            },
            Kind::Text(ComponentValueKind::String),
            Op::EmptyString,
        )
        | (Draft::Record { confirmed, .. }, Kind::Record(_), Op::EmptyRecord)
        | (Draft::List { confirmed, .. }, Kind::List(_), Op::EmptyList)
        | (Draft::Map { confirmed, .. }, Kind::Map(_), Op::EmptyMap)
            if !*confirmed =>
        {
            *confirmed = true
        }
        (
            Draft::Optional {
                value,
                pending,
                chosen,
            },
            Kind::Optional(inner),
            op,
        ) => match op {
            Op::SetNull => {
                *value = None;
                *pending = None;
                *chosen = true;
            }
            Op::BeginSome if pending.is_none() => *pending = Some(begin(inner)),
            Op::ConfirmSome => {
                *value = pending.take();
                *chosen = true;
            }
            Op::CancelSome => *pending = None,
            _ => return Err(unavailable()),
        },
        (
            Draft::List {
                items,
                pending,
                confirmed,
            },
            Kind::List(item),
            op,
        ) => match op {
            Op::BeginItem if pending.is_none() => *pending = Some(begin(item)),
            Op::ConfirmItem => {
                items.push(*pending.take().ok_or_else(unavailable)?);
                *confirmed = true;
            }
            Op::CancelItem => *pending = None,
            Op::RemoveItem(id) => {
                let index = items
                    .iter()
                    .position(|child| child.id == id)
                    .ok_or_else(unavailable)?;
                items.remove(index);
            }
            _ => return Err(unavailable()),
        },
        (
            Draft::Map {
                entries,
                pending,
                confirmed,
            },
            Kind::Map(value),
            op,
        ) => match op {
            Op::BeginEntry if pending.is_none() => {
                *pending = Some((String::new(), false, begin(value)))
            }
            Op::ConfirmEntry => {
                let (key, _, child) = pending.take().ok_or_else(unavailable)?;
                entries.insert(key, *child);
                *confirmed = true;
            }
            Op::CancelEntry => *pending = None,
            Op::RemoveEntry(id) => {
                let key = entries
                    .iter()
                    .find(|(_, child)| child.id == id)
                    .map(|(key, _)| key.clone())
                    .ok_or_else(unavailable)?;
                entries.remove(&key);
            }
            Op::EmptyKey => {
                let (_, entered, _) = pending
                    .as_mut()
                    .filter(|(_, entered, _)| !*entered)
                    .ok_or_else(unavailable)?;
                *entered = true;
            }
            _ => return Err(unavailable()),
        },
        _ => return Err(unavailable()),
    }
    Ok(())
}

fn unavailable() -> String {
    "This draft action is no longer available".to_owned()
}

pub fn is_entity_reference(shape: &ComponentValueShape, input: &DraftInput) -> bool {
    matches!(input, DraftInput::Value(path)
        if shape_at(shape, &path.0) == Some(&ComponentValueShape::EntityRef))
}

fn shape_at<'a>(
    mut shape: &'a ComponentValueShape,
    segments: &[PathSegment],
) -> Option<&'a ComponentValueShape> {
    for segment in segments {
        shape = match (shape, segment) {
            (ComponentValueShape::Record { members }, PathSegment::Member(name)) => {
                &members.iter().find(|member| &member.name == name)?.shape
            }
            (
                ComponentValueShape::Optional { value },
                PathSegment::Child {
                    role: ChildRole::Some | ChildRole::PendingSome,
                    ..
                },
            ) => value,
            (
                ComponentValueShape::List { item },
                PathSegment::Child {
                    role: ChildRole::ListItem | ChildRole::PendingListItem,
                    ..
                },
            ) => item,
            (
                ComponentValueShape::Map { value },
                PathSegment::Child {
                    role: ChildRole::MapEntry | ChildRole::PendingMapEntry,
                    ..
                },
            ) => value,
            _ => return None,
        };
    }
    Some(shape)
}

// Keep role and identity checks identical for rendering and editing a draft.
macro_rules! draft_traversal {
    ($name:ident, $input:ident, $borrow:ident, $deref:ident, $iter:ident, $values:ident $(, $mut:ident)?) => {
        fn $name<'a>(root: &'a $($mut)? RootDraft, segments: &[PathSegment]) -> Option<&'a $($mut)? ValueDraft> {
            let mut node = root.node.$borrow()?;
            for segment in segments {
                let (id, role) = match segment {
                    PathSegment::Member(name) => {
                        let ValueDraft::Record { members, .. } = node else { return None };
                        node = members.$iter().find(|(member, _)| member == name).map(|(_, node)| node)?;
                        continue;
                    }
                    PathSegment::Child { id, role } => (*id, role),
                };
                let child = match (node, role) {
                    (ValueDraft::Optional { value, .. }, ChildRole::Some) => value.$deref()?,
                    (ValueDraft::Optional { pending, .. }, ChildRole::PendingSome)
                    | (ValueDraft::List { pending, .. }, ChildRole::PendingListItem) => pending.$deref()?,
                    (ValueDraft::List { items, .. }, ChildRole::ListItem) => items.$iter().find(|c| c.id == id)?,
                    (ValueDraft::Map { entries, .. }, ChildRole::MapEntry) => entries.$values().find(|c| c.id == id)?,
                    (ValueDraft::Map { pending, .. }, ChildRole::PendingMapEntry) => pending.$borrow()?.2.$borrow(),
                    _ => return None,
                };
                if child.id != id { return None; }
                node = & $($mut)? child.node;
            }
            Some(node)
        }

        fn $input<'a>(root: &'a $($mut)? RootDraft, input: &DraftInput)
            -> Option<(&'a $($mut)? String, &'a $($mut)? bool)>
        {
            match input {
                DraftInput::Value(path) => match $name(root, &path.0)? {
                    ValueDraft::Text { text, entered } => Some((text, entered)),
                    _ => None,
                },
                DraftInput::MapKey { parent, child } => match $name(root, &parent.0)? {
                    ValueDraft::Map { pending: Some((key, entered, pending)), .. }
                        if pending.id == *child => Some((key, entered)),
                    _ => None,
                },
            }
        }
    };
}

draft_traversal!(node, input_text, as_ref, as_deref, iter, values);
draft_traversal!(
    node_mut,
    input_text_mut,
    as_mut,
    as_deref_mut,
    iter_mut,
    values_mut,
    mut
);

pub fn text<'a>(root: &'a RootDraft, input: &DraftInput) -> Option<&'a str> {
    input_text(root, input).map(|(text, _)| text.as_str())
}

pub fn set_text(root: &mut RootDraft, input: &DraftInput, text: &str) -> Result<(), String> {
    let (target, entered) = input_text_mut(root, input)
        .ok_or_else(|| "This draft input is no longer available".to_owned())?;
    text.clone_into(target);
    *entered = true;
    Ok(())
}

#[test]
fn numeric_domain_failure_disables_confirmation_without_consuming_the_child() {
    use nara_reflect::ComponentNumericDomain;
    let item =
        Shape::scalar(ComponentValueKind::U64).with_numeric_domain(ComponentNumericDomain::U8);
    let error = item
        .validate_value(&ComponentValue::U64(256))
        .unwrap_err()
        .to_string();
    let child = ChildDraft::new(Draft::new(&item));
    let path = DraftPath::default().child(&child, ChildRole::PendingListItem);
    let input = DraftInput::Value(path.clone());
    let confirm = DraftAction {
        path,
        operation: Op::ConfirmItem,
    };
    let shape = Shape::list(item);
    let mut root = RootDraft {
        node: Some(Draft::List {
            items: Vec::new(),
            pending: Some(Box::new(child)),
            confirmed: false,
        }),
    };
    set_text(&mut root, &input, "256").unwrap();
    let preview = rows(&root, &shape);
    assert!(
        preview
            .iter()
            .any(|row| matches!(row, StructuredRow::Label(label) if label == &error))
    );
    assert!(preview.iter().any(|row| matches!(row, StructuredRow::Button { action, enabled: false, .. } if action == &confirm)));
    let before = root.clone();
    assert_eq!(apply(&mut root, &shape, None, &confirm), Err(error));
    assert_eq!(root, before);
    set_text(&mut root, &input, "255").unwrap();
    apply(&mut root, &shape, None, &confirm).unwrap();
    assert_eq!(
        root.node.unwrap().value(&shape).unwrap(),
        ComponentValue::List(vec![ComponentValue::U64(255)])
    );
}

#[cfg(test)]
#[path = "../tests/unit/field_draft.rs"]
mod tests;

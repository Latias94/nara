use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    error::Error,
    fmt::{self, Display, Formatter},
};

use nara_core::{
    AssetId, EntityUuid,
    source::{AssetProductRef, AssetRef},
};

use crate::{
    ComponentCodecError, ComponentFieldPath, ComponentFieldPathError, ComponentFieldPathSegment,
    ComponentValue, ComponentValueKind, ComponentValueRef,
};

use super::{
    ComponentPropertyKey, ComponentShapeErrorKind, ComponentValueShape, keyed_list_member,
    validation::shape_error,
};

/// Maximum combined operations admitted in a single [`KeyedListPatch`].
pub const MAX_KEYED_LIST_PATCH_OPS: usize = 4_096;

/// Placement anchor for inserting or reordering an element in a `KeyedList`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum InsertAnchor {
    Start,
    End,
    Before(ComponentPropertyKey),
    After(ComponentPropertyKey),
}

/// Inserts a new element into a `KeyedList` at a deterministic anchor position.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct KeyedListInsert {
    pub anchor: InsertAnchor,
    pub value: ComponentValue,
}

/// Moves an existing element in a `KeyedList` relative to another surviving key or list boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct KeyedListReorder {
    pub key: ComponentPropertyKey,
    pub anchor: InsertAnchor,
}

/// Structured, deterministic patch over a reflected `KeyedList`.
///
/// Operations validate atomically before mutating and execute in canonical phase order:
/// `remove -> insert -> reorder -> patch`. Conflicting operations (such as removing and patching
/// the same key, duplicate inserts/reorders, self-referencing or deleted anchors, or mutating the
/// declared key member) fail cleanly without modifying the target value.
#[derive(Debug, Clone, Default, PartialEq)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Deserialize),
    serde(default)
)]
pub struct KeyedListPatch {
    pub remove: BTreeSet<ComponentPropertyKey>,
    pub insert: Vec<KeyedListInsert>,
    pub reorder: Vec<KeyedListReorder>,
    pub patch: BTreeMap<ComponentPropertyKey, BTreeMap<ComponentFieldPath, ComponentValue>>,
}

#[cfg(any(feature = "serde", feature = "postcard"))]
impl serde::Serialize for KeyedListPatch {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        // Only named fields can be omitted. Postcard reads all four positions in order.
        let binary = !serializer.is_human_readable();
        let present = [
            !self.remove.is_empty(),
            !self.insert.is_empty(),
            !self.reorder.is_empty(),
            !self.patch.is_empty(),
        ]
        .map(|used| binary || used);
        let mut fields = serializer
            .serialize_struct("KeyedListPatch", present.iter().filter(|&&p| p).count())?;
        let [remove, insert, reorder, patch] = present;
        if remove {
            fields.serialize_field("remove", &self.remove)?;
        }
        if insert {
            fields.serialize_field("insert", &self.insert)?;
        }
        if reorder {
            fields.serialize_field("reorder", &self.reorder)?;
        }
        if patch {
            fields.serialize_field("patch", &self.patch)?;
        }
        fields.end()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyedListPatchError {
    NotKeyedList,
    OperationLimitExceeded {
        ops: usize,
        limit: usize,
    },
    ConflictingKeyOperation {
        key: ComponentPropertyKey,
    },
    DuplicateInsertKey {
        key: ComponentPropertyKey,
    },
    DuplicateReorderKey {
        key: ComponentPropertyKey,
    },
    InsertKeyAlreadyExists {
        key: ComponentPropertyKey,
    },
    MissingKey {
        key: ComponentPropertyKey,
    },
    MissingAnchor {
        anchor: ComponentPropertyKey,
    },
    SelfReferencingAnchor {
        key: ComponentPropertyKey,
    },
    CannotMutateKeyMember {
        key: ComponentPropertyKey,
        member: String,
    },
    EmptyPatchFieldPath {
        key: ComponentPropertyKey,
    },
    Path {
        key: ComponentPropertyKey,
        source: ComponentFieldPathError,
    },
    Validation(String),
}

impl Display for KeyedListPatchError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotKeyedList => formatter.write_str("target shape is not a KeyedList"),
            Self::OperationLimitExceeded { ops, limit } => write!(
                formatter,
                "keyed list patch contains {ops} operations, exceeding limit {limit}"
            ),
            Self::ConflictingKeyOperation { key } => write!(
                formatter,
                "keyed list patch combines removal with another operation on key {key}"
            ),
            Self::DuplicateInsertKey { key } => {
                write!(formatter, "keyed list patch inserts duplicate key {key}")
            }
            Self::DuplicateReorderKey { key } => {
                write!(
                    formatter,
                    "keyed list patch reorders key {key} more than once"
                )
            }
            Self::InsertKeyAlreadyExists { key } => write!(
                formatter,
                "keyed list patch inserts key {key}, which already exists"
            ),
            Self::MissingKey { key } => {
                write!(formatter, "keyed list patch references missing key {key}")
            }
            Self::MissingAnchor { anchor } => write!(
                formatter,
                "keyed list patch references missing or removed anchor key {anchor}"
            ),
            Self::SelfReferencingAnchor { key } => write!(
                formatter,
                "keyed list patch cannot anchor key {key} relative to itself"
            ),
            Self::CannotMutateKeyMember { key, member } => write!(
                formatter,
                "keyed list patch cannot mutate declared key member '{member}' on item {key}"
            ),
            Self::EmptyPatchFieldPath { key } => write!(
                formatter,
                "keyed list patch field path for key {key} must not be empty"
            ),
            Self::Path { key, source } => {
                write!(formatter, "keyed list patch failed on item {key}: {source}")
            }
            Self::Validation(message) => {
                write!(formatter, "keyed list patch validation failed: {message}")
            }
        }
    }
}

impl Error for KeyedListPatchError {}

// Stable node indices make every splice independent of the distance moved.
// Node zero is the boundary of a circular list. Only insertion advances cursors.
#[derive(Default)]
struct Node {
    prev: usize,
    next: usize,
    after: Option<usize>,
    value: ComponentValue,
}
struct Order {
    indices: HashMap<ComponentPropertyKey, usize>,
    nodes: Vec<Node>,
}
impl Order {
    fn with_capacity(len: usize) -> Self {
        let mut nodes = Vec::with_capacity(len + 1);
        nodes.push(Node::default());
        Self {
            indices: HashMap::with_capacity(len),
            nodes,
        }
    }
    fn index(&self, key: &ComponentPropertyKey) -> Result<usize, KeyedListPatchError> {
        self.indices
            .get(key)
            .copied()
            .ok_or_else(|| KeyedListPatchError::MissingKey { key: key.clone() })
    }
    fn place(
        &mut self,
        index: usize,
        anchor: &InsertAnchor,
        inserting: bool,
    ) -> Result<(), KeyedListPatchError> {
        let lookup = |key: &ComponentPropertyKey| {
            self.indices
                .get(key)
                .copied()
                .ok_or_else(|| KeyedListPatchError::MissingAnchor {
                    anchor: key.clone(),
                })
        };
        let prev = match anchor {
            InsertAnchor::Start => 0,
            InsertAnchor::End => self.nodes[0].prev,
            InsertAnchor::Before(key) => self.nodes[lookup(key)?].prev,
            InsertAnchor::After(key) => {
                let pos = lookup(key)?;
                if inserting {
                    self.nodes[pos].after.replace(index).unwrap_or(pos)
                } else {
                    pos
                }
            }
        };
        let next = self.nodes[prev].next;
        self.nodes[index].prev = prev;
        self.nodes[index].next = next;
        self.nodes[prev].next = index;
        self.nodes[next].prev = index;
        Ok(())
    }
    fn insert(
        &mut self,
        key: ComponentPropertyKey,
        value: ComponentValue,
        anchor: &InsertAnchor,
    ) -> Result<(), KeyedListPatchError> {
        if self.indices.contains_key(&key) {
            return Err(KeyedListPatchError::InsertKeyAlreadyExists { key });
        }
        let index = self.nodes.len();
        self.nodes.push(Node {
            value,
            ..Default::default()
        });
        self.place(index, anchor, true)?;
        self.indices.insert(key, index);
        Ok(())
    }
    fn reorder(&mut self, op: &KeyedListReorder) -> Result<(), KeyedListPatchError> {
        let index = self.index(&op.key)?;
        let Node { prev, next, .. } = self.nodes[index];
        self.nodes[prev].next = next;
        self.nodes[next].prev = prev;
        self.place(index, &op.anchor, false)
    }
    fn finish(mut self) -> ComponentValue {
        let mut values = Vec::with_capacity(self.indices.len());
        let mut index = self.nodes[0].next;
        while index != 0 {
            let node = &mut self.nodes[index];
            values.push(std::mem::take(&mut node.value));
            index = node.next;
        }
        ComponentValue::List(values)
    }
}

impl KeyedListPatch {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.remove.is_empty()
            && self.insert.is_empty()
            && self.reorder.is_empty()
            && self.patch.is_empty()
    }

    #[must_use]
    pub fn op_count(&self) -> usize {
        let patch_ops = self.patch.values().fold(0usize, |ops, fields| {
            ops.saturating_add(fields.len().max(1))
        });
        self.remove
            .len()
            .saturating_add(self.insert.len())
            .saturating_add(self.reorder.len())
            .saturating_add(patch_ops)
    }

    /// Atomically validates and applies this patch to a clone of `current`, verifying the final
    /// list against `shape` before returning.
    pub fn validate_and_apply(
        &self,
        current: &ComponentValue,
        shape: &ComponentValueShape,
    ) -> Result<ComponentValue, KeyedListPatchError> {
        let ComponentValueShape::KeyedList { item, key } = shape else {
            return Err(KeyedListPatchError::NotKeyedList);
        };
        let ops = self.op_count();
        if ops > MAX_KEYED_LIST_PATCH_OPS {
            return Err(KeyedListPatchError::OperationLimitExceeded {
                ops,
                limit: MAX_KEYED_LIST_PATCH_OPS,
            });
        }
        shape
            .validate_value(current)
            .map_err(|err| KeyedListPatchError::Validation(err.to_string()))?;
        let member = keyed_list_member(item, key)
            .map_err(|kind| KeyedListPatchError::Validation(format!("{kind:?}")))?;
        let ComponentValue::List(source_items) = current else {
            return Err(KeyedListPatchError::NotKeyedList);
        };

        // Pre-validate conflict matrix across all phases before mutating.
        let mut insert_entries = Vec::with_capacity(self.insert.len());
        let mut seen_inserts = HashSet::new();
        for ins in &self.insert {
            item.validate_value(&ins.value)
                .map_err(|err| KeyedListPatchError::Validation(err.to_string()))?;
            let ins_key = ins
                .value
                .get(&member.name)
                .and_then(|v| ComponentPropertyKey::from_value(v.into()))
                .ok_or_else(|| {
                    KeyedListPatchError::Validation(format!(
                        "inserted item is missing declared key member '{}'",
                        member.name
                    ))
                })?;
            if self.remove.contains(&ins_key) {
                return Err(KeyedListPatchError::ConflictingKeyOperation { key: ins_key });
            }
            if !seen_inserts.insert(ins_key.clone()) {
                return Err(KeyedListPatchError::DuplicateInsertKey { key: ins_key });
            }
            insert_entries.push((ins_key, ins));
        }

        let mut seen_reorders = HashSet::with_capacity(self.reorder.len());
        for reorder in &self.reorder {
            if self.remove.contains(&reorder.key) {
                return Err(KeyedListPatchError::ConflictingKeyOperation {
                    key: reorder.key.clone(),
                });
            }
            if !seen_reorders.insert(&reorder.key) {
                return Err(KeyedListPatchError::DuplicateReorderKey {
                    key: reorder.key.clone(),
                });
            }
            match &reorder.anchor {
                InsertAnchor::Before(anchor) | InsertAnchor::After(anchor)
                    if anchor == &reorder.key =>
                {
                    return Err(KeyedListPatchError::SelfReferencingAnchor {
                        key: reorder.key.clone(),
                    });
                }
                InsertAnchor::Before(anchor) | InsertAnchor::After(anchor)
                    if self.remove.contains(anchor) =>
                {
                    return Err(KeyedListPatchError::MissingAnchor {
                        anchor: anchor.clone(),
                    });
                }
                _ => {}
            }
        }

        for (target_key, field_patches) in &self.patch {
            if self.remove.contains(target_key) {
                return Err(KeyedListPatchError::ConflictingKeyOperation {
                    key: target_key.clone(),
                });
            }
            for field_path in field_patches.keys() {
                if field_path.is_empty() {
                    return Err(KeyedListPatchError::EmptyPatchFieldPath {
                        key: target_key.clone(),
                    });
                }
                if matches!(
                    field_path.segments().first(),
                    Some(ComponentFieldPathSegment::Field(name)) if name == &member.name
                ) {
                    return Err(KeyedListPatchError::CannotMutateKeyMember {
                        key: target_key.clone(),
                        member: member.name.clone(),
                    });
                }
            }
        }

        // Phase 1: Remove.
        let mut working = Order::with_capacity(source_items.len() + insert_entries.len());
        let mut removed: HashSet<_> = self.remove.iter().collect();
        for value in source_items {
            let item_key = value
                .get(&member.name)
                .and_then(|v| ComponentPropertyKey::from_value(v.into()))
                .ok_or_else(|| {
                    KeyedListPatchError::Validation(format!(
                        "existing item is missing declared key member '{}'",
                        member.name
                    ))
                })?;
            if !removed.remove(&item_key) {
                working.insert(item_key, value.clone(), &InsertAnchor::End)?;
            }
        }
        if let Some(key) = self.remove.iter().find(|key| removed.contains(*key)) {
            return Err(KeyedListPatchError::MissingKey { key: key.clone() });
        }

        for (key, ins) in insert_entries {
            working.insert(key, ins.value.clone(), &ins.anchor)?;
        }
        for reorder in &self.reorder {
            working.reorder(reorder)?;
        }
        for (target_key, field_patches) in &self.patch {
            // A key-only composition can leave an empty group. It still asserts existence.
            let index = working.index(target_key)?;
            let mut indexes = crate::value::NestedIndexes::default();
            let target_val = &mut working.nodes[index].value;
            for (field_path, replacement) in field_patches {
                let (resolved, leaf) = indexes
                    .resolve_write(target_val, field_path, item)
                    .map_err(|source| match source {
                        ComponentFieldPathError::CannotMutateKeyMember { member, .. } => {
                            KeyedListPatchError::CannotMutateKeyMember {
                                key: target_key.clone(),
                                member,
                            }
                        }
                        other => KeyedListPatchError::Path {
                            key: target_key.clone(),
                            source: other,
                        },
                    })?;
                match leaf {
                    Some(shape) => shape.validate_value(replacement),
                    None => replacement.validate(),
                }
                .map_err(|err| KeyedListPatchError::Validation(err.to_string()))?;
                target_val
                    .set_path(&resolved, replacement.clone())
                    .map_err(|source| KeyedListPatchError::Path {
                        key: target_key.clone(),
                        source,
                    })?;
            }
        }

        let result = working.finish();
        shape
            .validate_value(&result)
            .map_err(|err| KeyedListPatchError::Validation(err.to_string()))?;
        Ok(result)
    }
}

/// Adds and removes members of a reflected set. Removal takes precedence on overlap.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SetPatch {
    pub add: Vec<ComponentValue>,
    pub remove: Vec<ComponentValue>,
}

impl SetPatch {
    pub fn apply(
        &self,
        current: &ComponentValue,
        shape: &ComponentValueShape,
    ) -> Result<ComponentValue, ComponentCodecError> {
        let ComponentValueShape::Set { item } = shape else {
            return Err(ComponentCodecError::invalid_field("<root>", "a set shape"));
        };
        shape.validate_value(current)?;
        let ComponentValue::List(current) = current else {
            unreachable!()
        };
        // Work with borrowed members until overlap and removal have been resolved.
        fn entries<'a>(
            item: &ComponentValueShape,
            values: &'a [ComponentValue],
        ) -> Result<BTreeMap<SetItemKey, &'a ComponentValue>, crate::ComponentShapeError> {
            let mut entries = BTreeMap::new();
            for value in values {
                item.validate_value(value)?;
                let key = SetItemKey::new(item, value.into()).ok_or_else(|| {
                    shape_error(&[], ComponentShapeErrorKind::InvalidSetItemShape)
                })?;
                if entries.insert(key, value).is_some() {
                    return Err(shape_error(&[], ComponentShapeErrorKind::DuplicateSetItem));
                }
            }
            Ok(entries)
        }
        let mut result = entries(item, current)?;
        result.extend(entries(item, &self.add)?);
        for key in entries(item, &self.remove)?.into_keys() {
            result.remove(&key);
        }
        Ok(ComponentValue::List(
            result.into_values().cloned().collect(),
        ))
    }
}

/// Compares two sets by their declared item identity, independent of authored order.
/// Values that are equal structurally are accepted without rebuilding their keys.
pub fn same_set_members(
    item: &ComponentValueShape,
    left: &ComponentValue,
    right: &ComponentValue,
) -> bool {
    if left == right {
        return true;
    }
    let (ComponentValue::List(left), ComponentValue::List(right)) = (left, right) else {
        return false;
    };
    if left.len() != right.len() {
        return false;
    }
    let keys = |values: &[ComponentValue]| {
        values
            .iter()
            .map(|value| SetItemKey::new(item, value.into()))
            .collect::<Option<BTreeSet<_>>>()
    };
    keys(left).zip(keys(right)).is_some_and(|(a, b)| a == b)
}

/// Sets and clears bits. Clearing takes precedence on overlap.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BitmaskPatch {
    pub set: u64,
    pub clear: u64,
}

impl BitmaskPatch {
    pub fn apply(&self, current: u64, bits: u8) -> Result<u64, ComponentCodecError> {
        for value in [current, self.set, self.clear] {
            validate_mask(bits, value).map_err(|kind| shape_error(&[], kind))?;
        }
        Ok((current | self.set) & !self.clear)
    }
}

pub(crate) fn validate_mask(bits: u8, value: u64) -> Result<(), ComponentShapeErrorKind> {
    if !(1..=64).contains(&bits) {
        return Err(ComponentShapeErrorKind::InvalidBitmaskWidth(bits));
    }
    if bits < 64 && value >> bits != 0 {
        return Err(ComponentShapeErrorKind::BitmaskOutOfRange { bits, value });
    }
    Ok(())
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SetItemKey {
    Bool(bool),
    I64(i64),
    U64(u64),
    String(String),
    Entity(EntityUuid),
    AssetPath(String),
    AssetId(AssetId),
    Product(AssetProductRef),
}

impl SetItemKey {
    pub(crate) fn new(shape: &ComponentValueShape, value: ComponentValueRef<'_>) -> Option<Self> {
        if matches!(shape, ComponentValueShape::AssetProductRef { .. }) {
            return asset_product(value).map(Self::Product);
        }
        if matches!(shape, ComponentValueShape::AssetRef { .. }) {
            return Some(match crate::decode_asset_reference_value(value).ok()? {
                AssetRef::Path(path) => Self::AssetPath(path.as_str().into()),
                AssetRef::StableId(id) => Self::AssetId(id),
                AssetRef::Product(product) => Self::Product(product),
            });
        }
        match value.as_value() {
            ComponentValue::Bool(value) => Some(Self::Bool(*value)),
            ComponentValue::I64(value) => Some(Self::I64(*value)),
            ComponentValue::U64(value) => Some(Self::U64(*value)),
            ComponentValue::String(value) => Some(Self::String(value.clone())),
            ComponentValue::EntityReference(value) => Some(Self::Entity(*value)),
            ComponentValue::AssetReference(value) => Some(Self::AssetId(*value)),
            _ => None,
        }
    }

    pub(super) fn supports(shape: &ComponentValueShape) -> bool {
        matches!(
            shape,
            ComponentValueShape::Scalar {
                kind: ComponentValueKind::String
                    | ComponentValueKind::I64
                    | ComponentValueKind::U64
                    | ComponentValueKind::Bool,
                ..
            } | ComponentValueShape::EntityRef
                | ComponentValueShape::AssetRef { .. }
                | ComponentValueShape::AssetProductRef { .. }
                | ComponentValueShape::StableAssetRef { .. }
                | ComponentValueShape::Bitmask { .. }
        )
    }
}

pub(crate) fn asset_product(value: ComponentValueRef<'_>) -> Option<AssetProductRef> {
    match crate::decode_asset_reference_value(value).ok()? {
        AssetRef::StableId(id) => Some(AssetProductRef::primary(id)),
        AssetRef::Product(product) => Some(product),
        AssetRef::Path(_) => None,
    }
}

/// Returns set items in native Postcard order using the declared item shape.
pub fn sort_set_items<'a>(
    item: &ComponentValueShape,
    values: &'a [ComponentValue],
) -> Result<Vec<&'a ComponentValue>, crate::ComponentShapeError> {
    let mut ordered = values
        .iter()
        .map(|value| {
            SetItemKey::new(item, value.into())
                .map(|key| (key, value))
                .ok_or_else(|| shape_error(&[], ComponentShapeErrorKind::InvalidSetItemShape))
        })
        .collect::<Result<Vec<_>, _>>()?;
    ordered.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    Ok(ordered.into_iter().map(|(_, value)| value).collect())
}

#[cfg(test)]
mod keyed_list_tests {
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
        let valid_key_path: ComponentFieldPath =
            r#"slots[key="main_hand"].damage"#.parse().unwrap();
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
                rack.replace_path_with_schema(
                    &p,
                    ComponentValue::String("renamed".into()),
                    &schema
                ),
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
                    ComponentValueShape::map(ComponentValueShape::scalar(
                        ComponentValueKind::String,
                    )),
                )
                .with_id(ComponentFieldId::new("tags")),
                ComponentShapeMember::new(
                    "runes",
                    ComponentValueShape::keyed_list(nested_item, ComponentFieldId::new("rune_id")),
                )
                .with_id(ComponentFieldId::new("runes")),
            ],
        };
        let outer_shape =
            ComponentValueShape::keyed_list(outer_item, ComponentFieldId::new("slot_id"));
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
}

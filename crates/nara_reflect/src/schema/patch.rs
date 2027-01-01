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
pub struct KeyedListPatch {
    pub remove: BTreeSet<ComponentPropertyKey>,
    pub insert: Vec<KeyedListInsert>,
    pub reorder: Vec<KeyedListReorder>,
    pub patch: BTreeMap<ComponentPropertyKey, BTreeMap<ComponentFieldPath, ComponentValue>>,
}

#[cfg(any(feature = "serde", feature = "postcard"))]
mod wire;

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

    fn validate_anchor(
        &self,
        key: &ComponentPropertyKey,
        anchor: &InsertAnchor,
    ) -> Result<(), KeyedListPatchError> {
        if let InsertAnchor::Before(target) | InsertAnchor::After(target) = anchor {
            if target == key {
                return Err(KeyedListPatchError::SelfReferencingAnchor { key: key.clone() });
            }
            if self.remove.contains(target) {
                return Err(KeyedListPatchError::MissingAnchor {
                    anchor: target.clone(),
                });
            }
        }
        Ok(())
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
            self.validate_anchor(&ins_key, &ins.anchor)?;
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
            self.validate_anchor(&reorder.key, &reorder.anchor)?;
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
                    Some(ComponentFieldPathSegment::Field(name) | ComponentFieldPathSegment::Variant(name))
                        if name == &member.name
                ) {
                    return Err(KeyedListPatchError::CannotMutateKeyMember {
                        key: target_key.clone(),
                        member: member.name.clone(),
                    });
                }
                if !matches!(
                    field_path.segments().first(),
                    Some(ComponentFieldPathSegment::Field(_))
                ) {
                    return Err(KeyedListPatchError::Path {
                        key: target_key.clone(),
                        source: ComponentFieldPathError::ExpectedMap {
                            path: ComponentFieldPath::empty(),
                        },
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
    keys(left)
        .zip(keys(right))
        .is_some_and(|(a, b)| a.len() == left.len() && b.len() == right.len() && a == b)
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
mod tests;

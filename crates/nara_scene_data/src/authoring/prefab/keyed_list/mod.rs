use super::super::reconcile::{
    EditKind, PrefabConflictReason, PrefabOverrideOutcome, PrefabReconcileReport,
    PrefabThreeWayConflict,
};
use super::{ValueShape, nested_shape};
use nara_core::EntityUuid;
use nara_reflect::ComponentTypeId;
use nara_reflect::{
    ComponentFieldPath, ComponentFieldPathError, ComponentFieldPathSegment, ComponentPropertyKey,
    ComponentValue, ComponentValueShape, InsertAnchor, KeyedListPatch, KeyedListPatchError,
    KeyedListReorder, MAX_KEYED_LIST_PATCH_OPS, same_representation,
};
use std::collections::{HashMap, HashSet};

pub(in super::super) struct KeyedListDescriptor<'a> {
    pub list: &'a ComponentValueShape,
    pub item: &'a ComponentValueShape,
    pub members: &'a [nara_reflect::ComponentShapeMember],
    pub key: &'a nara_reflect::ComponentShapeMember,
}
impl<'a> KeyedListDescriptor<'a> {
    pub fn new(mut list: &'a ComponentValueShape) -> Option<Self> {
        while let ComponentValueShape::Optional { value } = list {
            list = value;
        }
        let ComponentValueShape::KeyedList { item, key } = list else {
            return None;
        };
        let ComponentValueShape::Record { members } = item.as_ref() else {
            return None;
        };
        let key = members.iter().find(|m| m.id.as_ref() == Some(key))?;
        Some(Self {
            list,
            item,
            members,
            key,
        })
    }
    pub fn key_of(&self, val: &ComponentValue) -> Option<ComponentPropertyKey> {
        val.get(&self.key.name)
            .and_then(|v| ComponentPropertyKey::from_value(v.into()))
    }
}

mod compose;
mod order;
mod reconcile;
pub use compose::compose_keyed_list_patches;
pub use reconcile::{KeyedListPatchReconcileItem, reconcile_keyed_list_patch};

pub(in super::super) fn emit_patch_conflicts_with_reason(
    (entity, component, list_path): (EntityUuid, &ComponentTypeId, &ComponentFieldPath),
    key_member: &str,
    item_shape: &ComponentValueShape,
    current: &HashMap<ComponentPropertyKey, &ComponentValue>,
    patch: &KeyedListPatch,
    reason: PrefabConflictReason,
    outcomes: &mut Vec<PrefabOverrideOutcome>,
) {
    let mut budget = CONFLICT_PREVIEW_BYTES;
    // Never retain an entire list per operation. Order-only conflicts carry just the key.
    let mut emit = |kind,
                    key: Option<&ComponentPropertyKey>,
                    field: Option<&ComponentFieldPath>,
                    replacement: Option<&ComponentValue>| {
        let new_base = key
            .and_then(|key| current.get(key))
            .and_then(|item| match (kind, field) {
                (EditKind::Reorder, _) => None,
                (_, Some(path)) => {
                    let resolved = item.resolve_path_with_shape(path, item_shape).ok()?;
                    preview(item.get_path(&resolved).ok()?, &mut budget)
                }
                _ => preview(item, &mut budget),
            });
        let path = key.map_or_else(
            || list_path.clone(),
            |k| append_key_path(list_path, k, field),
        );
        outcomes.push(PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
            identity: None,
            kind,
            entity,
            component: component.clone(),
            path: Some(path),
            old_base: None,
            new_base,
            override_value: replacement.and_then(|v| preview(v, &mut budget)),
            reason,
        }));
    };
    for key in &patch.remove {
        emit(EditKind::Remove, Some(key), None, None);
    }
    for ins in &patch.insert {
        let key = ins
            .value
            .get(key_member)
            .and_then(|v| ComponentPropertyKey::from_value(v.into()));
        emit(EditKind::Insert, key.as_ref(), None, Some(&ins.value));
    }
    for reorder in &patch.reorder {
        emit(EditKind::Reorder, Some(&reorder.key), None, None);
    }
    for (key, fields) in &patch.patch {
        for (field, val) in fields {
            emit(EditKind::Patch, Some(key), Some(field), Some(val));
        }
    }
}

pub(in super::super) fn index_keyed_list<'a>(
    list: &'a ComponentValue,
    key_member: &str,
) -> Option<HashMap<ComponentPropertyKey, &'a ComponentValue>> {
    let ComponentValue::List(items) = list else {
        return None;
    };
    let mut map = HashMap::with_capacity(items.len());
    for item in items {
        let key = item
            .get(key_member)
            .and_then(|v| ComponentPropertyKey::from_value(v.into()))?;
        if map.insert(key, item).is_some() {
            return None;
        }
    }
    Some(map)
}

fn ordered_keys(list: &ComponentValue, key_member: &str) -> Vec<ComponentPropertyKey> {
    let ComponentValue::List(items) = list else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            item.get(key_member)
                .and_then(|v| ComponentPropertyKey::from_value(v.into()))
        })
        .collect()
}

fn read_item_field(
    item: &ComponentValue,
    rel_path: &ComponentFieldPath,
    item_shape: &ComponentValueShape,
) -> Result<ComponentValue, PrefabConflictReason> {
    let resolved = item
        .resolve_path_with_shape(rel_path, item_shape)
        .map_err(|err| match err {
            ComponentFieldPathError::MissingField { .. }
            | ComponentFieldPathError::IndexOutOfBounds { .. }
            | ComponentFieldPathError::KeyNotFound { .. } => {
                PrefabConflictReason::FieldRemovedInBase
            }
            _ => PrefabConflictReason::IncompatibleValueShape,
        })?;
    item.read_path(&resolved).map_err(|err| match err {
        ComponentFieldPathError::MissingField { .. }
        | ComponentFieldPathError::IndexOutOfBounds { .. }
        | ComponentFieldPathError::KeyNotFound { .. } => PrefabConflictReason::FieldRemovedInBase,
        _ => PrefabConflictReason::IncompatibleValueShape,
    })
}

fn append_key_path(
    list_path: &ComponentFieldPath,
    key: &ComponentPropertyKey,
    tail: Option<&ComponentFieldPath>,
) -> ComponentFieldPath {
    let mut segments = list_path.segments().to_vec();
    segments.push(ComponentFieldPathSegment::key(key.clone()));
    if let Some(tail) = tail {
        segments.extend(tail.segments().iter().cloned());
    }
    ComponentFieldPath::new(segments)
}

// Validate the parts of the patch contract that do not depend on list membership.
pub(super) fn validate_structure(
    patch: &KeyedListPatch,
    shape: &ComponentValueShape,
) -> Result<(), KeyedListPatchError> {
    use KeyedListPatchError as Error;
    let descriptor = KeyedListDescriptor::new(shape).ok_or(Error::NotKeyedList)?;
    let member = descriptor.key.name.as_str();
    let ops = patch.op_count().max(patch.patch.len());
    if ops > MAX_KEYED_LIST_PATCH_OPS {
        return Err(Error::OperationLimitExceeded {
            ops,
            limit: MAX_KEYED_LIST_PATCH_OPS,
        });
    }
    let check_key = |key: &ComponentPropertyKey| {
        if patch.remove.contains(key) {
            Err(Error::ConflictingKeyOperation { key: key.clone() })
        } else {
            Ok(())
        }
    };
    let check_anchor = |key: &ComponentPropertyKey, anchor: &InsertAnchor| {
        check_key(key)?;
        if let InsertAnchor::Before(k) | InsertAnchor::After(k) = anchor {
            if key == k {
                return Err(Error::SelfReferencingAnchor { key: key.clone() });
            }
            if patch.remove.contains(k) {
                return Err(Error::MissingAnchor { anchor: k.clone() });
            }
        }
        Ok(())
    };
    let mut inserted = HashSet::new();
    for ins in &patch.insert {
        descriptor
            .item
            .validate_value(&ins.value)
            .map_err(|e| Error::Validation(e.to_string()))?;
        let key = descriptor
            .key_of(&ins.value)
            .ok_or_else(|| Error::Validation(format!("missing key {member}")))?;
        check_anchor(&key, &ins.anchor)?;
        if !inserted.insert(key.clone()) {
            return Err(Error::DuplicateInsertKey { key });
        }
    }
    let mut moved = HashSet::new();
    for r in &patch.reorder {
        check_anchor(&r.key, &r.anchor)?;
        if !moved.insert(&r.key) {
            return Err(Error::DuplicateReorderKey { key: r.key.clone() });
        }
    }
    for (key, fields) in &patch.patch {
        check_key(key)?;
        for (path, value) in fields {
            if path.is_empty() {
                return Err(Error::EmptyPatchFieldPath { key: key.clone() });
            }
            if matches!(path.segments().first(),Some(ComponentFieldPathSegment::Field(name)) if name == member)
            {
                return Err(Error::CannotMutateKeyMember {
                    key: key.clone(),
                    member: member.into(),
                });
            }
            match nested_shape(descriptor.item, path.segments()) {
                Some(ValueShape::Declared(shape)) => shape
                    .validate_value(value)
                    .map_err(|e| Error::Validation(e.to_string()))?,
                Some(ValueShape::Dynamic) => value
                    .validate()
                    .map_err(|e| Error::Validation(e.to_string()))?,
                None => return Err(Error::Validation(format!("unknown item field {path}"))),
            }
        }
    }
    Ok(())
}

const CONFLICT_PREVIEW_BYTES: usize = 4 * 1024 * 1024;

// Conflict previews are optional. Charge nested allocations before cloning any value.
fn preview(value: &ComponentValue, budget: &mut usize) -> Option<ComponentValue> {
    *budget = budget.checked_sub(value.retained_bytes())?;
    Some(value.clone())
}

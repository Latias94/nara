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

/// The base precedes both edits. A supplied result follows both edits in the same namespace.
/// Without either snapshot only order-independent transformations are legal.
pub fn compose_keyed_list_patches(
    first: &KeyedListPatch,
    second: &KeyedListPatch,
    list_shape: &ComponentValueShape,
    base: Option<&ComponentValue>,
    resulting_list: Option<&ComponentValue>,
) -> Result<KeyedListPatch, KeyedListPatchError> {
    let mut unwrapped = list_shape;
    while let ComponentValueShape::Optional { value } = unwrapped {
        unwrapped = value;
    }
    let ComponentValueShape::KeyedList { item, key } = unwrapped else {
        return Err(KeyedListPatchError::NotKeyedList);
    };
    let ComponentValueShape::Record { members } = item.as_ref() else {
        return Err(KeyedListPatchError::NotKeyedList);
    };
    let key_member = members
        .iter()
        .find(|m| m.id.as_ref() == Some(key))
        .ok_or(KeyedListPatchError::NotKeyedList)?;
    let key_of = |val: &ComponentValue| {
        val.get(&key_member.name)
            .and_then(|v| ComponentPropertyKey::from_value(v.into()))
    };

    let mut merged = first.clone();

    let sequential = base
        .map(|base| {
            let intermediate = first.validate_and_apply(base, unwrapped)?;
            second.validate_and_apply(&intermediate, unwrapped)
        })
        .transpose()?;
    if let (Some(expected), Some(actual)) = (&sequential, resulting_list)
        && !same_representation(expected, actual)
    {
        return Err(KeyedListPatchError::Validation(
            "inconsistent composition snapshots".into(),
        ));
    }
    let target = sequential.as_ref().or(resulting_list);
    let need_context =
        || KeyedListPatchError::Validation("composition requires a base or resulting list".into());
    for key in &second.remove {
        if let Some(pos) = merged
            .insert
            .iter()
            .position(|i| key_of(&i.value).as_ref() == Some(key))
        {
            // A removed insertion may have advanced an After cursor still used by
            // surviving inserts, even when no explicit anchor refers to its key.
            if target.is_none()
                && let InsertAnchor::After(anchor) = &merged.insert[pos].anchor
                && merged.insert[pos + 1..]
                    .iter()
                    .any(|i| matches!(&i.anchor,InsertAnchor::After(k) if k==anchor))
            {
                return Err(need_context());
            }
            merged.insert.remove(pos);
        } else {
            merged.remove.insert(key.clone());
        }
        merged.reorder.retain(|r| &r.key != key);
        merged.patch.remove(key);
    }
    // Apply `second.insert`.
    for ins in &second.insert {
        let Some(ins_key) = key_of(&ins.value) else {
            return Err(KeyedListPatchError::Validation(format!(
                "inserted item is missing declared key member '{}'",
                key_member.name
            )));
        };
        if merged.remove.remove(&ins_key) {
            if target.is_none() {
                return Err(need_context());
            }
            // Re-inserting a previously removed base key becomes a reorder + full non-key field
            // replacement so `remove` and `insert` never collide on the same key.
            merged.reorder.retain(|r| r.key != ins_key);
            merged.reorder.push(KeyedListReorder {
                key: ins_key.clone(),
                anchor: ins.anchor.clone(),
            });
            let fields = merged.patch.entry(ins_key).or_default();
            fields.clear();
            for member in members {
                if member.name == key_member.name {
                    continue;
                }
                let field_path = ComponentFieldPath::from_fields([member.name.as_str()]);
                if let Some(val) = ins.value.get(&member.name) {
                    fields.insert(field_path, val.clone());
                } else if matches!(member.shape, ComponentValueShape::Optional { .. }) {
                    fields.insert(field_path, ComponentValue::Null);
                }
            }
        } else {
            if merged
                .insert
                .iter()
                .any(|existing| key_of(&existing.value).as_ref() == Some(&ins_key))
            {
                return Err(KeyedListPatchError::InsertKeyAlreadyExists { key: ins_key });
            }
            merged.insert.push(ins.clone());
        }
    }

    let mut final_items = HashMap::new();
    if let Some(result) = target {
        unwrapped
            .validate_value(result)
            .map_err(|e| KeyedListPatchError::Validation(e.to_string()))?;
        let ComponentValue::List(items) = result else {
            return Err(KeyedListPatchError::NotKeyedList);
        };
        let mut moved: HashSet<_> = merged
            .reorder
            .drain(..)
            .map(|r| r.key)
            .chain(second.reorder.iter().map(|r| r.key.clone()))
            .collect();
        let mut inserted = HashMap::new();
        for ins in merged.insert.drain(..) {
            inserted.insert(key_of(&ins.value).ok_or_else(need_context)?, ins);
        }
        // Untouched keys form an ordered subsequence. Insert relative to that subsequence,
        // then place each moved survivor behind its final predecessor, left to right.
        let mut predecessor = InsertAnchor::Start;
        let mut stable = InsertAnchor::Start;
        for item in items {
            let key = key_of(item).ok_or_else(need_context)?;
            if second.patch.contains_key(&key) {
                final_items.insert(key.clone(), item);
            }
            if let Some(mut ins) = inserted.remove(&key) {
                moved.remove(&key);
                ins.anchor = stable;
                merged.insert.push(ins);
                stable = InsertAnchor::After(key.clone());
            } else if moved.remove(&key) {
                merged.reorder.push(KeyedListReorder {
                    key: key.clone(),
                    anchor: predecessor,
                });
            } else {
                stable = InsertAnchor::After(key.clone());
            }
            predecessor = InsertAnchor::After(key);
        }
        if !inserted.is_empty() || !moved.is_empty() {
            return Err(need_context());
        }
    } else {
        let lost_anchor = |anchor: &InsertAnchor| {
            matches!(anchor,
            InsertAnchor::Before(k) | InsertAnchor::After(k) if second.remove.contains(k))
        };
        if merged.insert.iter().any(|i| lost_anchor(&i.anchor))
            || merged.reorder.iter().any(|r| lost_anchor(&r.anchor))
        {
            return Err(need_context());
        }
        // Insert cursors reset across patch boundaries. Append new rows temporarily and
        // move them into place after the earlier reorders.
        if !first.reorder.is_empty() || !first.insert.is_empty() {
            let mut cursors = HashMap::new();
            let start = merged.insert.len() - second.insert.len();
            for ins in &mut merged.insert[start..] {
                let key = key_of(&ins.value).ok_or_else(need_context)?;
                let mut anchor = std::mem::replace(&mut ins.anchor, InsertAnchor::End);
                if let InsertAnchor::After(k) = &mut anchor
                    && let Some(prev) = cursors.insert(k.clone(), key.clone())
                {
                    *k = prev;
                }
                merged.reorder.push(KeyedListReorder { key, anchor });
            }
        }
        let moved: HashSet<_> = merged.reorder.iter().map(|r| &r.key).collect();
        if second.reorder.iter().any(|r| moved.contains(&r.key)) {
            return Err(need_context());
        }
        merged.reorder.extend_from_slice(&second.reorder);
    }
    // Apply `second.patch`.
    for (target_key, fields) in &second.patch {
        if merged.remove.contains(target_key) {
            return Err(KeyedListPatchError::MissingKey {
                key: target_key.clone(),
            });
        }
        if !merged.patch.contains_key(target_key)
            && let Some(ins) = merged
                .insert
                .iter_mut()
                .find(|ins| key_of(&ins.value).as_ref() == Some(target_key))
        {
            for (rel_path, replacement) in fields {
                if rel_path.is_empty() {
                    return Err(KeyedListPatchError::EmptyPatchFieldPath {
                        key: target_key.clone(),
                    });
                }
                let resolved = ins
                    .value
                    .resolve_set_path_with_shape(rel_path, item)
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
                ins.value
                    .set_path(&resolved, replacement.clone())
                    .map_err(|source| KeyedListPatchError::Path {
                        key: target_key.clone(),
                        source,
                    })?;
            }
            continue;
        }
        let target_fields = merged.patch.entry(target_key.clone()).or_default();
        for (rel_path, replacement) in fields {
            // A sorted field map cannot preserve the order of writes through index/key
            // aliases. Materialize just their common subtree from the sequential result.
            if let Some(prefix) = target_fields
                .keys()
                .find_map(|prior| alias_prefix(prior, rel_path))
            {
                let result = final_items.get(target_key).ok_or_else(need_context)?;
                let subtree = read_item_field(result, &prefix, item).map_err(|_| need_context())?;
                target_fields.retain(|p, _| !p.segments().starts_with(prefix.segments()));
                target_fields.insert(prefix, subtree);
                continue;
            }
            if rel_path.is_empty() {
                return Err(KeyedListPatchError::EmptyPatchFieldPath {
                    key: target_key.clone(),
                });
            }
            if matches!(
                rel_path.segments().first(),
                Some(ComponentFieldPathSegment::Field(name)) if name == &key_member.name
            ) {
                return Err(KeyedListPatchError::CannotMutateKeyMember {
                    key: target_key.clone(),
                    member: key_member.name.clone(),
                });
            }
            // Fold into an existing ancestor patch if present.
            let ancestor = target_fields.keys().find_map(|existing| {
                let rest = rel_path.segments().strip_prefix(existing.segments())?;
                (!rest.is_empty()).then(|| (existing.clone(), rest.to_vec()))
            });
            if let Some((parent_path, rest)) = ancestor {
                if let Some(parent_val) = target_fields.get_mut(&parent_path) {
                    let rest_path = ComponentFieldPath::new(rest);
                    if let Some(ValueShape::Declared(parent_shape)) =
                        nested_shape(item, parent_path.segments())
                    {
                        let resolved = parent_val
                            .resolve_set_path_with_shape(&rest_path, &parent_shape)
                            .map_err(|source| KeyedListPatchError::Path {
                                key: target_key.clone(),
                                source,
                            })?;
                        parent_val
                            .set_path(&resolved, replacement.clone())
                            .map_err(|source| KeyedListPatchError::Path {
                                key: target_key.clone(),
                                source,
                            })?;
                    } else {
                        parent_val
                            .set_path(&rest_path, replacement.clone())
                            .map_err(|source| KeyedListPatchError::Path {
                                key: target_key.clone(),
                                source,
                            })?;
                    }
                }
                continue;
            }
            // Remove any strict descendants shadowed by this wider path.
            let descendants: Vec<ComponentFieldPath> = target_fields
                .keys()
                .filter(|existing| existing.segments().starts_with(rel_path.segments()))
                .cloned()
                .collect();
            for desc in descendants {
                target_fields.remove(&desc);
            }
            target_fields.insert(rel_path.clone(), replacement.clone());
        }
    }

    let ops = merged.op_count();
    if ops > MAX_KEYED_LIST_PATCH_OPS {
        return Err(KeyedListPatchError::OperationLimitExceeded {
            ops,
            limit: MAX_KEYED_LIST_PATCH_OPS,
        });
    }

    if let (Some(base), Some(expected)) = (base, target) {
        let replay = merged.validate_and_apply(base, unwrapped)?;
        if !same_representation(&replay, expected) {
            return Err(KeyedListPatchError::Validation(
                "composed patch differs from sequential replay".into(),
            ));
        }
    }
    Ok(merged)
}

fn alias_prefix(a: &ComponentFieldPath, b: &ComponentFieldPath) -> Option<ComponentFieldPath> {
    use ComponentFieldPathSegment::{Index, Key};
    let (i, (left, right)) = a
        .segments()
        .iter()
        .zip(b.segments())
        .enumerate()
        .find(|(_, (a, b))| a != b)?;
    matches!((left, right), (Index(_), Key(_)) | (Key(_), Index(_)))
        .then(|| ComponentFieldPath::new(a.segments()[..i].iter().cloned()))
}

// A linked order indexed by key keeps adjacency tests and moves constant-time, without
// copying payloads. Sentinel slot 0 joins the tail to the head, also for the empty list.
#[derive(Default)]
struct WorkingOrder {
    slots: HashMap<ComponentPropertyKey, usize>,
    links: Vec<(usize, usize)>,
    after: HashMap<ComponentPropertyKey, usize>,
}

impl WorkingOrder {
    fn new(keys: impl Iterator<Item = ComponentPropertyKey>) -> Self {
        let mut order = Self {
            links: vec![(0, 0)],
            ..Self::default()
        };
        for key in keys {
            order.insert(key, &InsertAnchor::End);
        }
        order
    }
    fn before(&self, anchor: &InsertAnchor) -> usize {
        match anchor {
            InsertAnchor::Start => self.links[0].1,
            InsertAnchor::End => 0,
            InsertAnchor::Before(k) => self.slots[k],
            InsertAnchor::After(k) => self.links[self.slots[k]].1,
        }
    }
    fn link(&mut self, slot: usize, right: usize) {
        let left = self.links[right].0;
        self.links[slot] = (left, right);
        self.links[left].1 = slot;
        self.links[right].0 = slot;
    }
    fn insert(&mut self, key: ComponentPropertyKey, anchor: &InsertAnchor) {
        let slot = self.links.len();
        let mut right = self.before(anchor);
        if let InsertAnchor::After(k) = anchor
            && let Some(prev) = self.after.insert(k.clone(), slot)
        {
            right = self.links[prev].1;
        }
        self.slots.insert(key, slot);
        self.links.push((0, 0));
        self.link(slot, right);
    }
    fn move_key(&mut self, key: &ComponentPropertyKey, anchor: &InsertAnchor) -> bool {
        let slot = self.slots[key];
        let right = self.before(anchor);
        let (prev, next) = self.links[slot];
        if right == slot || right == next {
            return false;
        }
        self.links[prev].1 = next;
        self.links[next].0 = prev;
        self.link(slot, right);
        true
    }
}
/// Result of per-key 3-way reconciliation of one [`KeyedListPatch`].
#[derive(Debug, Clone, PartialEq)]
pub struct KeyedListPatchReconcileItem {
    pub report: PrefabReconcileReport,
    pub merged_patch: KeyedListPatch,
}

/// Reconciles one [`KeyedListPatch`] per-key against `(old_list, new_list)`.
///
/// Upstream insertions at index 0 and sibling-field edits (e.g., `.name`) merge cleanly with
/// downstream patches on other fields of the same key (e.g., `.damage`) with ZERO conflict and
/// ZERO index drift. Missing `old_list` emits explicit [`PrefabConflictReason::UnknownBase`].
#[must_use]
pub fn reconcile_keyed_list_patch(
    entity: EntityUuid,
    component: &ComponentTypeId,
    list_path: &ComponentFieldPath,
    list_shape: &ComponentValueShape,
    old_list: Option<&ComponentValue>,
    new_list: &ComponentValue,
    patch: &KeyedListPatch,
) -> KeyedListPatchReconcileItem {
    let mut outcomes = Vec::new();
    let mut merged = KeyedListPatch::default();

    let incompatible = || KeyedListPatchReconcileItem {
        report: PrefabReconcileReport {
            outcomes: vec![PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::List,
                entity,
                component: component.clone(),
                path: Some(list_path.clone()),
                old_base: old_list.cloned(),
                new_base: Some(new_list.clone()),
                override_value: None,
                reason: PrefabConflictReason::IncompatibleValueShape,
            })],
        },
        merged_patch: patch.clone(),
    };
    let ComponentValueShape::KeyedList { item, .. } = list_shape else {
        return incompatible();
    };
    let item_shape = item.as_ref();
    let Some(key_member) = extract_key_member(list_shape) else {
        return incompatible();
    };
    let Some(new_by_key) = index_keyed_list(new_list, key_member) else {
        return incompatible();
    };

    let Some((old_val, old_by_key)) =
        old_list.and_then(|list| Some((list, index_keyed_list(list, key_member)?)))
    else {
        emit_patch_conflicts_with_reason(
            entity,
            component,
            list_path,
            key_member,
            item_shape,
            &new_by_key,
            patch,
            PrefabConflictReason::UnknownBase,
            &mut outcomes,
        );
        return KeyedListPatchReconcileItem {
            report: PrefabReconcileReport { outcomes },
            merged_patch: patch.clone(),
        };
    };
    let old_order: Vec<ComponentPropertyKey> = ordered_keys(old_val, key_member);
    let new_order: Vec<ComponentPropertyKey> = ordered_keys(new_list, key_member);

    let shared_positions = |keys: &[ComponentPropertyKey], other: &HashMap<_, _>| {
        keys.iter()
            .filter(|k| other.contains_key(*k))
            .enumerate()
            .map(|(i, k)| (k.clone(), i))
            .collect::<HashMap<_, _>>()
    };
    let old_positions = shared_positions(&old_order, &new_by_key);
    let new_positions = shared_positions(&new_order, &old_by_key);
    // 1. Reconcile removals.
    for key in &patch.remove {
        let key_path = append_key_path(list_path, key, None);
        match (old_by_key.get(key).copied(), new_by_key.get(key).copied()) {
            (_, None) => {
                outcomes.push(PrefabOverrideOutcome::RedundantWithNewBase {
                    entity,
                    component: component.clone(),
                    path: Some(key_path),
                });
            }
            (Some(old_item), Some(new_item)) if same_representation(old_item, new_item) => {
                merged.remove.insert(key.clone());
                outcomes.push(PrefabOverrideOutcome::Preserved {
                    entity,
                    component: component.clone(),
                    path: Some(key_path),
                    relocated_parent: None,
                });
            }
            (old_item, Some(new_item)) => {
                merged.remove.insert(key.clone());
                outcomes.push(PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                    identity: None,
                    kind: EditKind::Remove,
                    entity,
                    component: component.clone(),
                    path: Some(key_path),
                    old_base: old_item.cloned(),
                    new_base: Some(new_item.clone()),
                    override_value: None,
                    reason: PrefabConflictReason::BaseAndOverrideBothModified,
                }));
            }
        }
    }

    let mut order = WorkingOrder::new(new_order.into_iter().filter(|k| !merged.remove.contains(k)));
    // 2. Reconcile insertions.
    let mut inserted_keys = HashMap::new();
    for ins in &patch.insert {
        let Some(ins_key) = ins
            .value
            .get(key_member)
            .and_then(|v| ComponentPropertyKey::from_value(v.into()))
        else {
            outcomes.push(PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::Insert,
                entity,
                component: component.clone(),
                path: Some(list_path.clone()),
                old_base: None,
                new_base: None,
                override_value: Some(ins.value.clone()),
                reason: PrefabConflictReason::IncompatibleValueShape,
            }));
            continue;
        };
        let key_path = append_key_path(list_path, &ins_key, None);
        if let Some(&existing) = new_by_key.get(&ins_key) {
            if same_representation(existing, &ins.value) {
                outcomes.push(PrefabOverrideOutcome::RedundantWithNewBase {
                    entity,
                    component: component.clone(),
                    path: Some(key_path),
                });
            } else {
                merged.insert.push(ins.clone());
                outcomes.push(PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                    identity: None,
                    kind: EditKind::Insert,
                    entity,
                    component: component.clone(),
                    path: Some(key_path),
                    old_base: old_by_key.get(&ins_key).copied().cloned(),
                    new_base: Some(existing.clone()),
                    override_value: Some(ins.value.clone()),
                    reason: PrefabConflictReason::BaseAndOverrideBothModified,
                }));
            }
            continue;
        }
        let anchor_missing = match &ins.anchor {
            InsertAnchor::Start | InsertAnchor::End => false,
            InsertAnchor::Before(anchor) | InsertAnchor::After(anchor) => {
                let exists = new_by_key.contains_key(anchor) || inserted_keys.contains_key(anchor);
                !exists || merged.remove.contains(anchor)
            }
        };
        if anchor_missing {
            merged.insert.push(ins.clone());
            outcomes.push(PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::Insert,
                entity,
                component: component.clone(),
                path: Some(key_path),
                old_base: None,
                new_base: None,
                override_value: Some(ins.value.clone()),
                reason: PrefabConflictReason::FieldRemovedInBase,
            }));
        } else {
            order.insert(ins_key.clone(), &ins.anchor);
            inserted_keys.insert(ins_key, &ins.value);
            merged.insert.push(ins.clone());
            outcomes.push(PrefabOverrideOutcome::Preserved {
                entity,
                component: component.clone(),
                path: Some(key_path),
                relocated_parent: None,
            });
        }
    }

    // 3. Reconcile reorders.
    for reorder in &patch.reorder {
        let key_path = append_key_path(list_path, &reorder.key, None);
        let key_present = (new_by_key.contains_key(&reorder.key)
            && !merged.remove.contains(&reorder.key))
            || inserted_keys.contains_key(&reorder.key);
        let anchor_missing = match &reorder.anchor {
            InsertAnchor::Start | InsertAnchor::End => false,
            InsertAnchor::Before(anchor) | InsertAnchor::After(anchor) => {
                let exists = new_by_key.contains_key(anchor) || inserted_keys.contains_key(anchor);
                !exists || merged.remove.contains(anchor)
            }
        };
        if !key_present || anchor_missing {
            merged.reorder.push(reorder.clone());
            outcomes.push(PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::Reorder,
                entity,
                component: component.clone(),
                path: Some(key_path),
                old_base: None,
                new_base: None,
                override_value: None,
                reason: PrefabConflictReason::FieldRemovedInBase,
            }));
            continue;
        }
        if !order.move_key(&reorder.key, &reorder.anchor) {
            outcomes.push(PrefabOverrideOutcome::RedundantWithNewBase {
                entity,
                component: component.clone(),
                path: Some(key_path),
            });
        } else if old_positions.get(&reorder.key) != new_positions.get(&reorder.key) {
            merged.reorder.push(reorder.clone());
            outcomes.push(PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::Reorder,
                entity,
                component: component.clone(),
                path: Some(key_path),
                old_base: None,
                new_base: None,
                override_value: None,
                reason: PrefabConflictReason::BaseAndOverrideBothModified,
            }));
        } else {
            merged.reorder.push(reorder.clone());
            outcomes.push(PrefabOverrideOutcome::Preserved {
                entity,
                component: component.clone(),
                path: Some(key_path),
                relocated_parent: None,
            });
        }
    }

    // Field edits share a working item too. An ancestor write can change the value that
    // a later descendant restores, even if the descendant equals the incoming base.
    for (key, fields) in &patch.patch {
        let incoming = new_by_key
            .get(key)
            .or_else(|| inserted_keys.get(key))
            .copied();
        let mut working = incoming.map(std::borrow::Cow::Borrowed);
        let mut remaining = fields.len();
        for (rel, replacement) in fields {
            remaining -= 1;
            let path = Some(append_key_path(list_path, key, Some(rel)));
            let read = |item: &ComponentValue| read_item_field(item, rel, item_shape).ok();
            let current = working.as_deref().and_then(read);
            if current
                .as_ref()
                .is_some_and(|v| same_representation(v, replacement))
            {
                outcomes.push(PrefabOverrideOutcome::RedundantWithNewBase {
                    entity,
                    component: component.clone(),
                    path,
                });
                continue;
            }
            merged
                .patch
                .entry(key.clone())
                .or_default()
                .insert(rel.clone(), replacement.clone());
            let old = old_by_key.get(key).and_then(|item| read(item));
            let new = incoming.and_then(read);
            let writable = working.as_mut().is_some_and(|item| {
                let Ok(resolved) = item.resolve_set_path_with_shape(rel, item_shape) else {
                    return false;
                };
                remaining == 0
                    || item
                        .to_mut()
                        .set_path(&resolved, replacement.clone())
                        .is_ok()
            });
            let unchanged = match (&old, &new) {
                (Some(a), Some(b)) => same_representation(a, b),
                (None, None) => old_by_key.contains_key(key),
                _ => false,
            };
            if writable && (inserted_keys.contains_key(key) || unchanged) {
                outcomes.push(PrefabOverrideOutcome::Preserved {
                    entity,
                    component: component.clone(),
                    path,
                    relocated_parent: None,
                });
            } else {
                let reason = if !writable {
                    working
                        .as_deref()
                        .and_then(|item| read_item_field(item, rel, item_shape).err())
                        .unwrap_or(if incoming.is_none() {
                            PrefabConflictReason::FieldRemovedInBase
                        } else {
                            PrefabConflictReason::IncompatibleValueShape
                        })
                } else {
                    PrefabConflictReason::BaseAndOverrideBothModified
                };
                outcomes.push(PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                    identity: None,
                    kind: EditKind::Patch,
                    entity,
                    component: component.clone(),
                    path,
                    old_base: old,
                    new_base: new,
                    override_value: Some(replacement.clone()),
                    reason,
                }));
            }
        }
    }

    KeyedListPatchReconcileItem {
        report: PrefabReconcileReport { outcomes },
        merged_patch: merged,
    }
}

pub(in super::super) fn extract_key_member(list_shape: &ComponentValueShape) -> Option<&str> {
    let mut unwrapped = list_shape;
    while let ComponentValueShape::Optional { value } = unwrapped {
        unwrapped = value;
    }
    let ComponentValueShape::KeyedList { item, key } = unwrapped else {
        return None;
    };
    let ComponentValueShape::Record { members } = item.as_ref() else {
        return None;
    };
    members
        .iter()
        .find(|m| m.id.as_ref() == Some(key))
        .map(|m| m.name.as_str())
}

#[allow(clippy::too_many_arguments)]
pub(in super::super) fn emit_patch_conflicts_with_reason(
    entity: EntityUuid,
    component: &ComponentTypeId,
    list_path: &ComponentFieldPath,
    key_member: &str,
    item_shape: &ComponentValueShape,
    current: &HashMap<ComponentPropertyKey, &ComponentValue>,
    patch: &KeyedListPatch,
    reason: PrefabConflictReason,
    outcomes: &mut Vec<PrefabOverrideOutcome>,
) {
    // Never retain an entire list per operation. Order-only conflicts carry just the key.
    let mut emit = |kind,
                    key: Option<&ComponentPropertyKey>,
                    field: Option<&ComponentFieldPath>,
                    replacement: Option<&ComponentValue>| {
        let new_base = key
            .and_then(|key| current.get(key))
            .and_then(|item| match (kind, field) {
                (EditKind::Reorder, _) => None,
                (_, Some(path)) => read_item_field(item, path, item_shape).ok(),
                _ => Some((*item).clone()),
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
            override_value: replacement.cloned(),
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

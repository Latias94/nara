use super::*;

/// The base precedes both edits. A supplied result follows both edits in the same namespace.
/// Without either snapshot only order-independent transformations are legal.
pub fn compose_keyed_list_patches(
    first: &KeyedListPatch,
    second: &KeyedListPatch,
    list_shape: &ComponentValueShape,
    base: Option<&ComponentValue>,
    resulting_list: Option<&ComponentValue>,
) -> Result<KeyedListPatch, KeyedListPatchError> {
    let descriptor =
        KeyedListDescriptor::new(list_shape).ok_or(KeyedListPatchError::NotKeyedList)?;
    let KeyedListDescriptor {
        list: unwrapped,
        members,
        key: key_member,
        item,
    } = descriptor;
    validate_structure(first, unwrapped)?;
    validate_structure(second, unwrapped)?;
    let key_of = |val: &ComponentValue| descriptor.key_of(val);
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
        // Rebuild in execution order. Sorting the union would replay stale descendants.
        let prior = std::mem::take(target_fields);
        for (later, (rel_path, replacement)) in prior
            .iter()
            .map(|op| (false, op))
            .chain(fields.iter().map(|op| (true, op)))
        {
            // A sorted field map cannot preserve the order of writes through index/key
            // aliases. Materialize just their common subtree from the sequential result.
            if later
                && let Some(prefix) = target_fields
                    .keys()
                    .filter(|path| prior.contains_key(*path))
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
                if let Some(result) = final_items.get(target_key) {
                    let subtree =
                        read_item_field(result, &parent_path, item).map_err(|_| need_context())?;
                    target_fields.insert(parent_path, subtree);
                } else if let Some(parent_val) = target_fields.get_mut(&parent_path) {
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
            target_fields
                .retain(|existing, _| !existing.segments().starts_with(rel_path.segments()));
            target_fields.insert(rel_path.clone(), replacement.clone());
        }
    }

    validate_structure(&merged, unwrapped)?;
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

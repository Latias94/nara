use super::*;

use super::order::WorkingOrder;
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

    let incompatible = || {
        let mut budget = CONFLICT_PREVIEW_BYTES;
        KeyedListPatchReconcileItem {
            report: PrefabReconcileReport {
                outcomes: vec![PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                    identity: None,
                    kind: EditKind::List,
                    entity,
                    component: component.clone(),
                    path: Some(list_path.clone()),
                    old_base: old_list.and_then(|value| preview(value, &mut budget)),
                    new_base: preview(new_list, &mut budget),
                    override_value: None,
                    reason: PrefabConflictReason::IncompatibleValueShape,
                })],
            },
            merged_patch: patch.clone(),
        }
    };
    let Some(descriptor) = KeyedListDescriptor::new(list_shape) else {
        return incompatible();
    };
    let item_shape = descriptor.item;
    let key_member = descriptor.key.name.as_str();
    if validate_structure(patch, list_shape).is_err() {
        return incompatible();
    }
    let Some(new_by_key) = index_keyed_list(new_list, key_member) else {
        return incompatible();
    };

    let Some((old_val, old_by_key)) =
        old_list.and_then(|list| Some((list, index_keyed_list(list, key_member)?)))
    else {
        emit_patch_conflicts_with_reason(
            (entity, component, list_path),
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
    // Scalar and removal-only patches need neither a linked order nor ordinal maps.
    let new_order = if patch.insert.is_empty() && patch.reorder.is_empty() {
        Vec::new()
    } else {
        ordered_keys(new_list, key_member)
    };
    let (old_positions, new_positions) = if patch.reorder.is_empty() {
        (HashMap::new(), HashMap::new())
    } else {
        let shared_positions = |keys: &[ComponentPropertyKey], other: &HashMap<_, _>| {
            keys.iter()
                .filter(|k| other.contains_key(*k))
                .enumerate()
                .map(|(i, k)| (k.clone(), i))
                .collect::<HashMap<_, _>>()
        };
        (
            shared_positions(&ordered_keys(old_val, key_member), &new_by_key),
            shared_positions(&new_order, &old_by_key),
        )
    };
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

    // Identical incoming inserts still participate in local insertion cursors. Replay
    // without those rows, then express their final placement as moves of existing keys.
    let shared: HashSet<_> = patch
        .insert
        .iter()
        .filter_map(|ins| {
            let key = ComponentPropertyKey::from_value(ins.value.get(key_member)?.into())?;
            same_representation(new_by_key.get(&key)?, &ins.value).then_some(key)
        })
        .collect();
    let mut order = WorkingOrder::new(
        new_order
            .iter()
            .filter(|k| !merged.remove.contains(*k) && !shared.contains(*k))
            .cloned(),
    );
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
        if let Some(&existing) = new_by_key.get(&ins_key)
            && !shared.contains(&ins_key)
        {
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
            continue;
        }
        if !order.has_anchor(&ins.anchor) {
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
            inserted_keys.insert(ins_key.clone(), &ins.value);
            if !shared.contains(&ins_key) {
                merged.insert.push(ins.clone());
            }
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
        if !order.contains(&reorder.key) || !order.has_anchor(&reorder.anchor) {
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

    if !shared.is_empty() {
        // Keep unplaceable operations available for their own decisions. Unrelated
        // conflicts must not suppress the order correction for a shared insert.
        let unresolved_moves: Vec<_> = merged
            .reorder
            .extract_if(.., |r| {
                !order.contains(&r.key) || !order.has_anchor(&r.anchor)
            })
            .collect();
        let mut moved = shared;
        moved.extend(merged.reorder.iter().map(|r| r.key.clone()));
        let mut inserts = HashMap::new();
        for ins in std::mem::take(&mut merged.insert) {
            let Some(key) = ins
                .value
                .get(key_member)
                .and_then(|v| ComponentPropertyKey::from_value(v.into()))
            else {
                return incompatible();
            };
            if inserted_keys.contains_key(&key) {
                inserts.insert(key, ins);
            } else {
                merged.insert.push(ins);
            }
        }
        let Some(ordered) = order.ordered_keys() else {
            return incompatible();
        };
        let mut stable = InsertAnchor::Start;
        let mut previous = InsertAnchor::Start;
        let mut actual =
            WorkingOrder::new(new_order.into_iter().filter(|k| !merged.remove.contains(k)));
        merged.reorder.clear();
        for key in ordered {
            if let Some(mut ins) = inserts.remove(key) {
                ins.anchor = stable;
                actual.insert(key.clone(), &ins.anchor);
                merged.insert.push(ins);
                stable = InsertAnchor::After(key.clone());
            } else if moved.contains(key) {
                merged.reorder.push(KeyedListReorder {
                    key: key.clone(),
                    anchor: previous,
                });
            } else {
                stable = InsertAnchor::After(key.clone());
            }
            previous = InsertAnchor::After(key.clone());
        }
        merged
            .reorder
            .retain(|r| actual.move_key(&r.key, &r.anchor));
        merged.reorder.extend(unresolved_moves);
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
            let new = if matches!(working, Some(std::borrow::Cow::Borrowed(_))) {
                current
            } else {
                incoming.and_then(read)
            };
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

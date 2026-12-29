use super::*;

pub(super) fn apply_reconcile_to_sparse_layer(
    view: &ReconcileView<'_>,
    SparseEditLayerMut {
        overrides,
        override_baselines,
        keyed_list_patches,
    }: SparseEditLayerMut<'_>,
    schemas: &ComponentSchemaCatalog,
    declaring_assets: &BTreeMap<String, SceneAssetRecord>,
    resolutions: &BTreeMap<PrefabConflictKey, PrefabConflictResolution>,
) -> Result<PrefabReconcileReport, PrefabReconcileReport> {
    let Evaluation {
        report,
        eval_overrides,
        eval_patches,
    } = reconcile_sparse_layer(
        view,
        SparseEditLayerRef {
            overrides,
            override_baselines,
            keyed_list_patches,
        },
        schemas,
        declaring_assets,
    );

    // Verify every conflict has a caller-supplied resolution BEFORE mutating anything.
    let has_unresolved = report
        .conflicts()
        .any(|conflict| !resolutions.contains_key(&conflict.resolution_key()));
    if has_unresolved {
        return Err(report);
    }

    // Apply on clones first so validation errors never partially mutate.
    let mut next_overrides = overrides.clone();
    let mut next_baselines = override_baselines.clone();
    let mut next_patches = keyed_list_patches.clone();

    for eval in eval_overrides {
        match &report.outcomes[eval.outcome] {
            PrefabOverrideOutcome::RedundantWithNewBase { .. } => {
                next_overrides.remove(&eval.address);
                next_baselines.remove(&eval.address);
            }
            PrefabOverrideOutcome::Preserved { .. } => {
                if let Some(baseline) = eval.new_baseline {
                    next_baselines.insert(eval.address, baseline);
                }
            }
            PrefabOverrideOutcome::Conflict(conflict) => {
                let key = conflict.resolution_key();
                match resolutions.get(&key).expect("verified conflict resolution") {
                    PrefabConflictResolution::TakeIncoming => {
                        next_overrides.remove(&eval.address);
                        next_baselines.remove(&eval.address);
                    }
                    PrefabConflictResolution::KeepLocal => {
                        if let Some(baseline) = eval.new_baseline {
                            next_baselines.insert(eval.address, baseline);
                        }
                    }
                    PrefabConflictResolution::SetValue(value) => {
                        let Some(path) = eval.path.as_ref() else {
                            return Err(report);
                        };
                        let Ok(raw) = encode_override_value(path, value, schemas, declaring_assets)
                        else {
                            return Err(report);
                        };
                        next_overrides.insert(eval.address.clone(), raw);
                        if let Some(baseline) = eval.new_baseline {
                            next_baselines.insert(eval.address, baseline);
                        }
                    }
                }
            }
        }
    }

    for eval in eval_patches {
        let Some(mut merged) = eval.merged_patch else {
            // Patch could not be evaluated against a valid live KeyedList (entity/component/field
            // removed, opaque, version mismatch, or invalid patch decoding). `TakeIncoming`
            // drops the stale patch cleanly; `KeepLocal`/`SetValue` cannot apply and fails.
            let mut drop_patch = false;
            for outcome in &report.outcomes[eval.outcomes] {
                if let PrefabOverrideOutcome::Conflict(conflict) = outcome {
                    let key = conflict.resolution_key();
                    match resolutions.get(&key).expect("verified conflict resolution") {
                        PrefabConflictResolution::TakeIncoming => {
                            drop_patch = true;
                        }
                        PrefabConflictResolution::KeepLocal
                        | PrefabConflictResolution::SetValue(_) => {
                            return Err(report);
                        }
                    }
                }
            }
            if drop_patch {
                next_patches.remove(&eval.address);
                next_baselines.remove(&eval.address);
            }
            continue;
        };
        let Some(path) = eval.path.as_ref() else {
            return Err(report);
        };
        let list_shape = eval.list_shape.as_ref();
        let key_member = list_shape.and_then(extract_key_member);
        let current_list = view
            .resolve(path.child_path())
            .and_then(|target| target.components.get(path.component()))
            .and_then(|rec| match rec {
                SceneComponent::Known { value, .. } => Some(value),
                SceneComponent::Unknown(_) => None,
            })
            .zip(find_schema(schemas, path.component()))
            .and_then(|(value, schema)| value.read_path_with_schema(path.field(), schema).ok());
        let new_by_key = current_list
            .as_ref()
            .zip(key_member)
            .and_then(|(list, member)| index_keyed_list(list, member));

        let mut replaced_with_whole_override = false;
        for outcome in &report.outcomes[eval.outcomes] {
            if let PrefabOverrideOutcome::Conflict(conflict) = outcome {
                let key = conflict.resolution_key();
                let resolution = resolutions.get(&key).expect("verified conflict resolution");
                // The display path can be canonicalized. Modify the exact authored operation.
                let Some(full_path) = key.operation_path.as_ref().or(conflict.path.as_ref()) else {
                    match resolution {
                        PrefabConflictResolution::TakeIncoming => {
                            merged = KeyedListPatch::default();
                        }
                        PrefabConflictResolution::KeepLocal => {}
                        PrefabConflictResolution::SetValue(_) => return Err(report),
                    }
                    continue;
                };
                let Some(tail) = full_path.segments().strip_prefix(path.field().segments()) else {
                    match resolution {
                        PrefabConflictResolution::TakeIncoming => {
                            merged = KeyedListPatch::default();
                        }
                        PrefabConflictResolution::KeepLocal => {}
                        PrefabConflictResolution::SetValue(_) => return Err(report),
                    }
                    continue;
                };
                if tail.is_empty() {
                    // List-level conflict (e.g. IncompatibleValueShape or list-wide UnknownBase).
                    match resolution {
                        PrefabConflictResolution::TakeIncoming => {
                            merged = KeyedListPatch::default();
                        }
                        PrefabConflictResolution::KeepLocal => {}
                        PrefabConflictResolution::SetValue(val) => {
                            let Ok(raw) =
                                encode_override_value(path, val, schemas, declaring_assets)
                            else {
                                return Err(report);
                            };
                            merged = KeyedListPatch::default();
                            next_patches.remove(&eval.address);
                            next_overrides.insert(eval.address.clone(), raw);
                            if let Some(baseline) = eval.new_baseline.clone() {
                                next_baselines.insert(eval.address.clone(), baseline);
                            }
                            replaced_with_whole_override = true;
                        }
                    }
                    continue;
                }
                if let Some((ComponentFieldPathSegment::Key(item_key), field_tail)) =
                    tail.split_first()
                {
                    match resolution {
                        PrefabConflictResolution::TakeIncoming => {
                            if field_tail.is_empty() {
                                if conflict.kind == EditKind::Remove {
                                    merged.remove.remove(item_key);
                                }
                                if conflict.kind == EditKind::Insert
                                    && let Some(member) = key_member
                                {
                                    merged.insert.retain(|ins| {
                                        ins.value
                                            .get(member)
                                            .and_then(|v| {
                                                ComponentPropertyKey::from_value(v.into())
                                            })
                                            .as_ref()
                                            != Some(item_key)
                                    });
                                }
                                if conflict.kind == EditKind::Reorder {
                                    merged.reorder.retain(|r| &r.key != item_key);
                                }
                            } else {
                                let rel = ComponentFieldPath::new(field_tail.iter().cloned());
                                if let Some(fields) = merged.patch.get_mut(item_key) {
                                    fields.remove(&rel);
                                    if fields.is_empty() {
                                        merged.patch.remove(item_key);
                                    }
                                }
                            }
                        }
                        PrefabConflictResolution::KeepLocal => {}
                        PrefabConflictResolution::SetValue(val) => {
                            if field_tail.is_empty() {
                                let Some(shape) = list_shape else {
                                    return Err(report);
                                };
                                let Some(member) = key_member else {
                                    return Err(report);
                                };
                                let mut unwrapped = shape;
                                while let ComponentValueShape::Optional { value } = unwrapped {
                                    unwrapped = value;
                                }
                                let ComponentValueShape::KeyedList { item, .. } = unwrapped else {
                                    return Err(report);
                                };
                                if item.validate_value(val).is_err() {
                                    return Err(report);
                                }
                                let val_key = val
                                    .get(member)
                                    .and_then(|v| ComponentPropertyKey::from_value(v.into()));
                                if val_key.as_ref() != Some(item_key) {
                                    return Err(report);
                                }
                                merged.remove.remove(item_key);
                                let exists_in_base = new_by_key
                                    .as_ref()
                                    .is_some_and(|map| map.contains_key(item_key));
                                if exists_in_base {
                                    merged.insert.retain(|ins| {
                                        ins.value
                                            .get(member)
                                            .and_then(|v| {
                                                ComponentPropertyKey::from_value(v.into())
                                            })
                                            .as_ref()
                                            != Some(item_key)
                                    });
                                    let ComponentValueShape::Record { members } = item.as_ref()
                                    else {
                                        return Err(report);
                                    };
                                    let fields = merged.patch.entry(item_key.clone()).or_default();
                                    fields.clear();
                                    for field_member in members {
                                        if field_member.name == member {
                                            continue;
                                        }
                                        let fp = ComponentFieldPath::from_fields([field_member
                                            .name
                                            .as_str()]);
                                        if let Some(v) = val.get(&field_member.name) {
                                            fields.insert(fp, v.clone());
                                        } else if matches!(
                                            field_member.shape,
                                            ComponentValueShape::Optional { .. }
                                        ) {
                                            fields.insert(fp, ComponentValue::Null);
                                        }
                                    }
                                    if fields.is_empty() {
                                        merged.patch.remove(item_key);
                                    }
                                } else {
                                    let existing_ins = merged.insert.iter_mut().find(|ins| {
                                        ins.value
                                            .get(member)
                                            .and_then(|v| {
                                                ComponentPropertyKey::from_value(v.into())
                                            })
                                            .as_ref()
                                            == Some(item_key)
                                    });
                                    if let Some(ins) = existing_ins {
                                        ins.value = val.clone();
                                    } else {
                                        merged.insert.push(KeyedListInsert {
                                            anchor: InsertAnchor::End,
                                            value: val.clone(),
                                        });
                                    }
                                    merged.patch.remove(item_key);
                                }
                            } else {
                                let rel = ComponentFieldPath::new(field_tail.iter().cloned());
                                merged
                                    .patch
                                    .entry(item_key.clone())
                                    .or_default()
                                    .insert(rel, val.clone());
                            }
                        }
                    }
                }
            }
        }

        if replaced_with_whole_override {
            continue;
        }
        if merged.is_empty() {
            next_patches.remove(&eval.address);
            next_baselines.remove(&eval.address);
        } else {
            let Ok(encoded) =
                encode_keyed_list_patch(path, &eval.address, &merged, schemas, declaring_assets)
            else {
                return Err(report);
            };
            next_patches.insert(eval.address.clone(), encoded);
            if let Some(baseline) = eval.new_baseline {
                next_baselines.insert(eval.address, baseline);
            }
        }
    }

    let layer = SparseEditLayerRef {
        overrides: &next_overrides,
        override_baselines: &next_baselines,
        keyed_list_patches: &next_patches,
    };
    if validate_layer(view, layer, schemas, declaring_assets).is_err() {
        return Err(report);
    }

    // Prune orphan `override_baselines` keys not referenced by any surviving override or patch.
    next_baselines
        .retain(|addr, _| next_overrides.contains_key(addr) || next_patches.contains_key(addr));

    *overrides = next_overrides;
    *override_baselines = next_baselines;
    *keyed_list_patches = next_patches;
    Ok(report)
}

fn validate_layer(
    view: &ReconcileView<'_>,
    layer: SparseEditLayerRef<'_>,
    schemas: &ComponentSchemaCatalog,
    assets: &BTreeMap<String, SceneAssetRecord>,
) -> Result<(), PrefabOverrideError> {
    let mut targets = BTreeMap::new();
    let groups = layer.group(|address, _| {
        let (ids, tail) = split_target(address)?;
        let row = view
            .resolve(&ids)
            .ok_or(PrefabOverrideError::MissingTarget)?;
        let path = PrefabOverridePath::parse_target(ids, tail, schemas, row)?;
        targets.insert(row.id, row);
        Ok::<_, PrefabOverrideError>(Some((row.id, path)))
    })?;
    for ((id, component), group) in groups {
        let mut record = targets[&id]
            .components
            .get(&component)
            .ok_or_else(|| PrefabOverrideError::MissingComponent(component.clone()))?
            .clone();
        let mount_semantics = match view {
            ReconcileView::Expanded { .. } => true,
            ReconcileView::Document(..) => false,
            ReconcileView::ExpandedVariantBase { scene, .. } => scene.provenance.contains_key(&id),
        };
        let context = LayerContext {
            schemas,
            assets,
            asset: None,
            kind: super::super::PrefabEdgeKind::Variant,
            mount_semantics,
            provenance: None,
        };
        group
            .apply(id, &component, &mut record, context)
            .map_err(|(_, e)| e)?;
    }
    Ok(())
}

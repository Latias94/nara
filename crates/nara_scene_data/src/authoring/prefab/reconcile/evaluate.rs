use super::*;

pub(super) fn reconcile_sparse_layer(
    view: &ReconcileView<'_>,
    SparseEditLayerRef {
        overrides,
        override_baselines,
        keyed_list_patches,
    }: SparseEditLayerRef<'_>,
    schemas: &ComponentSchemaCatalog,
    declaring_assets: &BTreeMap<String, SceneAssetRecord>,
) -> Evaluation {
    let mut eval_overrides = Vec::with_capacity(overrides.len());
    let mut eval_patches = Vec::with_capacity(keyed_list_patches.len());
    let mut all_outcomes = Vec::new();
    let identify = |outcome: &mut PrefabOverrideOutcome, address: &str| {
        let PrefabOverrideOutcome::Conflict(c) = outcome else {
            return;
        };
        let ids = split_target(address)
            .map(|(ids, _)| ids)
            .unwrap_or_default();
        let canonical = c
            .path
            .as_ref()
            .filter(|p| {
                p.segments()
                    .iter()
                    .any(|s| matches!(s, ComponentFieldPathSegment::Index(_)))
            })
            .and_then(|path| {
                let schema = find_schema(schemas, &c.component)?;
                view.resolve(&ids)?
                    .components
                    .get(&c.component)?
                    .value()?
                    .canonicalize_path_with_schema(path, schema)
                    .ok()
            });
        let operation_path = if c.kind == EditKind::Patch {
            let authored = c.path.clone();
            if let Some(path) = &canonical {
                c.path = Some(path.clone());
            }
            authored
        } else {
            None
        };
        c.identity = Some(Box::new(PrefabConflictKey {
            layer: Some(view.layer_id()),
            mount_path: ids,
            component: c.component.clone(),
            field: canonical.or_else(|| c.path.clone()),
            kind: c.kind,
            // Distinct operations can address the same canonical item by index and key.
            operation_path,
            invalid_address: c.path.is_none().then(|| address.to_owned()),
        }));
    };

    for (address, raw) in overrides {
        let mut eval = evaluate_override(
            view,
            address,
            raw,
            override_baselines.get(address),
            schemas,
            declaring_assets,
        );
        identify(&mut eval.outcome, address);
        let outcome = all_outcomes.len();
        all_outcomes.push(eval.outcome);
        eval_overrides.push(EvaluatedOverride {
            outcome,
            address: eval.address,
            path: eval.path,
            new_baseline: eval.new_baseline,
        });
    }

    for (address, raw_patch) in keyed_list_patches {
        let mut eval = evaluate_list_patch(
            view,
            address,
            raw_patch,
            override_baselines.get(address),
            schemas,
            declaring_assets,
        );
        for outcome in &mut eval.outcomes {
            identify(outcome, address);
        }
        let start = all_outcomes.len();
        all_outcomes.append(&mut eval.outcomes);
        eval_patches.push(EvaluatedListPatch {
            outcomes: start..all_outcomes.len(),
            address: eval.address,
            path: eval.path,
            new_baseline: eval.new_baseline,
            merged_patch: eval.merged_patch,
            list_shape: eval.list_shape,
        });
    }

    Evaluation {
        report: PrefabReconcileReport {
            outcomes: all_outcomes,
        },
        eval_overrides,
        eval_patches,
    }
}

fn evaluate_override(
    view: &ReconcileView<'_>,
    address: &str,
    raw: &RawRon,
    baseline: Option<&OverrideBaseline>,
    schemas: &ComponentSchemaCatalog,
    declaring_assets: &BTreeMap<String, SceneAssetRecord>,
) -> EvaluatedOverride {
    let Ok((ids, tail)) = split_target(address) else {
        let entity = view.display_entity(&[]);
        return EvaluatedOverride {
            address: address.to_owned(),
            path: None,
            outcome: PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::Scalar,
                entity,
                component: ComponentTypeId::new("unknown.InvalidPath"),
                path: None,
                old_base: None,
                new_base: None,
                override_value: None,
                reason: PrefabConflictReason::IncompatibleValueShape,
            }),
            new_baseline: None,
        };
    };

    let Some(target) = view.resolve(&ids) else {
        let entity = view.display_entity(&ids);
        let parsed = PrefabOverridePath::parse(address, schemas).ok();
        let component = parsed
            .as_ref()
            .map(|p| p.component().clone())
            .unwrap_or_else(|| ComponentTypeId::new("unknown.Component"));
        let field = parsed.as_ref().map(|p| p.field().clone());
        let override_value = parsed
            .as_ref()
            .and_then(|p| p.decode_replacement(raw, schemas, declaring_assets).ok());
        return EvaluatedOverride {
            address: address.to_owned(),
            path: parsed,
            outcome: PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::Scalar,
                entity,
                component,
                path: field,
                old_base: None,
                new_base: None,
                override_value,
                reason: PrefabConflictReason::EntityRemovedInBase,
            }),
            new_baseline: None,
        };
    };

    let entity = target.id;
    let path = match PrefabOverridePath::parse_target(ids, tail, schemas, target) {
        Ok(path) => path,
        Err(PrefabOverrideError::MissingComponent(component)) => {
            let parsed = PrefabOverridePath::parse(address, schemas).ok();
            let field = parsed.as_ref().map(|p| p.field().clone());
            let override_value = parsed
                .as_ref()
                .and_then(|p| p.decode_replacement(raw, schemas, declaring_assets).ok());
            return EvaluatedOverride {
                address: address.to_owned(),
                path: parsed,
                outcome: PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                    identity: None,
                    kind: EditKind::Scalar,
                    entity,
                    component,
                    path: field,
                    old_base: None,
                    new_base: None,
                    override_value,
                    reason: PrefabConflictReason::ComponentRemovedInBase,
                }),
                new_baseline: None,
            };
        }
        Err(_) => {
            return EvaluatedOverride {
                address: address.to_owned(),
                path: None,
                outcome: PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                    identity: None,
                    kind: EditKind::Scalar,
                    entity,
                    component: ComponentTypeId::new("unknown.Component"),
                    path: None,
                    old_base: None,
                    new_base: None,
                    override_value: None,
                    reason: PrefabConflictReason::IncompatibleValueShape,
                }),
                new_baseline: None,
            };
        }
    };

    let component = path.component().clone();
    let field_path = (!path.field().is_empty()).then(|| path.field().clone());

    let Some(record) = target.components.get(&component) else {
        return EvaluatedOverride {
            address: address.to_owned(),
            path: Some(path),
            outcome: PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::Scalar,
                entity,
                component,
                path: field_path,
                old_base: None,
                new_base: None,
                override_value: None,
                reason: PrefabConflictReason::ComponentRemovedInBase,
            }),
            new_baseline: None,
        };
    };

    let (SceneComponent::Known { version, value }, Some(schema)) =
        (record, find_schema(schemas, &component))
    else {
        // Codex P1-6: opaque component or missing schema emits UnknownBase.
        return EvaluatedOverride {
            address: address.to_owned(),
            path: Some(path),
            outcome: PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::Scalar,
                entity,
                component,
                path: field_path,
                old_base: None,
                new_base: None,
                override_value: None,
                reason: PrefabConflictReason::UnknownBase,
            }),
            new_baseline: None,
        };
    };

    if *version != schema.version() {
        return EvaluatedOverride {
            address: address.to_owned(),
            path: Some(path),
            outcome: PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::Scalar,
                entity,
                component,
                path: field_path,
                old_base: None,
                new_base: None,
                override_value: None,
                reason: PrefabConflictReason::UnknownBase,
            }),
            new_baseline: None,
        };
    }

    let Ok(override_val) = path.decode_replacement(raw, schemas, declaring_assets) else {
        return EvaluatedOverride {
            address: address.to_owned(),
            path: Some(path),
            outcome: PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::Scalar,
                entity,
                component,
                path: field_path,
                old_base: None,
                new_base: None,
                override_value: None,
                reason: PrefabConflictReason::IncompatibleValueShape,
            }),
            new_baseline: None,
        };
    };

    let new_base_val = match value.read_path_with_schema(path.field(), schema) {
        Ok(val) => val,
        Err(
            ComponentFieldPathError::MissingField { .. }
            | ComponentFieldPathError::IndexOutOfBounds { .. }
            | ComponentFieldPathError::KeyNotFound { .. },
        ) => {
            return EvaluatedOverride {
                address: address.to_owned(),
                path: Some(path),
                outcome: PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                    identity: None,
                    kind: EditKind::Scalar,
                    entity,
                    component,
                    path: field_path,
                    old_base: None,
                    new_base: None,
                    override_value: Some(override_val),
                    reason: PrefabConflictReason::FieldRemovedInBase,
                }),
                new_baseline: None,
            };
        }
        Err(_) => {
            return EvaluatedOverride {
                address: address.to_owned(),
                path: Some(path),
                outcome: PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                    identity: None,
                    kind: EditKind::Scalar,
                    entity,
                    component,
                    path: field_path,
                    old_base: None,
                    new_base: None,
                    override_value: Some(override_val),
                    reason: PrefabConflictReason::IncompatibleValueShape,
                }),
                new_baseline: None,
            };
        }
    };

    let new_baseline = encode_override_value(&path, &new_base_val, schemas, declaring_assets)
        .ok()
        .map(|encoded| OverrideBaseline {
            value: Some(encoded),
            removed: false,
            schema_version: schema.version(),
        });

    if same_representation(&new_base_val, &override_val) {
        return EvaluatedOverride {
            address: address.to_owned(),
            path: Some(path),
            outcome: PrefabOverrideOutcome::RedundantWithNewBase {
                entity,
                component,
                path: field_path,
            },
            new_baseline,
        };
    }

    // Codex P1-6: missing or uninterpretable baseline MUST emit UnknownBase (never treat new_base as old_base!).
    let Some(baseline) = baseline else {
        return EvaluatedOverride {
            address: address.to_owned(),
            path: Some(path),
            outcome: PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::Scalar,
                entity,
                component,
                path: field_path,
                old_base: None,
                new_base: Some(new_base_val),
                override_value: Some(override_val),
                reason: PrefabConflictReason::UnknownBase,
            }),
            new_baseline,
        };
    };

    if baseline.schema_version != schema.version() {
        return EvaluatedOverride {
            address: address.to_owned(),
            path: Some(path),
            outcome: PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::Scalar,
                entity,
                component,
                path: field_path,
                old_base: None,
                new_base: Some(new_base_val),
                override_value: Some(override_val),
                reason: PrefabConflictReason::UnknownBase,
            }),
            new_baseline,
        };
    }

    if baseline.removed {
        return EvaluatedOverride {
            address: address.to_owned(),
            path: Some(path),
            outcome: PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::Scalar,
                entity,
                component,
                path: field_path,
                old_base: None,
                new_base: Some(new_base_val),
                override_value: Some(override_val),
                reason: PrefabConflictReason::BaseAndOverrideBothModified,
            }),
            new_baseline,
        };
    }

    let Some(old_raw) = baseline.value.as_ref() else {
        return EvaluatedOverride {
            address: address.to_owned(),
            path: Some(path),
            outcome: PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::Scalar,
                entity,
                component,
                path: field_path,
                old_base: None,
                new_base: Some(new_base_val),
                override_value: Some(override_val),
                reason: PrefabConflictReason::UnknownBase,
            }),
            new_baseline,
        };
    };

    let Ok(old_base_val) = path.decode_replacement(old_raw, schemas, declaring_assets) else {
        return EvaluatedOverride {
            address: address.to_owned(),
            path: Some(path),
            outcome: PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::Scalar,
                entity,
                component,
                path: field_path,
                old_base: None,
                new_base: Some(new_base_val),
                override_value: Some(override_val),
                reason: PrefabConflictReason::UnknownBase,
            }),
            new_baseline,
        };
    };

    if same_representation(&old_base_val, &new_base_val) {
        EvaluatedOverride {
            address: address.to_owned(),
            path: Some(path),
            outcome: PrefabOverrideOutcome::Preserved {
                entity,
                component,
                path: field_path,
                relocated_parent: None,
            },
            new_baseline,
        }
    } else {
        EvaluatedOverride {
            address: address.to_owned(),
            path: Some(path),
            outcome: PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::Scalar,
                entity,
                component,
                path: field_path,
                old_base: Some(old_base_val),
                new_base: Some(new_base_val),
                override_value: Some(override_val),
                reason: PrefabConflictReason::BaseAndOverrideBothModified,
            }),
            new_baseline,
        }
    }
}

fn evaluate_list_patch(
    view: &ReconcileView<'_>,
    address: &str,
    raw_patch: &RawKeyedListPatch,
    baseline: Option<&OverrideBaseline>,
    schemas: &ComponentSchemaCatalog,
    declaring_assets: &BTreeMap<String, SceneAssetRecord>,
) -> EvaluatedListPatch {
    let Ok((ids, tail)) = split_target(address) else {
        let entity = view.display_entity(&[]);
        return EvaluatedListPatch {
            address: address.to_owned(),
            path: None,
            outcomes: vec![PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::List,
                entity,
                component: ComponentTypeId::new("unknown.InvalidPath"),
                path: None,
                old_base: None,
                new_base: None,
                override_value: None,
                reason: PrefabConflictReason::IncompatibleValueShape,
            })],
            merged_patch: None,
            list_shape: None,
            new_baseline: None,
        };
    };
    let Some(target) = view.resolve(&ids) else {
        let entity = view.display_entity(&ids);
        let parsed = PrefabOverridePath::parse(address, schemas).ok();
        let component = parsed
            .as_ref()
            .map(|p| p.component().clone())
            .unwrap_or_else(|| ComponentTypeId::new("unknown.Component"));
        let field = parsed.as_ref().map(|p| p.field().clone());
        return EvaluatedListPatch {
            address: address.to_owned(),
            path: parsed,
            outcomes: vec![PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::List,
                entity,
                component,
                path: field,
                old_base: None,
                new_base: None,
                override_value: None,
                reason: PrefabConflictReason::EntityRemovedInBase,
            })],
            merged_patch: None,
            list_shape: None,
            new_baseline: None,
        };
    };
    let entity = target.id;
    let Ok(path) = PrefabOverridePath::parse_target(ids, tail, schemas, target) else {
        let parsed = PrefabOverridePath::parse(address, schemas).ok();
        let component = parsed
            .as_ref()
            .map(|p| p.component().clone())
            .unwrap_or_else(|| ComponentTypeId::new("unknown.Component"));
        let field = parsed.as_ref().map(|p| p.field().clone());
        let reason = if parsed
            .as_ref()
            .is_some_and(|p| !target.components.contains_key(p.component()))
        {
            PrefabConflictReason::ComponentRemovedInBase
        } else {
            PrefabConflictReason::IncompatibleValueShape
        };
        return EvaluatedListPatch {
            address: address.to_owned(),
            path: parsed,
            outcomes: vec![PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::List,
                entity,
                component,
                path: field,
                old_base: None,
                new_base: None,
                override_value: None,
                reason,
            })],
            merged_patch: None,
            list_shape: None,
            new_baseline: None,
        };
    };

    let component = path.component().clone();
    let Some(record) = target.components.get(&component) else {
        return EvaluatedListPatch {
            address: address.to_owned(),
            path: Some(path.clone()),
            outcomes: vec![PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::List,
                entity,
                component,
                path: Some(path.field().clone()),
                old_base: None,
                new_base: None,
                override_value: None,
                reason: PrefabConflictReason::ComponentRemovedInBase,
            })],
            merged_patch: None,
            list_shape: None,
            new_baseline: None,
        };
    };
    let (SceneComponent::Known { version, value }, Some(schema)) =
        (record, find_schema(schemas, &component))
    else {
        return EvaluatedListPatch {
            address: address.to_owned(),
            path: Some(path.clone()),
            outcomes: vec![PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::List,
                entity,
                component,
                path: Some(path.field().clone()),
                old_base: None,
                new_base: None,
                override_value: None,
                reason: PrefabConflictReason::UnknownBase,
            })],
            merged_patch: None,
            list_shape: None,
            new_baseline: None,
        };
    };
    if *version != schema.version() {
        return EvaluatedListPatch {
            address: address.to_owned(),
            path: Some(path.clone()),
            outcomes: vec![PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::List,
                entity,
                component,
                path: Some(path.field().clone()),
                old_base: None,
                new_base: None,
                override_value: None,
                reason: PrefabConflictReason::UnknownBase,
            })],
            merged_patch: None,
            list_shape: None,
            new_baseline: None,
        };
    }

    let Ok((list_shape, decoded_patch)) =
        decode_keyed_list_patch(&path, address, raw_patch, schemas, declaring_assets)
    else {
        return EvaluatedListPatch {
            address: address.to_owned(),
            path: Some(path.clone()),
            outcomes: vec![PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::List,
                entity,
                component,
                path: Some(path.field().clone()),
                old_base: None,
                new_base: None,
                override_value: None,
                reason: PrefabConflictReason::IncompatibleValueShape,
            })],
            merged_patch: None,
            list_shape: None,
            new_baseline: None,
        };
    };

    let Ok(new_list) = value.read_path_with_schema(path.field(), schema) else {
        return EvaluatedListPatch {
            address: address.to_owned(),
            path: Some(path.clone()),
            outcomes: vec![PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                identity: None,
                kind: EditKind::List,
                entity,
                component,
                path: Some(path.field().clone()),
                old_base: None,
                new_base: None,
                override_value: None,
                reason: PrefabConflictReason::FieldRemovedInBase,
            })],
            merged_patch: None,
            list_shape: Some(list_shape),
            new_baseline: None,
        };
    };

    let new_baseline = encode_override_value(&path, &new_list, schemas, declaring_assets)
        .ok()
        .map(|encoded| OverrideBaseline {
            value: Some(encoded),
            removed: false,
            schema_version: schema.version(),
        });

    if baseline.is_some_and(|b| b.schema_version == schema.version() && b.removed) {
        let mut outcomes = Vec::new();
        let ComponentValueShape::KeyedList { item, .. } = &list_shape else {
            unreachable!("decoded keyed list")
        };
        let key_member = extract_key_member(&list_shape).expect("decoded keyed list");
        let current = index_keyed_list(&new_list, key_member).unwrap_or_default();
        emit_patch_conflicts_with_reason(
            entity,
            &component,
            path.field(),
            key_member,
            item,
            &current,
            &decoded_patch,
            PrefabConflictReason::BaseAndOverrideBothModified,
            &mut outcomes,
        );
        return EvaluatedListPatch {
            address: address.to_owned(),
            path: Some(path),
            outcomes,
            merged_patch: Some(decoded_patch),
            list_shape: Some(list_shape),
            new_baseline,
        };
    }

    let old_list = baseline
        .filter(|b| !b.removed && b.schema_version == schema.version())
        .and_then(|b| b.value.as_ref())
        .and_then(|raw| path.decode_replacement(raw, schemas, declaring_assets).ok());

    let item = reconcile_keyed_list_patch(
        entity,
        &component,
        path.field(),
        &list_shape,
        old_list.as_ref(),
        &new_list,
        &decoded_patch,
    );
    EvaluatedListPatch {
        address: address.to_owned(),
        path: Some(path),
        outcomes: item.report.outcomes,
        merged_patch: Some(item.merged_patch),
        list_shape: Some(list_shape),
        new_baseline,
    }
}

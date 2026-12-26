use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use nara_core::EntityUuid;
use nara_reflect::{
    ComponentFieldPath, ComponentFieldPathError, ComponentFieldPathSegment, ComponentPropertyKey,
    ComponentSchema, ComponentSchemaCatalog, ComponentTypeId, ComponentValue, ComponentValueShape,
    InsertAnchor, KeyedListPatch, same_representation,
};

use super::{
    super::{
        OverrideBaseline, PrefabInstance, RawKeyedListPatch, RawRon, SceneAssetRecord,
        SceneComponent, SceneDocument, SceneEntity,
    },
    ExpandedScene, PrefabOverrideError, PrefabOverridePath, PrefabVariant,
    address::{
        decode_keyed_list_patch, encode_keyed_list_patch, encode_override_value, find_schema,
        split_target,
    },
};

/// A decoded replacement in the same UUID namespace as both base snapshots.
/// A missing path addresses the entire component.
#[derive(Debug, Clone, PartialEq)]
pub struct PrefabOverride {
    pub entity: EntityUuid,
    pub component: ComponentTypeId,
    pub path: Option<ComponentFieldPath>,
    pub value: ComponentValue,
    /// The declared target shape, absent for dynamic entries.
    pub shape: Option<ComponentValueShape>,
}

impl PrefabOverride {
    /// Decode a variant or instance override map against the original local prefab.
    /// Supply the declaring document's asset aliases. Nested instance paths cross
    /// document boundaries and require resolution in an expanded scene first.
    pub fn decode_all(
        old_base: &SceneDocument,
        overrides: &BTreeMap<String, RawRon>,
        schemas: &ComponentSchemaCatalog,
        assets: &BTreeMap<String, SceneAssetRecord>,
    ) -> Result<Vec<Self>, PrefabOverrideError> {
        let entities = index(old_base);
        let mut roots = old_base.entities.iter().filter(|row| row.parent.is_none());
        let root = roots.next().filter(|_| roots.next().is_none());
        let mut decoded = Vec::with_capacity(overrides.len());
        for (address, raw) in overrides {
            let (ids, tail) = split_target(address)?;
            let target = match ids.as_slice() {
                [] => root,
                [id] => entities.get(id).copied(),
                _ => return Err(PrefabOverrideError::InvalidPath),
            }
            .ok_or(PrefabOverrideError::MissingTarget)?;
            let path = PrefabOverridePath::parse_target(ids, tail, schemas, target)?;
            decoded.push(Self {
                entity: target.id,
                component: path.component().clone(),
                path: (!path.field().is_empty()).then(|| path.field().clone()),
                value: path.decode_replacement(raw, schemas, assets)?,
                shape: path.value_shape(schemas)?.map(|shape| shape.into_owned()),
            });
        }
        Ok(decoded)
    }

    fn compatible(&self, value: &ComponentValue) -> bool {
        match &self.shape {
            Some(shape) => shape.accepts_value(value),
            None => value.kind() == self.value.kind(),
        }
    }

    fn read(
        &self,
        row: Option<&SceneEntity>,
        schemas: Option<&ComponentSchemaCatalog>,
    ) -> Result<ComponentValue, PrefabConflictReason> {
        use PrefabConflictReason::*;
        let value = row
            .ok_or(EntityRemovedInBase)?
            .components
            .get(&self.component)
            .ok_or(ComponentRemovedInBase)?
            .value()
            .ok_or(IncompatibleValueShape)?;
        let Some(path) = &self.path else {
            return Ok(value.clone());
        };
        let result = if let Some(schema) =
            schemas.and_then(|catalog| find_schema(catalog, &self.component))
        {
            value.read_path_with_schema(path, schema)
        } else {
            value.read_path(path)
        };
        result.map_err(|error| match error {
            ComponentFieldPathError::MissingField { .. }
            | ComponentFieldPathError::IndexOutOfBounds { .. }
            | ComponentFieldPathError::KeyNotFound { .. } => FieldRemovedInBase,
            _ => IncompatibleValueShape,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefabConflictReason {
    EntityRemovedInBase,
    ComponentRemovedInBase,
    FieldRemovedInBase,
    BaseAndOverrideBothModified,
    IncompatibleValueShape,
    /// Baseline was missing, had an incompatible schema version, or referenced an opaque
    /// component. Never silently substitutes the current base as the old base.
    UnknownBase,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PrefabThreeWayConflict {
    pub entity: EntityUuid,
    pub component: ComponentTypeId,
    pub path: Option<ComponentFieldPath>,
    pub old_base: Option<ComponentValue>,
    pub new_base: Option<ComponentValue>,
    pub override_value: Option<ComponentValue>,
    pub reason: PrefabConflictReason,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PrefabOverrideOutcome {
    Preserved {
        entity: EntityUuid,
        component: ComponentTypeId,
        path: Option<ComponentFieldPath>,
        /// Previous and current parent UUIDs, present only for a move.
        relocated_parent: Option<(Option<EntityUuid>, Option<EntityUuid>)>,
    },
    RedundantWithNewBase {
        entity: EntityUuid,
        component: ComponentTypeId,
        path: Option<ComponentFieldPath>,
    },
    Conflict(PrefabThreeWayConflict),
}

/// Resolution policy chosen by a caller or user for a single [`PrefabThreeWayConflict`].
#[derive(Debug, Clone, PartialEq)]
pub enum PrefabConflictResolution {
    KeepLocal,
    TakeIncoming,
    SetValue(ComponentValue),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PrefabReconcileReport {
    pub outcomes: Vec<PrefabOverrideOutcome>,
}

impl PrefabReconcileReport {
    pub fn preserved(&self) -> impl Iterator<Item = &PrefabOverrideOutcome> {
        self.outcomes
            .iter()
            .filter(|outcome| matches!(outcome, PrefabOverrideOutcome::Preserved { .. }))
    }

    pub fn relocated(&self) -> impl Iterator<Item = &PrefabOverrideOutcome> {
        self.outcomes.iter().filter(|outcome| {
            matches!(
                outcome,
                PrefabOverrideOutcome::Preserved {
                    relocated_parent: Some(_),
                    ..
                }
            )
        })
    }

    pub fn redundant(&self) -> impl Iterator<Item = &PrefabOverrideOutcome> {
        self.outcomes
            .iter()
            .filter(|outcome| matches!(outcome, PrefabOverrideOutcome::RedundantWithNewBase { .. }))
    }

    pub fn conflicts(&self) -> impl Iterator<Item = &PrefabThreeWayConflict> {
        self.outcomes.iter().filter_map(|outcome| match outcome {
            PrefabOverrideOutcome::Conflict(conflict) => Some(conflict),
            _ => None,
        })
    }

    #[must_use]
    pub fn has_conflicts(&self) -> bool {
        self.conflicts().next().is_some()
    }
}

impl fmt::Display for PrefabReconcileReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} preserved ({} relocated), {} redundant, {} conflicts",
            self.preserved().count(),
            self.relocated().count(),
            self.redundant().count(),
            self.conflicts().count()
        )?;
        for conflict in self.conflicts() {
            write!(f, "\n{} / {}", conflict.entity, conflict.component)?;
            if let Some(path) = &conflict.path {
                write!(f, "::{path}")?;
            }
            write!(f, " ({:?})", conflict.reason)?;
        }
        Ok(())
    }
}

fn index(doc: &SceneDocument) -> BTreeMap<EntityUuid, &SceneEntity> {
    doc.entities.iter().map(|row| (row.id, row)).collect()
}

/// Compare each explicit replacement without modifying either snapshot or the edits.
/// Ordinary parent changes never change the UUID address. Outcomes sort by entity,
/// component and field, retaining input order for duplicate addresses.
#[must_use]
pub fn reconcile_prefab_overrides(
    old_base: &SceneDocument,
    new_base: &SceneDocument,
    variant_or_instance_overrides: &[PrefabOverride],
) -> PrefabReconcileReport {
    reconcile_prefab_overrides_inner(old_base, new_base, variant_or_instance_overrides, None)
}

/// Like [`reconcile_prefab_overrides`], with schema awareness so `KeyedList` `[key=...]` paths
/// resolve accurately across upstream insertions and reorders.
#[must_use]
pub fn reconcile_prefab_overrides_with_schemas(
    old_base: &SceneDocument,
    new_base: &SceneDocument,
    variant_or_instance_overrides: &[PrefabOverride],
    schemas: &ComponentSchemaCatalog,
) -> PrefabReconcileReport {
    reconcile_prefab_overrides_inner(
        old_base,
        new_base,
        variant_or_instance_overrides,
        Some(schemas),
    )
}

fn reconcile_prefab_overrides_inner(
    old_base: &SceneDocument,
    new_base: &SceneDocument,
    variant_or_instance_overrides: &[PrefabOverride],
    schemas: Option<&ComponentSchemaCatalog>,
) -> PrefabReconcileReport {
    let old = index(old_base);
    let new = index(new_base);
    let mut edits: Vec<_> = variant_or_instance_overrides.iter().collect();
    edits.sort_by_key(|&edit| (edit.entity, &edit.component, &edit.path));
    let outcomes = edits
        .into_iter()
        .map(|edit| {
            let entity = edit.entity;
            let component = edit.component.clone();
            let path = edit.path.clone();
            let before = old.get(&entity).copied();
            let after = new.get(&entity).copied();
            let previous = edit.read(before, schemas);
            let current = edit.read(after, schemas);
            let reason = match (&previous, &current) {
                (_, Err(reason)) => *reason,
                (_, Ok(value)) if !edit.compatible(value) || !edit.compatible(&edit.value) => {
                    PrefabConflictReason::IncompatibleValueShape
                }
                (_, Ok(value)) if same_representation(value, &edit.value) => {
                    return PrefabOverrideOutcome::RedundantWithNewBase {
                        entity,
                        component,
                        path,
                    };
                }
                (Ok(a), Ok(b)) if edit.compatible(a) => {
                    if same_representation(a, b) {
                        let from = before.and_then(|row| row.parent);
                        let to = after.and_then(|row| row.parent);
                        return PrefabOverrideOutcome::Preserved {
                            entity,
                            component,
                            path,
                            relocated_parent: (from != to).then_some((from, to)),
                        };
                    }
                    PrefabConflictReason::BaseAndOverrideBothModified
                }
                _ => PrefabConflictReason::IncompatibleValueShape,
            };
            PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                entity,
                component,
                path,
                old_base: previous.ok(),
                new_base: current.ok(),
                override_value: Some(edit.value.clone()),
                reason,
            })
        })
        .collect();
    PrefabReconcileReport { outcomes }
}

/// Captures a sparse [`OverrideBaseline`] from an effective parent entity row at edit time.
pub fn capture_override_baseline(
    parent_entity: &SceneEntity,
    path: &PrefabOverridePath,
    schemas: &ComponentSchemaCatalog,
    assets: &BTreeMap<String, SceneAssetRecord>,
) -> Result<OverrideBaseline, PrefabOverrideError> {
    let schema = find_schema(schemas, path.component())
        .ok_or_else(|| PrefabOverrideError::MissingSchema(path.component().clone()))?;
    let Some(record) = parent_entity.components.get(path.component()) else {
        return Ok(OverrideBaseline {
            value: None,
            removed: true,
            schema_version: schema.version(),
        });
    };
    let SceneComponent::Known { version, value } = record else {
        return Err(PrefabOverrideError::OpaqueComponent(
            path.component().clone(),
        ));
    };
    if *version != schema.version() {
        return Err(PrefabOverrideError::VersionMismatch {
            stored: *version,
            current: schema.version(),
        });
    }
    match value.read_path_with_schema(path.field(), schema) {
        Ok(current) => {
            let encoded = encode_override_value(path, &current, schemas, assets)?;
            Ok(OverrideBaseline {
                value: Some(encoded),
                removed: false,
                schema_version: schema.version(),
            })
        }
        Err(
            ComponentFieldPathError::MissingField { .. }
            | ComponentFieldPathError::IndexOutOfBounds { .. }
            | ComponentFieldPathError::KeyNotFound { .. },
        ) => Ok(OverrideBaseline {
            value: None,
            removed: true,
            schema_version: schema.version(),
        }),
        Err(err) => Err(err.into()),
    }
}

/// Captures a sparse [`OverrideBaseline`] for a `KeyedList` field prior to applying a
/// [`RawKeyedListPatch`].
pub fn capture_keyed_list_baseline(
    parent_entity: &SceneEntity,
    path: &PrefabOverridePath,
    schemas: &ComponentSchemaCatalog,
    assets: &BTreeMap<String, SceneAssetRecord>,
) -> Result<OverrideBaseline, PrefabOverrideError> {
    capture_override_baseline(parent_entity, path, schemas, assets)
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

    let (item_shape, key_member) = match list_shape {
        ComponentValueShape::KeyedList { item, key } => {
            let member = match item.as_ref() {
                ComponentValueShape::Record { members } => members
                    .iter()
                    .find(|m| m.id.as_ref() == Some(key))
                    .map(|m| m.name.as_str()),
                _ => None,
            };
            (item.as_ref(), member)
        }
        _ => {
            outcomes.push(PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                entity,
                component: component.clone(),
                path: Some(list_path.clone()),
                old_base: old_list.cloned(),
                new_base: Some(new_list.clone()),
                override_value: None,
                reason: PrefabConflictReason::IncompatibleValueShape,
            }));
            return KeyedListPatchReconcileItem {
                report: PrefabReconcileReport { outcomes },
                merged_patch: patch.clone(),
            };
        }
    };
    let Some(key_member) = key_member else {
        outcomes.push(PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
            entity,
            component: component.clone(),
            path: Some(list_path.clone()),
            old_base: old_list.cloned(),
            new_base: Some(new_list.clone()),
            override_value: None,
            reason: PrefabConflictReason::IncompatibleValueShape,
        }));
        return KeyedListPatchReconcileItem {
            report: PrefabReconcileReport { outcomes },
            merged_patch: patch.clone(),
        };
    };

    let Some(new_by_key) = index_keyed_list(new_list, key_member) else {
        outcomes.push(PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
            entity,
            component: component.clone(),
            path: Some(list_path.clone()),
            old_base: old_list.cloned(),
            new_base: Some(new_list.clone()),
            override_value: None,
            reason: PrefabConflictReason::IncompatibleValueShape,
        }));
        return KeyedListPatchReconcileItem {
            report: PrefabReconcileReport { outcomes },
            merged_patch: patch.clone(),
        };
    };

    // Codex P1-6: missing or uninterpretable old baseline MUST emit UnknownBase!
    let Some(old_val) = old_list else {
        emit_unknown_base_for_patch(entity, component, list_path, new_list, patch, &mut outcomes);
        return KeyedListPatchReconcileItem {
            report: PrefabReconcileReport { outcomes },
            merged_patch: patch.clone(),
        };
    };
    let Some(old_by_key) = index_keyed_list(old_val, key_member) else {
        emit_unknown_base_for_patch(entity, component, list_path, new_list, patch, &mut outcomes);
        return KeyedListPatchReconcileItem {
            report: PrefabReconcileReport { outcomes },
            merged_patch: patch.clone(),
        };
    };

    let old_order: Vec<ComponentPropertyKey> = ordered_keys(old_val, key_member);
    let new_order: Vec<ComponentPropertyKey> = ordered_keys(new_list, key_member);

    // 1. Reconcile removals.
    for key in &patch.remove {
        let key_path = append_key_path(list_path, key, None);
        match (old_by_key.get(key), new_by_key.get(key)) {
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

    // 2. Reconcile insertions.
    let mut inserted_keys = BTreeSet::new();
    for ins in &patch.insert {
        let Some(ins_key) = ins
            .value
            .get(key_member)
            .and_then(|v| ComponentPropertyKey::from_value(v.into()))
        else {
            outcomes.push(PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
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
        if let Some(existing) = new_by_key.get(&ins_key) {
            if same_representation(existing, &ins.value) {
                outcomes.push(PrefabOverrideOutcome::RedundantWithNewBase {
                    entity,
                    component: component.clone(),
                    path: Some(key_path),
                });
            } else {
                merged.insert.push(ins.clone());
                outcomes.push(PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                    entity,
                    component: component.clone(),
                    path: Some(key_path),
                    old_base: old_by_key.get(&ins_key).cloned(),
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
                let exists = new_by_key.contains_key(anchor) || inserted_keys.contains(anchor);
                !exists || merged.remove.contains(anchor)
            }
        };
        if anchor_missing {
            merged.insert.push(ins.clone());
            outcomes.push(PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                entity,
                component: component.clone(),
                path: Some(key_path),
                old_base: None,
                new_base: None,
                override_value: Some(ins.value.clone()),
                reason: PrefabConflictReason::FieldRemovedInBase,
            }));
        } else {
            inserted_keys.insert(ins_key);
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
            || inserted_keys.contains(&reorder.key);
        let anchor_missing = match &reorder.anchor {
            InsertAnchor::Start | InsertAnchor::End => false,
            InsertAnchor::Before(anchor) | InsertAnchor::After(anchor) => {
                let exists = new_by_key.contains_key(anchor) || inserted_keys.contains(anchor);
                !exists || merged.remove.contains(anchor)
            }
        };
        if !key_present || anchor_missing {
            merged.reorder.push(reorder.clone());
            outcomes.push(PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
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
        if reorder_already_satisfied(&new_order, &reorder.key, &reorder.anchor) {
            outcomes.push(PrefabOverrideOutcome::RedundantWithNewBase {
                entity,
                component: component.clone(),
                path: Some(key_path),
            });
        } else if key_moved_relative_to_shared_peers(&old_order, &new_order, &reorder.key) {
            merged.reorder.push(reorder.clone());
            outcomes.push(PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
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

    // 4. Reconcile per-key field patches (independent of index shifts & sibling field edits!).
    for (target_key, fields) in &patch.patch {
        let new_item = new_by_key.get(target_key).or_else(|| {
            merged.insert.iter().find_map(|ins| {
                let k = ins
                    .value
                    .get(key_member)
                    .and_then(|v| ComponentPropertyKey::from_value(v.into()))?;
                (k == *target_key).then_some(&ins.value)
            })
        });
        let old_item = old_by_key.get(target_key);
        for (rel_path, downstream_val) in fields {
            let full_path = append_key_path(list_path, target_key, Some(rel_path));
            let Some(new_item) = new_item else {
                merged
                    .patch
                    .entry(target_key.clone())
                    .or_default()
                    .insert(rel_path.clone(), downstream_val.clone());
                outcomes.push(PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                    entity,
                    component: component.clone(),
                    path: Some(full_path),
                    old_base: old_item.and_then(|i| read_item_field(i, rel_path, item_shape).ok()),
                    new_base: None,
                    override_value: Some(downstream_val.clone()),
                    reason: PrefabConflictReason::FieldRemovedInBase,
                }));
                continue;
            };
            let new_field = match read_item_field(new_item, rel_path, item_shape) {
                Ok(val) => val,
                Err(reason) => {
                    merged
                        .patch
                        .entry(target_key.clone())
                        .or_default()
                        .insert(rel_path.clone(), downstream_val.clone());
                    outcomes.push(PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                        entity,
                        component: component.clone(),
                        path: Some(full_path),
                        old_base: old_item
                            .and_then(|i| read_item_field(i, rel_path, item_shape).ok()),
                        new_base: None,
                        override_value: Some(downstream_val.clone()),
                        reason,
                    }));
                    continue;
                }
            };
            if same_representation(&new_field, downstream_val) {
                outcomes.push(PrefabOverrideOutcome::RedundantWithNewBase {
                    entity,
                    component: component.clone(),
                    path: Some(full_path),
                });
                continue;
            }
            let old_field = old_item.and_then(|i| read_item_field(i, rel_path, item_shape).ok());
            match old_field {
                Some(old_val) if same_representation(&old_val, &new_field) => {
                    merged
                        .patch
                        .entry(target_key.clone())
                        .or_default()
                        .insert(rel_path.clone(), downstream_val.clone());
                    outcomes.push(PrefabOverrideOutcome::Preserved {
                        entity,
                        component: component.clone(),
                        path: Some(full_path),
                        relocated_parent: None,
                    });
                }
                other => {
                    merged
                        .patch
                        .entry(target_key.clone())
                        .or_default()
                        .insert(rel_path.clone(), downstream_val.clone());
                    outcomes.push(PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                        entity,
                        component: component.clone(),
                        path: Some(full_path),
                        old_base: other,
                        new_base: Some(new_field),
                        override_value: Some(downstream_val.clone()),
                        reason: PrefabConflictReason::BaseAndOverrideBothModified,
                    }));
                }
            }
        }
    }

    KeyedListPatchReconcileItem {
        report: PrefabReconcileReport { outcomes },
        merged_patch: merged,
    }
}

fn emit_unknown_base_for_patch(
    entity: EntityUuid,
    component: &ComponentTypeId,
    list_path: &ComponentFieldPath,
    new_list: &ComponentValue,
    patch: &KeyedListPatch,
    outcomes: &mut Vec<PrefabOverrideOutcome>,
) {
    if patch.is_empty() {
        return;
    }
    let mut emitted = false;
    for key in &patch.remove {
        emitted = true;
        outcomes.push(PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
            entity,
            component: component.clone(),
            path: Some(append_key_path(list_path, key, None)),
            old_base: None,
            new_base: Some(new_list.clone()),
            override_value: None,
            reason: PrefabConflictReason::UnknownBase,
        }));
    }
    for (key, fields) in &patch.patch {
        for (rel_path, value) in fields {
            emitted = true;
            outcomes.push(PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                entity,
                component: component.clone(),
                path: Some(append_key_path(list_path, key, Some(rel_path))),
                old_base: None,
                new_base: Some(new_list.clone()),
                override_value: Some(value.clone()),
                reason: PrefabConflictReason::UnknownBase,
            }));
        }
    }
    if !emitted {
        outcomes.push(PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
            entity,
            component: component.clone(),
            path: Some(list_path.clone()),
            old_base: None,
            new_base: Some(new_list.clone()),
            override_value: None,
            reason: PrefabConflictReason::UnknownBase,
        }));
    }
}

fn index_keyed_list(
    list: &ComponentValue,
    key_member: &str,
) -> Option<BTreeMap<ComponentPropertyKey, ComponentValue>> {
    let ComponentValue::List(items) = list else {
        return None;
    };
    let mut map = BTreeMap::new();
    for item in items {
        let key = item
            .get(key_member)
            .and_then(|v| ComponentPropertyKey::from_value(v.into()))?;
        map.insert(key, item.clone());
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

fn reorder_already_satisfied(
    order: &[ComponentPropertyKey],
    key: &ComponentPropertyKey,
    anchor: &InsertAnchor,
) -> bool {
    let Some(pos) = order.iter().position(|k| k == key) else {
        return false;
    };
    match anchor {
        InsertAnchor::Start => pos == 0,
        InsertAnchor::End => pos + 1 == order.len(),
        InsertAnchor::Before(other) => order.get(pos + 1) == Some(other),
        InsertAnchor::After(other) => pos > 0 && order.get(pos - 1) == Some(other),
    }
}

fn key_moved_relative_to_shared_peers(
    old_order: &[ComponentPropertyKey],
    new_order: &[ComponentPropertyKey],
    key: &ComponentPropertyKey,
) -> bool {
    let shared: BTreeSet<&ComponentPropertyKey> =
        old_order.iter().filter(|k| new_order.contains(k)).collect();
    let old_pos = old_order
        .iter()
        .filter(|k| shared.contains(k))
        .position(|k| k == key);
    let new_pos = new_order
        .iter()
        .filter(|k| shared.contains(k))
        .position(|k| k == key);
    old_pos != new_pos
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

enum ReconcileView<'a> {
    Document(&'a SceneDocument),
    Expanded {
        scene: &'a ExpandedScene,
        instance: EntityUuid,
    },
}

impl<'a> ReconcileView<'a> {
    fn resolve(&self, ids: &[EntityUuid]) -> Option<&'a SceneEntity> {
        match self {
            Self::Document(doc) => match ids {
                [] => {
                    let mut roots = doc.entities.iter().filter(|row| row.parent.is_none());
                    roots.next().filter(|_| roots.next().is_none())
                }
                [id] => doc.entities.iter().find(|row| row.id == *id),
                _ => None,
            },
            Self::Expanded { scene, instance } => scene.resolve_target(*instance, ids),
        }
    }

    fn fallback_entity_id(&self, ids: &[EntityUuid]) -> EntityUuid {
        if let Some(last) = ids.last() {
            return *last;
        }
        match self {
            Self::Document(doc) => doc
                .entities
                .iter()
                .find(|row| row.parent.is_none())
                .map(|row| row.id)
                .unwrap_or_else(|| EntityUuid::try_from_uuid(uuid::Uuid::from_u128(1)).unwrap()),
            Self::Expanded { instance, .. } => *instance,
        }
    }
}

/// Reconciles a [`PrefabInstance`]'s sparse `overrides`, `override_baselines`, and
/// `keyed_list_patches` against a freshly expanded un-overridden parent prefab.
#[must_use]
pub fn reconcile_prefab_instance(
    new_parent_expanded: &ExpandedScene,
    instance_id: EntityUuid,
    instance: &PrefabInstance,
    schemas: &ComponentSchemaCatalog,
    declaring_assets: &BTreeMap<String, SceneAssetRecord>,
) -> PrefabReconcileReport {
    reconcile_sparse_layer(
        &ReconcileView::Expanded {
            scene: new_parent_expanded,
            instance: instance_id,
        },
        &instance.overrides,
        &instance.override_baselines,
        &instance.keyed_list_patches,
        schemas,
        declaring_assets,
    )
    .0
}

/// Reconciles a [`PrefabVariant`]'s sparse `overrides`, `override_baselines`, and
/// `keyed_list_patches` against its resolved base prefab document (or expanded base).
#[must_use]
pub fn reconcile_prefab_variant(
    new_base: &SceneDocument,
    variant: &PrefabVariant,
    schemas: &ComponentSchemaCatalog,
    declaring_assets: &BTreeMap<String, SceneAssetRecord>,
) -> PrefabReconcileReport {
    reconcile_sparse_layer(
        &ReconcileView::Document(new_base),
        &variant.overrides,
        &variant.override_baselines,
        &variant.keyed_list_patches,
        schemas,
        declaring_assets,
    )
    .0
}

/// Atomically reconciles a [`PrefabInstance`] against `new_parent_expanded`, applying any
/// caller-supplied conflict resolutions, pruning `RedundantWithNewBase` entries, and advancing
/// `override_baselines` ONLY after all remaining edits validate cleanly.
///
/// If any unresolved conflict remains, returns `Err(report)` without mutating `instance`.
pub fn apply_reconcile_to_instance(
    new_parent_expanded: &ExpandedScene,
    instance_id: EntityUuid,
    instance: &mut PrefabInstance,
    schemas: &ComponentSchemaCatalog,
    declaring_assets: &BTreeMap<String, SceneAssetRecord>,
    resolutions: &BTreeMap<
        (EntityUuid, ComponentTypeId, Option<ComponentFieldPath>),
        PrefabConflictResolution,
    >,
) -> Result<PrefabReconcileReport, PrefabReconcileReport> {
    let mut candidate = instance.clone();
    let report = apply_reconcile_to_sparse_layer(
        &ReconcileView::Expanded {
            scene: new_parent_expanded,
            instance: instance_id,
        },
        &mut candidate.overrides,
        &mut candidate.override_baselines,
        &mut candidate.keyed_list_patches,
        schemas,
        declaring_assets,
        resolutions,
    )?;
    *instance = candidate;
    Ok(report)
}

/// Atomically reconciles a [`PrefabVariant`] against `new_base`, pruning redundant entries and
/// advancing `override_baselines` ONLY when zero unresolved conflicts remain and all surviving
/// edits validate cleanly.
pub fn apply_reconcile_to_variant(
    new_base: &SceneDocument,
    variant: &mut PrefabVariant,
    schemas: &ComponentSchemaCatalog,
    declaring_assets: &BTreeMap<String, SceneAssetRecord>,
    resolutions: &BTreeMap<
        (EntityUuid, ComponentTypeId, Option<ComponentFieldPath>),
        PrefabConflictResolution,
    >,
) -> Result<PrefabReconcileReport, PrefabReconcileReport> {
    let mut candidate = variant.clone();
    let report = apply_reconcile_to_sparse_layer(
        &ReconcileView::Document(new_base),
        &mut candidate.overrides,
        &mut candidate.override_baselines,
        &mut candidate.keyed_list_patches,
        schemas,
        declaring_assets,
        resolutions,
    )?;
    *variant = candidate;
    Ok(report)
}

struct EvaluatedOverride {
    address: String,
    path: Option<PrefabOverridePath>,
    outcome: PrefabOverrideOutcome,
    new_baseline: Option<OverrideBaseline>,
}

struct EvaluatedListPatch {
    address: String,
    path: Option<PrefabOverridePath>,
    outcomes: Vec<PrefabOverrideOutcome>,
    merged_patch: Option<KeyedListPatch>,
    new_baseline: Option<OverrideBaseline>,
}

fn reconcile_sparse_layer(
    view: &ReconcileView<'_>,
    overrides: &BTreeMap<String, RawRon>,
    override_baselines: &BTreeMap<String, OverrideBaseline>,
    keyed_list_patches: &BTreeMap<String, RawKeyedListPatch>,
    schemas: &ComponentSchemaCatalog,
    declaring_assets: &BTreeMap<String, SceneAssetRecord>,
) -> (
    PrefabReconcileReport,
    Vec<EvaluatedOverride>,
    Vec<EvaluatedListPatch>,
) {
    let mut eval_overrides = Vec::with_capacity(overrides.len());
    let mut eval_patches = Vec::with_capacity(keyed_list_patches.len());
    let mut all_outcomes = Vec::new();

    for (address, raw) in overrides {
        let eval = evaluate_override(
            view,
            address,
            raw,
            override_baselines.get(address),
            schemas,
            declaring_assets,
        );
        all_outcomes.push(eval.outcome.clone());
        eval_overrides.push(eval);
    }

    for (address, raw_patch) in keyed_list_patches {
        let eval = evaluate_list_patch(
            view,
            address,
            raw_patch,
            override_baselines.get(address),
            schemas,
            declaring_assets,
        );
        all_outcomes.extend(eval.outcomes.iter().cloned());
        eval_patches.push(eval);
    }

    (
        PrefabReconcileReport {
            outcomes: all_outcomes,
        },
        eval_overrides,
        eval_patches,
    )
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
        let entity = view.fallback_entity_id(&[]);
        return EvaluatedOverride {
            address: address.to_owned(),
            path: None,
            outcome: PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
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
        let entity = view.fallback_entity_id(&ids);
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
        let entity = view.fallback_entity_id(&[]);
        return EvaluatedListPatch {
            address: address.to_owned(),
            path: None,
            outcomes: vec![PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                entity,
                component: ComponentTypeId::new("unknown.InvalidPath"),
                path: None,
                old_base: None,
                new_base: None,
                override_value: None,
                reason: PrefabConflictReason::IncompatibleValueShape,
            })],
            merged_patch: None,
            new_baseline: None,
        };
    };
    let Some(target) = view.resolve(&ids) else {
        let entity = view.fallback_entity_id(&ids);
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
                entity,
                component,
                path: field,
                old_base: None,
                new_base: None,
                override_value: None,
                reason: PrefabConflictReason::EntityRemovedInBase,
            })],
            merged_patch: None,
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
                entity,
                component,
                path: field,
                old_base: None,
                new_base: None,
                override_value: None,
                reason,
            })],
            merged_patch: None,
            new_baseline: None,
        };
    };

    let component = path.component().clone();
    let Some(record) = target.components.get(&component) else {
        return EvaluatedListPatch {
            address: address.to_owned(),
            path: Some(path.clone()),
            outcomes: vec![PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                entity,
                component,
                path: Some(path.field().clone()),
                old_base: None,
                new_base: None,
                override_value: None,
                reason: PrefabConflictReason::ComponentRemovedInBase,
            })],
            merged_patch: None,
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
                entity,
                component,
                path: Some(path.field().clone()),
                old_base: None,
                new_base: None,
                override_value: None,
                reason: PrefabConflictReason::UnknownBase,
            })],
            merged_patch: None,
            new_baseline: None,
        };
    };
    if *version != schema.version() {
        return EvaluatedListPatch {
            address: address.to_owned(),
            path: Some(path.clone()),
            outcomes: vec![PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                entity,
                component,
                path: Some(path.field().clone()),
                old_base: None,
                new_base: None,
                override_value: None,
                reason: PrefabConflictReason::UnknownBase,
            })],
            merged_patch: None,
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
                entity,
                component,
                path: Some(path.field().clone()),
                old_base: None,
                new_base: None,
                override_value: None,
                reason: PrefabConflictReason::IncompatibleValueShape,
            })],
            merged_patch: None,
            new_baseline: None,
        };
    };

    let Ok(new_list) = value.read_path_with_schema(path.field(), schema) else {
        return EvaluatedListPatch {
            address: address.to_owned(),
            path: Some(path.clone()),
            outcomes: vec![PrefabOverrideOutcome::Conflict(PrefabThreeWayConflict {
                entity,
                component,
                path: Some(path.field().clone()),
                old_base: None,
                new_base: None,
                override_value: None,
                reason: PrefabConflictReason::FieldRemovedInBase,
            })],
            merged_patch: None,
            new_baseline: None,
        };
    };

    let old_list = baseline
        .filter(|b| !b.removed && b.schema_version == schema.version())
        .and_then(|b| b.value.as_ref())
        .and_then(|raw| path.decode_replacement(raw, schemas, declaring_assets).ok());

    let new_baseline = encode_override_value(&path, &new_list, schemas, declaring_assets)
        .ok()
        .map(|encoded| OverrideBaseline {
            value: Some(encoded),
            removed: false,
            schema_version: schema.version(),
        });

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
        new_baseline,
    }
}

fn apply_reconcile_to_sparse_layer(
    view: &ReconcileView<'_>,
    overrides: &mut BTreeMap<String, RawRon>,
    override_baselines: &mut BTreeMap<String, OverrideBaseline>,
    keyed_list_patches: &mut BTreeMap<String, RawKeyedListPatch>,
    schemas: &ComponentSchemaCatalog,
    declaring_assets: &BTreeMap<String, SceneAssetRecord>,
    resolutions: &BTreeMap<
        (EntityUuid, ComponentTypeId, Option<ComponentFieldPath>),
        PrefabConflictResolution,
    >,
) -> Result<PrefabReconcileReport, PrefabReconcileReport> {
    let (report, eval_overrides, eval_patches) = reconcile_sparse_layer(
        view,
        overrides,
        override_baselines,
        keyed_list_patches,
        schemas,
        declaring_assets,
    );

    // Verify every conflict has a caller-supplied resolution BEFORE mutating anything.
    let has_unresolved = report.conflicts().any(|conflict| {
        !resolutions.contains_key(&(
            conflict.entity,
            conflict.component.clone(),
            conflict.path.clone(),
        ))
    });
    if has_unresolved {
        return Err(report);
    }

    // Apply on clones first so validation errors never partially mutate.
    let mut next_overrides = overrides.clone();
    let mut next_baselines = override_baselines.clone();
    let mut next_patches = keyed_list_patches.clone();

    for eval in eval_overrides {
        match &eval.outcome {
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
                let key = (
                    conflict.entity,
                    conflict.component.clone(),
                    conflict.path.clone(),
                );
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
            continue;
        };
        let Some(path) = eval.path.as_ref() else {
            return Err(report);
        };
        for outcome in &eval.outcomes {
            if let PrefabOverrideOutcome::Conflict(conflict) = outcome {
                let key = (
                    conflict.entity,
                    conflict.component.clone(),
                    conflict.path.clone(),
                );
                let resolution = resolutions.get(&key).expect("verified conflict resolution");
                if let Some(full_path) = conflict.path.as_ref()
                    && let Some(tail) = full_path.segments().strip_prefix(path.field().segments())
                    && let Some((ComponentFieldPathSegment::Key(item_key), field_tail)) =
                        tail.split_first()
                {
                    match resolution {
                        PrefabConflictResolution::TakeIncoming => {
                            if field_tail.is_empty() {
                                merged.remove.remove(item_key);
                                merged.reorder.retain(|r| &r.key != item_key);
                                merged.patch.remove(item_key);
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
                            if !field_tail.is_empty() {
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

        if merged.is_empty() {
            next_patches.remove(&eval.address);
            next_baselines.remove(&eval.address);
        } else {
            // Validate merged patch against current parent list BEFORE committing!
            if let Ok((list_shape, _)) = decode_keyed_list_patch(
                path,
                &eval.address,
                &RawKeyedListPatch::default(),
                schemas,
                declaring_assets,
            ) && let Some(target) = view.resolve(path.child_path())
                && let Some(SceneComponent::Known { value, .. }) =
                    target.components.get(path.component())
                && let Some(schema) = find_schema(schemas, path.component())
                && let Ok(current_list) = value.read_path_with_schema(path.field(), schema)
                && merged
                    .validate_and_apply(&current_list, &list_shape)
                    .is_err()
            {
                return Err(report);
            }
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

    // Validate surviving scalar overrides against new_parent before committing.
    for (address, raw) in &next_overrides {
        let Ok((ids, tail)) = split_target(address) else {
            return Err(report);
        };
        let Some(target) = view.resolve(&ids) else {
            return Err(report);
        };
        let Ok(path) = PrefabOverridePath::parse_target(ids, tail, schemas, target) else {
            return Err(report);
        };
        if path
            .decode_replacement(raw, schemas, declaring_assets)
            .is_err()
        {
            return Err(report);
        }
    }

    *overrides = next_overrides;
    *override_baselines = next_baselines;
    *keyed_list_patches = next_patches;
    Ok(report)
}

#[allow(dead_code)]
fn _assert_schema_type(_: &ComponentSchema) {}

use std::{collections::BTreeMap, fmt};

use nara_core::EntityUuid;
use nara_reflect::{
    ComponentFieldPath, ComponentFieldPathError, ComponentSchemaCatalog, ComponentTypeId,
    ComponentValue, ComponentValueShape, same_representation,
};

use super::{
    super::{RawRon, SceneAssetRecord, SceneDocument, SceneEntity},
    PrefabOverrideError, PrefabOverridePath,
    address::split_target,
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

    fn read(&self, row: Option<&SceneEntity>) -> Result<ComponentValue, PrefabConflictReason> {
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
        value.read_path(path).map_err(|error| match error {
            ComponentFieldPathError::MissingField { .. }
            | ComponentFieldPathError::IndexOutOfBounds { .. } => FieldRemovedInBase,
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
            let previous = edit.read(before);
            let current = edit.read(after);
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

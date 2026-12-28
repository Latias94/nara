use std::collections::{BTreeMap, BTreeSet};

use nara_core::EntityUuid;
use nara_reflect::{
    BitmaskPatch, ComponentFieldPath, ComponentFieldPathError, ComponentFieldPathSegment,
    ComponentFieldSchema, ComponentTypeId, ComponentValue, ComponentValueShape, SetPatch,
    same_set_members,
};
use nara_scene::authoring::SceneEntity;

use super::{find_row, operations};
use crate::{EditorCommand, EditorSession, InspectorPatch};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SkippedWrite {
    AlreadySatisfied,
    NoOpRelativeToBase,
    CombinedPatch,
}

/// Rebase independent edits and retain why each omitted write was skipped.
pub(super) fn check(
    session: &EditorSession,
    baseline: &[SceneEntity],
    writes: &mut [(EntityUuid, EditorCommand)],
    changed: &BTreeSet<EntityUuid>,
) -> Result<BTreeMap<usize, SkippedWrite>, BTreeSet<EntityUuid>> {
    let mut skip = BTreeMap::new();
    let mut conflicts = BTreeSet::new();
    let mut replacements = Vec::new();
    for (index, (entity, command)) in writes.iter().enumerate() {
        if !changed.contains(entity) || skip.contains_key(&index) {
            continue;
        }
        let result = (|| {
            let (component, path) = field(command)?;
            if operations::is_transform(component.as_str()) {
                return None;
            }
            let schema = session.registry().schema(component)?;
            let root = comparison_path(path);
            let value = |row: &SceneEntity| -> Option<ComponentValue> {
                let record = row.components.get(component)?;
                if record.version() != schema.version() {
                    return None;
                }
                match record.value()?.get_path(&root) {
                    Ok(value) => Some(value.clone()),
                    Err(ComponentFieldPathError::MissingField { .. }) => schema
                        .fields()
                        .iter()
                        .find(|field| field.path() == &root)?
                        .default_value()
                        .cloned(),
                    Err(_) => None,
                }
            };
            let base = value(find_row(baseline, *entity)?)?;
            let current = value(find_row(&session.preview_scene().entities, *entity)?)?;
            if base == current {
                return Some(());
            }
            if &root != path {
                return None; // Indexed and variant paths depend on the containing value.
            }
            let overlapping = writes
                .iter()
                .enumerate()
                .filter(|(_, (other_entity, write))| {
                    entity == other_entity
                        && field(write).is_some_and(|(key, other_path)| {
                            key == component
                                && (other_path.segments().starts_with(path.segments())
                                    || path.segments().starts_with(other_path.segments()))
                        })
                });
            match command {
                EditorCommand::SetField { value, .. } => {
                    if overlapping.count() != 1 || (value != &current && value != &base) {
                        return None;
                    }
                    skip.insert(
                        index,
                        if value == &current {
                            SkippedWrite::AlreadySatisfied
                        } else {
                            SkippedWrite::NoOpRelativeToBase
                        },
                    );
                }
                EditorCommand::PatchField { .. } => {
                    let field = operations::patch_field(session, component, path).ok()?;
                    let mut proposed = base.clone();
                    let mut redundant = Vec::new();
                    for (other, (_, write)) in overlapping {
                        let EditorCommand::PatchField {
                            path: other_path,
                            patch,
                            ..
                        } = write
                        else {
                            return None;
                        };
                        if other_path != path {
                            return None;
                        }
                        proposed = patch.apply(&proposed, field).ok()?;
                        if other != index {
                            redundant.push(other);
                        }
                    }
                    // Only the net delta is a write. Applying the original sequence to the live
                    // field could undo a user's change even when the proposed delta is empty.
                    let patch = rebase_delta(field, &base, &current, &proposed)?;
                    skip.extend(
                        redundant
                            .into_iter()
                            .map(|i| (i, SkippedWrite::CombinedPatch)),
                    );
                    replacements.push((index, patch));
                }
                _ => return None,
            }
            Some(())
        })();
        if result.is_none() {
            conflicts.insert(*entity);
        }
    }
    if !conflicts.is_empty() {
        return Err(conflicts);
    }
    for (index, replacement) in replacements {
        if let EditorCommand::PatchField { patch, .. } = &mut writes[index].1 {
            *patch = replacement;
        }
    }
    Ok(skip)
}

fn field(command: &EditorCommand) -> Option<(&ComponentTypeId, &ComponentFieldPath)> {
    match command {
        EditorCommand::SetField {
            component, path, ..
        }
        | EditorCommand::PatchField {
            component, path, ..
        } => Some((component, path)),
        _ => None,
    }
}

fn comparison_path(path: &ComponentFieldPath) -> ComponentFieldPath {
    path.segments()
        .iter()
        .take_while(|segment| matches!(segment, ComponentFieldPathSegment::Field(_)))
        .cloned()
        .collect()
}

fn rebase_delta(
    field: &ComponentFieldSchema,
    base: &ComponentValue,
    current: &ComponentValue,
    proposed: &ComponentValue,
) -> Option<InspectorPatch> {
    match (field.shape(), base, current, proposed) {
        (
            ComponentValueShape::Bitmask { .. },
            ComponentValue::U64(base),
            ComponentValue::U64(current),
            ComponentValue::U64(proposed),
        ) => {
            let net = base ^ proposed;
            ((base ^ current) & net == 0).then_some(InspectorPatch::Bitmask(BitmaskPatch {
                set: net & proposed,
                clear: net & base,
            }))
        }
        (shape @ ComponentValueShape::Set { item }, _, _, _) => {
            let add = set_difference(proposed, base, shape)?;
            let remove = set_difference(base, proposed, shape)?;
            let members = ComponentValue::List(add.iter().chain(&remove).cloned().collect());
            let outside_base = ComponentValue::List(set_difference(&members, base, shape)?);
            let outside_current = ComponentValue::List(set_difference(&members, current, shape)?);
            same_set_members(item, &outside_base, &outside_current)
                .then_some(InspectorPatch::Set(SetPatch { add, remove }))
        }
        _ => None,
    }
}

fn set_difference(
    left: &ComponentValue,
    right: &ComponentValue,
    shape: &ComponentValueShape,
) -> Option<Vec<ComponentValue>> {
    let ComponentValue::List(remove) = right else {
        return None;
    };
    match (SetPatch {
        add: Vec::new(),
        remove: remove.clone(),
    })
    .apply(left, shape)
    .ok()?
    {
        ComponentValue::List(members) => Some(members),
        _ => None,
    }
}

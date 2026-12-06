use std::collections::BTreeSet;

use nara_core::EntityUuid;
use nara_reflect::{
    ComponentFieldPath, ComponentFieldPathError, ComponentFieldPathSegment, ComponentTypeId,
    ComponentValue, ComponentValueShape, same_set_members,
};
use nara_scene::authoring::SceneEntity;

use super::{find_row, operations};
use crate::{EditorCommand, EditorSession, InspectorPatch};

/// Returns the indexes of converged assignments, or the entities with overlapping writes.
pub(super) fn check(
    session: &EditorSession,
    baseline: &[SceneEntity],
    writes: &[(EntityUuid, EditorCommand)],
    changed: &BTreeSet<EntityUuid>,
) -> Result<BTreeSet<usize>, BTreeSet<EntityUuid>> {
    let mut converged = BTreeSet::new();
    let mut conflicts = BTreeSet::new();
    for (index, (entity, command)) in writes.iter().enumerate() {
        if !changed.contains(entity) {
            continue;
        }
        let result = field(command)
            .zip(find_row(baseline, *entity))
            .zip(find_row(&session.preview_scene().entities, *entity))
            .and_then(|(((component, path), base), current)| {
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
                    let value = record.value()?;
                    match value.get_path(&root) {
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
                let base = value(base)?;
                let current = value(current)?;
                if base == current {
                    return Some(false);
                }
                if &root != path {
                    return None; // Indexed and variant paths depend on the containing value.
                }
                // A changed field needs an unambiguous proposed value or delta. Sequential
                // writes to overlapping paths still work whenever those paths have stayed put.
                if writes
                    .iter()
                    .enumerate()
                    .any(|(other, (other_entity, write))| {
                        index != other
                            && entity == other_entity
                            && field(write).is_some_and(|(key, other_path)| {
                                key == component
                                    && (other_path.segments().starts_with(path.segments())
                                        || path.segments().starts_with(other_path.segments()))
                            })
                    })
                {
                    return None;
                }
                match command {
                    EditorCommand::SetField { value, .. } => {
                        (value == &current || value == &base).then_some(true)
                    }
                    EditorCommand::PatchField { patch, .. } => {
                        let field = operations::patch_field(session, component, path).ok()?;
                        disjoint(patch, field.shape(), &base, &current).then_some(false)
                    }
                    _ => None,
                }
            });
        match result {
            Some(true) => {
                converged.insert(index);
            }
            Some(false) => {}
            None => {
                conflicts.insert(*entity);
            }
        }
    }
    if conflicts.is_empty() {
        Ok(converged)
    } else {
        Err(conflicts)
    }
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

fn disjoint(
    patch: &InspectorPatch,
    shape: &ComponentValueShape,
    base: &ComponentValue,
    current: &ComponentValue,
) -> bool {
    match (patch, shape, base, current) {
        (
            InspectorPatch::Bitmask(patch),
            _,
            ComponentValue::U64(base),
            ComponentValue::U64(current),
        ) => (base ^ current) & (patch.set | patch.clear) == 0,
        (
            InspectorPatch::Set(patch),
            ComponentValueShape::Set { item },
            ComponentValue::List(base),
            ComponentValue::List(current),
        ) => patch.add.iter().chain(&patch.remove).all(|key| {
            let contains = |members: &[ComponentValue]| {
                members.iter().any(|member| {
                    member == key
                        || matches!(
                            item.as_ref(),
                            ComponentValueShape::AssetRef { .. }
                                | ComponentValueShape::AssetProductRef { .. }
                        ) && same_set_members(
                            item,
                            &ComponentValue::List(vec![member.clone()]),
                            &ComponentValue::List(vec![key.clone()]),
                        )
                })
            };
            contains(base) == contains(current)
        }),
        _ => false,
    }
}

use nara_asset::AssetRef;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use nara_core::{AssetId, EntityUuid};
use nara_reflect::{
    ComponentCodecError, ComponentFieldPathError, ComponentSchema, ComponentValue,
    ComponentValueShape, decode_asset_reference_value, same_set_members, validate_component_value,
};
use nara_scene::authoring::{SceneDocument, SceneEntity, prefab::ExpandedScene};

use super::{EditorCommand, EditorError, SceneProjection, prefabs};
use crate::EditorRegistry;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct RowSlot {
    pub(super) authored: usize,
    pub(super) projected: Option<usize>,
}

pub(super) fn local_slots(
    scene: &SceneDocument,
    projection: &SceneProjection,
    command: &EditorCommand,
    allow_unresolved_prefabs: bool,
) -> Option<Vec<RowSlot>> {
    if !allow_unresolved_prefabs && matches!(projection, SceneProjection::AwaitingPrefabs) {
        return None;
    }
    let mut entities = BTreeSet::new();
    if !collect_row_targets(command, &mut entities) {
        return None;
    }
    let expanded = projection.expanded();
    entities
        .into_iter()
        .map(|entity| {
            let authored = row_index(scene, entity)?;
            if scene.entities[authored].prefab.is_some() {
                return None;
            }
            let projected = match expanded {
                Some(expanded) => Some(row_index(&expanded.document, entity)?),
                None => None,
            };
            Some(RowSlot {
                authored,
                projected,
            })
        })
        .collect()
}

fn collect_row_targets(command: &EditorCommand, targets: &mut BTreeSet<EntityUuid>) -> bool {
    match command {
        EditorCommand::Rename { entity, .. } => {
            targets.insert(*entity);
            true
        }
        EditorCommand::SetField { entities, .. }
        | EditorCommand::PatchField { entities, .. }
        | EditorCommand::SetComponent { entities, .. }
        | EditorCommand::RemoveComponent { entities, .. } => {
            targets.extend(entities.iter().copied());
            true
        }
        EditorCommand::Batch(commands) => commands
            .iter()
            .all(|command| collect_row_targets(command, targets)),
        EditorCommand::DeclareAsset(_)
        | EditorCommand::Create(_)
        | EditorCommand::Delete(_)
        | EditorCommand::Reparent { .. }
        | EditorCommand::RevertPrefabOverride(_)
        | EditorCommand::RevertPrefabOverrideToLayer { .. } => false,
    }
}

/// These commands preserve IDs, parents and aliases. Component writes admit payloads through
/// the registry's validated keys and versions, and removals only drop previously admitted data.
pub(super) fn prepare_rows(
    scene: &SceneDocument,
    registry: &EditorRegistry,
    slots: Vec<RowSlot>,
    command: EditorCommand,
) -> Result<Vec<(RowSlot, SceneEntity)>, EditorError> {
    let mut affected = SceneDocument::new(scene.id);
    affected.entities = slots
        .iter()
        .map(|slot| scene.entities[slot.authored].clone())
        .collect();
    apply_command(
        &mut affected,
        registry,
        &BTreeMap::new(),
        &mut EditProjection::default(),
        command,
    )?;
    Ok(slots
        .into_iter()
        .zip(affected.entities)
        .filter(|(slot, row)| scene.entities[slot.authored] != *row)
        .collect())
}

pub(super) fn prepare_document(
    scene: &SceneDocument,
    registry: &EditorRegistry,
    sources: &BTreeMap<AssetId, SceneDocument>,
    expanded: Option<&Arc<ExpandedScene>>,
    command: EditorCommand,
) -> Result<Option<(SceneDocument, SceneProjection)>, EditorError> {
    let mut after = scene.clone();
    let mut projection = EditProjection {
        initial: expanded,
        ..Default::default()
    };
    apply_command(&mut after, registry, sources, &mut projection, command)?;
    after.entities.sort_unstable_by_key(|row| row.id);
    if *scene == after {
        return Ok(None);
    }
    after.validate()?;
    let projection = SceneProjection::admitted(prefabs::expand(&after, sources, registry)?);
    Ok(Some((after, projection)))
}

#[derive(Default)]
struct EditProjection<'a> {
    initial: Option<&'a Arc<ExpandedScene>>,
    changed: BTreeSet<EntityUuid>,
}

impl<'a> EditProjection<'a> {
    fn before_edit(&mut self, entity: EntityUuid) -> Option<&'a Arc<ExpandedScene>> {
        self.initial.filter(|_| self.changed.insert(entity))
    }
}

fn apply_command(
    scene: &mut SceneDocument,
    registry: &EditorRegistry,
    prefabs: &BTreeMap<AssetId, SceneDocument>,
    projection: &mut EditProjection<'_>,
    command: EditorCommand,
) -> Result<(), EditorError> {
    match command {
        EditorCommand::DeclareAsset(asset) => prefabs::declare_asset(&mut scene.assets, asset),
        EditorCommand::Create(entity) => {
            projection.initial = None;
            if scene.entities.iter().any(|row| row.id == entity.id) {
                return Err(EditorError::DuplicateEntity(entity.id));
            }
            check_name(&entity.name)?;
            for (component, record) in entity.components.iter().chain(
                entity
                    .prefab
                    .iter()
                    .flat_map(|mount| &mount.added_components),
            ) {
                if let (Some(schema), Some(value)) = (registry.schema(component), record.value())
                    && schema.version() == record.version()
                {
                    validate_compact_assets(schema, value)?;
                }
            }
            scene.entities.push(entity);
        }
        EditorCommand::Delete(entities) => {
            projection.initial = None;
            delete_subtrees(scene, entities)?;
        }
        EditorCommand::Rename { entity, name } => {
            check_name(&name)?;
            row_mut(scene, entity)?.name = name;
        }
        EditorCommand::Reparent { entities, parent } => {
            projection.initial = None;
            super::reparent::preserve_world(scene, registry, prefabs, entities, parent)?;
        }
        EditorCommand::SetField {
            entities,
            component,
            path,
            value,
        } => {
            let schema = registry.editable(&component)?;
            prefabs::check_editable_field(schema, &path)?;
            let mut requirement: Option<crate::ColliderProduct> = None;
            for entity in entities {
                let view = projection.before_edit(entity);
                let inherited = prefabs::projection(scene, prefabs, registry, view, entity)?;
                if crate::collider::mesh_slot(&component, &path) {
                    let source = inherited.as_ref().map_or(&*scene, |p| &p.document);
                    let kind = prefabs::row(source, entity)
                        .and_then(|r| r.components.get(&component))
                        .and_then(|r| r.value())
                        .and_then(crate::ColliderProduct::for_value);
                    requirement = Some(
                        kind.and_then(|kind| {
                            requirement.map_or(Some(kind), |prev| prev.intersection(kind))
                        })
                        .ok_or_else(|| {
                            ComponentCodecError::invalid_field(
                                "mesh",
                                "a common collider product kind for this selection",
                            )
                        })?,
                    );
                }
                prefabs::set_field(
                    scene,
                    registry,
                    inherited.as_deref(),
                    entity,
                    schema,
                    &path,
                    &value,
                )?;
            }
        }
        EditorCommand::SetComponent {
            entities,
            component,
            value,
        } => {
            let schema = registry.editable(&component)?;
            let payload = prefabs::known(&component, &value, schema)?;
            validate_component_value(schema, payload)?;
            validate_compact_assets(schema, payload)?;
            for entity in entities {
                let view = projection.before_edit(entity);
                prefabs::set_component(scene, prefabs, registry, view, entity, &component, &value)?;
            }
        }
        EditorCommand::PatchField {
            entities,
            component,
            path,
            patch,
        } => {
            let schema = registry.editable(&component)?;
            prefabs::check_editable_field(schema, &path)?;
            let field = schema
                .fields()
                .iter()
                .find(|field| field.path() == &path)
                .ok_or_else(|| EditorError::ReadOnlyField(path.clone()))?;
            for entity in BTreeSet::from_iter(entities) {
                let view = projection.before_edit(entity);
                let inherited = prefabs::projection(scene, prefabs, registry, view, entity)?;
                let row = if let Some(expanded) = &inherited {
                    if scene.variant.is_some() {
                        prefabs::row(&expanded.document, entity)
                            .ok_or(EditorError::MissingEntity(entity))?
                    } else {
                        let origin = expanded
                            .provenance
                            .get(&entity)
                            .ok_or(EditorError::MissingEntity(entity))?;
                        expanded
                            .resolve_target(origin.instance, &origin.child_path)
                            .ok_or(EditorError::MissingEntity(entity))?
                    }
                } else {
                    row_mut(scene, entity)?
                };
                let record = row.components.get(&component).ok_or_else(|| {
                    EditorError::MissingComponent {
                        entity,
                        component: component.clone(),
                    }
                })?;
                let current = prefabs::known(&component, record, schema)?;
                let current = match current.get_path(&path) {
                    Ok(value) => value,
                    Err(ComponentFieldPathError::MissingField { .. }) => field
                        .default_value()
                        .ok_or_else(|| ComponentCodecError::missing_field(path.to_string()))?,
                    Err(error) => return Err(error.into()),
                };
                let next = patch.apply(current, field)?;
                let changed = match field.shape() {
                    ComponentValueShape::Set { item } => !same_set_members(item, current, &next),
                    _ => next != *current,
                };
                if changed {
                    if let (Some(expanded), crate::InspectorPatch::KeyedList(keyed_patch)) =
                        (inherited.as_deref(), &patch)
                    {
                        prefabs::store_keyed_list_patch(
                            scene,
                            registry,
                            expanded,
                            entity,
                            schema,
                            &path,
                            keyed_patch,
                            &next,
                        )?;
                    } else {
                        prefabs::set_field(
                            scene,
                            registry,
                            inherited.as_deref(),
                            entity,
                            schema,
                            &path,
                            &next,
                        )?;
                    }
                }
            }
        }
        EditorCommand::RemoveComponent {
            entities,
            component,
        } => {
            projection.initial = None;
            for entity in entities {
                prefabs::remove_component(scene, prefabs, registry, entity, &component)?;
            }
        }
        EditorCommand::RevertPrefabOverride(edit) => {
            projection.initial = None;
            prefabs::revert(scene, &edit, registry, prefabs)?;
        }
        EditorCommand::RevertPrefabOverrideToLayer { edit, target } => {
            projection.initial = None;
            prefabs::revert_to_layer(scene, &edit, target, registry, prefabs)?;
        }
        EditorCommand::Batch(commands) => {
            for command in commands {
                apply_command(scene, registry, prefabs, projection, command)?;
            }
        }
    }
    Ok(())
}

pub(super) fn validate_compact_assets(
    schema: &ComponentSchema,
    value: &ComponentValue,
) -> Result<(), EditorError> {
    for field in schema.fields() {
        if let Some(value) = value.get_path(field.path()).ok().or(field.default_value())
            && !contains_compact_assets(field.shape(), value)
        {
            return Err(EditorError::NonCompactAssetReference(field.path().clone()));
        }
    }
    Ok(())
}

/// Reports whether this schema value contains a compact, scene-local asset alias.
pub fn contains_compact_assets(shape: &ComponentValueShape, value: &ComponentValue) -> bool {
    walk_asset_references(value, Some(shape), &mut |reference| {
        !matches!(reference, AssetRef::Path(_))
    })
}

/// Visits effective asset references until the visitor returns false.
pub(super) fn walk_asset_references(
    value: &ComponentValue,
    shape: Option<&ComponentValueShape>,
    visit: &mut impl FnMut(AssetRef) -> bool,
) -> bool {
    use ComponentValue as Value;
    use ComponentValueShape as Shape;
    match (shape, value) {
        (Some(Shape::Optional { value: inner }), value) if !matches!(value, Value::Null) => {
            walk_asset_references(value, Some(inner), visit)
        }
        (Some(Shape::AssetRef { .. } | Shape::AssetProductRef { .. }), _) => {
            decode_asset_reference_value(value).is_ok_and(visit)
        }
        (Some(Shape::Enum { variants }), Value::Map(values)) => {
            let Some((name, payload)) = values.first_key_value() else {
                return true;
            };
            variants
                .iter()
                .find(|variant| variant.name == *name)
                .and_then(|variant| variant.payload.as_ref())
                .is_none_or(|shape| walk_asset_references(payload, Some(shape), visit))
        }
        (Some(Shape::Record { members }), Value::Map(items)) => members.iter().all(|member| {
            items
                .get(&member.name)
                .or(member.default_value.as_ref())
                .is_none_or(|value| walk_asset_references(value, Some(&member.shape), visit))
        }),
        (
            Some(Shape::List { item } | Shape::KeyedList { item, .. } | Shape::Set { item }),
            Value::List(items),
        ) => items
            .iter()
            .all(|value| walk_asset_references(value, Some(item), visit)),
        (Some(Shape::Map { value: inner }), Value::Map(items)) => items
            .values()
            .all(|value| walk_asset_references(value, Some(inner), visit)),
        (None | Some(Shape::DynamicMap { .. }), Value::Map(items)) => items
            .values()
            .all(|value| walk_asset_references(value, None, visit)),
        (None, Value::List(items)) => items
            .iter()
            .all(|value| walk_asset_references(value, None, visit)),
        (None | Some(Shape::StableAssetRef { .. }), Value::AssetReference(id)) => {
            visit(AssetRef::StableId(*id))
        }
        _ => true,
    }
}

fn check_name(name: &str) -> Result<(), EditorError> {
    if name.trim().is_empty() {
        Err(EditorError::EmptyName)
    } else {
        Ok(())
    }
}

pub(super) fn row_index(scene: &SceneDocument, entity: EntityUuid) -> Option<usize> {
    let index = scene
        .entities
        .binary_search_by_key(&entity, |row| row.id)
        .ok()?;
    scene
        .entities
        .get(index)
        .is_some_and(|row| row.id == entity)
        .then_some(index)
}

pub(super) fn row_mut(
    scene: &mut SceneDocument,
    entity: EntityUuid,
) -> Result<&mut SceneEntity, EditorError> {
    let index = row_index(scene, entity)
        .or_else(|| scene.entities.iter().position(|row| row.id == entity))
        .ok_or(EditorError::MissingEntity(entity))?;
    Ok(&mut scene.entities[index])
}

fn delete_subtrees(
    scene: &mut SceneDocument,
    entities: Vec<EntityUuid>,
) -> Result<(), EditorError> {
    let mut children = BTreeMap::<_, Vec<_>>::new();
    let mut present = BTreeSet::new();
    for row in &scene.entities {
        present.insert(row.id);
        if let Some(parent) = row.parent {
            children.entry(parent).or_default().push(row.id);
        }
    }
    let mut removed = BTreeSet::new();
    let mut pending = entities;
    while let Some(entity) = pending.pop() {
        if !present.contains(&entity) {
            return Err(EditorError::MissingEntity(entity));
        }
        if removed.insert(entity) {
            pending.extend(children.remove(&entity).unwrap_or_default());
        }
    }
    scene.entities.retain(|row| !removed.contains(&row.id));
    Ok(())
}

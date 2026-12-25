use std::collections::{BTreeMap, BTreeSet};

use nara_core::EntityUuid;
use nara_dev_protocol::editor_ipc::ProposalOpWire;
use nara_reflect::{
    BitmaskPatch, ComponentFieldPath, ComponentFieldSchema, ComponentTypeId, ComponentValueKind,
    ComponentValueShape, Schema, SetPatch,
};
use nara_scene::{
    authoring::{
        RawRon, SceneComponent, SceneDocument, SceneEntity, UnknownComponent,
        prefab::{PrefabOverridePath, decode_override_value},
    },
    spatial::Transform,
};

use super::ProposalError;
use nara_editor_core::{EditorCommand, EditorSession, InspectorPatch, check_editable_field};

pub(super) fn target(op: &ProposalOpWire) -> EntityUuid {
    match op {
        ProposalOpWire::SetField { entity, .. }
        | ProposalOpWire::SetTransform { entity, .. }
        | ProposalOpWire::CreateEntity { entity, .. }
        | ProposalOpWire::DeleteEntity { entity }
        | ProposalOpWire::PatchBitmask { entity, .. }
        | ProposalOpWire::PatchSet { entity, .. } => *entity,
    }
}

pub(super) fn is_transform(component: &str) -> bool {
    component == Transform::COMPONENT_ID
}

pub(super) fn is_placement(op: &ProposalOpWire) -> bool {
    match op {
        ProposalOpWire::CreateEntity { .. } | ProposalOpWire::SetTransform { .. } => true,
        ProposalOpWire::SetField {
            component,
            field_path,
            ..
        } if component == nara_scene::spatial::RenderOrder2d::COMPONENT_ID
            && field_path == "sub_order" =>
        {
            true
        }
        ProposalOpWire::SetField { component, .. }
        | ProposalOpWire::PatchBitmask { component, .. }
        | ProposalOpWire::PatchSet { component, .. } => is_transform(component),
        ProposalOpWire::DeleteEntity { .. } => false,
    }
}

pub(super) fn lower(
    session: &EditorSession,
    ops: &[&ProposalOpWire],
) -> Result<Vec<(EntityUuid, EditorCommand)>, ProposalError> {
    let authored = session.document().scene();
    let registry = session.registry();
    let mut creates = SceneDocument::new(authored.id);
    let mut parents = Vec::new();
    let mut writes = Vec::new();
    for &op in ops {
        let entity = target(op);
        let command = match op {
            ProposalOpWire::CreateEntity {
                parent,
                name,
                components_ron,
                ..
            } => {
                let mut row = SceneEntity::new(entity, name.as_deref().unwrap_or("Entity"));
                for (component, payload) in components_ron {
                    let id = ComponentTypeId::try_new(component).map_err(ProposalError::invalid)?;
                    let schema = registry.editable(&id).map_err(ProposalError::invalid)?;
                    row.components.insert(
                        id.clone(),
                        SceneComponent::Unknown(UnknownComponent {
                            type_id: id,
                            version: schema.version(),
                            raw: RawRon::from_ron(payload).map_err(ProposalError::invalid)?,
                        }),
                    );
                }
                creates.entities.push(row);
                parents.push(*parent);
                continue;
            }
            ProposalOpWire::DeleteEntity { .. } => continue,
            ProposalOpWire::SetTransform {
                translation,
                rotation,
                scale,
                ..
            } => {
                if !(translation.is_finite()
                    && rotation.is_finite()
                    && rotation.is_normalized()
                    && scale.is_finite())
                {
                    return Err(ProposalError::invalid(
                        "a proposed transform requires finite translation and scale and a unit quaternion",
                    ));
                }
                let id = ComponentTypeId::new(Transform::COMPONENT_ID);
                let schema = registry.editable(&id).map_err(ProposalError::invalid)?;
                let value = Transform {
                    translation: *translation,
                    rotation: *rotation,
                    scale: *scale,
                }
                .encode_component()
                .map_err(ProposalError::invalid)?;
                EditorCommand::SetComponent {
                    entities: vec![entity],
                    component: id,
                    value: SceneComponent::known(schema.version(), value),
                }
            }
            ProposalOpWire::SetField {
                component,
                field_path,
                value_ron,
                ..
            } => {
                let (component, path) = field_address(session, component, field_path)?;
                let address = PrefabOverridePath::new([], component.clone(), path.clone())
                    .map_err(ProposalError::invalid)?;
                let raw = RawRon::from_ron(value_ron).map_err(ProposalError::invalid)?;
                let value =
                    decode_override_value(&address, &raw, registry.catalog(), &authored.assets)
                        .map_err(ProposalError::invalid)?;
                EditorCommand::SetField {
                    entities: vec![entity],
                    component,
                    path,
                    value,
                }
            }
            ProposalOpWire::PatchBitmask {
                component,
                field_path,
                set_bits,
                clear_bits,
                ..
            } => {
                let (component, path) = field_address(session, component, field_path)?;
                let field = patch_field(session, &component, &path)?;
                let ComponentValueShape::Bitmask { bits, .. } = field.shape() else {
                    return Err(ProposalError::invalid(
                        "bitmask patches require a bitmask field",
                    ));
                };
                let patch = BitmaskPatch {
                    set: mask(set_bits, *bits)?,
                    clear: mask(clear_bits, *bits)?,
                };
                EditorCommand::PatchField {
                    entities: vec![entity],
                    component,
                    path,
                    patch: InspectorPatch::Bitmask(patch),
                }
            }
            ProposalOpWire::PatchSet {
                component,
                field_path,
                add,
                remove,
                ..
            } => {
                let (component, path) = field_address(session, component, field_path)?;
                let field = patch_field(session, &component, &path)?;
                let ComponentValueShape::Set { item } = field.shape() else {
                    return Err(ProposalError::invalid("set patches require a set field"));
                };
                let address = PrefabOverridePath::new([], component.clone(), path.clone())
                    .map_err(ProposalError::invalid)?;
                let decode = |keys: &[String]| {
                    let members = keys
                        .iter()
                        .map(|key| key_ron(item, key))
                        .collect::<Result<Vec<_>, _>>()?
                        .join(",");
                    let raw = RawRon::from_ron(&format!("[{members}]"))
                        .map_err(ProposalError::invalid)?;
                    // Use the compact codec for item decoding, including entity/asset IDs and aliases.
                    let nara_reflect::ComponentValue::List(members) =
                        decode_override_value(&address, &raw, registry.catalog(), &authored.assets)
                            .map_err(ProposalError::invalid)?
                    else {
                        return Err(ProposalError::invalid("expected a set of keys"));
                    };
                    Ok(members)
                };
                let patch = SetPatch {
                    add: decode(add)?,
                    remove: decode(remove)?,
                };
                EditorCommand::PatchField {
                    entities: vec![entity],
                    component,
                    path,
                    patch: InspectorPatch::Set(patch),
                }
            }
        };
        writes.push((entity, command));
    }
    if !creates.entities.is_empty() {
        creates.assets.clone_from(&authored.assets);
        let diagnostics = creates
            .resolve_unknown_components(registry.catalog().components())
            .map_err(ProposalError::invalid)?;
        if let Some(error) = diagnostics.first() {
            return Err(ProposalError::invalid(error));
        }
        if creates
            .entities
            .iter()
            .flat_map(|row| row.components.values())
            .any(|component| component.value().is_none())
        {
            return Err(ProposalError::invalid(
                "new entities require decodable components from the active schema catalog",
            ));
        }
    }
    // Attach parents after decoding. The final batch validates links in the complete scene.
    Ok(creates
        .entities
        .into_iter()
        .zip(parents)
        .map(|(mut row, parent)| {
            row.parent = parent;
            (row.id, EditorCommand::Create(row))
        })
        .chain(writes)
        .collect())
}

fn field_address(
    session: &EditorSession,
    component: &str,
    field_path: &str,
) -> Result<(ComponentTypeId, ComponentFieldPath), ProposalError> {
    let component = ComponentTypeId::try_new(component).map_err(ProposalError::invalid)?;
    let path = field_path.parse().map_err(ProposalError::invalid)?;
    let schema = session
        .registry()
        .editable(&component)
        .map_err(ProposalError::invalid)?;
    check_editable_field(schema, &path).map_err(ProposalError::invalid)?;
    Ok((component, path))
}

pub(super) fn patch_field<'a>(
    session: &'a EditorSession,
    component: &ComponentTypeId,
    path: &ComponentFieldPath,
) -> Result<&'a ComponentFieldSchema, ProposalError> {
    session
        .registry()
        .editable(component)
        .map_err(ProposalError::invalid)?
        .fields()
        .iter()
        .find(|field| field.path() == path)
        .ok_or_else(|| ProposalError::invalid(format_args!("no declared field at {path}")))
}

fn mask(positions: &[u8], width: u8) -> Result<u64, ProposalError> {
    positions.iter().try_fold(0, |mask, &bit| {
        if bit >= width || bit >= u64::BITS as u8 {
            return Err(ProposalError::invalid(format_args!(
                "bit index {bit} exceeds field width {width}"
            )));
        }
        Ok(mask | 1 << bit)
    })
}

fn key_ron(shape: &ComponentValueShape, key: &str) -> Result<String, ProposalError> {
    use ComponentValueKind as Kind;
    use ComponentValueShape as Shape;
    match shape {
        Shape::Scalar {
            kind: Kind::String, ..
        }
        | Shape::EntityRef
        | Shape::AssetRef { .. }
        | Shape::AssetProductRef { .. }
        | Shape::StableAssetRef { .. } => ron::to_string(key).map_err(ProposalError::invalid),
        Shape::Scalar {
            kind: Kind::Bool, ..
        } => key
            .parse::<bool>()
            .map(|v| v.to_string())
            .map_err(ProposalError::invalid),
        Shape::Scalar {
            kind: Kind::I64, ..
        } => key
            .parse::<i64>()
            .map(|v| v.to_string())
            .map_err(ProposalError::invalid),
        Shape::Scalar {
            kind: Kind::U64, ..
        }
        | Shape::Bitmask { .. } => key
            .parse::<u64>()
            .map(|v| v.to_string())
            .map_err(ProposalError::invalid),
        _ => Err(ProposalError::invalid("unsupported set key schema")),
    }
}

pub(super) fn delete_targets(ops: &[&ProposalOpWire]) -> BTreeSet<EntityUuid> {
    ops.iter()
        .filter_map(|op| match op {
            ProposalOpWire::DeleteEntity { entity } => Some(*entity),
            _ => None,
        })
        .collect()
}

/// The command implementation deletes subtrees. Require each authored member in the proposal;
/// prefab-generated rows are owned by their authored mount and disappear with that mount.
pub(super) fn check_deletion_closure(
    source: &SceneDocument,
    deletions: &BTreeSet<EntityUuid>,
) -> Result<(), BTreeSet<EntityUuid>> {
    if deletions.is_empty() {
        return Ok(());
    }
    let authored: BTreeSet<_> = source.entities.iter().map(|row| row.id).collect();
    let mut omitted: BTreeSet<_> = deletions.difference(&authored).copied().collect();
    for row in &source.entities {
        if row.parent.is_some_and(|parent| deletions.contains(&parent))
            && !deletions.contains(&row.id)
        {
            omitted.insert(row.id);
        }
    }
    if omitted.is_empty() {
        Ok(())
    } else {
        Err(omitted)
    }
}

pub(crate) fn check_references(
    before: &SceneDocument,
    proposed: &SceneDocument,
) -> BTreeSet<EntityUuid> {
    if before == proposed {
        return BTreeSet::new();
    }
    let old: BTreeMap<_, _> = before.entities.iter().map(|row| (row.id, row)).collect();
    let surviving: BTreeSet<_> = proposed.entities.iter().map(|row| row.id).collect();
    let mut conflicts = BTreeSet::new();
    for row in &proposed.entities {
        let missing: BTreeSet<_> = references(row).difference(&surviving).copied().collect();
        if missing.is_empty() {
            continue;
        }
        let previous = old
            .get(&row.id)
            .map_or_else(BTreeSet::new, |row| references(row));
        for reference in missing {
            if old.contains_key(&reference) || !previous.contains(&reference) {
                conflicts.extend([row.id, reference]);
            }
        }
    }
    conflicts
}

fn references(row: &SceneEntity) -> BTreeSet<EntityUuid> {
    use nara_reflect::ComponentValue;
    let mut stack: Vec<_> = row
        .components
        .values()
        .chain(
            row.prefab
                .iter()
                .flat_map(|mount| mount.added_components.values()),
        )
        .filter_map(SceneComponent::value)
        .collect();
    let mut references = BTreeSet::new();
    while let Some(value) = stack.pop() {
        match value {
            ComponentValue::EntityReference(id) => {
                references.insert(*id);
            }
            ComponentValue::List(list) => stack.extend(list),
            ComponentValue::Map(map) => stack.extend(map.values()),
            _ => {}
        }
    }
    references
}

/// Recognizes the built-in placement inputs and project fields that directly describe geometry.
pub(super) fn geometry_changed(before: &SceneEntity, after: &SceneEntity) -> bool {
    fn component_changed(
        component: &ComponentTypeId,
        before: Option<&SceneComponent>,
        after: Option<&SceneComponent>,
    ) -> bool {
        if before == after {
            return false;
        }
        matches!(
            component.as_str(),
            "nara.ColliderSource"
                | "nara.Collider3dSource"
                | "nara.RigidBody2d"
                | "nara.RigidBody3d"
                | "nara.Sprite3dSource"
                | "nara.SpriteSource"
                | "nara.TilemapSource"
                | "nara.Mesh3d"
                | "nara.ModelScene3dSource"
        ) || component.as_str().rsplit('.').next().is_some_and(|name| {
            name.starts_with("Nav") || name.contains("Collider") || name.contains("Mesh")
        }) || changed_geometry_fields(
            before.and_then(SceneComponent::value),
            after.and_then(SceneComponent::value),
        )
    }

    use nara_reflect::ComponentValue as Value;
    fn changed_geometry_fields(before: Option<&Value>, after: Option<&Value>) -> bool {
        fn fields(value: Option<&Value>) -> Option<&BTreeMap<String, Value>> {
            match value {
                Some(Value::Map(fields)) => Some(fields),
                _ => None,
            }
        }
        let old = fields(before);
        let next = fields(after);
        let differs = |name: &String| {
            let before = old.and_then(|fields| fields.get(name));
            let after = next.and_then(|fields| fields.get(name));
            before != after
                && (matches!(
                    name.as_str(),
                    "collider"
                        | "shape"
                        | "size"
                        | "dimensions"
                        | "extents"
                        | "half_extents"
                        | "radius"
                        | "mesh"
                        | "navmesh"
                        | "nav_mesh"
                        | "navigation"
                ) || changed_geometry_fields(before, after))
        };
        old.into_iter()
            .flat_map(|fields| fields.keys())
            .chain(next.into_iter().flat_map(|fields| fields.keys()))
            .any(differs)
    }

    before
        .components
        .keys()
        .chain(after.components.keys())
        .any(|id| component_changed(id, before.components.get(id), after.components.get(id)))
}

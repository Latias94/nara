use bevy_ecs::{entity::Entity, world::World};
use nara_reflect::{
    ComponentCodecError, ComponentFieldPath, ComponentTypeId, ComponentValue, ComponentValueKind,
    Schema, SchemaValue,
};
use nara_scene::{
    SceneRegistry, SchemaPropertyOps, SchemaPropertyValues,
    spatial::{MorphWeights3d, Transform3d},
};

use super::{
    KeyframeValue, PropertyAnimationError, PropertySample,
    staging::{CommitProperty, SchemaStage, ValidatedSchemaSlot},
};

pub(super) fn schema_properties(
    world: &World,
    component: &ComponentTypeId,
    builtin: impl FnOnce(&str) -> Option<SchemaPropertyOps>,
) -> Result<SchemaPropertyOps, PropertyAnimationError> {
    world
        .get_resource::<SceneRegistry>()
        .and_then(|registry| registry.schema_properties(component))
        .or_else(|| builtin(component.as_str()))
        .ok_or_else(|| PropertyAnimationError::MissingApplier(component.clone()))
}

pub(super) fn prepare_schema_property<T>(
    world: &World,
    entity: Entity,
    sample: &PropertySample<'_, T>,
    staged: &mut SchemaStage,
    next_slot: usize,
) -> Result<Option<CommitProperty>, PropertyAnimationError> {
    let ops = schema_properties(world, sample.component, |component| match component {
        Transform3d::COMPONENT_ID => Some(SchemaPropertyOps::of::<Transform3d>()),
        MorphWeights3d::COMPONENT_ID => Some(SchemaPropertyOps::of::<MorphWeights3d>()),
        _ => None,
    })?;
    let component = ops.values(world, entity)?;
    let schema = component.schema()?;
    let path = sample.path;
    let value = schema_value(component, &schema, path, &sample.value)?;
    let first_field = staged.value.is_none();
    let restore_path = ComponentFieldPath::new(path.segments().first().cloned());
    let validate_batch = schema.has_value_validator();
    component.stage_field(
        path,
        value.clone(),
        &schema,
        &mut staged.value,
        validate_batch,
    )?;
    let reinsert = first_field
        .then(|| ops.capture_restore(world, entity))
        .transpose()?;
    if validate_batch {
        let slot = staged.validated.get_or_insert_with(|| ValidatedSchemaSlot {
            slot: next_slot,
            ops,
            schema,
            entries: Vec::new(),
            restores: Vec::new(),
            reinsert,
        });
        if !slot
            .restores
            .iter()
            .any(|(existing, _)| existing == &restore_path)
        {
            let before = component.read_field(&restore_path)?;
            slot.restores.push((restore_path, before));
        }
        slot.entries.push((path.clone(), value));
        return Ok(None);
    }
    let before = component.read_field(&restore_path)?;
    let path = path.clone();
    Ok(Some(CommitProperty::schema(
        move |world| {
            ops.write_field(world, entity, &path, value, &schema)
                .is_ok()
        },
        move |world| {
            if let Ok(schema) = ops
                .values(world, entity)
                .and_then(|component| component.schema().map_err(Into::into))
            {
                let _ = ops.write_field(world, entity, &restore_path, before, &schema);
            }
        },
        reinsert,
    )))
}

impl ValidatedSchemaSlot {
    pub(super) fn into_commit(self, entity: Entity) -> CommitProperty {
        let Self {
            ops,
            schema,
            entries,
            restores,
            reinsert,
            ..
        } = self;
        CommitProperty::schema(
            move |world| ops.write_fields(world, entity, &entries, &schema).is_ok(),
            move |world| {
                if let Ok(schema) = ops
                    .values(world, entity)
                    .and_then(|component| component.schema().map_err(Into::into))
                {
                    let _ = ops.write_fields(world, entity, &restores, &schema);
                }
            },
            reinsert,
        )
    }
}

/// Checks one keyframe using the registered Schema and native field codec.
pub fn validate_schema_keyframe<T: Schema>(
    component: &T,
    path: &ComponentFieldPath,
    value: &KeyframeValue,
) -> Result<(), PropertyAnimationError> {
    validate_schema_property(component, path, value)
}

pub(super) fn validate_schema_property(
    component: &dyn SchemaPropertyValues,
    path: &ComponentFieldPath,
    value: &KeyframeValue,
) -> Result<(), PropertyAnimationError> {
    let schema = component.schema()?;
    let value = schema_value(component, &schema, path, value)?;
    component.validate_field(path, value, &schema)?;
    Ok(())
}

fn schema_value(
    component: &dyn SchemaPropertyValues,
    schema: &nara_reflect::TypeSchema,
    path: &ComponentFieldPath,
    value: &KeyframeValue,
) -> Result<ComponentValue, PropertyAnimationError> {
    let field = schema
        .field_at_path(path)
        .ok_or_else(|| ComponentCodecError::missing_field(path.to_string()))?;
    if field.is_read_only() {
        return Err(ComponentCodecError::ReadOnlyField {
            field: field.path().to_string(),
        }
        .into());
    }
    if let KeyframeValue::I64(value) = value {
        let relative = &path.segments()[field.path().segments().len()..];
        let kind = field.shape().path_kind(relative)?;
        if kind == Some(ComponentValueKind::U64)
            || kind.is_none() && matches!(component.read_field(path), Ok(ComponentValue::U64(_)))
        {
            let value = u64::try_from(*value)
                .map_err(|_| PropertyAnimationError::WrongValue(path.clone()))?;
            return Ok(ComponentValue::U64(value));
        }
    }
    Ok(match value {
        KeyframeValue::F32(value) => value.encode(),
        KeyframeValue::Vec2(value) => value.encode(),
        KeyframeValue::Vec3(value) => value.encode(),
        KeyframeValue::Vec4(value) => value.encode(),
        KeyframeValue::Quat(value) => value.encode(),
        KeyframeValue::Color(value) => value.encode(),
        KeyframeValue::Bool(value) => value.encode(),
        KeyframeValue::I64(value) => value.encode(),
        KeyframeValue::String(value) => value.encode(),
    }?)
}

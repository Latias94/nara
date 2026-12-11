use bevy_ecs::{component::ComponentMutability, entity::Entity, world::World};
use nara_reflect::{
    ComponentCodecError, ComponentFieldPath, ComponentTypeId, ComponentValue, Schema, TypeSchema,
    validate_component_value,
};

#[derive(Debug, thiserror::Error)]
pub enum SchemaPropertyError {
    #[error("no native schema is available for '{0}'")]
    MissingSchema(ComponentTypeId),
    #[error("the entity does not have component '{0}'")]
    MissingComponent(&'static str),
    #[error(transparent)]
    Codec(#[from] ComponentCodecError),
}

/// Native Schema values accessible on a decoded row or in a live world.
pub trait SchemaPropertyValues {
    fn schema(&self) -> Result<TypeSchema, ComponentCodecError>;

    fn read_field(&self, path: &ComponentFieldPath) -> Result<ComponentValue, ComponentCodecError>;

    /// Stages a field using the native codec. With deferred validation, the caller validates
    /// the combined candidate once all fields are staged.
    fn stage_field(
        &self,
        path: &ComponentFieldPath,
        value: ComponentValue,
        schema: &TypeSchema,
        staged: &mut Option<ComponentValue>,
        defer_validation: bool,
    ) -> Result<(), ComponentCodecError>;

    /// Checks a single field using the native codec before a complete candidate is available.
    fn validate_field(
        &self,
        path: &ComponentFieldPath,
        value: ComponentValue,
        schema: &TypeSchema,
    ) -> Result<(), ComponentCodecError> {
        self.stage_field(path, value, schema, &mut None, true)
    }
}

impl<T: Schema> SchemaPropertyValues for T {
    fn schema(&self) -> Result<TypeSchema, ComponentCodecError> {
        T::type_schema()
    }

    fn read_field(&self, path: &ComponentFieldPath) -> Result<ComponentValue, ComponentCodecError> {
        self.get_field(path)
    }

    fn stage_field(
        &self,
        path: &ComponentFieldPath,
        value: ComponentValue,
        schema: &TypeSchema,
        staged: &mut Option<ComponentValue>,
        defer_validation: bool,
    ) -> Result<(), ComponentCodecError> {
        if defer_validation {
            self.prepare_field_write_unvalidated(path, value, schema, staged)?;
        } else {
            self.prepare_field_write(path, value, schema, staged)?;
        }
        Ok(())
    }
}

type ReadComponent = fn(&World, Entity) -> Option<&dyn SchemaPropertyValues>;
type RestoreComponent = Box<dyn FnOnce(&mut World)>;
type CaptureRestore = fn(&World, Entity) -> Result<RestoreComponent, SchemaPropertyError>;
type WriteField = fn(
    &mut World,
    Entity,
    &ComponentFieldPath,
    ComponentValue,
    &TypeSchema,
) -> Result<(), SchemaPropertyError>;
type WriteFields = fn(
    &mut World,
    Entity,
    &[(ComponentFieldPath, ComponentValue)],
    &TypeSchema,
) -> Result<(), SchemaPropertyError>;

/// Type-erased native access to the fields of a registered Schema component.
#[derive(Clone, Copy)]
pub struct SchemaPropertyOps {
    component: &'static str,
    read: ReadComponent,
    capture: CaptureRestore,
    write: WriteField,
    write_batch: WriteFields,
}

impl SchemaPropertyOps {
    #[must_use]
    pub const fn of<T: Schema>() -> Self {
        Self {
            component: T::COMPONENT_ID,
            read: |world, entity| world.get::<T>(entity).map(|value| value as _),
            capture: capture_restore::<T>,
            write: write_field::<T>,
            write_batch: write_fields::<T>,
        }
    }

    pub fn values(
        self,
        world: &World,
        entity: Entity,
    ) -> Result<&dyn SchemaPropertyValues, SchemaPropertyError> {
        (self.read)(world, entity).ok_or(SchemaPropertyError::MissingComponent(self.component))
    }

    /// Captures the encoded component for reinsertion if a subsequent hook removes it.
    pub fn capture_restore(
        self,
        world: &World,
        entity: Entity,
    ) -> Result<RestoreComponent, SchemaPropertyError> {
        (self.capture)(world, entity)
    }

    pub fn write_field(
        self,
        world: &mut World,
        entity: Entity,
        path: &ComponentFieldPath,
        value: ComponentValue,
        schema: &TypeSchema,
    ) -> Result<(), SchemaPropertyError> {
        (self.write)(world, entity, path, value, schema)
    }

    /// Validates the combined candidate against the live component, then commits its fields.
    pub fn write_fields(
        self,
        world: &mut World,
        entity: Entity,
        entries: &[(ComponentFieldPath, ComponentValue)],
        schema: &TypeSchema,
    ) -> Result<(), SchemaPropertyError> {
        (self.write_batch)(world, entity, entries, schema)
    }
}

fn capture_restore<T: Schema>(
    world: &World,
    entity: Entity,
) -> Result<RestoreComponent, SchemaPropertyError> {
    let component = native::<T>(world, entity)?;
    let before = T::decode_component((&component.encode_component()?).into())?;
    Ok(Box::new(move |world| {
        if let Ok(mut target) = world.get_entity_mut(entity)
            && !target.contains::<T>()
        {
            target.insert(before);
        }
    }))
}

fn write_field<T: Schema>(
    world: &mut World,
    entity: Entity,
    path: &ComponentFieldPath,
    value: ComponentValue,
    schema: &TypeSchema,
) -> Result<(), SchemaPropertyError> {
    let component = native::<T>(world, entity)?;
    if let Some(write) = component.prepare_field_write(path, value, schema, &mut None)? {
        apply_native::<T>(world, entity, write)?;
    }
    Ok(())
}

fn write_fields<T: Schema>(
    world: &mut World,
    entity: Entity,
    entries: &[(ComponentFieldPath, ComponentValue)],
    schema: &TypeSchema,
) -> Result<(), SchemaPropertyError> {
    let component = native::<T>(world, entity)?;
    let mut staged = Some(component.encode_component()?);
    let mut writes = Vec::with_capacity(entries.len());
    for (path, value) in entries {
        writes.extend(component.prepare_field_write_unvalidated(
            path,
            value.clone(),
            schema,
            &mut staged,
        )?);
    }
    if let Some(candidate) = staged.as_ref() {
        validate_component_value(schema, candidate)?;
    }
    if !writes.is_empty() {
        apply_native::<T>(world, entity, move |component| {
            for write in writes {
                write(component);
            }
        })?;
    }
    Ok(())
}

fn native<T: Schema>(world: &World, entity: Entity) -> Result<&T, SchemaPropertyError> {
    world
        .get::<T>(entity)
        .ok_or(SchemaPropertyError::MissingComponent(T::COMPONENT_ID))
}

fn apply_native<T: Schema>(
    world: &mut World,
    entity: Entity,
    write: impl FnOnce(&mut T),
) -> Result<(), SchemaPropertyError> {
    let missing = || SchemaPropertyError::MissingComponent(T::COMPONENT_ID);
    if T::Mutability::MUTABLE {
        let mut target = world.get_entity_mut(entity).map_err(|_| missing())?;
        // SAFETY: this branch is only used for a mutable Bevy component.
        let mut component = unsafe { target.get_mut_assume_mutable::<T>() }.ok_or_else(missing)?;
        write(&mut component);
    } else if !matches!(world.modify_component(entity, write), Ok(Some(())))
        || world.get::<T>(entity).is_none()
    {
        return Err(missing());
    }
    Ok(())
}

use crate::authoring::PreparedValueWrite;
use nara_ecs::{Component, Entity, World};
use std::any::Any;

use crate::{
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
        staged: &mut Option<ComponentValue>,
        defer_validation: bool,
    ) -> Result<(), ComponentCodecError>;

    /// Checks a single field using the native codec before a complete candidate is available.
    fn validate_field(
        &self,
        path: &ComponentFieldPath,
        value: ComponentValue,
    ) -> Result<(), ComponentCodecError> {
        self.stage_field(path, value, &mut None, true)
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
        staged: &mut Option<ComponentValue>,
        defer_validation: bool,
    ) -> Result<(), ComponentCodecError> {
        stage_field(self, path, value, staged, defer_validation)
    }
}

// Native codecs additionally provide a snapshot and preparation against a shared schema.
pub(crate) trait NativeValues: SchemaPropertyValues + Any {
    fn encode(&self) -> Result<ComponentValue, ComponentCodecError>;
    fn check(
        &self,
        edit: Edit<'_>,
        schema: &TypeSchema,
        staged: &mut Option<ComponentValue>,
    ) -> Result<(), ComponentCodecError>;
}

impl<T: Schema> NativeValues for T {
    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        self.encode_component()
    }

    fn check(
        &self,
        edit: Edit<'_>,
        schema: &TypeSchema,
        staged: &mut Option<ComponentValue>,
    ) -> Result<(), ComponentCodecError> {
        edit.prepare(self, schema, staged).map(drop)
    }
}

pub(crate) struct Edit<'a> {
    path: &'a ComponentFieldPath,
    value: ComponentValue,
    deferred: bool,
}

impl Edit<'_> {
    fn prepare<T: Schema>(
        self,
        component: &T,
        schema: &TypeSchema,
        staged: &mut Option<ComponentValue>,
    ) -> Result<Option<crate::authoring::PreparedValueWrite<T>>, ComponentCodecError> {
        let prepare = if self.deferred {
            T::prepare_field_write_unvalidated
        } else {
            T::prepare_field_write
        };
        prepare(component, self.path, self.value, schema, staged)
    }
}

#[inline(never)]
fn stage_field(
    component: &dyn NativeValues,
    path: &ComponentFieldPath,
    value: ComponentValue,
    staged: &mut Option<ComponentValue>,
    deferred: bool,
) -> Result<(), ComponentCodecError> {
    let schema = component.schema()?;
    component.check(
        Edit {
            path,
            value,
            deferred,
        },
        &schema,
        staged,
    )
}

type ReadComponent = fn(&World, Entity) -> Option<&dyn NativeValues>;
type RestoreComponent = Box<dyn FnOnce(&mut World)>;
type DecodeRestore = fn(Entity, &ComponentValue) -> Result<RestoreComponent, ComponentCodecError>;
enum Edits<'a> {
    Single(&'a ComponentFieldPath, ComponentValue),
    Batch(&'a [(ComponentFieldPath, ComponentValue)]),
}
type Write =
    fn(SchemaPropertyOps, &mut World, Entity, Edits<'_>) -> Result<(), SchemaPropertyError>;

/// Type-erased native access to the fields of a registered Schema component.
#[derive(Clone, Copy)]
pub struct SchemaPropertyOps {
    component: &'static str,
    read: ReadComponent,
    restore: DecodeRestore,
    schema: fn() -> Result<TypeSchema, ComponentCodecError>,
    write: Write,
}

impl SchemaPropertyOps {
    #[must_use]
    pub const fn of<T: Component + Schema>() -> Self {
        Self {
            component: T::COMPONENT_ID,
            read: |world, entity| world.get::<T>(entity).map(|value| value as _),
            restore: decode_restore::<T>,
            schema: T::type_schema,
            write: |ops, world, entity, edits| {
                write_native(
                    ops,
                    world,
                    entity,
                    edits,
                    &mut Writes::<T> {
                        first: None,
                        rest: Vec::new(),
                    },
                )
            },
        }
    }

    pub fn values(
        self,
        world: &World,
        entity: Entity,
    ) -> Result<&dyn SchemaPropertyValues, SchemaPropertyError> {
        let native = (self.read)(world, entity)
            .ok_or(SchemaPropertyError::MissingComponent(self.component))?;
        Ok(native)
    }

    /// Captures the encoded component for reinsertion if a subsequent hook removes it.
    pub fn capture_restore(
        self,
        world: &World,
        entity: Entity,
    ) -> Result<RestoreComponent, SchemaPropertyError> {
        let component = (self.read)(world, entity)
            .ok_or(SchemaPropertyError::MissingComponent(self.component))?;
        Ok((self.restore)(entity, &component.encode()?)?)
    }

    /// Validates a staged candidate value against this component's native Schema.
    pub fn validate_candidate(self, candidate: &ComponentValue) -> Result<(), SchemaPropertyError> {
        let schema = (self.schema)()?;
        validate_component_value(&schema, candidate)?;
        Ok(())
    }

    pub fn write_field(
        self,
        world: &mut World,
        entity: Entity,
        path: &ComponentFieldPath,
        value: ComponentValue,
    ) -> Result<(), SchemaPropertyError> {
        (self.write)(self, world, entity, Edits::Single(path, value))
    }

    /// Validates the combined candidate against the live component, then commits its fields.
    pub fn write_fields(
        self,
        world: &mut World,
        entity: Entity,
        entries: &[(ComponentFieldPath, ComponentValue)],
    ) -> Result<(), SchemaPropertyError> {
        (self.write)(self, world, entity, Edits::Batch(entries))
    }
}

fn decode_restore<T: Component + Schema>(
    entity: Entity,
    encoded: &ComponentValue,
) -> Result<RestoreComponent, ComponentCodecError> {
    let before = T::decode_component(encoded.into())?;
    Ok(Box::new(move |world| {
        if let Ok(mut target) = world.get_entity_mut(entity)
            && !target.contains::<T>()
        {
            target.insert(before);
        }
    }))
}

// Keep the existing prepared closures typed. The first edit stays inline and a
// batch shares one vector, without boxing each closure again for type erasure.
struct Writes<T> {
    first: Option<PreparedValueWrite<T>>,
    rest: Vec<PreparedValueWrite<T>>,
}

trait PendingWrites {
    fn prepare(
        &mut self,
        component: &dyn NativeValues,
        edit: Edit<'_>,
        schema: &TypeSchema,
        staged: &mut Option<ComponentValue>,
    ) -> Result<bool, ComponentCodecError>;
    fn finish_batch(&mut self, candidate: &ComponentValue) -> Result<(), ComponentCodecError>;
    fn commit(&mut self, world: &mut World, entity: Entity) -> Result<(), SchemaPropertyError>;
}

impl<T: Component + Schema> PendingWrites for Writes<T> {
    fn prepare(
        &mut self,
        component: &dyn NativeValues,
        edit: Edit<'_>,
        schema: &TypeSchema,
        staged: &mut Option<ComponentValue>,
    ) -> Result<bool, ComponentCodecError> {
        if edit.deferred && !T::NATIVE_TRANSACTION_FIELDS {
            let encoded = staged.as_mut().expect("complete batch candidate");
            let resolved = encoded.resolve_replace_path(edit.path, schema)?;
            return crate::authoring::stage_component_field(
                encoded, schema, edit.path, &resolved, edit.value,
            );
        }
        let component = (component as &dyn Any)
            .downcast_ref::<T>()
            .expect("registered schema type");
        let Some(write) = edit.prepare(component, schema, staged)? else {
            return Ok(false);
        };
        if self.first.is_none() {
            self.first = Some(write);
        } else {
            self.rest.push(write);
        }
        Ok(true)
    }

    fn finish_batch(&mut self, candidate: &ComponentValue) -> Result<(), ComponentCodecError> {
        if !T::NATIVE_TRANSACTION_FIELDS {
            let replacement = T::decode_component(candidate.into())?;
            self.first = Some(Box::new(move |target| *target = replacement));
        }
        Ok(())
    }

    fn commit(&mut self, world: &mut World, entity: Entity) -> Result<(), SchemaPropertyError> {
        let result = nara_ecs::mutate_component::<T, _>(world, entity, |target| {
            for write in self.first.take().into_iter().chain(self.rest.drain(..)) {
                write(target);
            }
        });
        if !matches!(result, Ok(Some(()))) || world.get::<T>(entity).is_none() {
            return Err(SchemaPropertyError::MissingComponent(T::COMPONENT_ID));
        }
        Ok(())
    }
}

#[inline(never)]
fn write_native(
    ops: SchemaPropertyOps,
    world: &mut World,
    entity: Entity,
    edits: Edits<'_>,
    writes: &mut dyn PendingWrites,
) -> Result<(), SchemaPropertyError> {
    let missing = || SchemaPropertyError::MissingComponent(ops.component);
    let component = (ops.read)(world, entity).ok_or_else(missing)?;
    let schema = component.schema()?;
    let changed = match edits {
        Edits::Single(path, value) => writes.prepare(
            component,
            Edit {
                path,
                value,
                deferred: false,
            },
            &schema,
            &mut None,
        )?,
        Edits::Batch(entries) => {
            let mut staged = Some(component.encode()?);
            let mut changed = false;
            for (path, value) in entries {
                changed |= writes.prepare(
                    component,
                    Edit {
                        path,
                        value: value.clone(),
                        deferred: true,
                    },
                    &schema,
                    &mut staged,
                )?;
            }
            if let Some(candidate) = staged.as_ref() {
                validate_component_value(&schema, candidate)?;
                if changed {
                    writes.finish_batch(candidate)?;
                }
            }
            changed
        }
    };
    if !changed {
        return Ok(());
    }
    writes.commit(world, entity)
}

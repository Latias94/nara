//! Stage typed field setters against one candidate per native component. The exclusive
//! world borrow spans preparation and commit, and setters cannot make structural edits.

use nara_ecs::{Component, Entity, bevy_ecs::component::ComponentMutability};
use nara_reflect::{RuntimeAccessOperation, Schema, TypeSchema, validate_component_value};

use super::{
    BTreeMap, ComponentFieldPath, ComponentTypeId, ComponentValue, FailedWrite, FencedWrite,
    FieldVersionKey, LiveWriteError, RuntimeCapabilities, RuntimeOp, World, record_field_write,
    resolve,
};
use crate::SceneRegistry;

type Setter = Box<dyn FnOnce(&mut World)>;
pub(crate) type PrepareField = fn(
    &World,
    Entity,
    &TypeSchema,
    &ComponentFieldPath,
    ComponentValue,
    &mut Option<ComponentValue>,
) -> Result<Option<Setter>, LiveWriteError>;

pub(crate) fn prepare_field<T: Component + Schema>(
    world: &World,
    entity: Entity,
    schema: &TypeSchema,
    path: &ComponentFieldPath,
    value: ComponentValue,
    staged: &mut Option<ComponentValue>,
) -> Result<Option<Setter>, LiveWriteError> {
    let caps = world
        .get_resource::<RuntimeCapabilities>()
        .ok_or(LiveWriteError::Unauthorized)?;
    if !T::Mutability::MUTABLE {
        return Err(LiveWriteError::ReadOnlyField);
    }
    let field = schema
        .field_at_path(path)
        .ok_or(LiveWriteError::UnknownField)?;
    if field.is_read_only() {
        return Err(LiveWriteError::ReadOnlyField);
    }
    // Match both the Rust type and the stable id. A scene codec alone grants no access.
    caps.check_typed_access::<T>(RuntimeAccessOperation::Write, std::slice::from_ref(path))
        .map_err(|_| LiveWriteError::Unauthorized)?;
    let component = world
        .get::<T>(entity)
        .ok_or(LiveWriteError::MissingComponent)?;
    if staged.is_none() {
        *staged = Some(
            component
                .encode_component()
                .map_err(|_| LiveWriteError::Codec)?,
        );
    }
    let Some(write) = component
        .prepare_field_write_unvalidated(path, value, schema, staged)
        .map_err(|_| LiveWriteError::Validation)?
    else {
        return Ok(None);
    };
    Ok(Some(Box::new(move |world| {
        let mut entity = world.entity_mut(entity);
        // SAFETY: the mutability check above excludes immutable components.
        let mut target = unsafe { entity.get_mut_assume_mutable::<T>() }
            .expect("preflighted component remains present during field writes");
        write(&mut target);
    })))
}

struct Candidate<'a> {
    schema: &'a TypeSchema,
    staged: Option<ComponentValue>,
    last_index: u32,
}

pub(super) fn commit(world: &mut World, operations: Vec<FencedWrite>) -> Result<bool, FailedWrite> {
    let registry = world
        .get_resource::<SceneRegistry>()
        .and_then(|registry| registry.loader.native_registry().ok())
        .ok_or(FailedWrite {
            index: 0,
            error: LiveWriteError::MissingAtomicCodec,
        })?;
    let mut candidates = BTreeMap::<(Entity, ComponentTypeId), Candidate<'_>>::new();
    let mut prepared = Vec::with_capacity(operations.len());
    for (index, write) in operations.into_iter().enumerate() {
        let index = index as u32;
        let failure = |error| FailedWrite { index, error };
        let RuntimeOp::WriteField {
            target,
            component,
            path,
            value,
        } = write.operation
        else {
            return Err(failure(LiveWriteError::UnsupportedOperation));
        };
        let entity = resolve(world, target).map_err(|error| failure(error.into()))?;
        let (schema, prepare) = registry
            .atomic_writer(&component)
            .ok_or_else(|| failure(LiveWriteError::MissingAtomicCodec))?;
        let candidate = candidates
            .entry((entity, component.clone()))
            .or_insert(Candidate {
                schema,
                staged: None,
                last_index: index,
            });
        candidate.last_index = index;
        let key = FieldVersionKey {
            target,
            component,
            path,
        };
        key.check(
            world,
            write.expected_field_version,
            write.expected_value.as_ref(),
        )
        .map_err(failure)?;
        let setter = prepare(
            world,
            entity,
            schema,
            &key.path,
            value,
            &mut candidate.staged,
        )
        .map_err(failure)?;
        prepared.push((key, setter));
    }
    for candidate in candidates.values() {
        if let Some(value) = &candidate.staged {
            validate_component_value(candidate.schema, value).map_err(|_| FailedWrite {
                index: candidate.last_index,
                error: LiveWriteError::Validation,
            })?;
        }
    }
    let mut changed = false;
    for (key, setter) in prepared {
        if let Some(setter) = setter {
            setter(world);
            changed = true;
        }
        record_field_write(world, key.target, key.component, key.path);
    }
    Ok(changed)
}

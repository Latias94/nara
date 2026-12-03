//! Explicit permissions for reflection on live ECS components.

use std::{
    any::TypeId,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use nara_app::{App, PluginError};
use nara_ecs::{Entity, Resource, World, bevy_ecs::component::Mutable};
use thiserror::Error;

use crate::{
    ComponentCodecError, ComponentFieldPath, ComponentFieldPathSegment, ComponentFieldSchema,
    ComponentRegistryError, ComponentSchemaVersion, ComponentTypeId, ComponentValue,
    ComponentValueKind, ComponentValueShape, Schema, TypeSchema, component_registry,
    registry::validate_schema,
};

/// An allowlist grants exactly the listed paths. Selecting a field returns its entire value.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    serde(rename_all = "snake_case")
)]
pub enum FieldScope {
    #[default]
    None,
    All,
    AllowList(BTreeSet<ComponentFieldPath>),
}

impl FieldScope {
    fn permits(&self, path: Option<&ComponentFieldPath>) -> bool {
        match self {
            Self::None => false,
            Self::All => true,
            Self::AllowList(paths) => path.map_or(!paths.is_empty(), |path| paths.contains(path)),
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct RuntimeComponentPermissions {
    pub read: FieldScope,
    pub write: FieldScope,
    pub insert: bool,
    pub remove: bool,
}

impl RuntimeComponentPermissions {
    #[must_use]
    pub const fn read_only() -> Self {
        Self {
            read: FieldScope::All,
            write: FieldScope::None,
            insert: false,
            remove: false,
        }
    }

    #[must_use]
    pub fn read_write() -> Self {
        Self {
            write: FieldScope::All,
            ..Self::read_only()
        }
    }

    #[must_use]
    pub fn read_fields(paths: impl IntoIterator<Item = ComponentFieldPath>) -> Self {
        Self {
            read: FieldScope::AllowList(paths.into_iter().collect()),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn write_fields(paths: impl IntoIterator<Item = ComponentFieldPath>) -> Self {
        Self {
            write: FieldScope::AllowList(paths.into_iter().collect()),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn full() -> Self {
        Self {
            insert: true,
            remove: true,
            ..Self::read_write()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct RuntimeComponentCapability {
    pub component: ComponentTypeId,
    pub schema_version: ComponentSchemaVersion,
    pub permissions: RuntimeComponentPermissions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    serde(rename_all = "snake_case")
)]
pub enum RuntimeAccessOperation {
    Read,
    Write,
    Insert,
    Remove,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    serde(rename_all = "snake_case")
)]
pub enum RuntimeAccessError {
    #[error("{operation:?} access to component '{component}' is unauthorized")]
    Unauthorized {
        component: ComponentTypeId,
        operation: RuntimeAccessOperation,
    },
    #[error("unknown component '{0}'")]
    UnknownComponent(ComponentTypeId),
    #[error("the target entity is missing")]
    MissingEntity,
    #[error("the target has no component '{0}'")]
    MissingComponent(ComponentTypeId),
    #[error("the target already has component '{0}'")]
    ComponentAlreadyPresent(ComponentTypeId),
    #[error("component '{component}' has no declared field path '{path}'")]
    UnknownField {
        component: ComponentTypeId,
        path: ComponentFieldPath,
    },
    #[error("component '{component}' field '{path}' is read-only")]
    ReadOnlyField {
        component: ComponentTypeId,
        path: ComponentFieldPath,
    },
    #[error("component '{component}' codec failed: {message}")]
    Codec {
        component: ComponentTypeId,
        message: String,
    },
    #[error("component '{component}' validation failed: {message}")]
    Validation {
        component: ComponentTypeId,
        message: String,
    },
}

#[derive(Debug, Error)]
pub enum RuntimeAccessRegistrationError {
    #[error("the component declares '{expected}' but provided schema '{actual}'")]
    ComponentIdMismatch {
        expected: &'static str,
        actual: ComponentTypeId,
    },
    #[error(transparent)]
    App(#[from] PluginError),
    #[error(transparent)]
    Codec(#[from] ComponentCodecError),
    #[error(transparent)]
    Catalog(#[from] ComponentRegistryError),
    #[error(transparent)]
    Access(#[from] RuntimeAccessError),
}

type ReadComponent =
    fn(&World, Entity, &TypeSchema, &FieldScope) -> Result<ComponentValue, RuntimeAccessError>;
type ReadField = fn(
    &World,
    Entity,
    &TypeSchema,
    &ComponentFieldPath,
) -> Result<ComponentValue, RuntimeAccessError>;
type WriteField = fn(
    &mut World,
    Entity,
    &TypeSchema,
    &ComponentFieldPath,
    ComponentValue,
) -> Result<(), RuntimeAccessError>;
type InsertComponent =
    fn(&mut World, Entity, &TypeSchema, ComponentValue) -> Result<(), RuntimeAccessError>;
type RemoveComponent = fn(&mut World, Entity) -> Result<bool, RuntimeAccessError>;

struct RegisteredComponent {
    type_id: TypeId,
    schema: TypeSchema,
    permissions: RuntimeComponentPermissions,
    contains: fn(&World, Entity) -> bool,
    read_component: ReadComponent,
    read_field: ReadField,
    write_field: WriteField,
    insert: InsertComponent,
    remove: RemoveComponent,
}

/// A copy-on-write registry. Clone the resource for exclusive calls that also need `&mut World`.
/// Registration installs only the resource. Invoke operations at a game-defined boundary.
#[derive(Clone, Default, Resource)]
pub struct RuntimeCapabilities {
    components: Arc<BTreeMap<ComponentTypeId, Arc<RegisteredComponent>>>,
}

impl RuntimeCapabilities {
    pub fn register<T: Schema<Mutability = Mutable>>(
        &mut self,
        permissions: RuntimeComponentPermissions,
    ) -> Result<&mut Self, RuntimeAccessRegistrationError> {
        let entry = RegisteredComponent::new::<T>(permissions)?;
        self.insert_registration(entry)?;
        Ok(self)
    }

    fn insert_registration(
        &mut self,
        entry: RegisteredComponent,
    ) -> Result<(), ComponentRegistryError> {
        let id = entry.schema.id().clone();
        if self.components.contains_key(&id) {
            return Err(ComponentRegistryError::DuplicateComponentId(id));
        }
        Arc::make_mut(&mut self.components).insert(id, Arc::new(entry));
        Ok(())
    }

    #[must_use]
    pub fn describe_components(&self) -> Vec<RuntimeComponentCapability> {
        self.components
            .iter()
            .map(|(id, entry)| RuntimeComponentCapability {
                component: id.clone(),
                schema_version: entry.schema.version(),
                permissions: entry.permissions.clone(),
            })
            .collect()
    }

    /// Checks a read grant without testing any entity or revealing component presence.
    pub fn check_read_permission(
        &self,
        world: &World,
        component: &ComponentTypeId,
    ) -> Result<(), RuntimeAccessError> {
        self.authorized(world, component, RuntimeAccessOperation::Read, None)?;
        Ok(())
    }

    /// Authorizes direct access to the registered Rust component and every requested field.
    pub fn check_typed_access<T: Schema>(
        &self,
        operation: RuntimeAccessOperation,
        fields: &[ComponentFieldPath],
    ) -> Result<ComponentTypeId, RuntimeAccessError> {
        let component = ComponentTypeId::new(T::COMPONENT_ID);
        let allowed = self.components.get(&component).is_some_and(|entry| {
            if entry.type_id != TypeId::of::<T>() {
                return false;
            }
            let scope = match operation {
                RuntimeAccessOperation::Read => &entry.permissions.read,
                RuntimeAccessOperation::Write => &entry.permissions.write,
                _ => return false,
            };
            if fields.is_empty() {
                return matches!(scope, FieldScope::All);
            }
            fields.iter().all(|path| {
                scope.permits(Some(path))
                    && match operation {
                        RuntimeAccessOperation::Read => declared_field(&entry.schema, path).is_ok(),
                        RuntimeAccessOperation::Write => {
                            editable_field(&entry.schema, path).is_ok()
                        }
                        _ => false,
                    }
            })
        });
        if allowed {
            Ok(component)
        } else {
            Err(RuntimeAccessError::Unauthorized {
                component,
                operation,
            })
        }
    }

    pub fn contains(
        &self,
        world: &World,
        entity: Entity,
        component: &ComponentTypeId,
    ) -> Result<bool, RuntimeAccessError> {
        let entry = self.authorized(world, component, RuntimeAccessOperation::Read, None)?;
        check_entity(world, entity)?;
        Ok((entry.contains)(world, entity))
    }

    #[must_use]
    pub fn list_entity_components(&self, world: &World, entity: Entity) -> Vec<ComponentTypeId> {
        self.components
            .iter()
            .filter(|(_, entry)| {
                entry.permissions.read.permits(None) && (entry.contains)(world, entity)
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// A scoped read returns a map keyed by canonical path strings, including for nested fields.
    pub fn read_component(
        &self,
        world: &World,
        entity: Entity,
        component: &ComponentTypeId,
    ) -> Result<ComponentValue, RuntimeAccessError> {
        let entry = self.authorized(world, component, RuntimeAccessOperation::Read, None)?;
        check_entity(world, entity)?;
        (entry.read_component)(world, entity, &entry.schema, &entry.permissions.read)
    }

    pub fn read_field(
        &self,
        world: &World,
        entity: Entity,
        component: &ComponentTypeId,
        path: &ComponentFieldPath,
    ) -> Result<ComponentValue, RuntimeAccessError> {
        let entry = self.authorized(world, component, RuntimeAccessOperation::Read, Some(path))?;
        declared_field(&entry.schema, path)?;
        check_entity(world, entity)?;
        (entry.read_field)(world, entity, &entry.schema, path)
    }

    pub fn write_field(
        &self,
        world: &mut World,
        entity: Entity,
        component: &ComponentTypeId,
        path: &ComponentFieldPath,
        value: ComponentValue,
    ) -> Result<(), RuntimeAccessError> {
        let entry = self.authorized(world, component, RuntimeAccessOperation::Write, Some(path))?;
        editable_field(&entry.schema, path)?;
        check_entity(world, entity)?;
        (entry.write_field)(world, entity, &entry.schema, path, value)
    }

    /// An insert grant authorizes initial construction of an absent component, including
    /// `read_only` fields supplied by the caller or filled from schema defaults.
    /// [`Self::write_field`] rejects subsequent edits to `read_only` fields.
    pub fn insert_component(
        &self,
        world: &mut World,
        entity: Entity,
        component: &ComponentTypeId,
        value: ComponentValue,
    ) -> Result<(), RuntimeAccessError> {
        let entry = self.authorized(world, component, RuntimeAccessOperation::Insert, None)?;
        (entry.insert)(world, entity, &entry.schema, value)
    }

    pub fn remove_component(
        &self,
        world: &mut World,
        entity: Entity,
        component: &ComponentTypeId,
    ) -> Result<bool, RuntimeAccessError> {
        let entry = self.authorized(world, component, RuntimeAccessOperation::Remove, None)?;
        (entry.remove)(world, entity)
    }

    fn authorized(
        &self,
        world: &World,
        component: &ComponentTypeId,
        operation: RuntimeAccessOperation,
        path: Option<&ComponentFieldPath>,
    ) -> Result<&RegisteredComponent, RuntimeAccessError> {
        use RuntimeAccessOperation::{Insert, Read, Remove, Write};
        let denied = || RuntimeAccessError::Unauthorized {
            component: component.clone(),
            operation,
        };
        let Some(entry) = self.components.get(component) else {
            let declared = component_registry(world).is_some_and(|catalog| {
                catalog
                    .components()
                    .binary_search_by(|schema| schema.id().cmp(component))
                    .is_ok()
            });
            return Err(if declared {
                denied()
            } else {
                RuntimeAccessError::UnknownComponent(component.clone())
            });
        };
        let allowed = match operation {
            Read => entry.permissions.read.permits(path),
            Write => entry.permissions.write.permits(path),
            Insert => entry.permissions.insert,
            Remove => entry.permissions.remove,
        };
        allowed.then_some(entry.as_ref()).ok_or_else(denied)
    }
}

pub trait RegisterRuntimeAccess {
    fn register_runtime_access<T: Schema<Mutability = Mutable>>(
        &mut self,
        permissions: RuntimeComponentPermissions,
    ) -> Result<&mut Self, RuntimeAccessRegistrationError>;
}

impl RegisterRuntimeAccess for App {
    fn register_runtime_access<T: Schema<Mutability = Mutable>>(
        &mut self,
        permissions: RuntimeComponentPermissions,
    ) -> Result<&mut Self, RuntimeAccessRegistrationError> {
        self.world_mut()?
            .register_runtime_access::<T>(permissions)?;
        Ok(self)
    }
}

impl RegisterRuntimeAccess for World {
    fn register_runtime_access<T: Schema<Mutability = Mutable>>(
        &mut self,
        permissions: RuntimeComponentPermissions,
    ) -> Result<&mut Self, RuntimeAccessRegistrationError> {
        let entry = RegisteredComponent::new::<T>(permissions)?;
        self.init_resource::<RuntimeCapabilities>();
        self.resource_mut::<RuntimeCapabilities>()
            .insert_registration(entry)?;
        Ok(self)
    }
}

impl RegisteredComponent {
    fn new<T: Schema<Mutability = Mutable>>(
        permissions: RuntimeComponentPermissions,
    ) -> Result<Self, RuntimeAccessRegistrationError> {
        let schema = T::type_schema()?;
        if schema.id().as_str() != T::COMPONENT_ID {
            return Err(RuntimeAccessRegistrationError::ComponentIdMismatch {
                expected: T::COMPONENT_ID,
                actual: schema.id().clone(),
            });
        }
        validate_schema(&schema)?;
        if let FieldScope::AllowList(paths) = &permissions.read {
            for path in paths {
                declared_field(&schema, path)?;
            }
        }
        if let FieldScope::AllowList(paths) = &permissions.write {
            for path in paths {
                editable_field(&schema, path)?;
            }
        }
        Ok(Self {
            type_id: TypeId::of::<T>(),
            schema,
            permissions,
            contains: |world, entity| world.get::<T>(entity).is_some(),
            read_component: read_component::<T>,
            read_field: read_field::<T>,
            write_field: write_field::<T>,
            insert: insert_component::<T>,
            remove: remove_component::<T>,
        })
    }
}

fn check_entity(world: &World, entity: Entity) -> Result<(), RuntimeAccessError> {
    world
        .get_entity(entity)
        .map(|_| ())
        .map_err(|_| RuntimeAccessError::MissingEntity)
}

fn declared_field<'schema>(
    schema: &'schema TypeSchema,
    path: &ComponentFieldPath,
) -> Result<&'schema ComponentFieldSchema, RuntimeAccessError> {
    schema
        .fields()
        .iter()
        .find(|field| {
            path.segments()
                .strip_prefix(field.path().segments())
                .is_some_and(|relative| shape_has_path(field.shape(), relative))
        })
        .ok_or_else(|| RuntimeAccessError::UnknownField {
            component: schema.id().clone(),
            path: path.clone(),
        })
}

fn editable_field(
    schema: &TypeSchema,
    path: &ComponentFieldPath,
) -> Result<(), RuntimeAccessError> {
    if declared_field(schema, path)?.is_read_only() {
        return Err(RuntimeAccessError::ReadOnlyField {
            component: schema.id().clone(),
            path: path.clone(),
        });
    }
    Ok(())
}

fn shape_has_path(shape: &ComponentValueShape, path: &[ComponentFieldPathSegment]) -> bool {
    use ComponentFieldPathSegment::{Field, Index};
    use ComponentValueShape::{DynamicMap, KeyedList, List, Map, Optional, Record};
    match (shape, path) {
        (_, []) => true,
        (Optional { value }, _) => shape_has_path(value, path),
        (Record { members }, [Field(name), rest @ ..]) => members
            .iter()
            .any(|member| member.name == *name && shape_has_path(&member.shape, rest)),
        (List { item } | KeyedList { item, .. }, [Index(_), rest @ ..]) => {
            shape_has_path(item, rest)
        }
        (Map { value }, [Field(_), rest @ ..]) => shape_has_path(value, rest),
        (DynamicMap { .. }, [Field(_), ..]) => true,
        (shape, [Index(_)]) => matches!(
            shape.value_kind(),
            ComponentValueKind::PackedU16
                | ComponentValueKind::PackedU32
                | ComponentValueKind::PackedI32
                | ComponentValueKind::PackedF32
                | ComponentValueKind::Bytes
        ),
        _ => false,
    }
}

fn read_component<T: Schema>(
    world: &World,
    entity: Entity,
    schema: &TypeSchema,
    scope: &FieldScope,
) -> Result<ComponentValue, RuntimeAccessError> {
    let component = world
        .get::<T>(entity)
        .ok_or_else(|| RuntimeAccessError::MissingComponent(schema.id().clone()))?;
    if let FieldScope::AllowList(paths) = scope {
        let values = paths
            .iter()
            .map(|path| {
                component
                    .get_field(path)
                    .map(|value| (path.to_string(), value))
            })
            .collect::<Result<BTreeMap<_, _>, _>>()
            .map_err(|error| codec_error(schema, error))?;
        return Ok(ComponentValue::Map(values));
    }
    component
        .encode_component()
        .map_err(|error| codec_error(schema, error))
}

fn read_field<T: Schema>(
    world: &World,
    entity: Entity,
    schema: &TypeSchema,
    path: &ComponentFieldPath,
) -> Result<ComponentValue, RuntimeAccessError> {
    world
        .get::<T>(entity)
        .ok_or_else(|| RuntimeAccessError::MissingComponent(schema.id().clone()))?
        .get_field(path)
        .map_err(|error| codec_error(schema, error))
}

fn write_field<T: Schema<Mutability = Mutable>>(
    world: &mut World,
    entity: Entity,
    schema: &TypeSchema,
    path: &ComponentFieldPath,
    value: ComponentValue,
) -> Result<(), RuntimeAccessError> {
    let mut component = world
        .get_mut::<T>(entity)
        .ok_or_else(|| RuntimeAccessError::MissingComponent(schema.id().clone()))?;
    let prepared = component
        .prepare_field_write(path, value, schema, &mut None)
        .map_err(|error| match error {
            ComponentCodecError::ReadOnlyField { .. } => RuntimeAccessError::ReadOnlyField {
                component: schema.id().clone(),
                path: path.clone(),
            },
            ComponentCodecError::InvalidField { .. }
            | ComponentCodecError::MissingField { .. }
            | ComponentCodecError::FieldPath(_) => validation_error(schema, error),
            _ => codec_error(schema, error),
        })?;
    if let Some(write) = prepared {
        write(&mut component);
    }
    Ok(())
}

fn insert_component<T: Schema>(
    world: &mut World,
    entity: Entity,
    schema: &TypeSchema,
    value: ComponentValue,
) -> Result<(), RuntimeAccessError> {
    let mut target = world
        .get_entity_mut(entity)
        .map_err(|_| RuntimeAccessError::MissingEntity)?;
    if target.contains::<T>() {
        return Err(RuntimeAccessError::ComponentAlreadyPresent(
            schema.id().clone(),
        ));
    }
    let value = schema
        .with_defaults(value)
        .map_err(|error| validation_error(schema, error))?;
    let component =
        T::decode_component((&value).into()).map_err(|error| codec_error(schema, error))?;
    target.insert(component);
    Ok(())
}

fn remove_component<T: Schema>(
    world: &mut World,
    entity: Entity,
) -> Result<bool, RuntimeAccessError> {
    let mut target = world
        .get_entity_mut(entity)
        .map_err(|_| RuntimeAccessError::MissingEntity)?;
    Ok(target.take::<T>().is_some())
}

fn codec_error(schema: &TypeSchema, error: ComponentCodecError) -> RuntimeAccessError {
    RuntimeAccessError::Codec {
        component: schema.id().clone(),
        message: error.to_string(),
    }
}

fn validation_error(schema: &TypeSchema, error: ComponentCodecError) -> RuntimeAccessError {
    RuntimeAccessError::Validation {
        component: schema.id().clone(),
        message: error.to_string(),
    }
}

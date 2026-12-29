//! Field-only transactions. The world stays exclusively borrowed through the last setter.
use super::*;
use crate::{authoring::validate_field_value, same_representation, validate_component_value};
use nara_ecs::bevy_ecs::world::WorldId;
use std::collections::btree_map::Entry;

type Setter = Box<dyn FnOnce(&mut World)>;
type Prepare = fn(
    &World,
    Entity,
    &TypeSchema,
    &ComponentFieldPath,
    ComponentValue,
    &mut Option<ComponentValue>,
) -> Result<Option<Setter>, ComponentCodecError>;

pub(super) enum Codec {
    Native(Prepare),
    Whole(fn(Entity, &ComponentValue) -> Result<Setter, ComponentCodecError>),
}

impl Codec {
    pub(super) fn new<T: Component<Mutability = Mutable> + Schema>() -> Self {
        if T::NATIVE_TRANSACTION_FIELDS {
            Self::Native(|world, entity, schema, path, value, staged| {
                let native = world
                    .get::<T>(entity)
                    .expect("candidate came from this component");
                let update = native.prepare_field_write_unvalidated(path, value, schema, staged)?;
                Ok(update.map(|write| setter::<T>(entity, write)))
            })
        } else {
            Self::Whole(|entity, value| {
                let decoded = T::decode_component(value.into())?;
                Ok(setter::<T>(entity, move |target| *target = decoded))
            })
        }
    }
}

fn setter<T: Component<Mutability = Mutable>>(
    entity: Entity,
    write: impl FnOnce(&mut T) + 'static,
) -> Setter {
    Box::new(move |world| {
        let mut target = world
            .get_mut::<T>(entity)
            .expect("transactions cannot make structural edits");
        write(&mut target);
    })
}

/// Zero-based request index. A whole-component failure belongs to its last request.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("field write {index} failed: {error}")]
pub struct RuntimeTransactionError {
    pub index: usize,
    #[source]
    pub error: RuntimeAccessError,
}

impl RegisteredComponent {
    // Handwritten codecs can include arbitrary candidate data in diagnostic strings.
    // A scoped caller may only see the error category, including during inverse writes.
    fn transaction_error(&self, mut error: RuntimeAccessError) -> RuntimeAccessError {
        if !matches!(self.permissions.read, FieldScope::All)
            && let RuntimeAccessError::Codec { message, .. }
            | RuntimeAccessError::Validation { message, .. } = &mut error
        {
            *message = "component details require full read access".into();
        }
        error
    }
}

struct Candidate<'a> {
    entry: &'a RegisteredComponent,
    staged: Option<ComponentValue>,
    last: usize,
    changed: bool,
}

struct UndoWrite {
    entity: Entity,
    component: ComponentTypeId,
    native: TypeId,
    path: ComponentFieldPath,
    previous: ComponentValue,
}

/// Same-world inverse writes. Values are private even for write-only grants.
/// Replay in reverse order through the current registry to enforce current permissions.
pub struct RuntimeUndo {
    world: WorldId,
    writes: Vec<UndoWrite>,
}

impl std::fmt::Debug for RuntimeUndo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeUndo")
            .field("writes", &self.writes.len())
            .finish_non_exhaustive()
    }
}

impl RuntimeUndo {
    pub fn is_empty(&self) -> bool {
        self.writes.is_empty()
    }

    /// Revalidates all edits before applying any. The returned token can redo the change.
    pub fn replay(
        &self,
        caps: &RuntimeCapabilities,
        world: &mut World,
    ) -> Result<Self, RuntimeTransactionError> {
        let mut transaction = caps.begin_transaction(world);
        for (index, write) in self.writes.iter().rev().enumerate() {
            if transaction.world.id() != self.world
                || caps
                    .components
                    .get(&write.component)
                    .is_none_or(|e| e.type_id != write.native)
            {
                return Err(RuntimeTransactionError {
                    index,
                    error: RuntimeAccessError::Unauthorized {
                        component: write.component.clone(),
                        operation: RuntimeAccessOperation::Write,
                    },
                });
            }
            transaction.write_field(
                write.entity,
                &write.component,
                &write.path,
                write.previous.clone(),
            )?;
        }
        transaction.commit()
    }
}

/// Dropping a transaction discards all staged changes. A failed write prevents commit.
pub struct RuntimeTransaction<'a> {
    caps: &'a RuntimeCapabilities,
    world: &'a mut World,
    candidates: BTreeMap<(Entity, ComponentTypeId), Candidate<'a>>,
    setters: Vec<Option<Setter>>,
    undo: RuntimeUndo,
    failure: Option<RuntimeTransactionError>,
}

impl RuntimeCapabilities {
    pub fn begin_transaction<'a>(&'a self, world: &'a mut World) -> RuntimeTransaction<'a> {
        RuntimeTransaction {
            caps: self,
            undo: RuntimeUndo {
                world: world.id(),
                writes: Vec::new(),
            },
            world,
            candidates: BTreeMap::new(),
            setters: Vec::new(),
            failure: None,
        }
    }
}

impl RuntimeTransaction<'_> {
    /// Returns whether this request changes the staged representation. An identical write
    /// still occupies its request index but creates no setter or undo record.
    pub fn write_field(
        &mut self,
        entity: Entity,
        component: &ComponentTypeId,
        path: &ComponentFieldPath,
        value: ComponentValue,
    ) -> Result<bool, RuntimeTransactionError> {
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        self.stage(entity, component, path, value).map_err(|error| {
            let failure = RuntimeTransactionError {
                index: self.setters.len(),
                error,
            };
            self.failure = Some(failure.clone());
            failure
        })
    }

    fn stage(
        &mut self,
        entity: Entity,
        component: &ComponentTypeId,
        path: &ComponentFieldPath,
        value: ComponentValue,
    ) -> Result<bool, RuntimeAccessError> {
        let entry = self.caps.authorized(
            self.world,
            component,
            RuntimeAccessOperation::Write,
            Some(path),
        )?;
        let schema = &entry.schema;
        editable_field(schema, path)?;
        check_entity(self.world, entity)?;
        let index = self.setters.len();
        let candidate = match self.candidates.entry((entity, component.clone())) {
            Entry::Occupied(slot) => slot.into_mut(),
            Entry::Vacant(slot) => {
                let encoded = entry
                    .native(self.world, entity)?
                    .encode()
                    .map_err(|e| entry.transaction_error(codec_error(schema, e)))?;
                slot.insert(Candidate {
                    entry,
                    staged: Some(encoded),
                    last: index,
                    changed: false,
                })
            }
        };
        candidate.last = index;
        let encoded = candidate.staged.as_mut().expect("complete candidate");
        let invalid = |e| entry.transaction_error(write_error(schema, path, e));
        let previous = encoded.read_path(path).map_err(|e| invalid(e.into()))?;
        if same_representation(&previous, &value) {
            self.setters.push(None);
            return Ok(false);
        }
        let setter = match entry.transaction {
            Codec::Native(prepare) => prepare(
                self.world,
                entity,
                schema,
                path,
                value,
                &mut candidate.staged,
            )
            .map_err(invalid)?,
            Codec::Whole(_) => {
                encoded
                    .replace_path(path, value)
                    .map_err(|e| invalid(e.into()))?;
                let field = declared_field(schema, path)?;
                let updated = encoded
                    .get_path(field.path())
                    .map_err(|e| invalid(e.into()))?;
                validate_field_value(field, updated).map_err(invalid)?;
                None
            }
        };
        self.setters.push(setter);
        candidate.changed = true;
        self.undo.writes.push(UndoWrite {
            entity,
            component: component.clone(),
            native: entry.type_id,
            path: path.clone(),
            previous,
        });
        Ok(true)
    }

    /// Validate every final candidate and prepare any whole-value replacements before
    /// invoking the first infallible typed setter.
    pub fn commit(mut self) -> Result<RuntimeUndo, RuntimeTransactionError> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        for ((entity, _), candidate) in self.candidates {
            let schema = &candidate.entry.schema;
            let invalid = |e| RuntimeTransactionError {
                index: candidate.last,
                error: candidate
                    .entry
                    .transaction_error(validation_error(schema, e)),
            };
            let value = candidate.staged.as_ref().expect("complete candidate");
            validate_component_value(schema, value).map_err(invalid)?;
            if candidate.changed
                && let Codec::Whole(decode) = candidate.entry.transaction
            {
                self.setters[candidate.last] = Some(decode(entity, value).map_err(invalid)?);
            }
        }
        for setter in self.setters.into_iter().flatten() {
            setter(self.world);
        }
        Ok(self.undo)
    }
}

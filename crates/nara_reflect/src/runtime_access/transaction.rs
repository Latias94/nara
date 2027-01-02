//! Field-only transactions. The world stays exclusively borrowed through the last setter.
use super::*;
use crate::{
    authoring::stage_resolved_component_field, same_representation, validate_component_value,
};
use nara_ecs::bevy_ecs::world::WorldId;
use std::collections::{HashSet, btree_map::Entry};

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
    // Access and replay use the granted path. Overlap also tracks the pre-write key.
    path: ComponentFieldPath,
    canonical: Option<ComponentFieldPath>,
    previous: ComponentValue,
    post: Option<ComponentValue>,
}

impl UndoWrite {
    fn guard_paths(&self) -> impl Iterator<Item = &ComponentFieldPath> {
        std::iter::once(&self.path).chain(&self.canonical)
    }
}

/// Same-world inverse writes. Values are private even for write-only grants.
/// Replay in reverse order through the current registry to enforce current permissions.
pub struct RuntimeUndo {
    world: WorldId,
    writes: Vec<UndoWrite>,
    payload: usize,
    available: bool,
}

impl std::fmt::Debug for RuntimeUndo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeUndo")
            .field("writes", &self.writes.len())
            .finish_non_exhaustive()
    }
}

impl RuntimeUndo {
    /// Includes vector capacity, path storage, previous values and normalized guards.
    pub fn retained_bytes(&self) -> usize {
        size_of::<Self>()
            .saturating_add(
                self.writes
                    .capacity()
                    .saturating_mul(size_of::<UndoWrite>()),
            )
            .saturating_add(self.payload)
    }

    pub fn is_available(&self) -> bool {
        self.available
    }

    fn discard(&mut self) {
        self.available = false;
        self.writes = Vec::new();
        self.payload = 0;
    }

    /// Grow `self.writes` geometrically while preserving `self.retained_bytes() <= limit`.
    /// Returns `false` if `self.writes.len() + additional` cannot fit within `limit`.
    fn reserve_bounded(&mut self, additional: usize, limit: usize) -> bool {
        let fixed = size_of::<Self>().saturating_add(self.payload);
        let Some(remaining) = limit.checked_sub(fixed) else {
            return false;
        };
        let max_cap = remaining / size_of::<UndoWrite>();
        let Some(needed) = self.writes.len().checked_add(additional) else {
            return false;
        };
        if needed > max_cap {
            return false;
        }
        let midpoint = needed + (max_cap - needed) / 2;
        if self.writes.capacity() > max_cap {
            self.writes.shrink_to(midpoint);
            if self.retained_bytes() > limit {
                self.writes.shrink_to(needed);
            }
            return self.retained_bytes() <= limit;
        }
        if self.writes.capacity() < needed {
            let geometric = self.writes.capacity().saturating_mul(2).max(needed);
            let target = geometric.min(midpoint);
            self.writes
                .reserve_exact(target.saturating_sub(self.writes.len()));
            if self.retained_bytes() > limit {
                self.writes.shrink_to(needed);
                return self.retained_bytes() <= limit;
            }
        }
        true
    }

    fn capture(&mut self, caps: &RuntimeCapabilities, world: &World, limit: usize) {
        // Visit newest first. Each surviving guard covers every earlier descendant.
        let mut min_retained = size_of::<Self>()
            .saturating_add(self.writes.len().saturating_mul(size_of::<UndoWrite>()))
            .saturating_add(self.payload);
        if min_retained > limit {
            self.discard();
            return;
        }
        {
            let mut guards = HashSet::new();
            for write in self.writes.iter_mut().rev() {
                let covered = write.guard_paths().any(|path| {
                    let segments = path.segments();
                    (0..=segments.len()).any(|len| {
                        guards.contains(&(write.entity, &write.component, &segments[..len]))
                    })
                });
                if covered {
                    debug_assert!(write.post.is_none());
                } else if write.post.is_none() {
                    // Only native values after the last setter reflect narrowing and overlapping writes.
                    let Some(value) = caps
                        .components
                        .get(&write.component)
                        .and_then(|entry| entry.native(world, write.entity).ok())
                        .and_then(|native| native.read_field(&write.path).ok())
                    else {
                        drop(guards);
                        self.discard();
                        return;
                    };
                    let bytes = value
                        .retained_bytes()
                        .saturating_sub(size_of::<ComponentValue>());
                    self.payload = self.payload.saturating_add(bytes);
                    min_retained = min_retained.saturating_add(bytes);
                    write.post = Some(value);
                    if min_retained > limit {
                        drop(guards);
                        self.discard();
                        return;
                    }
                }
                // A covered index replacement can still link an older key to that index.
                for path in write.guard_paths() {
                    guards.insert((write.entity, &write.component, path.segments()));
                }
            }
        }
        if self.retained_bytes() > limit {
            self.writes.shrink_to_fit();
            if self.retained_bytes() > limit {
                self.discard();
            }
        }
    }

    /// Combine consecutive commits into one atomic inverse. Refresh only guards affected
    /// by the later writes, leaving unrelated drift detectable.
    pub fn append(
        &mut self,
        mut later: Self,
        caps: &RuntimeCapabilities,
        world: &World,
        limit: usize,
    ) {
        if !self.available
            || !later.available
            || self.world != later.world
            || self.world != world.id()
        {
            self.discard();
            return;
        }
        if !later.writes.is_empty() && !self.writes.is_empty() {
            // `old` overlaps `new` iff either guard path is a prefix of the other on the
            // same `(entity, component)`. Index `later` by exact paths and all their prefixes
            // so overlap invalidation scales in O((N + M) * path_depth) instead of O(N * M).
            let mut later_exact = HashSet::with_capacity(later.writes.len());
            let mut later_prefixes = HashSet::with_capacity(later.writes.len());
            for new in &later.writes {
                for path in new.guard_paths() {
                    let segments = path.segments();
                    later_exact.insert((new.entity, &new.component, segments));
                    for len in 0..=segments.len() {
                        later_prefixes.insert((new.entity, &new.component, &segments[..len]));
                    }
                }
            }
            for old in &mut self.writes {
                if old.post.is_none() {
                    continue;
                }
                let overlaps = old.guard_paths().any(|path| {
                    let segments = path.segments();
                    later_prefixes.contains(&(old.entity, &old.component, segments))
                        || (0..=segments.len()).any(|len| {
                            later_exact.contains(&(old.entity, &old.component, &segments[..len]))
                        })
                });
                if overlaps && let Some(value) = old.post.take() {
                    self.payload = self.payload.saturating_sub(
                        value
                            .retained_bytes()
                            .saturating_sub(size_of::<ComponentValue>()),
                    );
                }
            }
        }
        self.payload = self.payload.saturating_add(later.payload);
        if !self.reserve_bounded(later.writes.len(), limit) {
            self.discard();
            return;
        }
        self.writes.append(&mut later.writes);
        if self.retained_bytes() > limit {
            self.discard();
            return;
        }
        self.capture(caps, world, limit);
    }

    /// Check post-commit drift under the current write grants without exposing either value.
    pub fn matches_current(
        &self,
        caps: &RuntimeCapabilities,
        world: &World,
    ) -> Result<bool, RuntimeAccessError> {
        if !self.available {
            return Err(RuntimeAccessError::UndoUnavailable);
        }
        for write in &self.writes {
            let entry = caps.authorized(
                world,
                &write.component,
                RuntimeAccessOperation::Write,
                Some(&write.path),
            )?;
            if world.id() != self.world || entry.type_id != write.native {
                return Ok(false);
            }
            let native = entry.native(world, write.entity)?;
            if let Some(post) = &write.post
                && !native
                    .read_field(&write.path)
                    .is_ok_and(|value| same_representation(post, &value))
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn is_empty(&self) -> bool {
        self.writes.is_empty()
    }

    /// Revalidates all edits before applying any. The returned token can redo the change.
    pub fn replay(
        &self,
        caps: &RuntimeCapabilities,
        world: &mut World,
    ) -> Result<Self, RuntimeTransactionError> {
        self.replay_with_budget(caps, world, usize::MAX)
    }

    /// Replay atomically with an independent budget for the redo token.
    pub fn replay_with_budget(
        &self,
        caps: &RuntimeCapabilities,
        world: &mut World,
        limit: usize,
    ) -> Result<Self, RuntimeTransactionError> {
        if !self.available {
            return Err(RuntimeTransactionError {
                index: 0,
                error: RuntimeAccessError::UndoUnavailable,
            });
        }
        let mut transaction = caps.begin_transaction(world).with_undo_budget(limit);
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
    undo_budget: usize,
    failure: Option<RuntimeTransactionError>,
}

impl RuntimeCapabilities {
    pub fn begin_transaction<'a>(&'a self, world: &'a mut World) -> RuntimeTransaction<'a> {
        RuntimeTransaction {
            caps: self,
            undo: RuntimeUndo {
                world: world.id(),
                writes: Vec::new(),
                payload: 0,
                available: true,
            },
            undo_budget: usize::MAX,
            world,
            candidates: BTreeMap::new(),
            setters: Vec::new(),
            failure: None,
        }
    }
}

impl RuntimeTransaction<'_> {
    /// Stop retaining inverses as soon as their combined storage exceeds this limit.
    /// Forward validation and commit are unaffected.
    #[must_use]
    pub fn with_undo_budget(mut self, limit: usize) -> Self {
        self.undo_budget = limit;
        if self.undo.retained_bytes() > limit {
            self.undo.discard();
        }
        self
    }

    pub fn undo_retained_bytes(&self) -> usize {
        self.undo.retained_bytes()
    }
    pub fn undo_available(&self) -> bool {
        self.undo.available
    }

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
                    .map_err(|e| entry.redact_error(codec_error(schema, e)))?;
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
        let invalid = |e| entry.redact_error(write_error(schema, path, e));
        let resolved = encoded
            .resolve_replace_path(path, schema)
            .map_err(|e| invalid(e.into()))?;
        let previous = encoded
            .path_value(&resolved)
            .map_err(|e| invalid(e.into()))?;
        if same_representation(&previous, &value) {
            self.setters.push(None);
            return Ok(false);
        }
        let mut inverse = None;
        if self.undo.available {
            // A replacement can change the key at this index before the next write.
            let canonical = encoded
                .canonicalize_path_with_schema(path, schema)
                .map_err(|e| invalid(e.into()))?;
            let canonical = (canonical != *path).then_some(canonical);
            let path_bytes = |path: &ComponentFieldPath| {
                path.retained_bytes()
                    .saturating_sub(size_of::<ComponentFieldPath>())
            };
            let payload = previous
                .retained_bytes()
                .saturating_sub(size_of::<ComponentValue>())
                .saturating_add(component.as_str().len())
                .saturating_add(path_bytes(path))
                .saturating_add(canonical.as_ref().map_or(0, path_bytes));
            let next_payload = self.undo.payload.saturating_add(payload);
            let next_len = self.undo.writes.len().saturating_add(1);
            let min_retained = size_of::<RuntimeUndo>()
                .saturating_add(next_payload)
                .saturating_add(next_len.saturating_mul(size_of::<UndoWrite>()));
            if min_retained > self.undo_budget {
                self.undo.discard();
            } else {
                inverse = Some((previous.into_owned(), canonical, payload));
            }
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
                let field = declared_field(schema, path)?;
                stage_resolved_component_field(encoded, field, &resolved, value)
                    .map_err(invalid)?;
                None
            }
        };
        if let Some((previous, canonical, payload)) = inverse {
            self.undo.payload = self.undo.payload.saturating_add(payload);
            if self.undo.reserve_bounded(1, self.undo_budget) {
                self.undo.writes.push(UndoWrite {
                    entity,
                    component: component.clone(),
                    native: entry.type_id,
                    path: path.clone(),
                    canonical,
                    previous,
                    post: None,
                });
            } else {
                self.undo.discard();
            }
        }
        self.setters.push(setter);
        candidate.changed = true;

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
                error: candidate.entry.redact_error(validation_error(schema, e)),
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
        self.undo.capture(self.caps, self.world, self.undo_budget);
        Ok(self.undo)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_write(entity: Entity) -> UndoWrite {
        UndoWrite {
            entity,
            component: ComponentTypeId::new("test.Counter"),
            native: TypeId::of::<()>(),
            path: "value".parse().unwrap(),
            canonical: None,
            previous: 0u32.into(),
            post: None,
        }
    }

    #[test]
    fn reserve_bounded_avoids_sawtooth_thrashing_with_payloads_under_tight_budget() {
        const COUNT: usize = 10_000;
        let write_size = size_of::<UndoWrite>();
        let mut world = World::new();
        let entity = world.spawn_empty().id();

        // 1. Uniform non-zero payload == size_of::<UndoWrite>() under an exact tight budget.
        let payload_per_write = write_size;
        let limit = size_of::<RuntimeUndo>() + COUNT * (write_size + payload_per_write);
        let mut undo = RuntimeUndo {
            world: world.id(),
            writes: Vec::new(),
            payload: 0,
            available: true,
        };
        let mut reallocs = 0usize;
        let mut last_cap = undo.writes.capacity();
        for _ in 0..COUNT {
            undo.payload += payload_per_write;
            assert!(undo.reserve_bounded(1, limit));
            assert!(undo.retained_bytes() <= limit);
            let cap = undo.writes.capacity();
            if cap != last_cap {
                reallocs += 1;
                last_cap = cap;
            }
            undo.writes.push(dummy_write(entity));
        }
        assert_eq!(undo.writes.len(), COUNT);
        assert!(undo.retained_bytes() <= limit);
        assert!(
            reallocs <= 64,
            "expected O(log N) reallocations for {COUNT} writes, got {reallocs}"
        );
        // One more write exceeds the exact tight budget and must be rejected cleanly.
        undo.payload += payload_per_write;
        assert!(!undo.reserve_bounded(1, limit));

        // 2. Back-loaded payload bursts force repeated `capacity > max_cap` shrinks as well as
        // grows; midpoint targeting must keep total reallocations strictly O(log N).
        let burst_payloads = |index: usize| {
            if index < COUNT / 2 {
                write_size / 4
            } else {
                write_size * 4
            }
        };
        let total_burst_payload: usize = (0..COUNT).map(burst_payloads).sum();
        let burst_limit = size_of::<RuntimeUndo>() + COUNT * write_size + total_burst_payload;
        let mut burst_undo = RuntimeUndo {
            world: world.id(),
            writes: Vec::new(),
            payload: 0,
            available: true,
        };
        let mut burst_reallocs = 0usize;
        let mut shrinks = 0usize;
        let mut burst_cap = burst_undo.writes.capacity();
        for index in 0..COUNT {
            burst_undo.payload += burst_payloads(index);
            assert!(burst_undo.reserve_bounded(1, burst_limit));
            assert!(burst_undo.retained_bytes() <= burst_limit);
            let cap = burst_undo.writes.capacity();
            if cap != burst_cap {
                if cap < burst_cap {
                    shrinks += 1;
                }
                burst_reallocs += 1;
                burst_cap = cap;
            }
            burst_undo.writes.push(dummy_write(entity));
        }
        assert_eq!(burst_undo.writes.len(), COUNT);
        assert!(shrinks > 0, "expected burst test to exercise shrink path");
        assert!(
            burst_reallocs <= 64,
            "expected O(log N) reallocations under bursty payloads, got {burst_reallocs} ({shrinks} shrinks)"
        );
    }
}

use std::{
    any::{TypeId, type_name},
    collections::{BTreeMap, HashSet},
    time::Duration,
};

use crate::{NetError, NetTick, replication::encode_value};
use nara_app::{App, AppFrameOutcome, FixedCheckpointRequirement, FixedTimelineSnapshot, States};
use nara_core::DeterministicRng;
use nara_ecs::{Component, Entity, Resource, World, bevy_ecs::component::ComponentId};
use nara_input::{
    ActionBuffer, ActionBufferSnapshot, ActionMaps, ActionState, FixedActionState,
    FixedInputOverride, RecordedActions, replay::FixedInputReplay,
};
use nara_reflect::Schema;

use super::{
    CanonicalDigest,
    digest::{entity_order, push_entity},
    input_queue::next_tick,
};

/// The deterministic random stream owned by the simulation. Fixed systems can use it directly
/// or register other mutable streams as simulation resources.
#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq)]
pub struct RollbackRng(pub DeterministicRng);

impl Default for RollbackRng {
    fn default() -> Self {
        Self(DeterministicRng::from_seed(0))
    }
}

type RestoreWorld = Box<dyn Fn(&mut World) -> Result<(), NetError> + Send + Sync>;
type Capture = Box<dyn Fn(&World) -> SavedWorld>;
type WriteDigest = Box<dyn Fn(&App, &mut CanonicalDigest) -> Result<(), NetError>>;

pub(super) struct SavedWorld {
    pub(super) entities: Vec<Entity>,
    pub(super) restore: RestoreWorld,
}

/// Checkpoint at a completed fixed boundary in the originating app.
pub struct RollbackCheckpoint {
    timeline: FixedTimelineSnapshot,
    rng: RollbackRng,
    actions: RecordedActions,
    buffer: ActionBufferSnapshot,
    saved: Vec<SavedWorld>,
}

/// Drives an app's fixed schedules using only the supplied input. Simulation systems own their
/// gameplay data in registered components, resources, or fixed states. Keep entities referred
/// to by retained checkpoints alive. Use registered components to represent the active state of
/// pooled entities. Local system state should be derived scratch data, with rollback message
/// consumers reading `nara_app::FixedEventLog` by tick.
///
/// Restore preserves Bevy change ticks for equal registered values and fixed states. Inserting a
/// missing value, removing an extra one, or replacing a different value is an ordinary ECS edit.
/// Bevy's world and system change-detection cursors keep advancing during resimulation. Use explicit
/// checkpointed state for gameplay that depends on historical changes or removals.
pub struct RollbackWorldRunner {
    app: App,
    captures: Vec<Capture>,
    digests: BTreeMap<(&'static str, &'static str), WriteDigest>,
    components: HashSet<TypeId>,
    resources: HashSet<TypeId>,
    checkpoint_resources: HashSet<ComponentId>,
}

impl RollbackWorldRunner {
    /// The app must have `nara_input::InputPlugin` installed. Startup runs before the first
    /// checkpoint so its effects are outside resimulation.
    pub fn new(mut app: App) -> Result<Self, NetError> {
        app.init_resource::<RollbackRng>()?;
        app.initialize_simulation().map_err(Box::new)?;
        if !app.world().contains_resource::<ActionMaps>()
            || !app.world().contains_resource::<ActionState>()
            || !app.world().contains_resource::<FixedActionState>()
            || !app.world().contains_resource::<ActionBuffer>()
        {
            return Err(NetError::InvalidConfig("rollback requires InputPlugin"));
        }
        let mut runner = Self {
            app,
            captures: Vec::new(),
            digests: BTreeMap::new(),
            components: HashSet::new(),
            resources: HashSet::new(),
            checkpoint_resources: HashSet::new(),
        };
        #[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
        super::physics::register(&mut runner);
        // Reserve built-in resources so a duplicate registration cannot override restoration.
        runner.resources.extend([
            TypeId::of::<RollbackRng>(),
            TypeId::of::<ActionBuffer>(),
            TypeId::of::<FixedActionState>(),
        ]);
        runner.validate_checkpoint_resources()?;
        Ok(runner)
    }

    pub const fn app(&self) -> &App {
        &self.app
    }

    /// Access at the host boundary, for example to collect input or inspect presentation data.
    /// Advance fixed simulation through this runner so its checkpoints stay valid.
    pub fn app_mut(&mut self) -> &mut App {
        &mut self.app
    }

    /// Captures native component values (including skipped fields) and compares their canonical
    /// Schema values. Register any additional digest fields with [`Self::register_digest`].
    /// `PartialEq` must cover all state that matters to simulation, including skipped fields.
    pub fn register_component<T: Component + Schema + Clone + PartialEq>(
        &mut self,
    ) -> Result<&mut Self, NetError> {
        let schema = T::type_schema()?;
        if !schema.supports_postcard() || schema.id().as_str() != T::COMPONENT_ID {
            return Err(NetError::InvalidConfig(
                "rollback components require a matching native Postcard Schema",
            ));
        }
        if self.digests.contains_key(&("component", T::COMPONENT_ID)) {
            return Err(NetError::ComponentIdConflict(T::COMPONENT_ID));
        }
        self.register_component_capture::<T>(PartialEq::eq);
        self.digests.insert(
            ("component", T::COMPONENT_ID),
            Box::new(move |app, digest| {
                let world = app.world();
                let mut rows: Vec<_> = world
                    .iter_entities()
                    .filter_map(|row| {
                        row.get::<T>()
                            .map(|value| (entity_order(world, row.id()), value))
                    })
                    .collect();
                rows.sort_unstable_by_key(|row| row.0);
                check_unique_keys(rows.iter().map(|row| row.0))?;
                digest.push_bytes(schema.postcard_schema_hash().as_bytes());
                digest.push_u64(rows.len() as u64);
                for (key, value) in rows {
                    push_entity(digest, key);
                    digest.push_bytes(&encode_value(&schema, value)?);
                }
                Ok(())
            }),
        );
        Ok(self)
    }

    /// App checkpoints already include all installed fixed states. This registers the stable
    /// encoding of one state's current and pending values for cross-peer comparison.
    pub fn register_fixed_state<S: States>(
        &mut self,
        key: &'static str,
        encode: fn(&S, &mut CanonicalDigest) -> Result<(), NetError>,
    ) -> Result<&mut Self, NetError> {
        if self.app.capture_fixed_state_snapshot::<S>().is_none() {
            return Err(NetError::InvalidConfig("register an installed fixed state"));
        }
        self.add_digest("fixed state", key, move |app, digest| {
            let state = app
                .capture_fixed_state_snapshot::<S>()
                .ok_or(NetError::InvalidConfig(
                    "fixed state was removed during rollback",
                ))?;
            encode(state.current(), digest)?;
            digest.push_bool(state.pending().is_some());
            if let Some(next) = state.pending() {
                encode(next, digest)?;
            }
            Ok(())
        })
    }

    /// Captures a game resource and skips restoring it when its native value is equal.
    pub fn register_resource<R: Resource + Clone + PartialEq>(
        &mut self,
        key: &'static str,
        encode: fn(&R, &mut CanonicalDigest) -> Result<(), NetError>,
    ) -> Result<&mut Self, NetError> {
        self.add_digest("resource", key, move |app, digest| {
            let resource = app.world().get_resource::<R>();
            digest.push_bool(resource.is_some());
            if let Some(resource) = resource {
                encode(resource, digest)?;
            }
            Ok(())
        })?;
        self.register_resource_capture::<R>();
        Ok(self)
    }

    /// Adds game-specific data to the digest. Encode identity-keyed collections in stable order.
    pub fn register_digest(
        &mut self,
        key: &'static str,
        encode: fn(&World, &mut CanonicalDigest) -> Result<(), NetError>,
    ) -> Result<&mut Self, NetError> {
        self.add_digest("game", key, move |app, digest| encode(app.world(), digest))
    }

    fn add_digest(
        &mut self,
        kind: &'static str,
        key: &'static str,
        encode: impl Fn(&App, &mut CanonicalDigest) -> Result<(), NetError> + 'static,
    ) -> Result<&mut Self, NetError> {
        if key.is_empty() || self.digests.contains_key(&(kind, key)) {
            return Err(NetError::InvalidConfig(
                "rollback digest keys must be distinct and nonempty",
            ));
        }
        self.digests.insert((kind, key), Box::new(encode));
        Ok(self)
    }

    pub fn tick(&self) -> Result<NetTick, NetError> {
        Ok(NetTick(self.app.capture_fixed_clock()?.time().tick()))
    }

    pub fn capture_checkpoint(&self) -> Result<RollbackCheckpoint, NetError> {
        self.validate_checkpoint_resources()?;
        let world = self.app.world();
        Ok(RollbackCheckpoint {
            timeline: self.app.capture_fixed_timeline()?,
            rng: *required::<RollbackRng>(world)?,
            actions: required::<FixedActionState>(world)?.snapshot(),
            buffer: required::<ActionBuffer>(world)?.snapshot(),
            saved: self.captures.iter().map(|capture| capture(world)).collect(),
        })
    }

    pub fn restore_checkpoint(&mut self, checkpoint: &RollbackCheckpoint) -> Result<(), NetError> {
        let world = self.app.world_mut()?;
        for &entity in checkpoint.saved.iter().flat_map(|part| &part.entities) {
            if !world.entities().contains_spawned(entity) {
                return Err(NetError::MissingCheckpointEntity(entity));
            }
        }
        required::<FixedActionState>(world)?;
        required::<ActionBuffer>(world)?;
        self.app.restore_fixed_timeline(&checkpoint.timeline)?;
        let world = self.app.world_mut()?;
        restore_resource(world, Some(&checkpoint.rng));
        if world.resource::<FixedActionState>().snapshot() != checkpoint.actions {
            world
                .resource_mut::<FixedActionState>()
                .restore(&checkpoint.actions);
        }
        if world.resource::<ActionBuffer>().snapshot() != checkpoint.buffer {
            world
                .resource_mut::<ActionBuffer>()
                .restore(&checkpoint.buffer);
        }
        for part in &checkpoint.saved {
            (part.restore)(world)?;
        }
        Ok(())
    }

    pub fn step(
        &mut self,
        delta: Duration,
        actions: RecordedActions,
    ) -> Result<AppFrameOutcome, NetError> {
        self.step_with_replay_buffer_clear(delta, actions, None)
    }

    pub(super) fn replay_buffer_clear_pending(&self) -> bool {
        self.app
            .world()
            .get_resource::<FixedInputReplay>()
            .is_some_and(FixedInputReplay::buffer_clear_pending)
    }

    pub(super) fn step_with_replay_buffer_clear(
        &mut self,
        delta: Duration,
        actions: RecordedActions,
        replay_buffer_clear: Option<bool>,
    ) -> Result<AppFrameOutcome, NetError> {
        self.validate_checkpoint_resources()?;
        let tick = next_tick(self.tick()?)?;
        let input = FixedInputOverride::new(tick.0, actions)?;
        let input = if let Some(clear) = replay_buffer_clear {
            input.with_replay_buffer_clear(clear)
        } else {
            input
        };
        let previous = self
            .app
            .world_mut()?
            .remove_resource::<FixedInputOverride>();
        self.app.insert_resource(input)?;
        let result = self.app.step_fixed_simulation(delta);
        let world = self.app.world_mut()?;
        world.remove_resource::<FixedInputOverride>();
        if let Some(previous) = previous {
            world.insert_resource(previous);
        }
        let outcome = result.map_err(Box::new)?;
        self.validate_checkpoint_resources()?;
        Ok(outcome)
    }

    /// Collects the live accumulator once on the host path. Replay uses only [`Self::step`].
    pub fn capture_live_input(&mut self, delta: Duration) -> Result<RecordedActions, NetError> {
        let clock = self.app.capture_fixed_clock()?;
        let elapsed = clock
            .time()
            .elapsed()
            .checked_add(delta)
            .ok_or(NetError::InvalidConfig("rollback capture time overflow"))?;
        let tick = next_tick(NetTick(clock.time().tick()))?;
        let world = self.app.world_mut()?;
        required::<ActionMaps>(world)?;
        required::<ActionState>(world)?;
        Ok(
            world.resource_scope(|world, mut live: nara_ecs::Mut<ActionState>| {
                live.capture_fixed_input(world.resource::<ActionMaps>(), elapsed, tick.0)
            })?,
        )
    }

    pub fn canonical_digest(&self) -> Result<[u8; 32], NetError> {
        self.validate_checkpoint_resources()?;
        let world = self.app.world();
        let clock = self.app.capture_fixed_clock()?;
        let time = clock.time();
        let mut digest = CanonicalDigest::new("nara.net.rollback.v1");
        digest.push_u64(time.tick());
        for span in [time.delta(), time.elapsed(), time.timestep()] {
            push_duration(&mut digest, span);
        }
        for word in required::<RollbackRng>(world)?.0.state() {
            digest.push_u64(word);
        }
        let buffer = required::<ActionBuffer>(world)?.snapshot();
        digest.push_u64(buffer.presses().count() as u64);
        for (seat, action, remaining) in buffer.presses() {
            digest.push_u32(seat.get());
            digest.push_str(action);
            push_duration(&mut digest, remaining);
        }
        #[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
        super::physics::digest(world, &mut digest)?;
        digest.push_u64(self.digests.len() as u64);
        for ((kind, key), encode) in &self.digests {
            let mut entry = CanonicalDigest::new("nara.net.rollback.registration.v1");
            encode(&self.app, &mut entry)?;
            digest.push_str(kind);
            digest.push_str(key);
            digest.push_bytes(&entry.finish());
        }
        Ok(digest.finish())
    }

    pub(super) fn add_capture(&mut self, capture: impl Fn(&World) -> SavedWorld + 'static) {
        self.captures.push(Box::new(capture));
    }

    pub(super) fn register_component_capture<T: Component + Clone>(
        &mut self,
        equal: fn(&T, &T) -> bool,
    ) {
        if self.components.insert(TypeId::of::<T>()) {
            self.add_capture(move |world| save_components::<T>(world, equal));
        }
    }

    #[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
    pub(super) fn register_physics_component<T: Component + Clone + PartialEq>(&mut self) {
        self.register_component_capture::<T>(PartialEq::eq);
    }

    #[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
    pub(super) fn register_marker<T: Component + Clone>(&mut self) {
        self.register_component_capture::<T>(|_, _| true);
    }

    pub(super) fn register_resource_capture<R: Resource + Clone + PartialEq>(&mut self) {
        if self.resources.insert(TypeId::of::<R>()) {
            self.add_capture(|world| {
                let value = world.get_resource::<R>().cloned();
                SavedWorld {
                    entities: Vec::new(),
                    restore: Box::new(move |world| {
                        restore_resource(world, value.as_ref());
                        Ok(())
                    }),
                }
            });
        }
    }

    #[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
    pub(super) fn support_checkpoint_resource<R: Resource>(&mut self) {
        if let Some(id) = self.app.world().component_id::<R>() {
            self.checkpoint_resources.insert(id);
        }
    }

    fn validate_checkpoint_resources(&self) -> Result<(), NetError> {
        let world = self.app.world();
        for (id, entity) in world.resource_entities().iter() {
            if !self.checkpoint_resources.contains(&id)
                && let Some(requirement) = world.get::<FixedCheckpointRequirement>(entity)
                && world.contains_resource_by_id(id)
            {
                return Err(NetError::UnsupportedRollbackResource(requirement.0));
            }
        }
        Ok(())
    }
}

fn restore_resource<R: Resource + Clone + PartialEq>(world: &mut World, saved: Option<&R>) {
    if world.get_resource::<R>() == saved {
        return;
    }
    if let Some(value) = saved {
        world.insert_resource(value.clone());
    } else {
        world.remove_resource::<R>();
    }
}

fn save_components<T: Component + Clone>(world: &World, equal: fn(&T, &T) -> bool) -> SavedWorld {
    let mut rows: Vec<_> = world
        .iter_entities()
        .filter_map(|row| row.get::<T>().map(|value| (row.id(), value.clone())))
        .collect();
    rows.sort_unstable_by_key(|(entity, _)| entity_order(world, *entity));
    let entities: Vec<_> = rows.iter().map(|row| row.0).collect();
    let saved: HashSet<_> = entities.iter().copied().collect();
    SavedWorld {
        entities,
        restore: Box::new(move |world| {
            let mut extra: Vec<_> = world
                .iter_entities()
                .filter(|row| row.contains::<T>() && !saved.contains(&row.id()))
                .map(|row| row.id())
                .collect();
            extra.sort_unstable_by_key(|&entity| entity_order(world, entity));
            for entity in extra {
                world.entity_mut(entity).remove::<T>();
            }
            for (entity, value) in &rows {
                if !world
                    .get::<T>(*entity)
                    .is_some_and(|current| equal(current, value))
                {
                    world.entity_mut(*entity).insert(value.clone());
                }
            }
            Ok(())
        }),
    }
}

pub(super) fn check_unique_keys<K: Eq>(keys: impl IntoIterator<Item = K>) -> Result<(), NetError> {
    let mut keys = keys.into_iter();
    if let Some(first) = keys.next() {
        let mut previous = first;
        for key in keys {
            if key == previous {
                return Err(NetError::InvalidConfig(
                    "duplicate identity in rollback digest",
                ));
            }
            previous = key;
        }
    }
    Ok(())
}

fn required<R: Resource>(world: &World) -> Result<&R, NetError> {
    world
        .get_resource()
        .ok_or(NetError::InvalidConfig(type_name::<R>()))
}

fn push_duration(digest: &mut CanonicalDigest, value: Duration) {
    digest.push_u64(value.as_secs());
    digest.push_u32(value.subsec_nanos());
}

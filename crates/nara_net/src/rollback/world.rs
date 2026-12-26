use std::{
    any::{TypeId, type_name},
    collections::{BTreeMap, HashMap, HashSet},
    time::Duration,
};

use crate::{NetError, NetTick, replication::encode_value};
use nara_app::{App, AppFrameOutcome, FixedTimelineSnapshot, States};
use nara_core::DeterministicRng;
use nara_ecs::{Component, Entity, Resource, World, bevy_ecs::component::ComponentId};
use nara_input::{
    ActionBuffer, ActionBufferSnapshot, ActionMaps, ActionState, FixedActionState,
    FixedInputOverride, INPUT_PLUGIN_ID, RecordedActions, replay::FixedInputReplay,
};
use nara_reflect::Schema;
use nara_scene_data::spatial::WorldOriginOffset3d;

use super::{
    CanonicalDigest, RollbackAdmissionPolicy, RollbackLocal, RollbackPlan, RollbackPlanAudit,
    RollbackTracked,
    digest::entity_order,
    input_queue::next_tick,
    scope::{EntityScope, ScopeSource},
    spatial,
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

type RestoreWorld = Box<
    dyn Fn(&mut World, &RestoreEntities<'_>, RestorePhase) -> Result<(), NetError> + Send + Sync,
>;
type Capture = Box<dyn Fn(&World, &EntityScope) -> SavedWorld>;
type WriteDigest = Box<dyn Fn(&App, &EntityScope, &mut CanonicalDigest) -> Result<(), NetError>>;
type ResolveComponent = fn(&World) -> Option<ComponentId>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RestorePhase {
    Write,
    Prune,
    Verify,
}

struct RestoreEntities<'a> {
    checkpoint: &'a [Entity],
    extra: &'a [Entity],
    tracked: &'a HashMap<TypeId, ResolveComponent>,
}

pub(super) struct SavedWorld {
    entities: Vec<Entity>,
    restore: RestoreWorld,
}

impl SavedWorld {
    pub(super) fn custom(
        entities: Vec<Entity>,
        restore: impl Fn(&mut World) -> Result<(), NetError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            entities,
            restore: Box::new(move |world, _, phase| match phase {
                RestorePhase::Write => restore(world),
                RestorePhase::Prune | RestorePhase::Verify => Ok(()),
            }),
        }
    }
}

/// Checkpoint at a completed fixed boundary in the originating app.
pub struct RollbackCheckpoint {
    timeline: FixedTimelineSnapshot,
    rng: RollbackRng,
    actions: RecordedActions,
    buffer: ActionBufferSnapshot,
    origin: Option<WorldOriginOffset3d>,
    entities: Vec<Entity>,
    saved: Vec<SavedWorld>,
}

impl RollbackCheckpoint {
    fn validate_entities(&self, world: &World) -> Result<(), NetError> {
        let saved_entities = self.saved.iter().flat_map(|part| &part.entities);
        for &entity in self.entities.iter().chain(saved_entities) {
            if !world.entities().contains_spawned(entity) {
                return Err(NetError::MissingCheckpointEntity(entity));
            }
        }
        Ok(())
    }
}

/// Drives an app's fixed schedules using only the supplied input. Simulation systems own their
/// gameplay data in registered components, resources, or fixed states. Keep entities referred
/// to by retained checkpoints alive. Use registered components to represent the active state of
/// pooled entities. Local system state should be derived scratch data, with rollback message
/// consumers reading `nara_app::FixedEventLog` by tick.
///
/// Forward and replay ticks both use [`App::step_fixed_simulation`]. Fixed `DespawnAfter`
/// timers expire without despawning. Recycle their entities after the checkpoint window.
/// Keep presentation clocks and irreversible host effects outside simulation. A fixed system
/// that affects future ticks must register its mutable state for both capture and digest.
///
/// Restore preserves Bevy change ticks for equal registered values and fixed states. Inserting a
/// missing value, removing an extra one, or replacing a different value is an ordinary ECS edit.
/// Component hooks must let the managed values and component presence converge to the checkpoint.
/// Bevy's world and system change-detection cursors keep advancing during resimulation. Use explicit
/// checkpointed state for gameplay that depends on historical changes or removals.
pub struct RollbackWorldRunner {
    app: App,
    captures: Vec<Capture>,
    spatial_captures: Vec<Capture>,
    #[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
    geometry: std::cell::RefCell<super::physics::GeometryCache>,
    #[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
    pub(super) physics_fields: BTreeMap<&'static str, WriteDigest>,
    digests: BTreeMap<(&'static str, &'static str), WriteDigest>,
    components: HashSet<TypeId>,
    tracked_components: HashMap<TypeId, ResolveComponent>,
    scope_sources: Vec<ScopeSource>,
    plan: RollbackPlan,
}

impl RollbackWorldRunner {
    /// The app must have `nara_input::InputPlugin` installed. Startup runs before the first
    /// checkpoint so its effects are outside resimulation.
    pub fn new(app: App) -> Result<Self, NetError> {
        Self::new_with(app, |_| Ok(()))
    }

    /// Checks installed plugin declarations before startup can run side effects.
    pub fn new_with_policy(app: App, policy: RollbackAdmissionPolicy) -> Result<Self, NetError> {
        policy.check(&app)?;
        Self::new(app)
    }

    /// Inspect current requirements against the hooks actually installed on this runner.
    pub fn audit_rollback_plan(&self) -> RollbackPlanAudit {
        self.plan.audit(&self.app)
    }

    /// Registers game-owned fixed systems' state after startup and before checking requirements.
    /// Use [`Self::register_resource`] or [`Self::register_resource_checkpoint`] for resources
    /// that declare a [`nara_app::FixedCheckpointRequirement`].
    pub fn new_with(
        mut app: App,
        configure: impl FnOnce(&mut Self) -> Result<(), NetError>,
    ) -> Result<Self, NetError> {
        app.init_resource::<RollbackRng>()?
            .init_resource::<nara_scene_data::RetainExpiredFixedEntities>()?;
        app.initialize_simulation().map_err(Box::new)?;
        if !app.has_plugin(INPUT_PLUGIN_ID)
            || !app.world().contains_resource::<ActionMaps>()
            || !app.world().contains_resource::<ActionState>()
            || !app.world().contains_resource::<FixedActionState>()
            || !app.world().contains_resource::<ActionBuffer>()
        {
            return Err(NetError::InvalidConfig("rollback requires InputPlugin"));
        }
        let mut runner = Self {
            app,
            captures: Vec::new(),
            spatial_captures: Vec::new(),
            #[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
            geometry: Default::default(),
            #[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
            physics_fields: BTreeMap::new(),
            digests: BTreeMap::new(),
            components: HashSet::new(),
            tracked_components: HashMap::new(),
            scope_sources: Vec::new(),
            plan: RollbackPlan::default(),
        };
        runner.register_component_capture::<RollbackTracked>(PartialEq::eq);
        spatial::register(&mut runner);
        #[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
        super::physics::register(&mut runner);
        #[cfg(any(feature = "nav-2d", feature = "nav-3d"))]
        super::navigation::register(&mut runner)?;
        // Reserve built-in resources so a duplicate registration cannot override restoration.
        for id in [
            TypeId::of::<RollbackRng>(),
            TypeId::of::<ActionBuffer>(),
            TypeId::of::<FixedActionState>(),
            TypeId::of::<WorldOriginOffset3d>(),
        ] {
            runner.support_checkpoint_resource_id(id);
        }
        configure(&mut runner)?;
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
            Box::new(move |app, scope, digest| {
                let world = app.world();
                let rows: Vec<_> = scope
                    .rows::<T>(world)
                    .map(|(entity, value)| (entity_order(world, entity), value))
                    .collect();
                check_unique_keys(rows.iter().map(|row| row.0))?;
                digest.push_bytes(schema.postcard_schema_hash().as_bytes());
                digest.push_u64(rows.len() as u64);
                for (key, value) in rows {
                    scope.push_entity(digest, key);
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
        self.add_digest("fixed state", key, move |app, _, digest| {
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
        self.add_digest("resource", key, move |app, _, digest| {
            let resource = app.world().get_resource::<R>();
            digest.push_bool(resource.is_some());
            if let Some(resource) = resource {
                encode(resource, digest)?;
            }
            Ok(())
        })?;
        self.register_resource_capture::<R>();
        self.plan.register_digest::<R>();
        Ok(self)
    }

    /// Registers an in-memory snapshot for a resource with private or non-cloneable state.
    /// `restore` rebuilds the resource from a captured value. The runner handles absence at
    /// the checkpoint boundary and calls `encode` on the current value for peer comparison.
    pub fn register_resource_checkpoint<R: Resource, S: Send + Sync + 'static>(
        &mut self,
        key: &'static str,
        capture: fn(&R) -> S,
        restore: fn(&mut World, &S),
        encode: fn(&R, &mut CanonicalDigest) -> Result<(), NetError>,
    ) -> Result<&mut Self, NetError> {
        let resource = TypeId::of::<R>();
        if self.plan.captures.contains(&resource) {
            return Err(NetError::InvalidConfig(
                "resource already has rollback capture",
            ));
        }
        self.add_digest("resource", key, move |app, _, digest| {
            let resource = app.world().get_resource::<R>();
            digest.push_bool(resource.is_some());
            if let Some(resource) = resource {
                encode(resource, digest)?;
            }
            Ok(())
        })?;
        self.support_checkpoint_resource::<R>();
        self.add_capture(move |world, _| {
            let saved = world.get_resource::<R>().map(capture);
            SavedWorld::custom(Vec::new(), move |world| {
                if let Some(value) = &saved {
                    restore(world, value);
                } else {
                    world.remove_resource::<R>();
                }
                Ok(())
            })
        });
        Ok(self)
    }

    /// Adds game-specific data to the digest. Exclude [`RollbackLocal`] entities and encode
    /// identity-keyed collections in stable order.
    pub fn register_digest(
        &mut self,
        key: &'static str,
        encode: fn(&World, &mut CanonicalDigest) -> Result<(), NetError>,
    ) -> Result<&mut Self, NetError> {
        self.add_digest("game", key, move |app, _, digest| {
            encode(app.world(), digest)
        })
    }

    pub(super) fn add_digest(
        &mut self,
        kind: &'static str,
        key: &'static str,
        encode: impl Fn(&App, &EntityScope, &mut CanonicalDigest) -> Result<(), NetError> + 'static,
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

    /// Captures the app's fixed timeline plus the runner's RNG, input snapshot and
    /// buffer, world origin, scoped entities, spatial data and registered state.
    /// Keep checkpoint entities alive until the checkpoint leaves the rollback window.
    pub fn capture_checkpoint(&self) -> Result<RollbackCheckpoint, NetError> {
        self.validate_checkpoint_resources()?;
        let world = self.app.world();
        let scope = self.entity_scope()?;
        Ok(RollbackCheckpoint {
            timeline: self.app.capture_fixed_timeline()?,
            rng: *required::<RollbackRng>(world)?,
            actions: required::<FixedActionState>(world)?.snapshot(),
            buffer: required::<ActionBuffer>(world)?.snapshot(),
            origin: world.get_resource::<WorldOriginOffset3d>().copied(),
            entities: scope.entities().to_vec(),
            saved: self
                .captures
                .iter()
                .chain(&self.spatial_captures)
                .map(|capture| capture(world, &scope))
                .collect(),
        })
    }

    /// Validates retained entities and restores the full runner checkpoint, including
    /// the fixed timeline. Host presentation and system-local cursors keep advancing.
    pub fn restore_checkpoint(&mut self, checkpoint: &RollbackCheckpoint) -> Result<(), NetError> {
        let world = self.app.world();
        checkpoint.validate_entities(world)?;
        let saved: HashSet<_> = checkpoint.entities.iter().copied().collect();
        let mut extra = self.scope_seeds();
        extra.retain(|entity| !saved.contains(entity));
        extra.sort_unstable_by_key(|&entity| (entity_order(world, entity), entity));
        extra.dedup();
        let scope = RestoreEntities {
            checkpoint: &checkpoint.entities,
            extra: &extra,
            tracked: &self.tracked_components,
        };
        required::<FixedActionState>(world)?;
        required::<ActionBuffer>(world)?;
        self.app.restore_fixed_timeline(&checkpoint.timeline)?;
        let world = self.app.world_mut()?;
        let live_origin = world.get_resource::<WorldOriginOffset3d>().copied();
        restore_resource(world, checkpoint.origin.as_ref());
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
        // Inserting any saved component can implicitly insert its required components.
        // Finish all writes before deciding which managed components to remove.
        for phase in [
            RestorePhase::Write,
            RestorePhase::Prune,
            RestorePhase::Verify,
        ] {
            for part in &checkpoint.saved {
                (part.restore)(world, &scope, phase)?;
            }
        }
        checkpoint.validate_entities(world)?;
        spatial::restore_host_origin(world, &saved, live_origin, checkpoint.origin);
        Ok(())
    }

    pub fn step(
        &mut self,
        delta: Duration,
        actions: RecordedActions,
    ) -> Result<AppFrameOutcome, NetError> {
        let clear = self.replay_buffer_clear_pending();
        let result = self.step_with_replay_buffer_clear(delta, actions, Some(clear))?;
        if clear {
            self.commit_buffer_clear()?;
        }
        Ok(result)
    }

    pub(super) fn commit_buffer_clear(&mut self) -> Result<(), NetError> {
        if let Some(mut replay) = self.app.world_mut()?.get_resource_mut::<FixedInputReplay>() {
            replay.commit_buffer_clear();
        }
        Ok(())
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
        let scope = self.entity_scope()?;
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
        {
            self.geometry
                .borrow_mut()
                .pass(|cache| super::physics::digest(world, &scope, &mut digest, cache))?;
            for encode in self.physics_fields.values() {
                encode(&self.app, &scope, &mut digest)?;
            }
        }
        scope.write_digest(world, &mut digest)?;
        let ordinal = |e| scope.ordinal(e);
        let mut fixed = nara_app::FixedBytes::new(&ordinal);
        self.app
            .encode_fixed_checkpoints(scope.entities(), &mut fixed);
        let fixed = fixed.try_finish()?;
        if !fixed.is_empty() {
            digest.push_str("fixed-plugins");
            digest.push_bytes(&fixed);
        }
        spatial::write_digest(world, &scope, &mut digest)?;
        let tracked: Vec<_> = scope.rows::<RollbackTracked>(world).collect();
        if !tracked.is_empty() {
            digest.push_str("rollback-tracked");
            digest.push_u64(tracked.len() as u64);
            for (entity, _) in tracked {
                scope.push_entity(&mut digest, entity_order(world, entity));
            }
        }
        digest.push_u64(self.digests.len() as u64);
        for ((kind, key), encode) in &self.digests {
            let mut entry = CanonicalDigest::new("nara.net.rollback.registration.v1");
            encode(&self.app, &scope, &mut entry)?;
            digest.push_str(kind);
            digest.push_str(key);
            digest.push_bytes(&entry.finish());
        }
        Ok(digest.finish())
    }

    fn entity_scope(&self) -> Result<EntityScope, NetError> {
        EntityScope::collect(self.app.world(), self.scope_seeds())
    }

    fn scope_seeds(&self) -> Vec<Entity> {
        let world = self.app.world();
        let mut entities: Vec<_> = EntityScope::direct_entities(
            world,
            self.tracked_components
                .values()
                .filter_map(|resolve| resolve(world)),
        )
        .collect();
        let mut related = Vec::new();
        self.app.fixed_checkpoint_entities(&mut related);
        for source in &self.scope_sources {
            source(world, &mut related);
        }
        entities.extend(related.into_iter().filter(|&entity| {
            world.entities().contains_spawned(entity)
                && world.get::<RollbackLocal>(entity).is_none()
        }));
        entities
    }

    #[cfg(any(
        feature = "physics-2d",
        feature = "physics-3d",
        feature = "nav-2d",
        feature = "nav-3d"
    ))]
    pub(super) fn add_scope_source(&mut self, source: impl Fn(&World, &mut Vec<Entity>) + 'static) {
        self.scope_sources.push(Box::new(source));
    }

    pub(super) fn add_capture(
        &mut self,
        capture: impl Fn(&World, &EntityScope) -> SavedWorld + 'static,
    ) {
        self.captures.push(Box::new(capture));
    }

    pub(super) fn register_component_capture<T: Component + Clone>(
        &mut self,
        equal: fn(&T, &T) -> bool,
    ) {
        self.track_component::<T>();
        if self.components.insert(TypeId::of::<T>()) {
            self.add_capture(move |world, scope| save_components::<T>(world, scope, equal, None));
        }
    }

    #[cfg(feature = "physics-3d")]
    pub(super) fn register_conditional_component_capture<T: Component + Clone>(
        &mut self,
        equal: fn(&T, &T) -> bool,
        tracks: fn(&T) -> bool,
    ) {
        if self.components.insert(TypeId::of::<T>()) {
            self.add_scope_source(move |world, entities| {
                entities.extend(
                    super::scope::entities_with::<T>(world)
                        .filter(|&entity| world.get::<T>(entity).is_some_and(tracks)),
                );
            });
            self.add_capture(move |world, scope| {
                save_components::<T>(world, scope, equal, Some(tracks))
            });
        }
    }

    /// Includes the owner of a component already captured by a subsystem's checkpoint.
    pub(super) fn track_component<T: Component>(&mut self) {
        self.tracked_components
            .insert(TypeId::of::<T>(), World::component_id::<T>);
    }

    /// Captures spatial state only for entities already in scope. Restores its values after
    /// subsystem checkpoints, which can reattach retained children or change their flags.
    pub(super) fn register_scoped_capture<T: Component + Clone>(
        &mut self,
        equal: fn(&T, &T) -> bool,
    ) {
        if self.components.insert(TypeId::of::<T>()) {
            self.spatial_captures.push(Box::new(move |world, scope| {
                save_components::<T>(world, scope, equal, None)
            }));
        }
    }

    #[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
    pub(super) fn register_physics_component<
        T: Component + Clone + PartialEq + super::physics::fields::Field,
    >(
        &mut self,
    ) {
        super::physics::fields::register::<T>(self);
        self.register_component_capture::<T>(PartialEq::eq);
    }

    #[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
    pub(super) fn register_marker<T: Component + Clone + super::physics::fields::Field>(&mut self) {
        super::physics::fields::register::<T>(self);
        self.register_component_capture::<T>(|_, _| true);
    }

    pub(super) fn register_resource_capture<R: Resource + Clone + PartialEq>(&mut self) {
        if self.plan.captures.insert(TypeId::of::<R>()) {
            self.add_capture(|world, _| {
                let value = world.get_resource::<R>().cloned();
                SavedWorld::custom(Vec::new(), move |world| {
                    restore_resource(world, value.as_ref());
                    Ok(())
                })
            });
        }
    }

    pub(super) fn support_checkpoint_resource<R: Resource>(&mut self) {
        self.support_checkpoint_resource_id(TypeId::of::<R>());
    }

    pub(super) fn support_checkpoint_resource_id(&mut self, resource: TypeId) {
        self.plan.captures.insert(resource);
        self.plan.digests.insert(resource);
    }

    fn validate_checkpoint_resources(&self) -> Result<(), NetError> {
        let world = self.app.world();
        for (resource, name) in super::plan::requirements(world) {
            if !resource.is_some_and(|id| self.plan.captures.contains(&id)) {
                return Err(NetError::UnsupportedRollbackResource(name));
            }
        }
        #[cfg(feature = "nav-3d")]
        super::navigation::validate(world)?;
        #[cfg(any(feature = "nav-2d", feature = "nav-3d"))]
        super::navigation::validate_local(world)?;
        #[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
        super::physics::validate_local(world)?;
        if world.component_id::<RollbackLocal>().is_some() {
            let mut fixed = Vec::new();
            self.app.fixed_checkpoint_entities(&mut fixed);
            if fixed
                .into_iter()
                .any(|e| world.get::<RollbackLocal>(e).is_some())
            {
                return Err(NetError::InvalidConfig(
                    "a fixed checkpoint participant cannot be RollbackLocal",
                ));
            }
        }
        spatial::validate_local(world)?;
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

fn save_components<T: Component + Clone>(
    world: &World,
    scope: &EntityScope,
    equal: fn(&T, &T) -> bool,
    tracks: Option<fn(&T) -> bool>,
) -> SavedWorld {
    let rows: Vec<_> = scope
        .rows::<T>(world)
        .map(|(entity, value)| (entity, value.clone()))
        .collect();
    let saved: HashSet<_> = rows.iter().map(|row| row.0).collect();
    SavedWorld {
        entities: Vec::new(),
        restore: Box::new(move |world, scope, phase| {
            if phase != RestorePhase::Prune {
                for (entity, value) in &rows {
                    let entity = *entity;
                    if world.get::<RollbackLocal>(entity).is_some()
                        || world
                            .get::<T>(entity)
                            .is_some_and(|current| equal(current, value))
                    {
                        continue;
                    }
                    let mut entity_mut = world
                        .get_entity_mut(entity)
                        .map_err(|_| NetError::MissingCheckpointEntity(entity))?;
                    if phase == RestorePhase::Verify {
                        return Err(component_restore_mismatch::<T>(entity));
                    }
                    entity_mut.insert(value.clone());
                }
            }
            if phase != RestorePhase::Write {
                let tracked = scope.tracked.contains_key(&TypeId::of::<T>());
                let absent = scope
                    .checkpoint
                    .iter()
                    .filter(|entity| !saved.contains(*entity));
                let extra = scope.extra.iter().filter(|_| tracked || tracks.is_some());
                for (&entity, from_checkpoint) in absent
                    .map(|entity| (entity, true))
                    .chain(extra.map(|entity| (entity, false)))
                {
                    if world.get::<RollbackLocal>(entity).is_none()
                        && world.get::<T>(entity).is_some_and(|value| {
                            from_checkpoint || tracked || tracks.is_some_and(|tracks| tracks(value))
                        })
                    {
                        if phase == RestorePhase::Verify {
                            return Err(component_restore_mismatch::<T>(entity));
                        }
                        world.entity_mut(entity).remove::<T>();
                    }
                }
            }
            Ok(())
        }),
    }
}

fn component_restore_mismatch<T>(entity: Entity) -> NetError {
    NetError::ComponentRestoreMismatch {
        entity,
        component: type_name::<T>(),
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

mod checkpoint;
mod digest_writer;
mod registration;
pub use checkpoint::NaraSnapshot;
pub(super) use checkpoint::SavedWorld;
pub use digest_writer::CanonicalDigest;
pub(super) use digest_writer::push_rotation;
use digest_writer::{finish_leaf, start_leaf};
use std::{
    any::{TypeId, type_name},
    collections::{BTreeMap, HashMap, HashSet},
    time::Duration,
};

use crate::{
    NetError,
    participant::{CheckpointParticipant, PortableParticipant, SettlementHook},
    timeline::next_nara_tick,
};
use nara_app::PluginId;
use nara_app::{App, AppFrameOutcome};
use nara_core::DeterministicRng;
use nara_ecs::{Entity, Resource, World, bevy_ecs::component::ComponentId};
use nara_input::{
    ActionBuffer, ActionMaps, ActionState, FixedActionState, FixedInputOverride, INPUT_PLUGIN_ID,
    RecordedActions, replay::FixedInputReplay,
};
use nara_scene_data::spatial::WorldOriginOffset3d;

use super::{
    RollbackAdmissionPolicy, RollbackLocal, RollbackPlan, RollbackPlanAudit, RollbackTracked,
    digest::entity_order,
    forensics::{DigestLeaf, SubsystemDigestBreakdown},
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

type Capture = Box<dyn Fn(&World, &EntityScope) -> SavedWorld>;
type WriteDigest = Box<dyn Fn(&App, &EntityScope, &mut CanonicalDigest) -> Result<(), NetError>>;
type ResolveComponent = fn(&World) -> Option<ComponentId>;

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
    pub(super) app: App,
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
    pub(super) owner: std::sync::Arc<()>,
    participants: BTreeMap<&'static str, Box<dyn CheckpointParticipant>>,
    pub(super) portable: BTreeMap<&'static str, Box<dyn PortableParticipant>>,
    pub(super) hooks: BTreeMap<&'static str, Box<dyn SettlementHook>>,
    covered: HashSet<PluginId>,
    required: HashMap<TypeId, &'static str>,
    restore_incomplete: bool,
    pub(super) portable_keys: HashSet<&'static str>,
    pub(super) portable_covered_keys: HashSet<&'static str>,
    states: HashSet<TypeId>,
    pub(super) messages: HashSet<TypeId>,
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
        let runner = Self::new(app)?;
        if policy == RollbackAdmissionPolicy::Strict {
            runner.require_coverage(false)?;
        }
        Ok(runner)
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
            owner: Default::default(),
            participants: Default::default(),
            portable: Default::default(),
            hooks: Default::default(),
            covered: HashSet::from([INPUT_PLUGIN_ID]),
            required: Default::default(),
            restore_incomplete: false,
            portable_keys: Default::default(),
            portable_covered_keys: Default::default(),
            states: Default::default(),
            messages: Default::default(),
        };
        runner.app.init_resource::<super::NetworkBindings>()?;
        runner.register_resource_capture::<super::NetworkBindings>();
        runner.register_component_capture::<super::RollbackIdentity>(PartialEq::eq);
        runner.register_component_capture::<RollbackTracked>(PartialEq::eq);
        spatial::register(&mut runner);
        #[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
        super::physics::register(&mut runner)?;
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
        runner.support_checkpoint_resource::<super::NetworkBindings>();
        configure(&mut runner)?;
        runner.required = super::plan::requirements(runner.app.world())
            .filter_map(|(id, n)| Some((id?, n)))
            .collect();
        for (id, name) in [
            (TypeId::of::<RollbackRng>(), type_name::<RollbackRng>()),
            (TypeId::of::<ActionBuffer>(), type_name::<ActionBuffer>()),
            (
                TypeId::of::<FixedActionState>(),
                type_name::<FixedActionState>(),
            ),
            (
                TypeId::of::<super::NetworkBindings>(),
                type_name::<super::NetworkBindings>(),
            ),
        ] {
            runner.required.insert(id, name);
        }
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

    pub fn is_tainted(&self) -> bool {
        self.restore_incomplete || self.app.is_checkpoint_tainted()
    }

    pub fn tick(&self) -> Result<u64, NetError> {
        Ok(self.app.capture_fixed_clock()?.time().tick())
    }

    pub fn step(
        &mut self,
        delta: Duration,
        actions: RecordedActions,
    ) -> Result<AppFrameOutcome, NetError> {
        let clear = self.replay_buffer_clear_pending();
        let result = self.step_with_inputs(delta, actions, clear, |_| |_| {}, |_| |_| {})?;
        if clear {
            self.commit_buffer_clear()?;
        }
        Ok(result)
    }

    fn commit_buffer_clear(&mut self) -> Result<(), NetError> {
        if let Some(mut replay) = self.app.world_mut()?.get_resource_mut::<FixedInputReplay>() {
            replay.commit_buffer_clear();
        }
        Ok(())
    }

    pub(super) fn reset_sequence(&self) -> Option<u64> {
        self.app
            .world()
            .get_resource::<FixedInputReplay>()
            .and_then(FixedInputReplay::pending_reset_sequence)
    }
    pub(super) fn acknowledge_reset(&mut self, sequence: u64) -> Result<(), NetError> {
        if let Some(mut replay) = self.app.world_mut()?.get_resource_mut::<FixedInputReplay>() {
            replay.acknowledge_submitted_reset(sequence);
        }
        Ok(())
    }
    fn replay_buffer_clear_pending(&self) -> bool {
        self.app
            .world()
            .get_resource::<FixedInputReplay>()
            .is_some_and(FixedInputReplay::buffer_clear_pending)
    }

    pub(super) fn step_with_inputs<P: FnOnce(&mut World), R: FnOnce(&mut World)>(
        &mut self,
        delta: Duration,
        actions: RecordedActions,
        replay_buffer_clear: bool,
        preflight: impl FnOnce(&mut World) -> P,
        publish: impl FnOnce(&mut World) -> R,
    ) -> Result<AppFrameOutcome, NetError> {
        self.validate_checkpoint_resources()?;
        if !self.app.fixed_tick_admitted() {
            return Err(NetError::FixedTickBlocked);
        }
        let tick = next_nara_tick(self.tick()?)?;
        let input =
            FixedInputOverride::new(tick, actions)?.with_replay_buffer_clear(replay_buffer_clear);
        let previous = self
            .app
            .world_mut()?
            .remove_resource::<FixedInputOverride>();
        self.app.insert_resource(input)?;
        // Evaluate fixed-tick gates against scratch buffers before mutating live Messages<M>.
        let restore_preflight = preflight(self.app.world_mut()?);
        let admitted = self.app.fixed_tick_admitted();
        restore_preflight(self.app.world_mut()?);
        if !admitted {
            let world = self.app.world_mut()?;
            world.remove_resource::<FixedInputOverride>();
            if let Some(previous) = previous {
                world.insert_resource(previous);
            }
            return Err(NetError::FixedTickBlocked);
        }
        let rollback = publish(self.app.world_mut()?);
        let result = self.app.step_fixed_simulation(delta);
        let world = self.app.world_mut()?;
        world.remove_resource::<FixedInputOverride>();
        if let Some(previous) = previous {
            world.insert_resource(previous);
        }
        if !matches!(&result, Ok(outcome) if outcome.status.fixed_steps > 0) {
            rollback(world);
        }
        let outcome = result.map_err(Box::new)?;
        if outcome.status.fixed_steps == 0 {
            return Err(NetError::FixedTickBlocked);
        }
        self.validate_checkpoint_resources()?;
        Ok(outcome)
    }

    /// Collects the live accumulator once on the host path. Replay uses only [`Self::step`].
    pub fn capture_live_input(&mut self, delta: Duration) -> Result<RecordedActions, NetError> {
        self.validate_checkpoint_resources()?;
        let clock = self.app.capture_fixed_clock()?;
        let elapsed = clock
            .time()
            .elapsed()
            .checked_add(delta)
            .ok_or(NetError::InvalidConfig("rollback capture time overflow"))?;
        let tick = next_nara_tick(clock.time().tick())?;
        let world = self.app.world_mut()?;
        required::<ActionMaps>(world)?;
        required::<ActionState>(world)?;
        Ok(
            world.resource_scope(|world, mut live: nara_ecs::Mut<ActionState>| {
                live.capture_fixed_input(
                    world.resource::<ActionMaps>(),
                    world.get_resource::<ActionBuffer>(),
                    elapsed,
                    tick,
                )
            })?,
        )
    }

    pub fn canonical_digest(&self) -> Result<[u8; 32], NetError> {
        self.write_canonical_digest::<false>(None)
    }

    /// Captures the existing canonical root and independently comparable leaves in one pass.
    pub fn canonical_digest_with_leaves(&self) -> Result<SubsystemDigestBreakdown, NetError> {
        let mut leaves = SubsystemDigestBreakdown::default();
        leaves.root = self.write_canonical_digest::<true>(Some(&mut leaves))?;
        Ok(leaves)
    }

    fn write_canonical_digest<const LEAVES: bool>(
        &self,
        mut leaves: Option<&mut SubsystemDigestBreakdown>,
    ) -> Result<[u8; 32], NetError> {
        self.validate_checkpoint_resources()?;
        let world = self.app.world();
        let scope = self.entity_scope()?;
        let clock = self.app.capture_fixed_clock()?;
        let time = clock.time();
        let mut digest = CanonicalDigest::new("nara.net.rollback.v1");
        let mut leaf = start_leaf::<LEAVES>();
        digest.write_section::<LEAVES>(&mut leaf, |digest| {
            digest.push_u64(time.tick());
            for span in [time.delta(), time.elapsed(), time.timestep()] {
                push_duration(digest, span);
            }
            for word in required::<RollbackRng>(world)?.0.state() {
                digest.push_u64(word);
            }
            required::<super::NetworkBindings>(world)?.digest(digest)?;
            let actions = required::<FixedActionState>(world)?.snapshot();
            digest.push_bytes(&postcard::to_stdvec(&actions)?);
            Ok(())
        })?;
        for (id, p) in &self.participants {
            let mut sub = CanonicalDigest::new(id);
            p.digest(world, &mut sub)?;
            let sub = sub.finish();
            digest.push_str(id);
            digest.push_bytes(&sub);
            if let Some(leaves) = &mut leaves {
                leaves.participants.push(DigestLeaf::participant(id, sub));
            }
        }
        digest.write_section::<LEAVES>(&mut leaf, |digest| {
            let buffer = required::<ActionBuffer>(world)?.snapshot();
            digest.push_u64(buffer.presses().count() as u64);
            for (seat, action, remaining) in buffer.presses() {
                digest.push_u32(seat.get());
                digest.push_str(action);
                push_duration(digest, remaining);
            }
            Ok(())
        })?;
        if let Some(leaves) = &mut leaves {
            leaves.clock_input = finish_leaf(&mut leaf);
        }
        #[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
        {
            digest.write_section::<LEAVES>(&mut leaf, |digest| {
                self.geometry
                    .borrow_mut()
                    .pass(|cache| super::physics::digest(world, &scope, digest, cache))?;
                for encode in self.physics_fields.values() {
                    encode(&self.app, &scope, digest)?;
                }
                Ok(())
            })?;
            if let Some(leaves) = &mut leaves {
                leaves.physics = Some(finish_leaf(&mut leaf));
            }
        }
        digest.write_section::<LEAVES>(&mut leaf, |digest| scope.write_digest(world, digest))?;
        let ordinal = |e| scope.ordinal(e);
        let mut fixed = nara_app::FixedBytes::new(&ordinal);
        if let Some(leaves) = &mut leaves {
            self.app.encode_fixed_checkpoints_with_leaves(
                scope.entities(),
                &mut fixed,
                |key, bytes| {
                    leaves
                        .fixed_plugins
                        .push(DigestLeaf::fixed_plugin(key, bytes));
                },
            );
        } else {
            self.app
                .encode_fixed_checkpoints(scope.entities(), &mut fixed);
        }
        let fixed = fixed.try_finish()?;
        if !fixed.is_empty() {
            digest.push_str("fixed-plugins");
            digest.push_bytes(&fixed);
        }
        digest.write_section::<LEAVES>(&mut leaf, |digest| {
            spatial::write_digest(world, &scope, digest)?;
            let tracked: Vec<_> = scope.rows::<RollbackTracked>(world).collect();
            if !tracked.is_empty() {
                digest.push_str("rollback-tracked");
                digest.push_u64(tracked.len() as u64);
                for (entity, _) in tracked {
                    scope.push_entity(digest, entity_order(world, entity));
                }
            }
            Ok(())
        })?;
        if let Some(leaves) = &mut leaves {
            leaves.ecs_spatial = finish_leaf(&mut leaf);
        }
        digest.push_u64(self.digests.len() as u64);
        for (&(kind, key), encode) in &self.digests {
            let mut entry = CanonicalDigest::new("nara.net.rollback.registration.v1");
            encode(&self.app, &scope, &mut entry)?;
            let entry = entry.finish();
            digest.push_str(kind);
            digest.push_str(key);
            digest.push_bytes(&entry);
            if let Some(leaves) = &mut leaves {
                leaves
                    .registrations
                    .push(DigestLeaf::registration(kind, key, entry));
            }
        }
        Ok(digest.finish())
    }

    pub(super) fn entity_scope(&self) -> Result<EntityScope, NetError> {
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

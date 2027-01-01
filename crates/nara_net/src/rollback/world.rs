use std::{
    any::{TypeId, type_name},
    collections::{BTreeMap, HashMap, HashSet},
    io::Read,
    time::Duration,
};

use super::digest::encode_value;
use crate::{
    NetError,
    participant::{
        CheckpointParticipant, ParticipantSlot, PortableParticipant, RollbackCoverageAudit,
        SettlementHook,
    },
    timeline::next_nara_tick,
};
use nara_app::PluginId;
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
    RollbackAdmissionPolicy, RollbackLocal, RollbackPlan, RollbackPlanAudit, RollbackTracked,
    canonical_fields,
    digest::entity_order,
    forensics::{DigestLeaf, SubsystemDigestBreakdown},
    scope::{EntityScope, ScopeSource},
    spatial,
};

type DigestError = nara_input::replay::CanonicalDigestError;
type LeafHasher = Option<Box<blake3::Hasher>>;

/// The rollback digest writer. The root uses the canonical replay framing. A scoped tap
/// can also hash the same fields into a diagnostic leaf during world traversal.
pub struct CanonicalDigest {
    root: canonical_fields::CanonicalDigest,
    leaf: LeafHasher,
}

macro_rules! push_integer {
    ($method:ident, $width:ty) => {
        #[inline]
        pub fn $method(&mut self, value: $width) {
            self.root.$method(value);
            if let Some(leaf) = &mut self.leaf {
                leaf.update(&value.to_le_bytes());
            }
        }
    };
}

impl CanonicalDigest {
    #[must_use]
    pub fn new(domain: &str) -> Self {
        Self {
            root: canonical_fields::CanonicalDigest::new(domain),
            leaf: None,
        }
    }

    push_integer!(push_u8, u8);
    push_integer!(push_u16, u16);
    push_integer!(push_u32, u32);
    push_integer!(push_u64, u64);
    push_integer!(push_i32, i32);
    push_integer!(push_i64, i64);

    pub fn push_bool(&mut self, value: bool) {
        self.push_u8(u8::from(value));
    }

    pub fn push_str(&mut self, value: &str) {
        self.push_bytes(value.as_bytes());
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) {
        self.root.push_bytes(bytes);
        if let Some(leaf) = &mut self.leaf {
            leaf.update(&(bytes.len() as u64).to_le_bytes());
            leaf.update(bytes);
        }
    }

    /// Streams one length-framed field. A short read or I/O error leaves both hashes intact.
    pub fn push_bytes_from_reader(&mut self, len: u64, reader: impl Read) -> std::io::Result<()> {
        struct Tap<'a, R>(R, &'a mut blake3::Hasher);
        impl<R: Read> Read for Tap<'_, R> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let written = self.0.read(buf)?;
                self.1.update(&buf[..written]);
                Ok(written)
            }
        }
        if let Some(leaf) = &mut self.leaf {
            let mut next = (**leaf).clone();
            next.update(&len.to_le_bytes());
            self.root
                .push_bytes_from_reader(len, Tap(reader, &mut next))?;
            **leaf = next;
            Ok(())
        } else {
            self.root.push_bytes_from_reader(len, reader)
        }
    }

    pub fn push_f32(&mut self, value: f32) -> Result<(), DigestError> {
        self.push_f32s([value])
    }

    pub fn push_f64(&mut self, value: f64) -> Result<(), DigestError> {
        if !value.is_finite() {
            return Err(DigestError::NonFinite);
        }
        self.push_u64(if value == 0.0 { 0 } else { value.to_bits() });
        Ok(())
    }

    pub fn push_vec2(&mut self, value: nara_core::Vec2) -> Result<(), DigestError> {
        self.push_f32s(value.to_array())
    }

    pub fn push_vec3(&mut self, value: nara_core::Vec3) -> Result<(), DigestError> {
        self.push_f32s(value.to_array())
    }

    pub fn push_quat(&mut self, value: nara_core::Quat) -> Result<(), DigestError> {
        self.push_f32s(value.to_array())
    }

    fn push_f32s<const N: usize>(&mut self, values: [f32; N]) -> Result<(), DigestError> {
        if !values.iter().all(|value| value.is_finite()) {
            return Err(DigestError::NonFinite);
        }
        for value in values {
            self.push_u32(if value == 0.0 { 0 } else { value.to_bits() });
        }
        Ok(())
    }

    #[must_use]
    pub fn finish(self) -> [u8; 32] {
        self.root.finish()
    }

    #[must_use]
    pub fn finish_hex(self) -> String {
        self.root.finish_hex()
    }

    #[inline]
    fn write_section<const LEAVES: bool>(
        &mut self,
        leaf: &mut LeafHasher,
        encode: impl FnOnce(&mut Self) -> Result<(), NetError>,
    ) -> Result<(), NetError> {
        if LEAVES {
            std::mem::swap(&mut self.leaf, leaf);
        }
        let result = encode(self);
        if LEAVES {
            std::mem::swap(&mut self.leaf, leaf);
        }
        result
    }
}

// Dependency encoders such as navigation write into their own participant/registration
// digest. They use the original writer type, with the resulting digest fed into the root.
impl std::ops::Deref for CanonicalDigest {
    type Target = canonical_fields::CanonicalDigest;

    fn deref(&self) -> &Self::Target {
        &self.root
    }
}

impl std::ops::DerefMut for CanonicalDigest {
    fn deref_mut(&mut self) -> &mut Self::Target {
        assert!(
            self.leaf.is_none(),
            "a tapped section must use the rollback digest writer"
        );
        &mut self.root
    }
}

pub(super) fn push_rotation(
    digest: &mut CanonicalDigest,
    q: nara_core::Quat,
) -> Result<(), NetError> {
    if digest.leaf.is_none() {
        return canonical_fields::push_rotation(&mut digest.root, q);
    }
    digest.push_f32s(nara_core::canonical_quat_hemisphere(q).ok_or(NetError::NonFinite)?)?;
    Ok(())
}

fn start_leaf<const LEAVES: bool>() -> LeafHasher {
    LEAVES.then(|| Box::new(blake3::Hasher::new()))
}

fn finish_leaf(leaf: &mut LeafHasher) -> [u8; 32] {
    let leaf = leaf.as_mut().expect("diagnostic section enabled");
    let digest = *leaf.finalize().as_bytes();
    leaf.reset();
    digest
}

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
pub struct NaraSnapshot {
    pub(super) owner: std::sync::Arc<()>,
    slots: BTreeMap<&'static str, ParticipantSlot>,
    timeline: FixedTimelineSnapshot,
    rng: RollbackRng,
    actions: RecordedActions,
    buffer: ActionBufferSnapshot,
    origin: Option<WorldOriginOffset3d>,
    entities: Vec<Entity>,
    saved: Vec<SavedWorld>,
}

impl NaraSnapshot {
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
        self.portable_keys.insert(T::COMPONENT_ID);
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
        })?;
        self.states.insert(TypeId::of::<S>());
        self.portable_keys.insert(key);
        Ok(self)
    }

    /// Captures a game resource and skips restoring it when its native value is equal.
    pub fn register_resource<R: Resource + Clone + PartialEq>(
        &mut self,
        key: &'static str,
        encode: fn(&R, &mut CanonicalDigest) -> Result<(), NetError>,
    ) -> Result<&mut Self, NetError> {
        self.portable_keys.insert(key);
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
        self.portable_keys.insert(key);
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

    pub fn is_tainted(&self) -> bool {
        self.restore_incomplete || self.app.is_checkpoint_tainted()
    }

    pub fn tick(&self) -> Result<u64, NetError> {
        Ok(self.app.capture_fixed_clock()?.time().tick())
    }

    /// Captures the app's fixed timeline plus the runner's RNG, input snapshot and
    /// buffer, world origin, scoped entities, spatial data and registered state.
    /// Keep checkpoint entities alive until the checkpoint leaves the rollback window.
    pub fn capture_checkpoint(&mut self) -> Result<NaraSnapshot, NetError> {
        self.validate_checkpoint_resources()?;
        let world = self.app.world();
        let scope = self.entity_scope()?;
        let mut snapshot = NaraSnapshot {
            owner: self.owner.clone(),
            slots: Default::default(),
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
        };
        let world = self.app.world_mut()?;
        for (&id, p) in &self.participants {
            let slot = snapshot.slots.entry(id).or_default();
            let result = p.capture_into(world, slot).and_then(|()| {
                slot.as_ref()
                    .map(|_| ())
                    .ok_or(NetError::InvalidConfig("empty participant slot"))
            });
            if let Err(error) = result {
                self.recycle_checkpoint(snapshot);
                return Err(error);
            }
        }
        Ok(snapshot)
    }

    pub fn recycle_checkpoint(&mut self, mut snapshot: NaraSnapshot) {
        if std::sync::Arc::ptr_eq(&snapshot.owner, &self.owner)
            && let Ok(world) = self.app.world_mut()
        {
            for (id, slot) in &mut snapshot.slots {
                self.participants[id].recycle(world, slot)
            }
        }
    }

    /// Validates retained entities and restores the full runner checkpoint, including
    /// the fixed timeline. Host presentation and system-local cursors keep advancing.
    pub fn restore_checkpoint(&mut self, checkpoint: &NaraSnapshot) -> Result<(), NetError> {
        let world = self.app.world();
        if !std::sync::Arc::ptr_eq(&checkpoint.owner, &self.owner)
            || checkpoint.slots.len() != self.participants.len()
        {
            return Err(nara_app::FixedCheckpointError::WrongWorld.into());
        }
        checkpoint.validate_entities(world)?;
        for (id, p) in &self.participants {
            p.preflight_restore(
                world,
                checkpoint
                    .slots
                    .get(id)
                    .and_then(Option::as_deref)
                    .ok_or(NetError::InvalidConfig("missing participant"))?,
            )?;
        }
        let saved: HashSet<_> = checkpoint.entities.iter().copied().collect();
        let mut extra = self.scope_seeds();
        extra.retain(|entity| !saved.contains(entity));
        super::scope::sort_entities(world, &mut extra)?;
        let scope = RestoreEntities {
            checkpoint: &checkpoint.entities,
            extra: &extra,
            tracked: &self.tracked_components,
        };
        required::<FixedActionState>(world)?;
        required::<ActionBuffer>(world)?;
        self.app.restore_fixed_timeline(&checkpoint.timeline)?;
        // App guards timeline writes. Only a complete restore can clear later failures.
        self.restore_incomplete = true;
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
        for (id, p) in &self.participants {
            p.restore(world, checkpoint.slots[id].as_deref().expect("preflighted"))?;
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
        let generation = world.resource::<nara_app::FixedRestoreGeneration>().get();
        for hook in self.hooks.values() {
            hook.reconcile_after_restore(world, generation)?
        }
        self.restore_incomplete = false;
        Ok(())
    }

    pub fn step(
        &mut self,
        delta: Duration,
        actions: RecordedActions,
    ) -> Result<AppFrameOutcome, NetError> {
        let clear = self.replay_buffer_clear_pending();
        let result = self.step_with_inputs(delta, actions, clear, |_| |_| {})?;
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
    pub(super) fn replay_buffer_clear_pending(&self) -> bool {
        self.app
            .world()
            .get_resource::<FixedInputReplay>()
            .is_some_and(FixedInputReplay::buffer_clear_pending)
    }

    pub(super) fn step_with_inputs<R: FnOnce(&mut World)>(
        &mut self,
        delta: Duration,
        actions: RecordedActions,
        replay_buffer_clear: bool,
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
        // The app rechecks admission with the override and host messages visible.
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
        if self.is_tainted() {
            return Err(nara_app::FixedCheckpointError::TaintedWorld.into());
        }
        for (id, name) in &self.required {
            if !resource_present(world, *id) {
                return Err(NetError::UnsupportedRollbackResource(name));
            }
        }
        for (resource, name) in super::plan::requirements(world) {
            if !resource.is_some_and(|id| {
                self.plan.captures.contains(&id) && self.plan.digests.contains(&id)
            }) {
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

fn resource_present(world: &World, id: TypeId) -> bool {
    world
        .components()
        .get_id(id)
        .is_some_and(|id| world.contains_resource_by_id(id))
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
impl RollbackWorldRunner {
    pub fn register_participant(
        &mut self,
        p: impl CheckpointParticipant,
    ) -> Result<&mut Self, NetError> {
        if p.id().is_empty()
            || self.participants.contains_key(p.id())
            || std::sync::Arc::strong_count(&self.owner) > 1
        {
            return Err(NetError::InvalidConfig(
                "duplicate or late checkpoint participant",
            ));
        }
        if let Some(id) = p.covers_resource() {
            if self
                .participants
                .values()
                .any(|other| other.covers_resource() == Some(id))
            {
                return Err(NetError::InvalidConfig("duplicate resource owner"));
            }
            self.support_checkpoint_resource_id(id);
        }
        if let Some(id) = p.covers_plugin() {
            self.cover_plugin(id)
        }
        self.portable_keys.insert(p.id());
        self.participants.insert(p.id(), Box::new(p));
        Ok(self)
    }
    pub fn register_portable(
        &mut self,
        p: impl PortableParticipant,
    ) -> Result<&mut Self, NetError> {
        let id = p.section_id();
        let extra = p.covered_checkpoint_keys();
        let mut declared = HashSet::new();
        if id.is_empty()
            || id.len() > 255
            || self.portable.contains_key(id)
            || self.portable_covered_keys.contains(id)
            || extra.iter().any(|key| {
                key.is_empty()
                    || *key == id
                    || !declared.insert(*key)
                    || self.portable.contains_key(key)
                    || self.portable_covered_keys.contains(key)
                    || !self.app.fixed_checkpoint_keys().any(|k| k == *key)
            })
        {
            return Err(NetError::InvalidConfig(
                "duplicate or invalid portable section",
            ));
        }
        self.portable_covered_keys.extend(extra.iter().copied());
        self.portable.insert(id, Box::new(p));
        Ok(self)
    }
    pub fn register_settlement(&mut self, h: impl SettlementHook) -> Result<&mut Self, NetError> {
        if h.id().is_empty()
            || self.hooks.contains_key(h.id())
            || h.source().is_empty()
            || crate::participant::is_reserved_effect_source(h.source())
            || self
                .hooks
                .values()
                .any(|other| other.source() == h.source())
        {
            return Err(NetError::InvalidConfig("duplicate settlement hook"));
        }
        self.hooks.insert(h.id(), Box::new(h));
        Ok(self)
    }
    pub(super) fn cover_plugin(&mut self, id: PluginId) {
        self.covered.insert(id);
    }
    #[cfg(any(feature = "physics-2d", feature = "physics-3d"))]
    pub(super) fn cover_message<M: nara_ecs::Message>(&mut self) {
        self.messages.insert(TypeId::of::<M>());
    }
    pub fn coverage_audit(&self) -> RollbackCoverageAudit {
        let a = self.audit_rollback_plan();
        let mut result = RollbackCoverageAudit {
            world_tainted: self.is_tainted(),
            unknown_plugins: a.unknown_plugins,
            incompatible_plugins: a.incompatible_plugins,
            uncovered_checkpointable_plugins: a
                .uncovered_checkpointable_plugins
                .into_iter()
                .filter(|id| !self.covered.contains(id))
                .collect(),
            missing_capture: a.missing_capture,
            missing_digest: a.missing_digest,
            missing_portable_participants: self
                .portable_keys
                .iter()
                .copied()
                .chain(self.app.fixed_checkpoint_keys())
                .filter(|id| {
                    !self.portable.contains_key(id) && !self.portable_covered_keys.contains(id)
                })
                .collect(),
        };
        for (id, name) in &self.required {
            if !resource_present(self.app.world(), *id) {
                result.missing_capture.push(name);
                result.missing_digest.push(name)
            }
        }
        for (id, name) in self.app.rollback_message_types() {
            if !self.messages.contains(&id) {
                result.missing_digest.push(name)
            }
        }
        if self
            .app
            .fixed_state_types()
            .any(|id| !self.states.contains(&id))
        {
            result.missing_digest.push("fixed state")
        }
        #[cfg(any(feature = "baryx-2d", feature = "baryx-3d"))]
        super::physics::portable::audit(self, &mut result.missing_portable_participants);
        result.missing_portable_participants.sort_unstable();
        result.missing_portable_participants.dedup();
        result.missing_capture.sort_unstable();
        result.missing_digest.sort_unstable();
        result
    }
    pub fn require_coverage(&self, portable: bool) -> Result<(), NetError> {
        let audit = self.coverage_audit();
        if !audit.is_same_world_ready() || portable && !audit.is_portable_ready() {
            return Err(NetError::CoverageIncomplete(format!("{audit:?}")));
        }
        self.validate_checkpoint_resources()
    }
}

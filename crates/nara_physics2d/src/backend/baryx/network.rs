//! Networked Baryx ownership and process-local rollback slots.
use super::*;
use crate::{PhysicsWorld2d, backend::WorldInner2d};
use baryx_2d::PhysicsError as NativeError;
use reelback_baryx::{BaryxError, BaryxHost2d, BaryxSimDriver2d, BaryxSnapshot2d};
use reelback_core::{
    BeforeFrame, CompletedTick, EntityKey, NonDestructiveOutcome, NonDestructiveReconcile,
    PortableCheckpoint, ReconcileKinematics, RollbackBackend,
};
use std::collections::BTreeMap;
use std::sync::Arc;

pub type NaraBaryxHost2d = BaryxHost2d<NaraBaryxDriver2d>;
/// Gameplay input is already staged by FixedUpdate. Nara caches are in the companion.
pub struct NaraBaryxDriver2d {
    dt: f32,
    owner: Arc<()>,
    portable: std::sync::Mutex<Vec<u8>>,
    #[cfg(test)]
    fail_step: bool,
    pub(super) hooks: Option<BaryxOneWayHooks>,
}
impl BaryxSimDriver2d for NaraBaryxDriver2d {
    type Input = ();
    type ExtraSnapshot = ();
    fn step_world(
        &mut self,
        world: &mut World2d,
        _: &BTreeMap<EntityKey, BodyId>,
        frame: BeforeFrame,
        dt: f32,
        _: &[()],
    ) -> Result<(), NativeError> {
        let next = frame
            .0
            .checked_add(1)
            .ok_or(NativeError::InvalidParameter)?;
        if dt != self.dt || world.step_index() != frame.0 {
            return Err(NativeError::InvalidParameter);
        }
        if let Some(hooks) = self.hooks.take() {
            world.step_with_hooks(dt, &InlineScheduler, &hooks)?;
        } else {
            world.step_default(dt)?;
        }
        #[cfg(test)]
        if self.fail_step {
            return Err(NativeError::InvalidParameter);
        }
        if world.step_index() != next {
            return Err(NativeError::InvalidParameter);
        }
        Ok(())
    }
    fn capture_extra(&self, slot: &mut Option<()>) {
        *slot = Some(());
    }
    fn restore_extra(&mut self, _: &()) -> Result<(), NativeError> {
        Ok(())
    }
    fn encode_extra(&self, out: &mut Vec<u8>) -> Result<(), BaryxError> {
        out.extend_from_slice(
            &self
                .portable
                .lock()
                .map_err(|_| BaryxError::MalformedCheckpointFrame)?,
        );
        Ok(())
    }
    fn decode_extra(&mut self, data: &[u8]) -> Result<(), BaryxError> {
        *self
            .portable
            .get_mut()
            .map_err(|_| BaryxError::MalformedCheckpointFrame)? = data.to_vec();
        Ok(())
    }
}
#[derive(Default, Clone)]
pub(super) struct Bindings {
    pub(super) keys: EntityHashMap<EntityKey>,
    pub(super) parked: EntityHashMap<BaryxBodyEntry>,
    epochs: EntityHashMap<u32>,
    // Only ECS retirement may be undone by a matching BodyFilter.
    pub(super) ecs_parked: EntityHashSet,
    pub(super) area_exits: Vec<(Entity, Entity)>,
}
#[derive(Clone)]
pub struct BaryxCompanion2d {
    network: Bindings,
    posture_residuals: EntityHashMap<[f64; 2]>,
    pending_pushes: Vec<BaryxPendingPush>,
    identity: Arc<()>,
    configured: bool,
    custom_gravity: bool,
    pixels_per_meter: f32,
    gravity: Vec2,
    areas: BaryxAreaState,
    bodies: EntityHashMap<BaryxBodyEntry>,
    retired_order: EntityHashMap<BodyOrder>,
    shape_entities: HashMap<ShapeId, Entity>,
    body_entities: HashMap<BodyId, Entity>,
    zero_mask_entities: EntityHashSet,
    active_contacts: nara_physics::ContactLifecycle<Vec2>,
    active_shape_pairs: BTreeMap<(Entity, Entity, bool), BTreeSet<ShapePairKey2d>>,
    pending_rebase_contacts: Vec<(ContactPair<Vec2>, bool)>,
    visual_bodies: Vec<Entity>,
    moving_bodies: Vec<Entity>,
    committed_tick: u64,
    errors: EntityHashMap<PhysicsError2d>,
    joints: EntityHashMap<BaryxJointEntry>,
    joint_errors: EntityHashMap<PhysicsError2d>,
    one_way_passages: BTreeMap<Entity, BTreeMap<Entity, BaryxCharPassage>>,
    one_way_exits: BTreeSet<(Entity, Entity)>,
    solver_passages: BTreeSet<(Entity, Entity)>,
    synchronized: bool,
}
impl BaryxCompanion2d {
    pub fn entity_key(&self, e: Entity) -> Option<EntityKey> {
        self.network.keys.get(&e).copied()
    }
}
pub struct NetworkedSnapshot2d {
    owner: Arc<()>,
    native: BaryxSnapshot2d,
    companion: BaryxCompanion2d,
}
impl NetworkedSnapshot2d {
    pub fn native(&self) -> &BaryxSnapshot2d {
        &self.native
    }
    pub fn companion(&self) -> &BaryxCompanion2d {
        &self.companion
    }
}
impl BaryxStorage {
    pub(super) fn host(&self) -> Option<&NaraBaryxHost2d> {
        match self {
            Self::Networked(h) => Some(h),
            _ => None,
        }
    }
    pub(super) fn host_mut(&mut self) -> Result<&mut NaraBaryxHost2d, PhysicsError2d> {
        match self {
            Self::Networked(h) => Ok(h),
            _ => Err(PhysicsError2d::NetworkIdentity),
        }
    }
}
impl BaryxWorld2d {
    fn companion(&self) -> BaryxCompanion2d {
        BaryxCompanion2d {
            network: self.network.clone(),
            posture_residuals: self.posture_residuals.clone(),
            pending_pushes: self.pending_pushes.clone(),
            identity: self.identity.clone(),
            configured: self.configured,
            custom_gravity: self.custom_gravity,
            pixels_per_meter: self.pixels_per_meter,
            gravity: self.gravity,
            areas: self.areas.clone(),
            bodies: self.bodies.clone(),
            retired_order: self.retired_order.clone(),
            shape_entities: self.shape_entities.clone(),
            body_entities: self.body_entities.clone(),
            zero_mask_entities: self.zero_mask_entities.clone(),
            active_contacts: self.active_contacts.clone(),
            active_shape_pairs: self.active_shape_pairs.clone(),
            pending_rebase_contacts: self.pending_rebase_contacts.clone(),
            visual_bodies: self.visual_bodies.clone(),
            moving_bodies: self.moving_bodies.clone(),
            committed_tick: self.committed_tick,
            errors: self.errors.clone(),
            joints: self.joints.clone(),
            joint_errors: self.joint_errors.clone(),
            one_way_passages: self.one_way_passages.clone(),
            one_way_exits: self.one_way_exits.clone(),
            solver_passages: self.solver_passages.clone(),
            synchronized: self.synchronized,
        }
    }
    fn install(&mut self, c: BaryxCompanion2d) {
        self.network = c.network;
        self.posture_residuals = c.posture_residuals;
        self.pending_pushes = c.pending_pushes;
        self.identity = c.identity;
        self.configured = c.configured;
        self.custom_gravity = c.custom_gravity;
        self.pixels_per_meter = c.pixels_per_meter;
        self.gravity = c.gravity;
        self.areas = c.areas;
        self.bodies = c.bodies;
        self.retired_order = c.retired_order;
        self.shape_entities = c.shape_entities;
        self.body_entities = c.body_entities;
        self.zero_mask_entities = c.zero_mask_entities;
        self.active_contacts = c.active_contacts;
        self.active_shape_pairs = c.active_shape_pairs;
        self.pending_rebase_contacts = c.pending_rebase_contacts;
        self.visual_bodies = c.visual_bodies;
        self.moving_bodies = c.moving_bodies;
        self.committed_tick = c.committed_tick;
        self.errors = c.errors;
        self.joints = c.joints;
        self.joint_errors = c.joint_errors;
        self.one_way_passages = c.one_way_passages;
        self.one_way_exits = c.one_way_exits;
        self.solver_passages = c.solver_passages;
        self.synchronized = c.synchronized;
        self.failure = None;
    }
    pub(super) fn capture(
        &mut self,
        slot: &mut Option<NetworkedSnapshot2d>,
    ) -> Result<(), PhysicsError2d> {
        if let Some(err) = self.failure {
            return Err(err);
        }
        let h = self.storage.host_mut()?;
        if slot
            .as_ref()
            .is_some_and(|s| !Arc::ptr_eq(&s.owner, &h.driver().owner))
        {
            return Err(PhysicsError2d::CheckpointFailed);
        }
        let mut native = None;
        if h.capture(&mut native).is_err() {
            h.recycle_slot(&mut native);
            return Err(PhysicsError2d::CheckpointFailed);
        }
        let owner = h.driver().owner.clone();
        if let Some(old) = slot.take() {
            h.recycle_slot(&mut Some(old.native));
        }
        *slot = Some(NetworkedSnapshot2d {
            owner,
            native: native.ok_or(PhysicsError2d::CheckpointFailed)?,
            companion: self.companion(),
        });
        Ok(())
    }
    fn preflight(&self, s: &NetworkedSnapshot2d) -> Result<(), PhysicsError2d> {
        let h = self.storage.host().ok_or(PhysicsError2d::NetworkIdentity)?;
        let c = &s.companion;
        if !Arc::ptr_eq(&s.owner, &h.driver().owner)
            || s.native.entities().len() != c.bodies.len() + c.network.parked.len()
        {
            return Err(PhysicsError2d::CheckpointFailed);
        }
        for (&e, entry) in c.bodies.iter().chain(&c.network.parked) {
            let key = c
                .network
                .keys
                .get(&e)
                .ok_or(PhysicsError2d::NetworkIdentity)?;
            if s.native.entities().get(key) != Some(&entry.body_id)
                || s.native.quarantine().is_quarantined(*key) != c.network.parked.contains_key(&e)
            {
                return Err(PhysicsError2d::NetworkIdentity);
            }
        }
        Ok(())
    }
    fn restore(&mut self, s: &NetworkedSnapshot2d) -> Result<(), PhysicsError2d> {
        self.preflight(s)?;
        self.storage
            .host_mut()?
            .restore(&s.native)
            .map_err(|_| PhysicsError2d::CheckpointFailed)?;
        self.install(s.companion.clone());
        self.synchronized = false;
        Ok(())
    }
    pub(super) fn reenter(&mut self, e: Entity) -> Result<(), PhysicsError2d> {
        if !self.network.parked.contains_key(&e) {
            return Err(PhysicsError2d::NetworkIdentity);
        }
        let key = self.network.keys[&e];
        self.storage
            .host_mut()?
            .reenter_entity(key)
            .map_err(|_| PhysicsError2d::CheckpointFailed)?;
        let entry = self
            .network
            .parked
            .remove(&e)
            .ok_or(PhysicsError2d::NetworkIdentity)?;
        self.body_entities.insert(entry.body_id, e);
        if let Some(col) = &entry.collider {
            for sh in &col.shapes {
                self.shape_entities.insert(sh.id, e);
            }
            if col.groups.memberships.0 == 0 || col.groups.filters.0 == 0 {
                self.zero_mask_entities.insert(e);
            }
        }
        self.bodies.insert(e, entry);
        self.network.ecs_parked.remove(&e);
        Ok(())
    }
    pub(super) fn quarantine(
        &mut self,
        e: Entity,
        tick: CompletedTick,
    ) -> Result<(), PhysicsError2d> {
        if self.network.parked.contains_key(&e) {
            return Ok(());
        }
        let key = *self
            .network
            .keys
            .get(&e)
            .ok_or(PhysicsError2d::NetworkIdentity)?;
        if !self.bodies.contains_key(&e) {
            return Err(PhysicsError2d::NetworkIdentity);
        }
        self.storage
            .host_mut()?
            .quarantine_entity(key, tick)
            .map_err(|_| PhysicsError2d::CheckpointFailed)?;
        self.close_contacts_for(e);
        self.retire_one_way_platform(e);
        self.pending_pushes.retain(|p| p.target_entity != e);
        self.zero_mask_entities.remove(&e);
        self.network.area_exits.extend(
            self.areas
                .overlaps
                .pairs()
                .filter(|&(a, b)| a == e || b == e),
        );
        self.network
            .area_exits
            .sort_by_key(|(a, b)| (self.network.keys[a], self.network.keys[b]));
        let remaining = self
            .areas
            .overlaps
            .pairs()
            .filter(|&(a, b)| a != e && b != e)
            .collect();
        self.areas
            .overlaps
            .update(remaining, |a, b| (a, b), |_, _, _| {});
        self.areas.errors.remove(&e);
        self.moving_bodies.retain(|&id| id != e);
        self.visual_bodies.retain(|&id| id != e);
        self.areas.applied.remove(&e);
        self.one_way_passages.remove(&e);
        self.solver_passages.retain(|&(a, b)| a != e && b != e);
        let entry = self
            .bodies
            .remove(&e)
            .ok_or(PhysicsError2d::NetworkIdentity)?;
        self.body_entities.remove(&entry.body_id);
        if let Some(col) = &entry.collider {
            for sh in &col.shapes {
                self.shape_entities.remove(&sh.id);
            }
        }
        self.retired_order.insert(e, entry.order);
        self.network.parked.insert(e, entry);
        Ok(())
    }
}
impl Bindings {
    // Use the entire incarnation in the existing ordering seam. Never inherit
    // allocation order from a peer's local ECS arena.
    pub(super) fn order(&self, entity: Entity, fallback: EntityOrderKey) -> EntityOrderKey {
        let Some(key) = self.keys.get(&entity) else {
            return fallback;
        };
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&key.network_id.get().to_be_bytes());
        bytes[8..12].copy_from_slice(&key.spawn_incarnation.to_be_bytes());
        EntityOrderKey::Authored(
            nara_core::EntityUuid::try_from_bytes(bytes).expect("nonzero network id"),
        )
    }
}
impl PhysicsWorld2d {
    pub fn networked_entity_key(&self, entity: Entity) -> Option<EntityKey> {
        self.network_backend()
            .ok()?
            .network
            .keys
            .get(&entity)
            .copied()
    }
    /// Update after installing a hard correction at the matching history boundary.
    pub fn set_networked_teleport_epoch(
        &mut self,
        entity: Entity,
        key: EntityKey,
        epoch: u32,
    ) -> Result<(), PhysicsError2d> {
        let b = self.network_backend_mut()?;
        if b.network.keys.get(&entity) != Some(&key) {
            return Err(PhysicsError2d::NetworkIdentity);
        }
        b.network.epochs.insert(entity, epoch);
        Ok(())
    }
}
impl PhysicsWorld2d {
    pub fn new_networked_baryx(dt: f32) -> Result<Self, PhysicsError2d> {
        if !(dt > 0.0 && dt.is_finite()) {
            return Err(PhysicsError2d::NetworkClock);
        }
        let w = Self::new_baryx();
        #[cfg(not(feature = "rapier"))]
        let WorldInner2d::Baryx(mut b) = w.inner;
        #[cfg(feature = "rapier")]
        let mut b = match w.inner {
            WorldInner2d::Baryx(b) => b,
            #[cfg(feature = "rapier")]
            _ => unreachable!(),
        };
        let driver = NaraBaryxDriver2d {
            owner: Arc::new(()),
            dt,
            portable: Default::default(),
            #[cfg(test)]
            fail_step: false,
            hooks: None,
        };
        let BaryxStorage::Standalone(native) = b.storage else {
            return Err(PhysicsError2d::NetworkIdentity);
        };
        b.storage = BaryxStorage::Networked(Box::new(BaryxHost2d::new(native, driver, dt)));
        Ok(Self {
            inner: WorldInner2d::Baryx(b),
        })
    }
    fn network_backend(&self) -> Result<&BaryxWorld2d, PhysicsError2d> {
        match &self.inner {
            WorldInner2d::Baryx(b) if b.storage.host().is_some() => Ok(b),
            _ => Err(PhysicsError2d::NetworkIdentity),
        }
    }
    fn network_backend_mut(&mut self) -> Result<&mut BaryxWorld2d, PhysicsError2d> {
        match &mut self.inner {
            WorldInner2d::Baryx(b) if b.storage.host().is_some() => Ok(b),
            _ => Err(PhysicsError2d::NetworkIdentity),
        }
    }
    pub fn is_networked_baryx(&self) -> bool {
        self.networked_host().is_some()
    }
    pub fn networked_host(&self) -> Option<&NaraBaryxHost2d> {
        self.network_backend().ok()?.storage.host()
    }
    pub fn networked_step_result(&self) -> Result<(), PhysicsError2d> {
        self.network_backend()?.failure.map_or(Ok(()), Err)
    }
    /// Register before first ECS synchronization. Each live incarnation has one local owner.
    pub fn register_networked_entity(
        &mut self,
        e: Entity,
        key: EntityKey,
        teleport_epoch: u32,
    ) -> Result<(), PhysicsError2d> {
        let b = self.network_backend_mut()?;
        if b.network.keys.contains_key(&e) || b.network.keys.values().any(|k| *k == key) {
            return Err(PhysicsError2d::NetworkIdentity);
        }
        b.network.keys.insert(e, key);
        b.network.epochs.insert(e, teleport_epoch);
        Ok(())
    }
    /// Release a metadata-only binding after its joint and all snapshot leases retire.
    /// The caller must also retire external references before reusing the key.
    pub fn unbind_networked_metadata(&mut self, e: Entity) -> Result<EntityKey, PhysicsError2d> {
        let b = self.network_backend_mut()?;
        let h = b.storage.host().ok_or(PhysicsError2d::NetworkIdentity)?;
        let key = *b
            .network
            .keys
            .get(&e)
            .ok_or(PhysicsError2d::NetworkIdentity)?;
        if Arc::strong_count(&h.driver().owner) != 1
            || h.body_id(key).is_some()
            || b.joints.contains_key(&e)
            || b.joints
                .values()
                .any(|j| j.spec.first == e || j.spec.second == e)
            || b.pending_pushes.iter().any(|p| p.target_entity == e)
            || b.pending_rebase_contacts
                .iter()
                .any(|(p, _)| p.a == e || p.b == e)
            || b.network.area_exits.iter().any(|&(a, c)| a == e || c == e)
        {
            return Err(PhysicsError2d::NetworkIdentity);
        }
        b.network.keys.remove(&e);
        b.network.epochs.remove(&e);
        b.joint_errors.remove(&e);
        Ok(key)
    }
    pub fn capture_networked_into(
        &mut self,
        slot: &mut Option<NetworkedSnapshot2d>,
    ) -> Result<(), PhysicsError2d> {
        self.network_backend_mut()?.capture(slot)
    }
    pub fn preflight_networked_restore(
        &self,
        s: &NetworkedSnapshot2d,
    ) -> Result<(), PhysicsError2d> {
        self.network_backend()?.preflight(s)
    }
    pub fn restore_networked(&mut self, s: &NetworkedSnapshot2d) -> Result<(), PhysicsError2d> {
        self.network_backend_mut()?.restore(s)
    }
    pub fn recycle_networked_slot(
        &mut self,
        slot: &mut Option<NetworkedSnapshot2d>,
    ) -> Result<(), PhysicsError2d> {
        if let Some(s) = slot.as_ref() {
            self.preflight_networked_restore(s)?;
        }
        if let Some(s) = slot.take() {
            self.network_backend_mut()?
                .storage
                .host_mut()?
                .recycle_slot(&mut Some(s.native));
        }
        Ok(())
    }
    pub fn quarantine_entity(
        &mut self,
        e: Entity,
        tick: CompletedTick,
    ) -> Result<(), PhysicsError2d> {
        let b = self.network_backend_mut()?;
        b.quarantine(e, tick)?;
        b.network.ecs_parked.remove(&e);
        Ok(())
    }
    pub fn restore_quarantined_entity(&mut self, e: Entity) -> Result<(), PhysicsError2d> {
        let b = self.network_backend_mut()?;
        b.reenter(e)?;
        b.synchronized = false;
        Ok(())
    }
    /// Caller guarantees no retained history or external users still reference eligible exits.
    pub fn reclaim_quarantined_before(
        &mut self,
        tick: CompletedTick,
    ) -> Result<Vec<EntityKey>, PhysicsError2d> {
        let b = self.network_backend_mut()?;
        // Host reclaim is a batch. Defer it while any eligible exit still needs its key.
        if !b.network.area_exits.is_empty() || !b.pending_rebase_contacts.is_empty() {
            let eligible = b
                .storage
                .host_mut()?
                .quarantine()
                .eligible_for_reclaim(tick);
            let retained = |e: Entity| {
                b.network
                    .keys
                    .get(&e)
                    .is_some_and(|key| eligible.iter().any(|(k, _)| k == key))
            };
            if b.network
                .area_exits
                .iter()
                .any(|&(a, body)| retained(a) || retained(body))
                || b.pending_rebase_contacts
                    .iter()
                    .any(|(pair, _)| retained(pair.a) || retained(pair.b))
            {
                return Ok(Vec::new());
            }
        }
        let mut backup = None;
        b.capture(&mut backup)?;
        let backup = backup.ok_or(PhysicsError2d::CheckpointFailed)?;
        let result = b.storage.host_mut()?.reclaim_quarantined(tick);
        if result.is_err() {
            b.restore(&backup)?;
        }
        b.storage.host_mut()?.recycle_slot(&mut Some(backup.native));
        let keys = result.map_err(|_| PhysicsError2d::CheckpointFailed)?;
        for k in &keys {
            if let Some((&e, _)) = b.network.keys.iter().find(|(_, key)| *key == k) {
                b.joints
                    .retain(|_, j| j.spec.first != e && j.spec.second != e);
                b.one_way_exits.retain(|&(a, b)| a != e && b != e);
                b.network.parked.remove(&e);
                b.network.ecs_parked.remove(&e);
                b.network.keys.remove(&e);
                b.network.epochs.remove(&e);
                b.posture_residuals.remove(&e);
                b.errors.remove(&e);
            }
        }
        Ok(keys)
    }
}
pub(super) fn network_error(e: BaryxError) -> PhysicsError2d {
    match e {
        BaryxError::Physics(p) => PhysicsError2d::NetworkNative(p),
        _ => PhysicsError2d::CheckpointFailed,
    }
}
impl BaryxWorld2d {
    // Disabled bodies share the native origin. Include their cached poses in the
    // same translation pass, without restoring shape or query membership.
    pub(super) fn begin_rebase(&mut self) -> Result<Option<NetworkedSnapshot2d>, PhysicsError2d> {
        if self.storage.host().is_none() {
            return Ok(None);
        }
        let mut slot = None;
        self.capture(&mut slot)?;
        self.bodies.extend(std::mem::take(&mut self.network.parked));
        Ok(slot)
    }
    pub(super) fn finish_rebase(&mut self, backup: Option<NetworkedSnapshot2d>) {
        if let Some(s) = &backup {
            for e in s.companion.network.parked.keys() {
                if let Some(entry) = self.bodies.remove(e) {
                    self.network.parked.insert(*e, entry);
                }
            }
        }
        self.finish_step(backup);
    }
    pub(super) fn finish_step(&mut self, mut backup: Option<NetworkedSnapshot2d>) {
        if let Some(s) = backup.take() {
            if let Some(err) = self.failure {
                self.failure = Some(self.restore(&s).err().unwrap_or(err));
            }
            if let Ok(h) = self.storage.host_mut() {
                h.recycle_slot(&mut Some(s.native));
            }
        }
    }
    pub(super) fn begin_step(
        &mut self,
        tick: u64,
        dt: f32,
    ) -> Result<Option<NetworkedSnapshot2d>, PhysicsError2d> {
        let Some(h) = self.storage.host() else {
            return Ok(None);
        };
        if h.driver().dt != dt || h.world().step_index().checked_add(1) != Some(tick) {
            return Err(PhysicsError2d::NetworkClock);
        }
        let mut backup = None;
        self.capture(&mut backup)?;
        Ok(backup)
    }
}
impl PhysicsWorld2d {
    /// Reconcile a locally simulated body at a committed boundary. Wire positions are global
    /// metres. Use World::resource_scope to borrow the ECS mirror and solver together.
    pub fn reconcile_committed_body(
        &mut self,
        ecs: &mut nara_ecs::World,
        e: Entity,
        key: EntityKey,
        epoch: u32,
        target: &ReconcileKinematics,
    ) -> Result<NonDestructiveOutcome, PhysicsError2d> {
        use NonDestructiveOutcome::*;
        use reelback_core::{ReconcileThresholds, ReconcileZone, classify_reconcile_zone};
        self.networked_step_result()?;
        let b = self.network_backend_mut()?;
        if b.network.keys.get(&e) != Some(&key) || ecs.get::<Transform>(e).is_none() {
            return Err(PhysicsError2d::NetworkIdentity);
        }
        if b.network.epochs.get(&e) != Some(&epoch) {
            return Ok(RequiresHardRollback);
        }
        if b.network.parked.contains_key(&e) {
            return Ok(SkippedDisabledOrStatic);
        }
        let entry = b.bodies.get(&e).ok_or(PhysicsError2d::NetworkIdentity)?;
        let h = b.storage.host().ok_or(PhysicsError2d::NetworkIdentity)?;
        let id = entry.body_id;
        if h.body_id(key) != Some(id) {
            return Err(PhysicsError2d::NetworkIdentity);
        }
        let w = h.world();
        if !w
            .is_body_enabled(id)
            .ok_or(PhysicsError2d::NetworkIdentity)?
            || w.body_type(id).ok_or(PhysicsError2d::NetworkIdentity)? == BodyType::Static
        {
            return Ok(SkippedDisabledOrStatic);
        }
        let tf = w
            .body_transform(id)
            .ok_or(PhysicsError2d::NetworkIdentity)?;
        let (lin, ang) = w.body_velocity(id).ok_or(PhysicsError2d::NetworkIdentity)?;
        let asleep = !w.is_body_awake(id).ok_or(PhysicsError2d::NetworkIdentity)?;
        let local = h.origin().global_to_local(target.position);
        let rotation = nara_core::Quat::from_array(target.rotation);
        if !rotation.is_finite()
            || rotation.length_squared() < 1e-8
            || !local.iter().all(|x| x.is_finite())
            || !target
                .angular_velocity
                .iter()
                .chain(&target.linear_velocity)
                .all(|x| x.is_finite())
        {
            return Err(PhysicsError2d::InvalidPose);
        }
        let distance = from_bx_vec2(tf.p).distance(Vec2::new(local[0] as f32, local[1] as f32));
        if rotation.x.abs() > 1e-4 || rotation.y.abs() > 1e-4 {
            return Err(PhysicsError2d::InvalidPose);
        }
        let angle = nara_core::Quat::from_rotation_z(from_bx_rot2(tf.q))
            .angle_between(rotation.normalize());
        let speed = from_bx_vec2(lin).distance(Vec2::new(
            target.linear_velocity[0],
            target.linear_velocity[1],
        ));
        let angular = (ang - target.angular_velocity[2]).abs();
        let policy = baryx_2d::ReconcilePolicy::default();
        let limits = ReconcileThresholds {
            hard_rollback_pos_m: policy.position_snap_threshold,
            hard_rollback_rot_rad: policy.rotation_snap_threshold,
            ..Default::default()
        };
        match classify_reconcile_zone(true, asleep, distance, angle, speed, &limits) {
            ReconcileZone::HardRollback | ReconcileZone::PredictiveInterpolate => {
                return Ok(RequiresHardRollback);
            }
            ReconcileZone::SkipNoOp
                if angular <= limits.deadband_vel_mps
                    && asleep == target.authoritative_sleeping =>
            {
                return Ok(SkippedNoOp);
            }
            ReconcileZone::SkipNoOp | ReconcileZone::SoftReconcile => {}
        }
        // The committed mirror cannot establish a current parent world transform.
        if entry.motion == RigidBodyMode::KinematicPosition
            && ecs.get::<nara_scene::spatial::ChildOf>(e).is_some()
        {
            return Err(PhysicsError2d::InvalidPose);
        }
        let outcome = b
            .storage
            .host_mut()?
            .reconcile_entity(key, target)
            .map_err(network_error)?;
        match outcome {
            SkippedNoOp | SkippedDisabledOrStatic | RequiresHardRollback => return Ok(outcome),
            Teleported => return Err(PhysicsError2d::CheckpointFailed),
            ReconciledPreservingWarmStart { .. } => {}
        }
        let w = b.storage.world();
        let tf = w.body_transform(id).expect("reconciled body");
        let (lin, ang) = w.body_velocity(id).expect("reconciled body");
        let entry = b.bodies.get_mut(&e).expect("validated identity");
        let mut transform = ecs.get_mut::<Transform>(e).expect("validated transform");
        let pose = PhysicsPose2d::new(from_bx_vec2(tf.p) * b.pixels_per_meter, from_bx_rot2(tf.q));
        pose.write_transform(&mut transform);
        entry.accepted = *transform;
        entry.local_target = pose;
        entry.world_target = pose;
        entry.written = Some(TransformWrite {
            snapshot: *transform,
            tick: transform.last_changed(),
        });
        if let Some(mut v) = ecs.get_mut::<Velocity2d>(e) {
            v.linear = from_bx_vec2(lin) * b.pixels_per_meter;
            v.angular = ang;
            entry.last_velocity = Some(*v);
        }
        entry.pose.previous = pose;
        entry.pose.current = pose;
        entry.pose.visual = None;
        entry.pose.snap = false;
        entry.pose.character_target = None;
        Ok(outcome)
    }
    /// Exact native state, adapter identity/origin and ordered Nara continuation data.
    pub fn networked_full_digest(&self) -> Result<[u8; 32], PhysicsError2d> {
        self.networked_step_result()?;
        let b = self.network_backend()?;
        let host = self
            .networked_host()
            .ok_or(PhysicsError2d::NetworkIdentity)?;
        let mut hash = baryx_2d::foundation::hash::CanonicalHasher::new("nara.networked.2d.v1");
        let keys = b.ordered_keys();
        let ord = |entity: Entity| {
            b.network
                .keys
                .get(&entity)
                .and_then(|k| keys.binary_search_by_key(k, |&(key, _)| key).ok())
                .map(|i| i as u64)
        };
        let mut bytes = FixedBytes::new(&ord);
        bytes.f32(host.driver().dt);
        bytes.len_prefix(b.network.area_exits.len());
        for &(area, body) in &b.network.area_exits {
            bytes.entity(area);
            bytes.entity(body);
        }
        bytes.len_prefix(keys.len());
        let mut entities = Vec::with_capacity(keys.len());
        for (key, e) in keys.iter().copied() {
            bytes.u64(key.network_id.get());
            bytes.u64(key.spawn_incarnation.into());
            bytes.u64(b.network.epochs[&e].into());
            bytes.flag(b.network.ecs_parked.contains(&e));
            b.encode_topology(e, &mut bytes);
            if let Some(entry) = b.bodies.get(&e).or_else(|| b.network.parked.get(&e)) {
                bytes.u64(entry.mass_version);
                bytes.u64(entry.pose.tick);
                bytes.floats(entry.accepted.translation.to_array());
                bytes.quat(entry.accepted.rotation.to_array());
                bytes.floats(entry.accepted.scale.to_array());
                bytes.option(entry.last_velocity, |o, v| {
                    o.floats(v.linear.to_array());
                    o.f32(v.angular);
                });
            }
            entities.push(e);
        }
        b.encode_components(&entities, &mut bytes, None);
        for data in [
            host.state_digest().map_err(network_error)?.as_slice(),
            host.adapter_metadata_digest().as_slice(),
            bytes
                .try_finish()
                .map_err(|_| PhysicsError2d::CheckpointFailed)?
                .as_slice(),
        ] {
            hash.push_u64(data.len() as u64);
            for chunk in data.chunks(8) {
                let mut word = [0; 8];
                word[..chunk.len()].copy_from_slice(chunk);
                hash.push_u64(u64::from_le_bytes(word));
            }
        }
        Ok(hash.finalize())
    }
}
impl BaryxWorld2d {
    fn ordered_keys(&self) -> Vec<(EntityKey, Entity)> {
        let mut keys: Vec<_> = self.network.keys.iter().map(|(&e, &k)| (k, e)).collect();
        keys.sort_unstable();
        keys
    }
}

use nara_scene::spatial::Transform;
#[cfg(test)]
mod tests;

mod portable;

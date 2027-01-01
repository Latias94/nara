//! Networked Baryx ownership and process-local rollback slots.
use super::*;
use crate::{PhysicsWorld2d, backend::WorldInner2d};
use baryx_2d::PhysicsError as NativeError;
use reelback_baryx::{BaryxError, BaryxHost2d, BaryxSimDriver, BaryxSnapshot2d, BaryxStep, Dim2d};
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
    #[cfg(test)]
    fail_step: bool,
    pub(super) hooks: Option<BaryxOneWayHooks>,
}
impl BaryxSimDriver<Dim2d> for NaraBaryxDriver2d {
    type Input = ();
    type Effect = ();
    fn step_world(
        &self,
        step: &mut BaryxStep<'_, Dim2d>,
        frame: BeforeFrame,
        dt: f32,
        _: &[()],
        _: &mut reelback_core::StepContext<'_, ()>,
    ) -> Result<(), BaryxError> {
        // The host checks both frame boundaries. Nara also forbids tick wraparound.
        if dt != self.dt || frame.get() == u64::MAX {
            return Err(NativeError::InvalidParameter.into());
        }
        if let Some(hooks) = &self.hooks {
            step.world_mut()
                .step_with_hooks(dt, &InlineScheduler, hooks)?;
        } else {
            step.world_mut().step(dt)?;
        }
        #[cfg(test)]
        if self.fail_step {
            return Err(NativeError::InvalidParameter.into());
        }
        Ok(())
    }
}

pub(super) fn step_host(host: &mut NaraBaryxHost2d) -> Result<(), BaryxError> {
    let frame = host.tick()?;
    let mut effects = reelback_core::ConfirmedEffectQueue::default();
    let mut ctx =
        reelback_core::StepContext::new(frame, reelback_core::SimulationPass::Live, &mut effects);
    host.step(frame, &[], &mut ctx)
}
#[derive(Default, Clone)]
pub(super) struct NetworkBindings {
    keys: EntityHashMap<EntityKey>,
    entities: HashMap<EntityKey, Entity>,
    pub(super) parked: EntityHashMap<BaryxBodyEntry>,
    epochs: EntityHashMap<u32>,
    // Only ECS retirement may be undone by a matching BodyFilter.
    pub(super) ecs_parked: EntityHashSet,
    pub(super) area_exits: Vec<(Entity, Entity)>,
}
#[derive(Clone)]
pub struct BaryxCompanion2d {
    network: NetworkBindings,
    state: BaryxWorldState2d,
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
            state: self.state.clone(),
        }
    }
    fn install(&mut self, c: BaryxCompanion2d) {
        self.network = c.network;
        self.state = c.state;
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
            || s.native.entities().len() != c.state.bodies.len() + c.network.parked.len()
        {
            return Err(PhysicsError2d::CheckpointFailed);
        }
        for (&e, entry) in c.state.bodies.iter().chain(&c.network.parked) {
            let key = c.network.require_key(e)?;
            if s.native.entities().get(&key) != Some(&entry.body_id)
                || s.native.quarantine().is_quarantined(key) != c.network.parked.contains_key(&e)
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
        self.state.synchronized = false;
        Ok(())
    }
    fn with_network_backup<T>(
        &mut self,
        edit: impl FnOnce(&mut Self) -> Result<T, PhysicsError2d>,
    ) -> Result<T, PhysicsError2d> {
        let mut backup = None;
        self.capture(&mut backup)?;
        let backup = backup.ok_or(PhysicsError2d::CheckpointFailed)?;
        let result = edit(self);
        if result.is_err() {
            self.restore(&backup)?;
        }
        self.storage
            .host_mut()?
            .recycle_slot(&mut Some(backup.native));
        result
    }

    pub(super) fn reenter(&mut self, e: Entity) -> Result<(), PhysicsError2d> {
        if !self.network.parked.contains_key(&e) {
            return Err(PhysicsError2d::NetworkIdentity);
        }
        let key = self.network.require_key(e)?;
        self.storage
            .host_mut()?
            .reenter_entity(key)
            .map_err(|_| PhysicsError2d::CheckpointFailed)?;
        let mut entry = self
            .network
            .parked
            .remove(&e)
            .ok_or(PhysicsError2d::NetworkIdentity)?;
        if let Some(p) = entry.deferred_position.take() {
            let inv_ppm = self.inv_ppm();
            let world = self.storage.world_mut();
            let mut target = world
                .body_transform(entry.body_id)
                .ok_or(PhysicsError2d::NetworkIdentity)?;
            target.p = to_bx_vec2(p);
            Self::correct_rebase_pose(world, &entry, target, inv_ppm)
                .map_err(PhysicsError2d::NetworkNative)?;
            world
                .sync_queries()
                .map_err(PhysicsError2d::NetworkNative)?;
        }
        self.state.body_entities.insert(entry.body_id, e);
        if let Some(col) = &entry.collider {
            for sh in &col.shapes {
                self.state.shape_entities.insert(sh.id, e);
            }
        }
        // Quarantine removes the interpolation work item. Restore only the
        // current step's samples, expiring motion while the body was parked.
        if entry.pose.tick != self.storage.world().step_index() {
            entry.pose.previous = entry.pose.current;
        } else if !entry.parked
            && entry.motion != RigidBodyMode::Static
            && entry.pose.previous != entry.pose.current
        {
            self.state.moving_bodies.push(e);
        }
        self.state.bodies.insert(e, entry);
        self.state.index_body(e);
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
        let key = self.network.require_key(e)?;
        if !self.state.bodies.contains_key(&e) {
            return Err(PhysicsError2d::NetworkIdentity);
        }
        let exits = self.network.order_pairs(
            self.network.area_exits.iter().copied().chain(
                self.state
                    .areas
                    .overlaps
                    .pairs()
                    .filter(|&(a, b)| a == e || b == e),
            ),
        )?;
        self.storage
            .host_mut()?
            .quarantine_entity(key, tick)
            .map_err(|_| PhysicsError2d::CheckpointFailed)?;
        self.network.area_exits = exits;
        let remaining = self
            .state
            .areas
            .overlaps
            .pairs()
            .filter(|&(a, b)| a != e && b != e)
            .collect();
        self.state
            .areas
            .overlaps
            .update(remaining, |a, b| (a, b), |_, _, _| {});
        self.state.areas.errors.remove(&e);
        self.state.areas.applied.remove(&e);
        let mut entry = self
            .retire_body_metadata(e)
            .ok_or(PhysicsError2d::NetworkIdentity)?;
        entry.kinematic_vel = (Vec2::ZERO, 0.0);
        entry.pose.character_target = None;
        self.network.parked.insert(e, entry);
        Ok(())
    }
}
impl NetworkBindings {
    fn bind(&mut self, e: Entity, key: EntityKey, epoch: u32) -> Result<(), PhysicsError2d> {
        if self.keys.contains_key(&e) || self.entities.contains_key(&key) {
            return Err(PhysicsError2d::NetworkIdentity);
        }
        self.keys.insert(e, key);
        self.entities.insert(key, e);
        self.epochs.insert(e, epoch);
        Ok(())
    }
    fn release(&mut self, e: Entity, key: EntityKey) {
        self.keys.remove(&e);
        self.entities.remove(&key);
        self.epochs.remove(&e);
    }
    pub(super) fn require_key(&self, e: Entity) -> Result<EntityKey, PhysicsError2d> {
        self.keys
            .get(&e)
            .copied()
            .ok_or(PhysicsError2d::NetworkIdentity)
    }
    fn resolve_key(&self, key: EntityKey) -> Result<Entity, PhysicsError2d> {
        self.entities
            .get(&key)
            .copied()
            .ok_or(PhysicsError2d::NetworkIdentity)
    }
    fn epoch(&self, e: Entity) -> Result<u32, PhysicsError2d> {
        self.epochs
            .get(&e)
            .copied()
            .ok_or(PhysicsError2d::NetworkIdentity)
    }
    fn order_pairs(
        &self,
        pairs: impl Iterator<Item = (Entity, Entity)>,
    ) -> Result<Vec<(Entity, Entity)>, PhysicsError2d> {
        let mut keyed = pairs
            .map(|(a, b)| Ok(((self.require_key(a)?, self.require_key(b)?), (a, b))))
            .collect::<Result<Vec<_>, PhysicsError2d>>()?;
        keyed.sort_unstable_by_key(|p| p.0);
        Ok(keyed.into_iter().map(|(_, pair)| pair).collect())
    }
    fn is_entity_referenced(
        &self,
        host: &NaraBaryxHost2d,
        state: &BaryxWorldState2d,
        e: Entity,
        key: EntityKey,
    ) -> bool {
        let touches = |(a, b): (Entity, Entity)| a == e || b == e;
        host.body_id(key).is_some()
            || self.parked.contains_key(&e)
            || state.bodies.contains_key(&e)
            || state.joints.contains_key(&e)
            || state
                .joints
                .values()
                .any(|j| touches((j.spec.first, j.spec.second)))
            || state.pending_pushes.iter().any(|p| p.target_entity == e)
            || state
                .pending_rebase_contacts
                .iter()
                .any(|(p, _)| touches((p.a, p.b)))
            || self.area_exits.iter().copied().any(touches)
            || state.one_way_passages.contains_key(&e)
            || state
                .one_way_passages
                .values()
                .any(|platforms| platforms.contains_key(&e))
            || state
                .one_way_exits
                .iter()
                .chain(&state.solver_passages)
                .copied()
                .any(touches)
            || state.moving_bodies.contains(&e)
            || state.areas.overlaps.pairs().any(touches)
            || state.areas.applied.contains_key(&e)
            || state.active_contacts.values().any(|p| touches((p.a, p.b)))
            || state
                .active_shape_pairs
                .iter()
                .any(|(&(a, b, _), _)| touches((a, b)))
            || state.posture_residuals.contains_key(&e)
    }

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
        if b.network.require_key(entity)? != key {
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
        let mut b = BaryxWorld2d::new();
        let driver = NaraBaryxDriver2d {
            owner: Arc::new(()),
            dt,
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
        b.network.bind(e, key, teleport_epoch)
    }
    /// Release a metadata-only binding after its joint and all snapshot leases retire.
    /// The caller must also retire external references before reusing the key.
    pub fn unbind_networked_metadata(&mut self, e: Entity) -> Result<EntityKey, PhysicsError2d> {
        let b = self.network_backend_mut()?;
        let h = b.storage.host().ok_or(PhysicsError2d::NetworkIdentity)?;
        let key = b.network.require_key(e)?;
        if Arc::strong_count(&h.driver().owner) != 1
            || b.network.is_entity_referenced(h, &b.state, e, key)
        {
            return Err(PhysicsError2d::NetworkIdentity);
        }
        b.network.release(e, key);
        b.state.joint_errors.remove(&e);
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
        b.flush_contact_retirements();
        b.network.ecs_parked.remove(&e);
        Ok(())
    }
    pub fn restore_quarantined_entity(&mut self, e: Entity) -> Result<(), PhysicsError2d> {
        let b = self.network_backend_mut()?;
        // Automatic reentry already runs inside the fixed-step transaction.
        if b.network
            .parked
            .get(&e)
            .is_some_and(|entry| entry.deferred_position.is_some())
        {
            b.with_network_backup(|b| b.reenter(e))?;
        } else {
            b.reenter(e)?;
        }
        b.state.synchronized = false;
        Ok(())
    }
    /// Caller guarantees no retained history or external users still reference eligible exits.
    pub fn reclaim_quarantined_before(
        &mut self,
        tick: CompletedTick,
    ) -> Result<Vec<EntityKey>, PhysicsError2d> {
        let b = self.network_backend_mut()?;
        // Host reclaim is a batch. Defer it while any eligible exit still needs its key.
        let eligible = b
            .storage
            .host_mut()?
            .quarantine()
            .eligible_for_reclaim(tick);
        let retired = eligible
            .iter()
            .map(|&(key, _)| b.network.resolve_key(key))
            .collect::<Result<EntityHashSet, _>>()?;
        let touches = |a, b| retired.contains(&a) || retired.contains(&b);
        if retired.is_empty()
            || b.network.area_exits.iter().any(|&(a, b)| touches(a, b))
            || b.state
                .pending_rebase_contacts
                .iter()
                .any(|(p, _)| touches(p.a, p.b))
        {
            return Ok(Vec::new());
        }
        b.with_network_backup(|b| {
            let keys = b
                .storage
                .host_mut()?
                .reclaim_quarantined(tick)
                .map_err(network_error)?;
            // Native body reclamation destroys incident joints, but not joints owned
            // by a separate entity. Destroy those in stable key order as well.
            b.state
                .joints
                .retain(|_, j| !touches(j.spec.first, j.spec.second));
            for &key in &keys {
                let e = b.network.resolve_key(key)?;
                if let Some(joint) = b.state.joints.remove(&e) {
                    b.storage
                        .world_mut()
                        .destroy_joint(joint.joint_id)
                        .map_err(PhysicsError2d::NetworkNative)?;
                }
                b.state.joint_errors.remove(&e);
            }
            b.state.rebuild_joint_index();
            b.state.one_way_exits.retain(|&(a, b)| !touches(a, b));
            for &key in &keys {
                let e = b.network.resolve_key(key)?;
                b.network.parked.remove(&e);
                b.network.ecs_parked.remove(&e);
                b.network.release(e, key);
                b.state.retired_order.remove(&e);
                b.state.posture_residuals.remove(&e);
                b.state.errors.remove(&e);
            }
            Ok(keys)
        })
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
        Ok(slot)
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
        // Never recreate a native incarnation if its local entry was lost. Check before
        // capturing a slot, since such a slot could not pass restore preflight.
        if h.entities().len() != self.state.bodies.len() + self.network.parked.len() {
            return Err(PhysicsError2d::NetworkRebuild);
        }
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
        let entry = b
            .state
            .bodies
            .get(&e)
            .ok_or(PhysicsError2d::NetworkIdentity)?;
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
        let local =
            nara_physics::numeric::local_coordinates(h.origin().global_to_local(target.position))
                .ok_or(PhysicsError2d::InvalidPose)?;
        let rotation = nara_physics::numeric::reconcile_rotation(target.rotation)
            .ok_or(PhysicsError2d::InvalidPose)?;
        if !target
            .angular_velocity
            .iter()
            .chain(&target.linear_velocity)
            .all(|x| x.is_finite())
        {
            return Err(PhysicsError2d::InvalidPose);
        }
        let distance = from_bx_vec2(tf.p).distance(Vec2::new(local[0], local[1]));
        if rotation.x.abs() > 1e-4 || rotation.y.abs() > 1e-4 {
            return Err(PhysicsError2d::InvalidPose);
        }
        let angle = nara_core::Quat::from_rotation_z(from_bx_rot2(tf.q)).angle_between(rotation);
        let speed = from_bx_vec2(lin).distance(Vec2::new(
            target.linear_velocity[0],
            target.linear_velocity[1],
        ));
        let angular = (ang - target.angular_velocity[2]).abs();
        if ![distance, angle, speed, angular]
            .into_iter()
            .all(f32::is_finite)
        {
            return Err(PhysicsError2d::InvalidPose);
        }
        let policy = baryx_2d::ReconcilePolicy::default();
        let limits = ReconcileThresholds {
            hard_rollback_pos_m: policy.position_snap_threshold,
            hard_rollback_rot_rad: policy.rotation_snap_threshold,
            ..Default::default()
        };
        let sample = reelback_core::ReconcileSample {
            is_locally_owned: true,
            local_sleeping: asleep,
            authoritative_sleeping: target.authoritative_sleeping,
            pos_err_m: distance,
            rot_err_rad: angle,
            lin_vel_err_mps: speed,
            ang_vel_err_rad_s: angular,
        };
        match classify_reconcile_zone(&sample, &limits) {
            ReconcileZone::HardRollback | ReconcileZone::PredictiveInterpolate => {
                return Ok(RequiresHardRollback);
            }
            ReconcileZone::SkipNoOp => return Ok(SkippedNoOp),
            ReconcileZone::SoftReconcile => {}
        }
        // The committed mirror cannot establish a current parent world transform.
        if entry.motion == RigidBodyMode::KinematicPosition
            && ecs.get::<nara_scene::spatial::ChildOf>(e).is_some()
        {
            return Err(PhysicsError2d::InvalidPose);
        }
        let mut normalized = *target;
        normalized.rotation = rotation.to_array();
        let outcome = b
            .storage
            .host_mut()?
            .reconcile_entity(key, &normalized)
            .map_err(network_error)?;
        match outcome {
            SkippedNoOp | SkippedDisabledOrStatic | RequiresHardRollback => return Ok(outcome),
            Teleported => return Err(PhysicsError2d::CheckpointFailed),
            ReconciledPreservingWarmStart { .. } => {}
        }
        b.storage
            .world_mut()
            .sync_queries()
            .map_err(PhysicsError2d::NetworkNative)?;
        let w = b.storage.world();
        let tf = w
            .body_transform(id)
            .ok_or(PhysicsError2d::NetworkIdentity)?;
        let (lin, ang) = w.body_velocity(id).ok_or(PhysicsError2d::NetworkIdentity)?;
        let entry = b
            .state
            .bodies
            .get_mut(&e)
            .ok_or(PhysicsError2d::NetworkIdentity)?;
        let mut transform = ecs
            .get_mut::<Transform>(e)
            .ok_or(PhysicsError2d::NetworkIdentity)?;
        let pose = PhysicsPose2d::new(
            from_bx_vec2(tf.p) * b.state.pixels_per_meter,
            from_bx_rot2(tf.q),
        );
        pose.write_transform(&mut transform);
        entry.accepted = *transform;
        entry.local_target = pose;
        entry.world_target = pose;
        entry.written = Some(TransformWrite {
            snapshot: *transform,
            tick: transform.last_changed(),
        });
        if let Some(mut v) = ecs.get_mut::<Velocity2d>(e) {
            v.linear = from_bx_vec2(lin) * b.state.pixels_per_meter;
            v.angular = ang;
            entry.last_velocity = Some(*v);
        }
        entry.pose.previous = pose;
        entry.pose.current = pose;
        entry.pose.visual = None;
        entry.pose.snap = false;
        entry.pose.character_target = None;
        entry.kinematic_vel = (Vec2::ZERO, 0.0);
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
            bytes.u64(b.network.epoch(e)?.into());
            bytes.flag(b.network.ecs_parked.contains(&e));
            b.encode_topology(e, &mut bytes);
            if let Some(entry) = b.state.bodies.get(&e).or_else(|| b.network.parked.get(&e)) {
                bytes.option(entry.deferred_position, |o, p| o.floats(p.to_array()));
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

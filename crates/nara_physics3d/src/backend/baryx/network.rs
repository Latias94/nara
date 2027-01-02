//! Networked Baryx ownership and process-local rollback slots.
use super::*;
use crate::{PhysicsWorld3d, backend::WorldInner3d};
use baryx_3d::PhysicsError as NativeError;
use reelback_baryx::{BaryxError, BaryxHost3d, BaryxSimDriver, BaryxSnapshot3d, BaryxStep, Dim3d};
use reelback_core::{
    BeforeFrame, CompletedTick, EntityKey, NonDestructiveOutcome, NonDestructiveReconcile,
    PortableCheckpoint, ReconcileKinematics, RollbackBackend,
};
use std::collections::BTreeMap;
use std::sync::Arc;

pub type NaraBaryxHost3d = BaryxHost3d<NaraBaryxDriver3d>;
/// Gameplay input is already staged by FixedUpdate. Nara caches are in the companion.
pub struct NaraBaryxDriver3d {
    dt: f32,
    owner: Arc<()>,
    #[cfg(test)]
    fail_step: bool,
    capacity: Option<CapacityParityDescriptor>,
}
impl BaryxSimDriver<Dim3d> for NaraBaryxDriver3d {
    type Input = ();
    type Effect = ();
    fn step_world(
        &self,
        step: &mut BaryxStep<'_, Dim3d>,
        frame: BeforeFrame,
        dt: f32,
        _: &[()],
        _: &mut reelback_core::StepContext<'_, ()>,
    ) -> Result<(), BaryxError> {
        // The host checks both frame boundaries. Nara also forbids tick wraparound.
        if dt != self.dt || frame.get() == u64::MAX {
            return Err(NativeError::InvalidParameter.into());
        }
        step.world_mut().step(dt)?;
        #[cfg(test)]
        if self.fail_step {
            return Err(NativeError::InvalidParameter.into());
        }
        Ok(())
    }
}

pub(super) fn step_host(host: &mut NaraBaryxHost3d) -> Result<(), BaryxError> {
    let frame = host.tick()?;
    let mut effects = reelback_core::ConfirmedEffectQueue::default();
    let mut ctx =
        reelback_core::StepContext::new(frame, reelback_core::SimulationPass::Live, &mut effects);
    host.step(frame, &[], &mut ctx)
}
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum WheelId {
    Network(EntityKey),
    Authored(nara_core::EntityUuid),
}
#[derive(Default, Clone)]
pub(super) struct NetworkBindings {
    keys: EntityHashMap<EntityKey>,
    entities: HashMap<EntityKey, Entity>,
    pub(super) parked: EntityHashMap<BaryxBodyEntry>,
    epochs: EntityHashMap<u32>,
    pub(super) wheel_ids: EntityHashMap<nara_core::EntityUuid>,
    // Only ECS retirement may be undone by a matching BodyFilter.
    pub(super) ecs_parked: EntityHashSet,
    pub(super) area_exits: Vec<(Entity, Entity)>,
}
#[derive(Clone)]
pub struct BaryxCompanion3d {
    network: NetworkBindings,
    state: BaryxWorldState3d,
}
impl BaryxCompanion3d {
    pub fn entity_key(&self, e: Entity) -> Option<EntityKey> {
        self.network.keys.get(&e).copied()
    }
}
pub struct NetworkedSnapshot3d {
    owner: Arc<()>,
    native: BaryxSnapshot3d,
    companion: BaryxCompanion3d,
}
impl NetworkedSnapshot3d {
    pub fn native(&self) -> &BaryxSnapshot3d {
        &self.native
    }
    pub fn companion(&self) -> &BaryxCompanion3d {
        &self.companion
    }
}
impl BaryxStorage {
    pub(super) fn host(&self) -> Option<&NaraBaryxHost3d> {
        match self {
            Self::Networked(h) => Some(h),
            _ => None,
        }
    }
    pub(super) fn host_mut(&mut self) -> Result<&mut NaraBaryxHost3d, PhysicsError3d> {
        match self {
            Self::Networked(h) => Ok(h),
            _ => Err(PhysicsError3d::NetworkIdentity),
        }
    }
}
impl BaryxWorld3d {
    fn companion(&self) -> BaryxCompanion3d {
        BaryxCompanion3d {
            network: self.network.clone(),
            state: self.state.clone(),
        }
    }
    fn install(&mut self, c: BaryxCompanion3d) {
        self.network = c.network;
        self.state = c.state;
        self.scratch = Default::default();
        self.failure = None;
    }
    pub(super) fn capture(
        &mut self,
        slot: &mut Option<NetworkedSnapshot3d>,
    ) -> Result<(), PhysicsError3d> {
        if let Some(err) = self.failure {
            return Err(err);
        }
        let h = self.storage.host_mut()?;
        if slot
            .as_ref()
            .is_some_and(|s| !Arc::ptr_eq(&s.owner, &h.driver().owner))
        {
            return Err(PhysicsError3d::CheckpointFailed);
        }
        let mut native = None;
        if h.capture(&mut native).is_err() {
            h.recycle_slot(&mut native);
            return Err(PhysicsError3d::CheckpointFailed);
        }
        let owner = h.driver().owner.clone();
        if let Some(old) = slot.take() {
            h.recycle_slot(&mut Some(old.native));
        }
        *slot = Some(NetworkedSnapshot3d {
            owner,
            native: native.ok_or(PhysicsError3d::CheckpointFailed)?,
            companion: self.companion(),
        });
        Ok(())
    }
    fn preflight(&self, s: &NetworkedSnapshot3d) -> Result<(), PhysicsError3d> {
        let h = self.storage.host().ok_or(PhysicsError3d::NetworkIdentity)?;
        let c = &s.companion;
        if !Arc::ptr_eq(&s.owner, &h.driver().owner)
            || s.native.entities().len() != c.state.bodies.len() + c.network.parked.len()
        {
            return Err(PhysicsError3d::CheckpointFailed);
        }
        for (&e, entry) in c.state.bodies.iter().chain(&c.network.parked) {
            let key = c
                .network
                .keys
                .get(&e)
                .ok_or(PhysicsError3d::NetworkIdentity)?;
            if s.native.entities().get(key) != Some(&entry.body_id)
                || s.native.quarantine().is_quarantined(*key) != c.network.parked.contains_key(&e)
            {
                return Err(PhysicsError3d::NetworkIdentity);
            }
        }
        Ok(())
    }
    fn restore(&mut self, s: &NetworkedSnapshot3d) -> Result<(), PhysicsError3d> {
        self.preflight(s)?;
        self.storage
            .host_mut()?
            .restore(&s.native)
            .map_err(|_| PhysicsError3d::CheckpointFailed)?;
        self.install(s.companion.clone());
        #[cfg(feature = "baryx-afterpose")]
        self.scratch.afterpose_exclusions.clear();
        self.state.reconcile_ecs = true;
        Ok(())
    }
    pub(super) fn reenter(&mut self, e: Entity) -> Result<(), PhysicsError3d> {
        if !self.network.parked.contains_key(&e) {
            return Err(PhysicsError3d::NetworkIdentity);
        }
        let key = self.network.require_key(e)?;
        self.storage
            .host_mut()?
            .reenter_entity(key)
            .map_err(|_| PhysicsError3d::CheckpointFailed)?;
        // The host shifts disabled bodies uniformly. Apply exempt and rounding
        // corrections only once the native body accepts mutations again.
        let entry = &self.network.parked[&e];
        let id = entry.body_id;
        let world = self.storage.world_mut();
        let current = world
            .body_transform(id)
            .ok_or(PhysicsError3d::NetworkRebuild)?;
        let desired = to_bx_vec3(
            entry
                .parented_position
                .map_or(entry.pose.current.translation, |p| p.rounded()),
        );
        if current.p != desired {
            world
                .set_body_transform(id, desired, current.q)
                .map_err(PhysicsError3d::NetworkNative)?;
            if let Some(target) = entry.pending_kinematic_target {
                world
                    .set_kinematic_target(
                        id,
                        to_bx_vec3(target.translation),
                        to_bx_quat(target.rotation),
                    )
                    .map_err(PhysicsError3d::NetworkNative)?;
            }
        }
        let mut entry = self
            .network
            .parked
            .remove(&e)
            .ok_or(PhysicsError3d::NetworkIdentity)?;
        self.state.body_entities.insert(entry.body_id, e);
        if let Some(col) = &entry.collider {
            for sh in &col.shapes {
                self.state.shape_entities.insert(*sh, e);
            }
            if col.sensor {
                self.state.sensor_entities.insert(e);
            }
            if col.groups.memberships.0 == 0 || col.groups.filters.0 == 0 {
                self.state.zero_mask_entities.insert(e);
            }
        }
        if entry.motion == RigidBodyMode::Dynamic && world.is_body_awake(id) == Some(true) {
            self.state.awake_dynamic.push(e);
        }
        if entry.motion == RigidBodyMode::KinematicVelocity {
            self.state.velocity_kinematics.insert(e);
        }
        if matches!(
            entry.motion,
            RigidBodyMode::KinematicPosition | RigidBodyMode::KinematicVelocity
        ) {
            self.state.kinematics.insert(e);
        }
        // Quarantine removes the interpolation work item. Restore only the
        // current step's samples, expiring motion while the body was parked.
        if entry.pose.tick != self.storage.world().step_index() {
            entry.pose.previous = entry.pose.current;
            entry.pose.tick = 0;
        } else if entry.pose.tick != 0 && entry.motion != RigidBodyMode::Static {
            self.state.moving_bodies.push(e);
        }
        self.state.bodies.insert(e, entry);
        self.state.index_loads(e);
        self.state.index_compound(e)?;
        self.network.ecs_parked.remove(&e);
        Ok(())
    }
    pub(super) fn quarantine(
        &mut self,
        e: Entity,
        tick: CompletedTick,
    ) -> Result<(), PhysicsError3d> {
        if self.network.parked.contains_key(&e) {
            return Ok(());
        }
        let key = *self
            .network
            .keys
            .get(&e)
            .ok_or(PhysicsError3d::NetworkIdentity)?;
        if !self.state.bodies.contains_key(&e) {
            return Err(PhysicsError3d::NetworkIdentity);
        }
        self.storage
            .host_mut()?
            .quarantine_entity(key, tick)
            .map_err(|_| PhysicsError3d::CheckpointFailed)?;
        self.scratch.contacts.retiring.insert(e);
        self.state.pending_pushes.retain(|p| p.target_entity != e);
        self.state.sensor_entities.remove(&e);
        self.state.zero_mask_entities.remove(&e);
        self.network.area_exits.extend(
            self.state
                .areas
                .overlaps
                .pairs()
                .filter(|&(a, b)| a == e || b == e),
        );
        self.network
            .area_exits
            .sort_unstable_by_key(|(a, b)| (self.network.keys.get(a), self.network.keys.get(b)));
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
        self.state.moving_bodies.retain(|&id| id != e);
        self.state.visual_bodies.retain(|&id| id != e);
        self.state.writeback.retain(|&id| id != e);
        self.clear_body_activity(e);
        let mut entry = self
            .state
            .bodies
            .remove(&e)
            .ok_or(PhysicsError3d::NetworkIdentity)?;
        self.state.body_entities.remove(&entry.body_id);
        if let Some(col) = &entry.collider {
            for sh in &col.shapes {
                self.state.shape_entities.remove(sh);
            }
        }
        self.state.retired_order.insert(e, entry.order);
        if entry.parented_position.is_none()
            && let Some(pose) = self.storage.world().body_transform(entry.body_id)
        {
            entry.pose.current.translation = from_bx_vec3(pose.p);
        }
        self.network.parked.insert(e, entry);
        Ok(())
    }
}
impl NetworkBindings {
    fn is_entity_referenced(
        &self,
        h: &NaraBaryxHost3d,
        state: &BaryxWorldState3d,
        e: Entity,
        key: EntityKey,
    ) -> bool {
        self.parked.contains_key(&e)
            || state.bodies.contains_key(&e)
            || h.body_id(key).is_some()
            || state.joints.contains_key(&e)
            || state
                .joints
                .values()
                .any(|j| j.spec.first == e || j.spec.second == e)
            || state.pending_pushes.iter().any(|p| p.target_entity == e)
            || state
                .pending_rebase_contacts
                .iter()
                .any(|(p, _)| p.a == e || p.b == e)
            || self.area_exits.iter().any(|&(a, c)| a == e || c == e)
            || state.vehicle_supports.contains_key(&e)
            || state
                .vehicle_supports
                .values()
                .any(|s| s.chassis == e || s.ground == Some(e))
            || state.moving_bodies.contains(&e)
            || state.writeback.contains(&e)
            || state.pending_wakes.contains(&e)
            || state.areas.overlaps.pairs().any(|(a, b)| a == e || b == e)
            || state.areas.effects.applied.contains_key(&e)
            || state.active_contacts.values().any(|p| p.a == e || p.b == e)
            || state
                .active_shape_pairs
                .iter()
                .any(|(&(a, b, _), _)| a == e || b == e)
            || state.posture_residuals.contains_key(&e)
    }

    pub(super) fn require_key(&self, e: Entity) -> Result<EntityKey, PhysicsError3d> {
        self.keys
            .get(&e)
            .copied()
            .ok_or(PhysicsError3d::NetworkIdentity)
    }
    fn resolve_key(&self, key: EntityKey) -> Result<Entity, PhysicsError3d> {
        self.entities
            .get(&key)
            .copied()
            .ok_or(PhysicsError3d::NetworkIdentity)
    }
    fn register(&mut self, e: Entity, key: EntityKey, epoch: u32) -> Result<(), PhysicsError3d> {
        if self.keys.contains_key(&e) || self.entities.contains_key(&key) {
            return Err(PhysicsError3d::NetworkIdentity);
        }
        self.keys.insert(e, key);
        self.entities.insert(key, e);
        self.epochs.insert(e, epoch);
        Ok(())
    }
    fn remove(&mut self, e: Entity) {
        if let Some(key) = self.keys.remove(&e) {
            self.entities.remove(&key);
        }
        self.epochs.remove(&e);
        self.parked.remove(&e);
        self.ecs_parked.remove(&e);
        self.wheel_ids.remove(&e);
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
impl PhysicsWorld3d {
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
    ) -> Result<(), PhysicsError3d> {
        let b = self.network_backend_mut()?;
        if b.network.keys.get(&entity) != Some(&key) {
            return Err(PhysicsError3d::NetworkIdentity);
        }
        b.network.epochs.insert(entity, epoch);
        Ok(())
    }
}
impl PhysicsWorld3d {
    pub fn new_networked_baryx(dt: f32) -> Result<Self, PhysicsError3d> {
        if !(dt > 0.0 && dt.is_finite()) {
            return Err(PhysicsError3d::NetworkClock);
        }
        let w = Self::new_baryx();
        #[cfg(not(feature = "rapier"))]
        let WorldInner3d::Baryx(mut b) = w.inner;
        #[cfg(feature = "rapier")]
        let mut b = match w.inner {
            WorldInner3d::Baryx(b) => b,
            #[cfg(feature = "rapier")]
            _ => unreachable!(),
        };
        let driver = NaraBaryxDriver3d {
            owner: Arc::new(()),
            dt,
            #[cfg(test)]
            fail_step: false,
            capacity: None,
        };
        let BaryxStorage::Standalone(native) = b.storage else {
            return Err(PhysicsError3d::NetworkIdentity);
        };
        b.storage = BaryxStorage::Networked(Box::new(BaryxHost3d::new(native, driver, dt)));
        Ok(Self {
            inner: WorldInner3d::Baryx(b),
        })
    }
    fn network_backend(&self) -> Result<&BaryxWorld3d, PhysicsError3d> {
        match &self.inner {
            WorldInner3d::Baryx(b) if b.storage.host().is_some() => Ok(b),
            _ => Err(PhysicsError3d::NetworkIdentity),
        }
    }
    fn network_backend_mut(&mut self) -> Result<&mut BaryxWorld3d, PhysicsError3d> {
        match &mut self.inner {
            WorldInner3d::Baryx(b) if b.storage.host().is_some() => Ok(b),
            _ => Err(PhysicsError3d::NetworkIdentity),
        }
    }
    pub fn is_networked_baryx(&self) -> bool {
        self.networked_host().is_some()
    }
    pub fn networked_host(&self) -> Option<&NaraBaryxHost3d> {
        self.network_backend().ok()?.storage.host()
    }
    /// Opt into per-stage digests on the live rollback host for determinism diagnostics.
    pub fn set_networked_determinism_log(&mut self, enabled: bool) -> Result<(), PhysicsError3d> {
        self.network_backend_mut()?
            .storage
            .host_mut()?
            .set_determinism_log_enabled(enabled);
        Ok(())
    }
    pub fn networked_step_result(&self) -> Result<(), PhysicsError3d> {
        self.network_backend()?.failure.map_or(Ok(()), Err)
    }
    /// Register before first ECS synchronization. Each live incarnation has one local owner.
    pub fn register_networked_entity(
        &mut self,
        e: Entity,
        key: EntityKey,
        teleport_epoch: u32,
    ) -> Result<(), PhysicsError3d> {
        let b = self.network_backend_mut()?;
        b.network.register(e, key, teleport_epoch)
    }
    /// Release a metadata-only binding after its joint and all snapshot leases retire.
    /// The caller must also retire external references before reusing the key.
    pub fn unbind_networked_metadata(&mut self, e: Entity) -> Result<EntityKey, PhysicsError3d> {
        let b = self.network_backend_mut()?;
        let h = b.storage.host().ok_or(PhysicsError3d::NetworkIdentity)?;
        let key = *b
            .network
            .keys
            .get(&e)
            .ok_or(PhysicsError3d::NetworkIdentity)?;
        if Arc::strong_count(&h.driver().owner) != 1
            || b.network.is_entity_referenced(h, &b.state, e, key)
        {
            return Err(PhysicsError3d::NetworkIdentity);
        }
        b.network.remove(e);
        b.state.joint_errors.remove(&e);
        Ok(key)
    }
    pub fn capture_networked_into(
        &mut self,
        slot: &mut Option<NetworkedSnapshot3d>,
    ) -> Result<(), PhysicsError3d> {
        self.network_backend_mut()?.capture(slot)
    }
    pub fn preflight_networked_restore(
        &self,
        s: &NetworkedSnapshot3d,
    ) -> Result<(), PhysicsError3d> {
        self.network_backend()?.preflight(s)
    }
    pub fn restore_networked(&mut self, s: &NetworkedSnapshot3d) -> Result<(), PhysicsError3d> {
        self.network_backend_mut()?.restore(s)
    }
    pub fn recycle_networked_slot(
        &mut self,
        slot: &mut Option<NetworkedSnapshot3d>,
    ) -> Result<(), PhysicsError3d> {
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
    ) -> Result<(), PhysicsError3d> {
        let b = self.network_backend_mut()?;
        b.quarantine(e, tick)?;
        b.flush_contact_retirements();
        b.network.ecs_parked.remove(&e);
        Ok(())
    }
    pub fn restore_quarantined_entity(&mut self, e: Entity) -> Result<(), PhysicsError3d> {
        let b = self.network_backend_mut()?;
        // Automatic reentry is covered by the step snapshot. Explicit reentry
        // needs the same rollback if the deferred native adjustment fails.
        let mut slot = None;
        b.capture(&mut slot)?;
        let result = b.reenter(e);
        let backup = slot.ok_or(PhysicsError3d::CheckpointFailed)?;
        let result = match result {
            Ok(()) => {
                b.state.reconcile_ecs = true;
                Ok(())
            }
            Err(err) => b.restore(&backup).and(Err(err)),
        };
        b.storage.host_mut()?.recycle_slot(&mut Some(backup.native));
        result
    }
    /// Caller guarantees no retained history or external users still reference eligible exits.
    pub fn reclaim_quarantined_before(
        &mut self,
        tick: CompletedTick,
    ) -> Result<Vec<EntityKey>, PhysicsError3d> {
        let b = self.network_backend_mut()?;
        // Host reclaim is a batch. Defer it while any eligible exit still needs its key.
        if !b.network.area_exits.is_empty() || !b.state.pending_rebase_contacts.is_empty() {
            let eligible = b
                .storage
                .host_mut()?
                .quarantine()
                .eligible_for_reclaim(tick);
            let eligible: HashSet<_> = eligible.into_iter().map(|(key, _)| key).collect();
            let retained = |e: Entity| {
                b.network
                    .keys
                    .get(&e)
                    .is_some_and(|key| eligible.contains(key))
            };
            if b.network
                .area_exits
                .iter()
                .any(|&(a, body)| retained(a) || retained(body))
                || b.state
                    .pending_rebase_contacts
                    .iter()
                    .any(|(pair, _)| retained(pair.a) || retained(pair.b))
            {
                return Ok(Vec::new());
            }
        }
        let mut backup = None;
        b.capture(&mut backup)?;
        let backup = backup.ok_or(PhysicsError3d::CheckpointFailed)?;
        let result = b.storage.host_mut()?.reclaim_quarantined(tick);
        let result = result
            .map_err(|_| PhysicsError3d::CheckpointFailed)
            .and_then(|keys| {
                if !keys.is_empty() {
                    let reclaimed = keys
                        .iter()
                        .map(|&k| b.network.resolve_key(k))
                        .collect::<Result<EntityHashSet, _>>()?;
                    // Native body reclamation destroys attached joints, but not owner-only joints.
                    for k in &keys {
                        let e = b.network.resolve_key(*k)?;
                        if let Some(j) = b.state.joints.get(&e)
                            && !reclaimed.contains(&j.spec.first)
                            && !reclaimed.contains(&j.spec.second)
                        {
                            b.storage
                                .world_mut()
                                .destroy_joint(j.joint_id)
                                .map_err(PhysicsError3d::NetworkNative)?;
                        }
                        b.purge_reclaimed_entity(e);
                    }
                    b.state.joints.retain(|_, j| {
                        !reclaimed.contains(&j.spec.first) && !reclaimed.contains(&j.spec.second)
                    });
                    b.state.index_disabled_contacts();
                }
                Ok(keys)
            });
        if result.is_err() {
            b.restore(&backup)?;
        }
        b.storage.host_mut()?.recycle_slot(&mut Some(backup.native));
        result
    }
}
pub(super) fn network_error(e: BaryxError) -> PhysicsError3d {
    match e {
        BaryxError::Physics(p) => PhysicsError3d::NetworkNative(p),
        _ => PhysicsError3d::CheckpointFailed,
    }
}
impl BaryxWorld3d {
    // Disabled bodies share the native origin. Include their cached poses in the
    // same translation pass, without restoring shape or query membership.
    pub(super) fn begin_rebase(&mut self) -> Result<Option<NetworkedSnapshot3d>, PhysicsError3d> {
        if self.storage.host().is_none() {
            return Ok(None);
        }
        let mut slot = None;
        self.capture(&mut slot)?;
        Ok(slot)
    }
    pub(super) fn finish_step(&mut self, mut backup: Option<NetworkedSnapshot3d>) {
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
    ) -> Result<Option<NetworkedSnapshot3d>, PhysicsError3d> {
        let Some(h) = self.storage.host() else {
            return Ok(None);
        };
        if h.driver().dt != dt || h.world().step_index().checked_add(1) != Some(tick) {
            return Err(PhysicsError3d::NetworkClock);
        }
        if h.entities().len() != self.state.bodies.len() + self.network.parked.len() {
            return Err(PhysicsError3d::NetworkRebuild);
        }
        let mut backup = None;
        self.capture(&mut backup)?;
        Ok(backup)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapacityParityDescriptor {
    pub bodies: u32,
    pub shapes: u32,
    pub pairs: u32,
    pub pages: u32,
}
impl CapacityParityDescriptor {
    fn native(self) -> Result<reelback_baryx::BaryxCapacityParity, PhysicsError3d> {
        let convert = |x| usize::try_from(x).map_err(|_| PhysicsError3d::CheckpointFailed);
        Ok(reelback_baryx::BaryxCapacityParity {
            bodies: convert(self.bodies)?,
            shapes: convert(self.shapes)?,
            pairs: convert(self.pairs)?,
            pages: convert(self.pages)?,
        })
    }
}
impl PhysicsWorld3d {
    pub fn reserve_capacity_parity(
        &mut self,
        desc: CapacityParityDescriptor,
    ) -> Result<(), PhysicsError3d> {
        let h = self.network_backend_mut()?.storage.host_mut()?;
        if h.world().step_index() != 0 || !h.entities().is_empty() || h.driver().capacity.is_some()
        {
            return Err(PhysicsError3d::CheckpointFailed);
        }
        h.reserve_capacity_parity(desc.native()?)
            .map_err(network_error)?;
        h.driver_mut().capacity = Some(desc);
        Ok(())
    }
    pub fn verify_capacity_parity(
        &self,
        remote: CapacityParityDescriptor,
    ) -> Result<(), PhysicsError3d> {
        self.networked_host()
            .and_then(|h| h.driver().capacity)
            .ok_or(PhysicsError3d::CheckpointFailed)?
            .native()?
            .verify_matches(remote.native()?)
            .map_err(network_error)
    }
}
mod reconcile;
impl PhysicsWorld3d {
    /// Exact native state, adapter identity/origin and ordered Nara continuation data.
    pub fn networked_full_digest(&self) -> Result<[u8; 32], PhysicsError3d> {
        self.networked_step_result()?;
        let b = self.network_backend()?;
        let host = self
            .networked_host()
            .ok_or(PhysicsError3d::NetworkIdentity)?;
        let mut hash = baryx_3d::foundation::hash::CanonicalHasher::new("nara.networked.3d.v1");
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
            bytes.u64(u64::from(
                *b.network
                    .epochs
                    .get(&e)
                    .ok_or(PhysicsError3d::NetworkIdentity)?,
            ));
            bytes.flag(b.network.ecs_parked.contains(&e));
            b.encode_topology(e, &mut bytes);
            if let Some(entry) = b.state.bodies.get(&e).or_else(|| b.network.parked.get(&e)) {
                bytes.u64(entry.mass_version);
                bytes.u64(entry.pose.tick);
                bytes.floats(entry.step_force.force.to_array());
                bytes.floats(entry.step_force.torque.to_array());
            }
            entities.push(e);
        }
        let contacts = b.canonical_contacts()?;
        bytes.len_prefix(contacts.len());
        for p in contacts {
            bytes.entity(p.a);
            bytes.entity(p.b);
            bytes.flag(p.is_sensor);
            bytes.floats(p.normal.to_array());
            bytes.floats(p.point.to_array());
            bytes.f32(p.penetration);
        }
        bytes.len_prefix(b.state.pending_wakes.len());
        for &e in &b.state.pending_wakes {
            bytes.entity(e);
        }
        let supports = b.ordered_supports()?;
        bytes.len_prefix(supports.len());
        for (id, support) in supports {
            match id {
                WheelId::Network(key) => {
                    bytes.tag(0);
                    bytes.u64(key.network_id.get());
                    bytes.u64(key.spawn_incarnation.into());
                }
                WheelId::Authored(uuid) => {
                    bytes.tag(1);
                    bytes.bytes(uuid.as_uuid().as_bytes());
                }
            }
            support.encode(&mut bytes);
        }
        b.encode_components(&entities, &mut bytes, None);
        for data in [
            host.state_digest().map_err(network_error)?.as_slice(),
            host.adapter_metadata_digest().as_slice(),
            bytes
                .try_finish()
                .map_err(|_| PhysicsError3d::CheckpointFailed)?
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
impl BaryxWorld3d {
    pub(super) fn ordered_supports(&self) -> Result<BTreeMap<WheelId, Support>, PhysicsError3d> {
        let mut sorted = BTreeMap::new();
        for (&e, &support) in &self.state.vehicle_supports {
            let id = self
                .network
                .keys
                .get(&e)
                .copied()
                .map(WheelId::Network)
                .or_else(|| {
                    self.network
                        .wheel_ids
                        .get(&e)
                        .copied()
                        .map(WheelId::Authored)
                })
                .ok_or(PhysicsError3d::NetworkIdentity)?;
            if sorted.insert(id, support).is_some() {
                return Err(PhysicsError3d::NetworkIdentity);
            }
        }
        Ok(sorted)
    }
    fn purge_reclaimed_entity(&mut self, e: Entity) {
        self.network.remove(e);
        self.state.joints.remove(&e);
        self.state.joint_errors.remove(&e);
        self.state.errors.remove(&e);
        self.state.areas.errors.remove(&e);
        self.state.posture_residuals.remove(&e);
        self.state.retired_order.remove(&e);
    }
    fn canonical_contacts(&self) -> Result<Vec<ContactPair<Vec3>>, PhysicsError3d> {
        let key = |e| self.network.keys.get(&e).copied();
        let mut contacts = Vec::new();
        for pair in self.state.active_contacts.values() {
            self.network.require_key(pair.a)?;
            self.network.require_key(pair.b)?;
            contacts.push(pair.for_checkpoint(key, Vec3::ZERO));
        }
        contacts.sort_unstable_by_key(|p| (key(p.a), key(p.b), p.is_sensor));
        Ok(contacts)
    }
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

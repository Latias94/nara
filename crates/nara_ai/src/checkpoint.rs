//! Only the final Arc release returns a slot. The simulation thread owns all CoW pools.
use crate::*;
use krisix::{prelude::*, snapshot::CanonicalHasher};
#[cfg(feature = "crowd")]
use krisix_crowd::prelude::*;
#[cfg(feature = "spatial")]
use krisix_spatial::prelude::*;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

#[derive(Clone, Default)]
pub(crate) struct HostState {
    pub budget: u32,
    pub deferred: VecDeque<AiEffect>,
    #[cfg(feature = "spatial")]
    pub navigation: spatial::Navigation,
    #[cfg(feature = "spatial")]
    pub budgets: Option<[u32; 4]>,
    #[cfg(feature = "crowd")]
    pub motion: Option<(f32, CrowdKinematics)>,
}
impl HostState {
    pub fn capture(rt: &AiRuntime) -> Self {
        Self {
            budget: rt.optional_budget,
            deferred: rt.delivery.deferred.clone(),
            #[cfg(feature = "spatial")]
            navigation: rt
                .spatial
                .as_ref()
                .map(|s| s.navigation.clone())
                .unwrap_or_default(),
            #[cfg(feature = "spatial")]
            budgets: rt
                .spatial
                .as_ref()
                .map(|s| [s.grid_budget, s.flow_budget, s.edge_budget, s.query_budget]),
            #[cfg(feature = "crowd")]
            motion: rt
                .crowd
                .as_ref()
                .map(|c| (c.delta_seconds, c.motion.clone())),
        }
    }
    pub fn prepare_restore(&self, rt: &AiRuntime) -> Result<Self, AiError> {
        #[cfg(feature = "spatial")]
        if self.budgets.is_some() != rt.spatial.is_some() {
            return Err(AiError::InvalidSnapshot);
        }
        #[cfg(feature = "spatial")]
        if let Some(field) = &rt.spatial
            && (self.navigation.portals.len() > usize::from(field.flow.config().max_portals)
                || self.navigation.portals.keys().any(|&(from, to)| {
                    from == to
                        || field.flow.cell_to_local(from).is_none()
                        || field.flow.cell_to_local(to).is_none()
                }))
        {
            return Err(AiError::InvalidSnapshot);
        }
        #[cfg(feature = "crowd")]
        match (&self.motion, &rt.crowd) {
            (Some((dt, m)), Some(c))
                if *dt == c.delta_seconds && m.0.len() <= c.world.config().max_units =>
            {
                m.prepare_restore()?;
            }
            (None, None) => {}
            _ => return Err(AiError::InvalidSnapshot),
        }
        for e in &self.deferred {
            let a = rt
                .brain
                .action(e.slot.action)
                .ok_or(AiError::InvalidSnapshot)?;
            if a.delivery != ActionDeliveryPolicy::DeferredUntilSettlement
                || a.channel != e.slot.key.channel
                || a.resources != e.slot.resources
                || a.targeted == (e.slot.target == TargetKey::None)
            {
                return Err(AiError::InvalidSnapshot);
            }
        }
        Ok(self.clone())
    }
    pub fn publish_restore(self, rt: &mut AiRuntime, epoch: u64) {
        rt.optional_budget = self.budget;
        rt.delivery.deferred = self.deferred;
        #[cfg(feature = "spatial")]
        if let (Some(s), Some([a, b, c, d])) = (&mut rt.spatial, self.budgets) {
            s.navigation = self.navigation;
            s.grid_budget = a;
            s.flow_budget = b;
            s.edge_budget = c;
            s.query_budget = d;
        }
        #[cfg(feature = "crowd")]
        if let (Some(c), Some((_, m))) = (&mut rt.crowd, self.motion) {
            c.motion.publish_restore(m);
        }
        rt.delivery.retire(epoch);
        rt.fault = None;
        rt.trace.clear();
        #[cfg(feature = "debug-draw")]
        {
            rt.overlay = Default::default();
        }
    }
    pub fn encode(&self) -> Result<Vec<u8>, AiError> {
        self.encode_with_queue(&self.deferred)
    }
    pub(crate) fn encode_with_queue(&self, queue: &VecDeque<AiEffect>) -> Result<Vec<u8>, AiError> {
        let write = |w: &mut WireWriter<'_>| -> Result<(), WireError> {
            w.u32(self.budget)?;
            w.count(queue.len())?;
            for e in queue {
                let s = e.slot;
                let k = s.key;
                w.u64(e.tick.0)?;
                w.u64(k.agent.0)?;
                w.u64(k.activation.0)?;
                w.u8(k.channel.0)?;
                w.u64(k.execution.0)?;
                w.u16(s.action.0)?;
                w.target(s.target)?;
                w.u32(s.resources.0)?;
            }
            #[cfg(feature = "spatial")]
            if let Some(b) = self.budgets {
                w.u8(self.navigation.source)?;
                w.u64(self.navigation.next)?;
                w.count(self.navigation.portals.len())?;
                for (&(from, to), &cost) in &self.navigation.portals {
                    for key in [from, to] {
                        w.u32(key.chunk_x as u32)?;
                        w.u32(key.chunk_y as u32)?;
                        w.u16(key.floor)?;
                        w.u16(key.local_x)?;
                        w.u16(key.local_y)?;
                    }
                    w.u16(cost.get())?;
                }
                for n in b {
                    w.u32(n)?;
                }
            }
            #[cfg(feature = "crowd")]
            if let Some((dt, m)) = &self.motion {
                w.f32_bits(*dt)?;
                w.count(m.0.len())?;
                for (id, row) in m.iter() {
                    w.u64(id.0)?;
                    for f in row.position.into_iter().chain(row.velocity) {
                        w.f32_bits(f)?;
                    }
                }
            }
            Ok(())
        };
        let mut size = WireWriter::sizing();
        write(&mut size)?;
        let mut data = vec![0; size.finish()];
        write(&mut WireWriter::new(&mut data))?;
        Ok(data)
    }
}
#[cfg(feature = "spatial")]
pub(crate) struct Fields {
    pub(crate) grid: GridSnapshot<'static>,
    pub(crate) flow: FlowFieldSnapshot<'static>,
    pub(crate) graph: GraphSnapshot<'static>,
    pub(crate) eqs: EqsSnapshot<'static>,
}
pub(crate) struct Slot {
    pub(crate) core: KrisixSnapshot<'static>,
    pub(crate) host: HostState,
    #[cfg(feature = "htn")]
    pub(crate) plans: planning::SavedPlans,
    #[cfg(feature = "htn")]
    pub(crate) htn_configured: bool,
    #[cfg(feature = "spatial")]
    pub(crate) fields: Option<Fields>,
    #[cfg(feature = "crowd")]
    pub(crate) crowd: Option<CrowdSnapshot<'static>>,
}
type Returns = Arc<Mutex<Vec<Slot>>>;
pub(crate) struct Pool {
    #[cfg(test)]
    pub(crate) fail_capture: bool,
    capacity: usize,
    allocated: usize,
    next: u64,
    returns: Returns,
    free: Vec<Slot>,
}
impl Pool {
    pub fn new(capacity: usize) -> Self {
        Self {
            #[cfg(test)]
            fail_capture: false,
            capacity,
            allocated: 0,
            next: 0,
            returns: Default::default(),
            free: Vec::new(),
        }
    }
}
/// Immutable, process-local anchor. Generations are independent of simulated time.
pub struct AiSnapshotLease {
    pub(crate) generation: u64,
    pub(crate) digest: [u8; 32],
    simulation: [u8; 32],
    effect_intent_digest: [u8; 32],
    pub(crate) slot: Option<Slot>,
    returns: Returns,
}
impl AiSnapshotLease {
    pub fn generation(&self) -> u64 {
        self.generation
    }
    /// Peer-comparable simulation state, independent of confirmation and delivery timing.
    pub fn simulation_digest(&self) -> [u8; 32] {
        self.simulation
    }
    /// Local rollback state including deferred delivery. Neither digest includes
    /// the irreversible frontier or ledger. Portable bytes use a separate checksum.
    pub fn snapshot_digest(&self) -> [u8; 32] {
        self.digest
    }
    /// Recompute the lease from immutable participant digests and host data.
    pub fn verify_snapshot_digest(&self) -> Result<(), AiError> {
        let slot = self.slot.as_ref().ok_or(AiError::InvalidSnapshot)?;
        let sim = slot.simulation_digest(
            self.effect_intent_digest,
            &slot.host.encode_with_queue(&VecDeque::new())?,
        );
        if sim != self.simulation || local_digest(sim, &slot.host.encode()?) != self.digest {
            return Err(AiError::InvalidSnapshot);
        }
        Ok(())
    }
    /// Local observation digest, equivalent to [Self::snapshot_digest].
    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }
}
impl Drop for AiSnapshotLease {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            self.returns
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(slot);
        }
    }
}
impl AiRuntime {
    pub(crate) fn drain_retired(&mut self) -> Result<(), AiError> {
        // Keep the current slot and the untouched tail in the queue until all
        // owners release their pages. try_recycle is idempotent for empty slots.
        let mut retired = self
            .pool
            .returns
            .lock()
            .map_err(|_| AiError::InvalidSnapshot)?;
        while let Some(slot) = retired.last_mut() {
            #[cfg(feature = "spatial")]
            if let Some(f) = &mut slot.fields {
                let s = self.spatial.as_mut().ok_or(AiError::InvalidSnapshot)?;
                s.grid.try_recycle(&mut f.grid)?;
                s.flow.try_recycle(&mut f.flow)?;
            }
            #[cfg(feature = "crowd")]
            if let Some(snapshot) = &mut slot.crowd {
                self.crowd
                    .as_mut()
                    .ok_or(AiError::InvalidSnapshot)?
                    .world
                    .try_recycle(snapshot)?;
            }
            slot.core.mark_recycled();
            self.pool
                .free
                .push(retired.pop().ok_or(AiError::InvalidSnapshot)?);
        }
        Ok(())
    }

    pub fn checkpoint(&self) -> Result<Arc<AiSnapshotLease>, AiError> {
        if let Some(e) = &self.fault {
            return Err(e.clone());
        }
        self.published.clone().ok_or(AiError::Unpublished)
    }
    pub(crate) fn reserve_snapshot(&mut self) -> Result<(), AiError> {
        self.drain_retired()?;
        if self.pool.next == u64::MAX {
            return Err(AiError::SnapshotPoolExhausted);
        }
        if self.pool.free.is_empty() {
            if self.pool.allocated >= self.pool.capacity {
                return Err(AiError::SnapshotPoolExhausted);
            }
            self.pool.free.push(Slot {
                core: self.kernel.alloc_snapshot()?,
                host: Default::default(),
                #[cfg(feature = "htn")]
                plans: Default::default(),
                #[cfg(feature = "htn")]
                htn_configured: false,
                #[cfg(feature = "spatial")]
                fields: None,
                #[cfg(feature = "crowd")]
                crowd: None,
            });
            self.pool.allocated += 1;
        }
        Ok(())
    }
    /// Capture after setup or host edits, before the next fixed checkpoint is requested.
    pub fn capture(&mut self) -> Result<Arc<AiSnapshotLease>, AiError> {
        let _fp = DeterministicFpGuard::enter();
        self.capture_with_edges(&[])
    }
    pub(crate) fn capture_with_edges(
        &mut self,
        edges: &[AiEffect],
    ) -> Result<Arc<AiSnapshotLease>, AiError> {
        let mut host = HostState::capture(self);
        host.deferred.extend(edges);
        let lease = self.build_lease(host)?;
        Ok(self.publish_lease(lease))
    }
    pub(crate) fn build_lease(&mut self, host: HostState) -> Result<Arc<AiSnapshotLease>, AiError> {
        let mut lease = self.take_lease()?;
        let slot = lease.slot.as_mut().ok_or(AiError::SnapshotPoolExhausted)?;
        self.kernel.capture_snapshot(&mut slot.core)?;
        slot.host = host;

        #[cfg(feature = "htn")]
        self.planners.save_into(&mut slot.plans)?;
        #[cfg(feature = "spatial")]
        if let (Some(s), Some(f)) = (&mut self.spatial, &mut slot.fields) {
            s.grid.capture_with_digest(&mut f.grid)?;
            s.flow.capture_with_digest(&mut f.flow)?;
            s.graph.capture(&mut f.graph)?;
            s.eqs.capture(&mut f.eqs)?;
        }
        #[cfg(feature = "crowd")]
        if let (Some(c), Some(snapshot)) = (&mut self.crowd, &mut slot.crowd) {
            c.world.capture_with_digest(snapshot)?;
        }
        let bytes = slot.host.encode()?;
        let simulation = slot.host.encode_with_queue(&VecDeque::new())?;
        #[cfg(test)]
        if std::mem::take(&mut self.pool.fail_capture) {
            return Err(AiError::SnapshotPoolExhausted);
        }
        Ok(self.finish_lease(lease, &bytes, &simulation))
    }
    pub(crate) fn take_lease(&mut self) -> Result<AiSnapshotLease, AiError> {
        self.reserve_snapshot()?;
        #[cfg(any(feature = "htn", feature = "spatial", feature = "crowd"))]
        let slot = self
            .pool
            .free
            .last_mut()
            .ok_or(AiError::SnapshotPoolExhausted)?;
        #[cfg(feature = "htn")]
        {
            slot.htn_configured = self.planners.configured();
        }
        #[cfg(feature = "spatial")]
        if slot.fields.is_none()
            && let Some(s) = &self.spatial
        {
            slot.fields = Some(Fields {
                grid: s.grid.alloc_snapshot()?,
                flow: s.flow.alloc_snapshot()?,
                graph: s.graph.alloc_snapshot(),
                eqs: s.eqs.alloc_snapshot(),
            });
        }
        #[cfg(feature = "crowd")]
        if slot.crowd.is_none()
            && let Some(c) = &self.crowd
        {
            slot.crowd = Some(c.world.alloc_snapshot()?);
        }
        Ok(AiSnapshotLease {
            generation: self.pool.next + 1,
            digest: [0; 32],
            simulation: [0; 32],
            effect_intent_digest: [0; 32],
            slot: self.pool.free.pop(),
            returns: self.pool.returns.clone(),
        })
    }
    pub(crate) fn finish_lease(
        &self,
        mut lease: AiSnapshotLease,
        host_bytes: &[u8],
        simulation_bytes: &[u8],
    ) -> Arc<AiSnapshotLease> {
        let slot = lease.slot.as_ref().expect("reserved lease");
        // Core already hashes raw committed_events, agent IDs, cadence and executions.
        // Add ordered committed slots before filtering, including on portable restore.
        let mut h = CanonicalHasher::new(b"nara.ai.effect-intent.v1");
        let slots = self.kernel.committed_slots();
        h.update(&(slots.len() as u64).to_le_bytes());
        for s in slots {
            h.update(&s.key.agent.0.to_le_bytes());
            h.update(&s.key.activation.0.to_le_bytes());
            h.update(&[s.key.channel.0]);
            h.update(&s.key.execution.0.to_le_bytes());
            h.update(&s.action.0.to_le_bytes());
            h.update_target_key(s.target);
            h.update(&s.resources.0.to_le_bytes());
        }
        // Events are fully covered by Core. Bind their pre-filter routing to
        // the committed slot stream without re-encoding payloads or effect IDs.
        for event in self.kernel.committed_events() {
            h.update(&[match event {
                IntentEvent::Enter(_, EffectDelivery::Continuous) => 0,
                IntentEvent::Enter(_, EffectDelivery::DeduplicatedEdge { .. }) => 1,
                IntentEvent::Enter(_, EffectDelivery::DeferredUntilSettlement) => 2,
                IntentEvent::Exit(..) => 3,
            }]);
        }
        lease.effect_intent_digest = h.finalize();
        lease.simulation = slot.simulation_digest(lease.effect_intent_digest, simulation_bytes);
        lease.digest = local_digest(lease.simulation, host_bytes);
        Arc::new(lease)
    }
    pub(crate) fn publish_lease(&mut self, lease: Arc<AiSnapshotLease>) -> Arc<AiSnapshotLease> {
        self.pool.next = lease.generation;

        self.published = Some(lease.clone());
        lease
    }
    pub(crate) fn next_epoch(&self) -> Result<u64, AiError> {
        self.delivery
            .epoch
            .checked_add(1)
            .ok_or(AiError::InvalidSnapshot)
    }
    pub fn restore(&mut self, lease: &Arc<AiSnapshotLease>) -> Result<(), AiError> {
        let _fp = DeterministicFpGuard::enter();
        let publish = self.prepare_lease_restore(lease)?;
        publish(self);
        Ok(())
    }

    pub(crate) fn can_restore(&self, lease: &Arc<AiSnapshotLease>) -> Result<(), AiError> {
        let _fp = DeterministicFpGuard::enter();
        self.prepare_lease_restore(lease).map(drop)
    }

    // App preflight and direct rollback must validate exactly the same participants.
    fn prepare_lease_restore<'a>(
        &self,
        lease: &'a Arc<AiSnapshotLease>,
    ) -> Result<impl FnOnce(&mut Self) + use<'a>, AiError> {
        if !Arc::ptr_eq(&lease.returns, &self.pool.returns) {
            return Err(AiError::InvalidSnapshot);
        }
        lease.verify_snapshot_digest()?;
        let epoch = self.next_epoch()?;
        let slot = lease.slot.as_ref().ok_or(AiError::InvalidSnapshot)?;
        #[cfg(feature = "htn")]
        if slot.htn_configured != self.planners.configured() {
            return Err(AiError::InvalidSnapshot);
        }
        let core = self.kernel.prepare_restore(&slot.core)?;
        #[cfg(feature = "htn")]
        let plans = self.planners.prepare_restore(&slot.plans)?;
        #[cfg(feature = "spatial")]
        let fields = match (&self.spatial, &slot.fields) {
            (Some(s), Some(f)) => Some((
                s.grid.prepare_restore(&f.grid)?,
                s.flow.prepare_restore(&f.flow)?,
                s.graph.prepare_restore(&f.graph)?,
                s.eqs.prepare_restore(&f.eqs)?,
            )),
            (None, None) => None,
            _ => return Err(AiError::InvalidSnapshot),
        };
        #[cfg(feature = "crowd")]
        let crowd = match (&self.crowd, &slot.crowd) {
            (Some(c), Some(s)) => Some(c.world.prepare_restore(s)?),
            (None, None) => None,
            _ => return Err(AiError::InvalidSnapshot),
        };
        let host = slot.host.prepare_restore(self)?;
        Ok(move |rt: &mut Self| {
            rt.kernel.publish_restore(core);
            #[cfg(feature = "htn")]
            rt.planners.publish_restore(plans);
            #[cfg(feature = "spatial")]
            if let (Some(s), Some((g, f, t, e))) = (&mut rt.spatial, fields) {
                s.grid.publish_restore(g);
                s.flow.publish_restore(f);
                s.graph.publish_restore(t);
                s.eqs.publish_restore(e);
            }
            #[cfg(feature = "crowd")]
            if let (Some(c), Some(t)) = (&mut rt.crowd, crowd) {
                c.world.publish_restore(t);
            }
            host.publish_restore(rt, epoch);
            rt.published = Some(lease.clone());
        })
    }
}

fn local_digest(simulation: [u8; 32], host: &[u8]) -> [u8; 32] {
    let mut h = CanonicalHasher::new(b"nara.ai.snapshot.v2");
    h.update(&simulation);
    h.update(host);
    h.finalize()
}
impl Slot {
    fn simulation_digest(&self, intents: [u8; 32], host_bytes: &[u8]) -> [u8; 32] {
        let mut h = CanonicalHasher::new(b"nara.ai.simulation.v2");
        h.update(&self.core.canonical_digest());
        h.update(&intents);
        h.update(host_bytes);
        #[cfg(feature = "htn")]
        for (id, s) in &self.plans {
            h.update(&id.0.to_le_bytes());
            h.update(&s.canonical_digest());
        }
        #[cfg(feature = "spatial")]
        if let Some(f) = &self.fields {
            h.update(&f.grid.canonical_digest().expect("captured grid"));
            h.update(&f.flow.canonical_digest().expect("captured flow"));
            h.update(&f.graph.canonical_digest());
            h.update(&f.eqs.canonical_digest());
        }
        #[cfg(feature = "crowd")]
        if let Some(c) = &self.crowd {
            h.update(&c.canonical_digest().expect("captured crowd"));
        }
        h.finalize()
    }
}

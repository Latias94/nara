//! Only the final Arc release returns a slot. The simulation thread owns all CoW pools.
use crate::*;
use krisix::{prelude::*, snapshot::CanonicalHasher};
#[cfg(feature = "crowd")]
use krisix_crowd::prelude::*;
#[cfg(feature = "spatial")]
use krisix_spatial::prelude::*;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

mod deferred;
pub(crate) use deferred::Deferred;
fn write_effect(w: &mut WireWriter<'_>, e: &AiEffect) -> Result<(), WireError> {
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
    Ok(())
}
#[derive(Clone, Default)]
pub(crate) struct HostState {
    pub budget: u32,
    pub htn: Option<[u8; 32]>,
    pub deferred: Deferred,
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
            htn: rt.htn_identity(),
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
        rt.check_deferred(self.deferred.len())?;
        if self.htn != rt.htn_identity() {
            return Err(AiError::InvalidSnapshot);
        }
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
        for e in self.deferred.iter() {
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
    pub fn encode(&self, limit: u64) -> Result<Vec<u8>, AiError> {
        self.encode_with_queue(&self.deferred, limit)
    }
    pub(crate) fn simulation_bytes(&self) -> Result<Vec<u8>, AiError> {
        self.encode_with_queue(&Deferred::default(), u64::MAX)
    }
    fn encode_with_queue(&self, queue: &Deferred, limit: u64) -> Result<Vec<u8>, AiError> {
        let write = |w: &mut WireWriter<'_>| -> Result<(), WireError> {
            w.u32(self.budget)?;
            w.count(queue.len())?;
            for e in queue.iter() {
                write_effect(w, e)?;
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
            w.u8(u8::from(self.htn.is_some()))?;
            if let Some(identity) = self.htn {
                for b in identity {
                    w.u8(b)?;
                }
            }
            Ok(())
        };
        let mut size = WireWriter::sizing();
        write(&mut size)?;
        let size = size.finish();
        if size as u64 > limit {
            return Err(WireError::LimitExceeded.into());
        }
        let mut data = vec![0; size];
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
    #[cfg(feature = "spatial")]
    pub(crate) fields: Option<Fields>,
    #[cfg(feature = "crowd")]
    pub(crate) crowd: Option<CrowdSnapshot<'static>>,
}
type Returns = Arc<Mutex<Vec<Slot>>>;
// A permit owns one fungible pool slot and one publication generation. Returned
// CoW storage can only be recycled when the fixed system gets exclusive access.
pub(crate) struct SlotPermit(Arc<AtomicUsize>);
impl Drop for SlotPermit {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Release);
    }
}
pub(crate) struct StepReservation {
    permit: SlotPermit,
    pub deferred: usize,
    reporter: nara_app::RuntimeFaultReporter,
}
pub(crate) struct Pool {
    step: Mutex<Option<StepReservation>>,
    #[cfg(test)]
    pub(crate) fail_capture: bool,
    available: Arc<AtomicUsize>,
    next: u64,
    returns: Returns,
    free: Vec<Slot>,
}
impl Pool {
    pub(crate) fn check_health(&self) -> Result<(), AiError> {
        if self.step.is_poisoned() || self.returns.is_poisoned() {
            return Err(AiError::CheckpointPoisoned);
        }
        Ok(())
    }
    pub fn new(capacity: usize) -> Self {
        Self {
            #[cfg(test)]
            fail_capture: false,
            step: Mutex::default(),
            available: Arc::new(AtomicUsize::new(capacity)),
            next: 0,
            returns: Default::default(),
            free: Vec::new(),
        }
    }
}
/// Immutable, process-local anchor. Generations are independent of simulated time.
pub struct AiSnapshotLease {
    // Dropped after the CoW storage has reached the return queue.
    _permit: SlotPermit,
    pub(crate) generation: u64,
    pub(crate) digest: [u8; 32],
    simulation: [u8; 32],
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
        let sim = slot.simulation_digest(&slot.host.simulation_bytes()?);
        if sim != self.simulation || local_digest(sim, &slot.host.deferred.digest()) != self.digest
        {
            return Err(AiError::InvalidSnapshot);
        }
        Ok(())
    }
}
impl Drop for AiSnapshotLease {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            // Drop cannot report a fault. Leave the queue poisoned for the
            // simulation thread and discard this slot outside the lock.
            if let Ok(mut returns) = self.returns.lock() {
                returns.push(slot);
            }
        }
    }
}
impl AiRuntime {
    pub(crate) fn drain_retired(&mut self) -> Result<(), AiError> {
        self.pool.check_health()?;
        // The simulation thread owns a popped slot exclusively. Requeue a partially
        // recycled slot on failure, leaving the untouched tail available for retry.
        loop {
            let Some(mut slot) = self
                .pool
                .returns
                .lock()
                .map_err(|_| AiError::CheckpointPoisoned)?
                .pop()
            else {
                return Ok(());
            };
            let result = self.recycle_slot(&mut slot);
            if let Err(error) = result {
                self.pool
                    .returns
                    .lock()
                    .map_err(|_| AiError::CheckpointPoisoned)?
                    .push(slot);
                return Err(error);
            }
            slot.host.deferred = Deferred::default();
            self.pool.free.push(slot);
        }
    }

    fn recycle_slot(&mut self, slot: &mut Slot) -> Result<(), AiError> {
        #[cfg(feature = "spatial")]
        if let Some(f) = &mut slot.fields {
            let s = self.spatial.as_mut().ok_or(AiError::InvalidSnapshot)?;
            s.grid.recycle(&mut f.grid)?;
            s.flow.recycle(&mut f.flow)?;
        }
        #[cfg(feature = "crowd")]
        if let Some(snapshot) = &mut slot.crowd {
            self.crowd
                .as_mut()
                .ok_or(AiError::InvalidSnapshot)?
                .world
                .recycle(snapshot)?;
        }
        slot.core.mark_recycled();
        Ok(())
    }

    pub fn checkpoint(&self) -> Result<Arc<AiSnapshotLease>, AiError> {
        if let Some(e) = &self.fault {
            return Err(e.clone());
        }
        self.pool.check_health()?;
        self.published.clone().ok_or(AiError::Unpublished)
    }
    fn reservation(&self) -> Result<std::sync::MutexGuard<'_, Option<StepReservation>>, AiError> {
        self.pool.check_health()?;
        let mut slot = self
            .pool
            .step
            .lock()
            .map_err(|_| AiError::CheckpointPoisoned)?;
        // Faulted schedules bypass both commit and frame cleanup.
        if slot.as_ref().is_some_and(|r| r.reporter.fault().is_some()) {
            slot.take();
        }
        Ok(slot)
    }
    fn reservation_for(
        &self,
        count: usize,
    ) -> Result<std::sync::MutexGuard<'_, Option<StepReservation>>, AiError> {
        let pending = self.reservation()?;
        self.check_deferred_capacity(
            count.saturating_add(pending.as_ref().map_or(0, |r| r.deferred)),
        )?;
        Ok(pending)
    }
    pub(crate) fn check_deferred(&self, count: usize) -> Result<(), AiError> {
        self.reservation_for(count).map(drop)
    }
    pub(crate) fn admit_fixed(
        &self,
        reporter: &nara_app::RuntimeFaultReporter,
        deferred: usize,
    ) -> Result<(), AiError> {
        let mut pending = self.reservation()?;
        self.check_deferred_capacity(self.pending_deferred_effects().saturating_add(deferred))?;
        if pending.is_none() {
            let permit = self.acquire_slot(false)?;
            *pending = Some(StepReservation {
                permit,
                deferred,
                reporter: reporter.clone(),
            });
        }
        Ok(())
    }
    pub(crate) fn take_fixed(&self) -> Result<Option<StepReservation>, AiError> {
        Ok(self.reservation()?.take())
    }
    pub(crate) fn check_step(&self, agents: usize) -> Result<SlotPermit, AiError> {
        // Admission must observe one reservation for both the deferred
        // budget and the generation held by a pending fixed tick.
        let pending = self.reservation_for(self.delivery_count(agents))?;
        self.acquire_slot(pending.is_some())
    }
    fn acquire_slot(&self, held: bool) -> Result<SlotPermit, AiError> {
        if self.pool.next >= u64::MAX - u64::from(held) {
            return Err(AiError::SnapshotPoolExhausted);
        }
        self.pool
            .available
            .try_update(Ordering::Acquire, Ordering::Relaxed, |n| n.checked_sub(1))
            .map_err(|_| AiError::SnapshotPoolExhausted)?;
        Ok(SlotPermit(self.pool.available.clone()))
    }
    fn reserve_snapshot(&mut self) -> Result<(), AiError> {
        self.drain_retired()?;
        if self.pool.free.is_empty() {
            self.pool.free.push(Slot {
                core: self.kernel.alloc_snapshot(),
                host: Default::default(),
                #[cfg(feature = "htn")]
                plans: Default::default(),
                #[cfg(feature = "spatial")]
                fields: None,
                #[cfg(feature = "crowd")]
                crowd: None,
            });
        }
        Ok(())
    }
    /// Capture after setup or host edits, before the next fixed checkpoint is requested.
    pub fn capture(&mut self) -> Result<Arc<AiSnapshotLease>, AiError> {
        let _fp = DeterministicFpGuard::enter();
        if let Some(error) = &self.fault {
            return Err(error.clone());
        }
        let lease = self.take_lease()?;
        self.capture_with_edges(lease, &[])
    }
    pub(crate) fn capture_with_edges(
        &mut self,
        reserved: AiSnapshotLease,
        edges: &[AiEffect],
    ) -> Result<Arc<AiSnapshotLease>, AiError> {
        let mut host = HostState::capture(self);
        host.deferred.append(edges)?;
        let deferred = host.deferred.clone();
        let lease = self.fill_lease(reserved, host)?;
        self.delivery.deferred = deferred;
        Ok(self.publish_lease(lease))
    }
    pub(crate) fn build_lease(&mut self, host: HostState) -> Result<Arc<AiSnapshotLease>, AiError> {
        let lease = self.take_lease()?;
        self.fill_lease(lease, host)
    }
    fn fill_lease(
        &mut self,
        mut lease: AiSnapshotLease,
        host: HostState,
    ) -> Result<Arc<AiSnapshotLease>, AiError> {
        let slot = lease.slot.as_mut().ok_or(AiError::SnapshotPoolExhausted)?;
        self.kernel.capture_with_digest(&mut slot.core)?;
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

        let simulation = slot.host.simulation_bytes()?;
        #[cfg(test)]
        if std::mem::take(&mut self.pool.fail_capture) {
            return Err(AiError::SnapshotPoolExhausted);
        }
        Ok(Self::finish_lease(lease, &simulation))
    }
    pub(crate) fn take_lease(&mut self) -> Result<AiSnapshotLease, AiError> {
        let permit = self.acquire_slot(self.reservation()?.is_some())?;
        self.materialize_slot(permit)
    }
    pub(crate) fn redeem_step(
        &mut self,
        step: StepReservation,
    ) -> Result<AiSnapshotLease, AiError> {
        self.materialize_slot(step.permit)
    }
    pub(crate) fn materialize_slot(
        &mut self,
        permit: SlotPermit,
    ) -> Result<AiSnapshotLease, AiError> {
        self.reserve_snapshot()?;
        #[cfg(any(feature = "spatial", feature = "crowd"))]
        let slot = self
            .pool
            .free
            .last_mut()
            .ok_or(AiError::SnapshotPoolExhausted)?;
        #[cfg(feature = "spatial")]
        if slot.fields.is_none()
            && let Some(s) = &self.spatial
        {
            slot.fields = Some(Fields {
                grid: s.grid.alloc_snapshot(),
                flow: s.flow.alloc_snapshot(),
                graph: s.graph.alloc_snapshot(),
                eqs: s.eqs.alloc_snapshot(),
            });
        }
        #[cfg(feature = "crowd")]
        if slot.crowd.is_none()
            && let Some(c) = &self.crowd
        {
            slot.crowd = Some(c.world.alloc_snapshot());
        }
        Ok(AiSnapshotLease {
            _permit: permit,
            generation: self.pool.next + 1,
            digest: [0; 32],
            simulation: [0; 32],
            slot: self.pool.free.pop(),
            returns: self.pool.returns.clone(),
        })
    }
    pub(crate) fn finish_lease(
        mut lease: AiSnapshotLease,
        simulation_bytes: &[u8],
    ) -> Arc<AiSnapshotLease> {
        let slot = lease.slot.as_ref().expect("reserved lease");
        lease.simulation = slot.simulation_digest(simulation_bytes);
        lease.digest = local_digest(lease.simulation, &slot.host.deferred.digest());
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
    fn simulation_digest(&self, host_bytes: &[u8]) -> [u8; 32] {
        let mut h = CanonicalHasher::new(b"nara.ai.simulation.v4");
        // Krisix captures the kernel digest, including active executions and the
        // full intent events (delivery policies and effect IDs) before host filtering.
        h.update(&self.core.canonical_digest().expect("captured core"));
        h.update(host_bytes);
        #[cfg(feature = "htn")]
        for (id, s) in &self.plans {
            h.update(&id.0.to_le_bytes());
            h.update(&s.canonical_digest().expect("captured planner"));
        }
        #[cfg(feature = "spatial")]
        if let Some(f) = &self.fields {
            h.update(&f.grid.canonical_digest().expect("captured grid"));
            h.update(&f.flow.canonical_digest().expect("captured flow"));
            h.update(&f.graph.canonical_digest().expect("captured graph"));
            h.update(&f.eqs.canonical_digest().expect("captured EQS"));
        }
        #[cfg(feature = "crowd")]
        if let Some(c) = &self.crowd {
            h.update(&c.canonical_digest().expect("captured crowd"));
        }
        h.finalize()
    }
}

#[cfg(test)]
fn poison<T>(lock: &Mutex<T>) {
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = lock.lock().unwrap();
            panic!("injected checkpoint failure");
        }))
        .is_err()
    );
}

#[test]
fn poisoned_pool_blocks_fixed_pre_step_even_with_a_prior_fault() {
    use nara_app::{App, FixedPreStep, FixedTime};
    let mut rt = crate::tests::simple();
    poison(&rt.pool.returns);
    rt.fault = Some(AiError::DeferredCapacity);
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let mut app = App::new();
    app.add_plugin(AiPlugin).unwrap();
    app.add_systems(FixedPreStep, move || {
        counter.fetch_add(1, Ordering::Relaxed);
    })
    .unwrap();
    app.insert_resource(rt).unwrap();
    let before = *app.world().resource::<FixedTime>();
    let _ = app.step_fixed(FixedTime::DEFAULT_TIMESTEP);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert_eq!(*app.world().resource::<FixedTime>(), before);
    let reporter = app.world().resource::<nara_app::RuntimeFaultReporter>();
    assert_eq!(
        reporter.fault().unwrap().source(),
        "nara.ai.checkpoint.poisoned"
    );
}

#[test]
fn poison_quarantines_both_checkpoint_queues_even_during_final_release() {
    for step in [true, false] {
        let mut rt = crate::tests::simple();
        let reporter = nara_app::RuntimeFaultReporter::new();
        let lease = rt.capture().unwrap();
        rt.admit_step(&reporter).unwrap();
        if step {
            poison(&rt.pool.step);
        } else {
            poison(&rt.pool.returns);
        }
        drop(rt.published.take());
        drop(lease);
        assert!(matches!(rt.take_fixed(), Err(AiError::CheckpointPoisoned)));
        assert_eq!(rt.admit_step(&reporter), Err(AiError::CheckpointPoisoned));
        assert!(matches!(rt.checkpoint(), Err(AiError::CheckpointPoisoned)));
        assert!(matches!(rt.capture(), Err(AiError::CheckpointPoisoned)));
        assert_eq!(rt.drain_retired(), Err(AiError::CheckpointPoisoned));
        let mut app = nara_app::App::new();
        app.add_plugin(AiPlugin).unwrap();
        app.insert_resource(rt).unwrap();
        let _ = app.step_fixed(std::time::Duration::from_millis(16));
        let fault = app
            .world()
            .resource::<nara_app::RuntimeFaultReporter>()
            .fault()
            .unwrap();
        assert_eq!(fault.source(), "nara.ai.checkpoint.poisoned");
    }
}

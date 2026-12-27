use crate::*;
use krisix::prelude::*;
use nara_ecs::{Component, Resource};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

static NEXT_RUNTIME_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AiError {
    Core(KrisixError),
    Wire(WireError),
    #[cfg(feature = "htn")]
    Htn(krisix_htn::HtnError),
    #[cfg(feature = "spatial")]
    Spatial(krisix_spatial::SpatialError),
    #[cfg(feature = "crowd")]
    Crowd(krisix_crowd::prelude::CrowdError),
    UnknownAction(ActionId),
    InvalidTarget(ActionId),
    DebugSymbols,
    InvalidConfiguration,
    SnapshotPoolExhausted,
    EffectLedgerFull,
    FutureSettlement(Tick),
    InvalidSnapshot,
    Unpublished,
    StaleCallback,
    DuplicateAgent(AgentId),
}
impl std::fmt::Display for AiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AI {self:?}")
    }
}
impl std::error::Error for AiError {}
macro_rules! convert {
    ($t:ty,$v:ident) => {
        impl From<$t> for AiError {
            fn from(e: $t) -> Self {
                Self::$v(e)
            }
        }
    };
}
convert!(KrisixError, Core);
convert!(WireError, Wire);
#[cfg(feature = "htn")]
convert!(krisix_htn::HtnError, Htn);
#[cfg(feature = "spatial")]
convert!(krisix_spatial::SpatialError, Spatial);
#[cfg(feature = "crowd")]
convert!(krisix_crowd::prelude::CrowdError, Crowd);

#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct AiAgent {
    pub id: AgentId,
    pub phase: PhaseSlot,
    pub sleeping: Option<bool>,
    pub cadence: Option<u32>,
}
impl AiAgent {
    pub fn new(id: AgentId, phase: PhaseSlot) -> Self {
        Self {
            id,
            phase,
            sleeping: None,
            cadence: None,
        }
    }
}

/// Frozen host inputs. The host can replace this resource before AiSet on every replay.
#[derive(Resource, Default, Clone)]
pub struct AiReadView {
    pub inputs: BTreeMap<(AgentId, TargetKey, InputKey), NormalizedScore>,
    pub probes: BTreeMap<(AgentId, TargetKey, ProbeKind), ProbeResult>,
    pub positions: BTreeMap<TargetKey, [f32; 3]>,
    candidates: BTreeMap<(AgentId, ActionId), Vec<Candidate>>,
    #[cfg(feature = "spatial")]
    pub cells: BTreeMap<AgentId, CellKey>,
    #[cfg(feature = "spatial")]
    pub queries: BTreeMap<AgentId, krisix_spatial::EqsQueryId>,
    #[cfg(feature = "spatial")]
    pub eqs_scores: BTreeMap<(AgentId, TargetKey), UtilityValue>,
    #[cfg(feature = "crowd")]
    pub unit_inputs: BTreeMap<(krisix_crowd::prelude::CrowdUnitId, InputKey), NormalizedScore>,
}
impl AiReadView {
    /// Stable target coordinates for the observation projection.
    pub fn set_position(&mut self, target: TargetKey, position: nara_core::Vec3) {
        self.positions.insert(target, position.to_array());
    }
    pub fn set_candidates(
        &mut self,
        agent: AgentId,
        action: ActionId,
        targets: impl IntoIterator<Item = TargetKey>,
    ) {
        let mut rows: Vec<_> = targets
            .into_iter()
            .map(|target| Candidate { target })
            .collect();
        rows.sort_unstable_by_key(|r| r.target);
        rows.dedup();
        self.candidates.insert((agent, action), rows);
    }
}
impl WorldView for AiReadView {
    fn read_input(
        &self,
        a: AgentId,
        t: TargetKey,
        k: InputKey,
    ) -> Result<NormalizedScore, KrisixError> {
        self.inputs
            .get(&(a, t, k))
            .copied()
            .ok_or(KrisixError::InvalidInput)
    }
    fn spatial_probe(&self, p: SpatialProbe) -> ProbeResult {
        self.probes
            .get(&(p.agent, p.target, p.kind))
            .copied()
            .unwrap_or(ProbeResult::Unavailable)
    }
    fn gather_candidates(&self, a: AgentId, k: ActionId) -> CandidateBatch<'_> {
        CandidateBatch(self.candidates.get(&(a, k)).map_or(&[], Vec::as_slice))
    }
}
/// A projection is completed before parallel evaluation begins.
pub trait AiWorldView {
    fn read_view(&self) -> &AiReadView;
}
impl AiWorldView for AiReadView {
    fn read_view(&self) -> &Self {
        self
    }
}

pub struct DecisionTrace {
    pub brain_hash: [u8; 32],
    limit: usize,
    events: VecDeque<TraceEvent>,
}
impl DecisionTrace {
    pub fn events(&self) -> impl ExactSizeIterator<Item = &TraceEvent> {
        self.events.iter()
    }
    pub fn set_capacity(&mut self, n: usize) {
        self.limit = n;
        self.events = VecDeque::with_capacity(n);
    }
    pub(crate) fn clear(&mut self) {
        self.events.clear()
    }
}
impl TraceSink for DecisionTrace {
    fn is_enabled(&self) -> bool {
        self.limit > 0
    }
    fn record(&mut self, event: TraceEvent) {
        if self.is_enabled() {
            if self.events.len() == self.limit {
                self.events.pop_front();
            }
            self.events.push_back(event);
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AiCallback {
    pub key: FeedbackKey,
    pub host_branch_epoch: u64,
    pub instance_id: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AiEffect {
    pub tick: Tick,
    pub slot: IntentSlot,
    pub delivery: EffectDelivery,
}
#[derive(Default)]
pub(crate) struct Delivery {
    pub epoch: u64,
    pub registered: BTreeSet<FeedbackKey>,
    pub deferred: VecDeque<AiEffect>,
    ledger: BTreeSet<(EffectId, Tick)>,
    pub(crate) ledger_limit: usize,
    ready: Vec<AiEffect>,
    pub settled_watermark: Option<Tick>,
}
// Delivery history and callback registrations are branch-external host state.
// Only unsettled edges follow the authoritative rollback timeline.
#[derive(Default)]
struct PendingDelivery {
    registered: BTreeSet<FeedbackKey>,
    ready: Vec<AiEffect>,
    deferred: Vec<AiEffect>,
    edges: BTreeSet<(EffectId, Tick)>,
}
impl Delivery {
    fn preflight_edges(
        &self,
        tick: Tick,
        k: &Kernel<'_, '_>,
        prepared: &PreparedCommit,
    ) -> Result<(), AiError> {
        if self.settled_watermark.is_some_and(|w| tick <= w) {
            return Ok(());
        }
        let available = self.ledger_limit - self.ledger.len();
        let verdicts = k.prepared_verdicts(prepared)?;
        if verdicts.len() <= available {
            return Ok(());
        }
        let mut needed = 0;
        for v in verdicts {
            if !v.accepted
                || v.is_same_pair_renewal
                || !k
                    .brain()
                    .action(v.action)
                    .is_some_and(|a| a.delivery == ActionDeliveryPolicy::DeduplicatedEdge)
            {
                continue;
            }
            // One action belongs to one channel, so its Enter ordinal is zero.
            // Scope transitions are unpublished. Reserve a full entry for those.
            let (scope, activation) = k
                .agent_scope(v.agent)
                .ok_or(AiError::InvalidConfiguration)?;
            if v.feedback_key
                .is_some_and(|key| key.activation == activation)
                && self.ledger.contains(&(
                    EffectId::from_edge(tick, v.agent, scope, v.action, v.target, 0),
                    tick,
                ))
            {
                continue;
            }
            needed += 1;
            if needed > available {
                return Err(AiError::EffectLedgerFull);
            }
        }
        Ok(())
    }
    fn prepare_route(&self, tick: Tick, k: &Kernel<'_, '_>) -> Result<PendingDelivery, AiError> {
        let mut next = PendingDelivery::default();
        for &slot in k.committed_slots() {
            next.registered.insert(slot.key);
            if k.brain()
                .action(slot.action)
                .is_some_and(|a| a.delivery == ActionDeliveryPolicy::Continuous)
            {
                next.ready.push(AiEffect {
                    tick,
                    slot,
                    delivery: EffectDelivery::Continuous,
                });
            }
        }
        for &event in k.committed_events() {
            if let IntentEvent::Enter(slot, delivery) = event {
                let effect = AiEffect {
                    tick,
                    slot,
                    delivery,
                };
                match delivery {
                    EffectDelivery::Continuous => {}
                    EffectDelivery::DeferredUntilSettlement => {
                        if self.settled_watermark.is_none_or(|w| tick > w) {
                            next.deferred.push(effect);
                        }
                    }
                    EffectDelivery::DeduplicatedEdge { effect_id } => {
                        let key = (effect_id, tick);
                        if self.settled_watermark.is_none_or(|w| tick > w)
                            && !self.ledger.contains(&key)
                            && next.edges.insert(key)
                        {
                            if self.ledger.len() + next.edges.len() > self.ledger_limit {
                                return Err(AiError::EffectLedgerFull);
                            }

                            next.ready.push(effect);
                        }
                    }
                }
            }
        }
        Ok(next)
    }
    fn commit_route(&mut self, next: PendingDelivery) {
        self.ready = next.ready;
        self.registered = next.registered;
        self.deferred.extend(next.deferred);
        self.ledger.extend(next.edges);
    }
    pub(crate) fn retire(&mut self, epoch: u64) {
        self.epoch = epoch;
        self.registered.clear();
        self.ready.clear();
    }
}
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct AiWatermarks {
    pub feedback: usize,
    pub events: usize,
    pub invalidations: usize,
    pub mandatory: usize,
    pub proposals: usize,
}
#[derive(Default, Resource)]
pub struct AiInputs {
    pub events: Vec<AgentEvent>,
    pub feedback: Vec<(AiCallback, TaskStatus)>,
    pub invalidations: Vec<AgentInvalidation>,
}

#[derive(Resource)]
pub struct AiRuntime {
    pub(crate) instance_id: u64,
    pub(crate) brain: Arc<CompiledBrain<'static>>,
    pub(crate) kernel: Kernel<'static, 'static>,
    batches: Vec<BatchOutput<'static>>,
    pub trace: DecisionTrace,
    pub(crate) optional_budget: u32,
    pub(crate) delivery: Delivery,
    pub(crate) pool: checkpoint::Pool,
    pub(crate) published: Option<Arc<AiSnapshotLease>>,
    pub(crate) fault: Option<AiError>,
    pub(crate) generation: u64,
    #[cfg(feature = "debug-draw")]
    pub(crate) overlay: nara_render_frame::AiOverlaySnapshot,
    #[cfg(feature = "debug-draw")]
    overlay_plane: nara_render_frame::AiOverlayPlane,
    #[cfg(feature = "htn")]
    pub(crate) planners: planning::Planners,
    #[cfg(feature = "spatial")]
    pub(crate) spatial: Option<SpatialAiWorld>,
    #[cfg(feature = "crowd")]
    pub(crate) crowd: Option<CrowdAiWorld>,
}
impl AiInputs {
    /// Validate the registration before enqueueing an asynchronous callback.
    /// Admission rechecks the branch in case a restore intervened.
    pub fn push_feedback(
        &mut self,
        rt: &AiRuntime,
        token: AiCallback,
        status: TaskStatus,
    ) -> Result<(), AiError> {
        if rt.callback(token.key) != Some(token) {
            return Err(AiError::StaleCallback);
        }
        self.feedback.push((token, status));
        Ok(())
    }
}
impl AiRuntime {
    pub fn new(
        brain: Arc<CompiledBrain<'static>>,
        config: KernelConfig,
        workers: usize,
        snapshot_capacity: usize,
    ) -> Result<Self, AiError> {
        let _fp = DeterministicFpGuard::enter();
        if workers == 0 || snapshot_capacity < 2 {
            return Err(AiError::InvalidConfiguration);
        }
        let kernel = Kernel::new_shared(brain.clone(), config)?;
        let batches = (0..workers)
            .map(|_| kernel.alloc_batch_output(true))
            .collect();
        let trace = DecisionTrace {
            brain_hash: brain.hash(),
            limit: 0,
            events: VecDeque::new(),
        };
        let mut rt = Self {
            instance_id: NEXT_RUNTIME_INSTANCE_ID
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .map_err(|_| AiError::InvalidConfiguration)?,
            brain,
            kernel,
            batches,
            trace,
            optional_budget: u32::MAX,
            delivery: Delivery {
                ledger_limit: 65_536,
                ..Default::default()
            },
            pool: checkpoint::Pool::new(snapshot_capacity),
            published: None,
            fault: None,
            generation: 0,
            #[cfg(feature = "debug-draw")]
            overlay: Default::default(),
            #[cfg(feature = "debug-draw")]
            overlay_plane: Default::default(),
            #[cfg(feature = "htn")]
            planners: Default::default(),
            #[cfg(feature = "spatial")]
            spatial: None,
            #[cfg(feature = "crowd")]
            crowd: None,
        };
        rt.capture()?;
        Ok(rt)
    }

    pub const fn instance_id(&self) -> u64 {
        self.instance_id
    }
    #[cfg(feature = "debug-draw")]
    pub fn set_overlay_plane(&mut self, plane: nara_render_frame::AiOverlayPlane) {
        self.overlay_plane = plane;
    }
    #[cfg(feature = "debug-draw")]
    pub const fn overlay_plane(&self) -> nara_render_frame::AiOverlayPlane {
        self.overlay_plane
    }
    pub fn set_optional_budget(&mut self, budget: u32) {
        self.optional_budget = budget;
        self.published = None;
    }
    pub fn kernel(&self) -> &Kernel<'static, 'static> {
        &self.kernel
    }
    pub fn fault(&self) -> Option<&AiError> {
        self.fault.as_ref()
    }
    pub fn host_branch_epoch(&self) -> u64 {
        self.delivery.epoch
    }
    /// Issue a new host token for an execution restored without its old callbacks.
    pub fn register_callback(&mut self, key: FeedbackKey) -> Result<AiCallback, AiError> {
        let active = self
            .kernel
            .active_execution(key.agent, key.channel)
            .ok_or(AiError::StaleCallback)?;
        if active.activation_id != key.activation || active.execution_id != key.execution {
            return Err(AiError::StaleCallback);
        }
        self.delivery.registered.insert(key);
        Ok(AiCallback {
            key,
            host_branch_epoch: self.delivery.epoch,
            instance_id: self.instance_id,
        })
    }
    pub fn callback(&self, key: FeedbackKey) -> Option<AiCallback> {
        self.delivery
            .registered
            .contains(&key)
            .then_some(AiCallback {
                key,
                host_branch_epoch: self.delivery.epoch,
                instance_id: self.instance_id,
            })
    }
    /// Host delivery only. Replayable gameplay reads the kernel's committed slots
    /// and events before deduplication. Budget the ledger for the entire unsettled
    /// window including discarded branches. Restore and retry after settlement on overflow.
    pub fn effects(&self) -> &[AiEffect] {
        &self.delivery.ready
    }
    pub(crate) fn clear_ready_effects(&mut self) {
        self.delivery.ready.clear();
    }
    /// Peak Reelback slots plus caller-budgeted live, settlement and export pins.
    pub const fn recommended_snapshot_pool_capacity(
        snapshot_capacity: usize,
        max_prediction: usize,
        headroom: usize,
    ) -> usize {
        snapshot_capacity
            .saturating_add(2)
            .saturating_add(max_prediction)
            .saturating_add(headroom)
    }
    /// Atomically publish a settled branch. Call again after restoring an anchor,
    /// even at an unchanged horizon. Only the authoritative delivery owner may drain.
    pub fn settle_and_publish(&mut self, tick: Tick) -> Result<Vec<AiEffect>, AiError> {
        let _fp = DeterministicFpGuard::enter();
        if let Some(e) = &self.fault {
            return Err(e.clone());
        }
        let previous = self.delivery.settled_watermark;
        if previous.is_none_or(|w| tick > w) && tick >= self.kernel.min_next_tick() {
            return Err(AiError::FutureSettlement(tick));
        }
        let horizon = previous.map_or(tick, |w| w.max(tick));
        let mut host = checkpoint::HostState::capture(self);
        let count = host.deferred.partition_point(|e| e.tick <= horizon);
        let effects = host
            .deferred
            .drain(..count)
            .filter(|e| previous.is_none_or(|w| e.tick > w))
            .collect();
        let ledger = self
            .delivery
            .ledger
            .iter()
            .copied()
            .filter(|&(_, t)| t > horizon)
            .collect();
        let remaining = host.deferred.clone();
        let lease = self.build_lease(host)?;
        self.delivery.settled_watermark = Some(horizon);
        self.delivery.ledger = ledger;
        self.delivery.deferred = remaining;
        self.publish_lease(lease);
        Ok(effects)
    }
    /// Drain settled edges in tick order. The host must keep rollback above its
    /// irreversible settlement boundary and recapture after draining.
    pub fn settle(&mut self, settled_tick: Tick) -> Vec<AiEffect> {
        let previous = self.delivery.settled_watermark;
        if previous.is_none_or(|old| old < settled_tick) {
            self.delivery.settled_watermark = Some(settled_tick);
        }
        self.delivery
            .ledger
            .retain(|&(_, tick)| tick > settled_tick);
        // Restored anchors retain their exact branch bytes and digest. Only drain
        // the prefix once, suppressing effects already settled on another branch.
        let n = self
            .delivery
            .deferred
            .partition_point(|e| e.tick <= settled_tick);
        if n != 0 {
            self.published = None;
        }
        self.delivery
            .deferred
            .drain(..n)
            .filter(|e| previous.is_none_or(|w| e.tick > w))
            .collect()
    }
    pub fn watermarks(&self) -> AiWatermarks {
        let k = &self.kernel;
        AiWatermarks {
            feedback: k.pending_feedback_len(),
            events: k.pending_events_len(),
            invalidations: k.pending_invalidations_len(),
            mandatory: k.pending_extension_mandatory_len(),
            proposals: k.pending_external_proposals_len(),
        }
    }
    pub fn despawn_agent(&mut self, id: AgentId) -> Result<(), AiError> {
        let _fp = DeterministicFpGuard::enter();
        self.kernel.despawn_agent(id)?;
        self.published = None;
        self.delivery.registered.retain(|key| key.agent != id);
        #[cfg(feature = "htn")]
        self.planners.live.remove(&id);
        #[cfg(feature = "spatial")]
        if let Some(s) = &mut self.spatial {
            s.eqs.cancel_agent_queries(id);
        }
        Ok(())
    }
    pub fn sync_agents(
        &mut self,
        agents: impl IntoIterator<Item = AiAgent>,
    ) -> Result<(), AiError> {
        let _fp = DeterministicFpGuard::enter();
        let mut sorted = BTreeMap::new();
        for a in agents {
            if sorted.insert(a.id, a).is_some() {
                return Err(AiError::DuplicateAgent(a.id));
            }
            if a.cadence == Some(0) {
                return Err(AiError::InvalidConfiguration);
            }
        }
        if sorted.len() > self.kernel.config().max_agents {
            return Err(KrisixError::CapacityExceeded.into());
        }
        if sorted.values().any(|a| {
            self.kernel
                .agent_phase_slot(a.id)
                .is_some_and(|phase| phase != a.phase)
        }) {
            return Err(AiError::InvalidConfiguration);
        }
        let mut removed: Vec<_> = self
            .kernel
            .live_agent_ids()
            .filter(|id| !sorted.contains_key(id))
            .collect();
        removed.sort_unstable();
        for id in removed {
            self.despawn_agent(id)?;
        }
        self.published = None;
        for (id, a) in sorted {
            if !self.kernel.contains_agent(id) {
                self.kernel.spawn_agent(id, a.phase)?;
            }
            let sleep = a.sleeping.unwrap_or(false);
            let period = a.cadence.unwrap_or(self.brain.default_cadence_period());
            if self.kernel.is_agent_sleeping(id) != Some(sleep) {
                self.kernel.set_agent_sleep(id, sleep)?;
            }
            if self.kernel.agent_cadence_period(id) != Some(period) {
                self.kernel.set_agent_cadence(id, period)?;
            }
        }
        Ok(())
    }
    fn admit(&mut self, inputs: &mut AiInputs) -> Result<(), AiError> {
        inputs.events.sort_by_key(|e| (e.agent, e.event_code));
        inputs.feedback.sort_by_key(|(c, s)| (c.key, *s as u8));
        inputs.invalidations.sort_by_key(|i| (i.agent, i.channel));
        fn push<T: Copy>(
            q: &mut Vec<T>,
            mut f: impl FnMut(T) -> Result<(), KrisixError>,
        ) -> Result<(), KrisixError> {
            let mut count = 0;
            let result = q.iter().try_for_each(|&item| {
                f(item)?;
                count += 1;
                Ok(())
            });
            q.drain(..count);
            result
        }
        push(&mut inputs.events, |e| self.kernel.push_event(e))?;
        push(&mut inputs.feedback, |(cb, status)| {
            self.kernel.push_feedback(ActionFeedback {
                key: cb.key,
                status,
            })
        })?;
        push(&mut inputs.invalidations, |v| {
            self.kernel.push_invalidation(v)
        })?;
        Ok(())
    }
    /// Run one fixed transition. Failed mandatory admission retains the accepted
    /// prefix in Core and the rejected tail in inputs. Restore a clean anchor
    /// before replaying the original input log after an interrupted transition.
    pub fn step(
        &mut self,
        tick: Tick,
        world: &impl AiWorldView,
        inputs: &mut AiInputs,
    ) -> Result<AiObserveSnapshotSource, AiError> {
        if let Some(e) = &self.fault {
            return Err(e.clone());
        }
        let _fp = DeterministicFpGuard::enter();
        let view = world.read_view();
        // Preflight failures leave the simulation retryable at the same boundary.
        self.reserve_snapshot()?;
        if inputs.feedback.iter().any(|(cb, _)| {
            cb.instance_id != self.instance_id
                || cb.host_branch_epoch != self.delivery.epoch
                || self.callback(cb.key) != Some(*cb)
        }) {
            return Err(AiError::StaleCallback);
        }
        let result = self.advance(tick, view, inputs);
        if let Err(e) = &result {
            self.fault = Some(e.clone());
        }
        result
    }
    fn advance(
        &mut self,
        tick: Tick,
        view: &AiReadView,
        inputs: &mut AiInputs,
    ) -> Result<AiObserveSnapshotSource, AiError> {
        self.admit(inputs)?;
        #[cfg(feature = "spatial")]
        if let Some(s) = &mut self.spatial {
            s.advance(tick, view, &mut self.kernel)?;
        }
        #[cfg(feature = "htn")]
        let submitted = self.planners.submit(tick, &mut self.kernel)?;
        let k = &mut self.kernel;
        let plan = k.plan_tick(view, tick, self.optional_budget, &mut self.trace, None)?;
        let trace = self.trace.is_enabled();
        let count = self.batches.len();
        let shared = &*k;
        let results = nara_app::tasks::compute_pool().scope(|scope| {
            for (w, batch) in self.batches.iter_mut().enumerate() {
                let plan = &plan;
                scope.spawn(async move {
                    let _fp = DeterministicFpGuard::enter();
                    batch.clear(trace);
                    shared.run_batch(
                        plan,
                        plan.worker_range(w, count),
                        view,
                        SimdMode::Auto,
                        ScoringMode::Pruned,
                        batch,
                    )
                });
            }
        });
        for r in results {
            r?;
        }
        let prepared = k.prepare_commit(&plan, &self.batches)?;
        self.delivery.preflight_edges(tick, k, &prepared)?;
        #[cfg(feature = "crowd")]
        let orders = self
            .crowd
            .as_ref()
            .map(|c| c.prepare_orders(k, &prepared))
            .transpose()?;
        #[cfg(feature = "htn")]
        let joint = self.planners.prepare(tick, k, &prepared, &submitted)?;
        #[cfg(feature = "crowd")]
        if let Some(c) = &mut self.crowd {
            c.run(tick, view)?;
        }
        k.publish_commit(prepared, &self.batches, &mut self.trace, None);
        #[cfg(feature = "htn")]
        self.planners.publish(joint);
        #[cfg(feature = "crowd")]
        if let (Some(c), Some(orders)) = (&mut self.crowd, orders) {
            c.publish_orders(orders)?;
        }
        let routed = self.delivery.prepare_route(tick, k)?;
        #[cfg(feature = "spatial")]
        if let Some(s) = &mut self.spatial {
            s.stage(tick)?;
        }
        let digest = self.capture_with_edges(&routed.deferred)?.digest;
        self.delivery.commit_route(routed);
        // Preserve actual paired utility for evaluated winners. Renewals without a
        // fresh proposal do not have a sample this tick.
        let proposals = self.batches.iter().flat_map(|batch| batch.proposals());
        #[cfg(feature = "htn")]
        let proposals = proposals.chain(submitted.values());
        let mut scores = BTreeMap::new();
        for p in proposals {
            let score = scores
                .entry((p.agent, p.action, p.target))
                .or_insert(p.utility);
            *score = (*score).max(p.utility);
        }
        let mut rows = BTreeMap::<u64, AiAgentObservation>::new();
        for id in self.kernel.live_agent_ids() {
            let row = AiAgentObservation {
                #[cfg(feature = "htn")]
                htn: self.planners.live.get(&id).map(|p| AiHtnEntry {
                    task_id: p.current_step().map(|s| s.task.0.into()),
                    remaining_steps: p.active_plan_remaining().len() as u32,
                    expansions: p.expansions_used(),
                }),
                #[cfg(feature = "spatial")]
                spatial: self.spatial.as_ref().and_then(|s| s.observe(id, view)),
                ..Default::default()
            };
            rows.insert(id.0, row);
        }
        for slot in self.kernel.committed_slots() {
            let row = rows.entry(slot.key.agent.0).or_default();
            row.decisions.push(AiDecisionEntry {
                channel: slot.key.channel.0,
                brain_hash: self.brain.hash(),
                action_id: Some(slot.action.0),
                target_entity: match slot.target {
                    TargetKey::Entity(id) => Some(id),
                    _ => None,
                },
                score: scores
                    .get(&(slot.key.agent, slot.action, slot.target))
                    .map(|s| s.get()),
            });
        }
        for row in rows.values_mut() {
            if row.decisions.is_empty() {
                row.decisions.push(AiDecisionEntry {
                    channel: 0,
                    brain_hash: self.brain.hash(),
                    ..Default::default()
                });
            }
        }
        #[cfg(not(feature = "crowd"))]
        let crowd_units = BTreeMap::new();
        #[cfg(feature = "crowd")]
        let mut crowd_units = BTreeMap::<u64, AiCrowdEntry>::new();
        #[cfg(feature = "crowd")]
        if let Some(c) = &self.crowd {
            for (id, m) in c.kinematics().iter() {
                crowd_units.insert(
                    id.0,
                    AiCrowdEntry {
                        position: m.position,
                        velocity: m.velocity,
                        neighbors: None,
                    },
                );
            }
        }
        #[cfg(feature = "debug-draw")]
        {
            self.overlay = overlay::project(self, view, tick.0, digest);
        }
        Ok(AiObserveSnapshotSource::new(
            tick.0,
            digest,
            rows,
            crowd_units,
        ))
    }
}

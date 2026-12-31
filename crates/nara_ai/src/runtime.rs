use crate::*;
use krisix::prelude::*;
use nara_core::diagnostics::BoundedHistory;
use nara_ecs::{Component, Resource};
use std::{
    collections::{BTreeMap, BTreeSet},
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
    WorkerPanicked,
    SnapshotPoolExhausted,
    /// Settle the retained prefix before retrying this tick.
    DeferredCapacity,
    FutureSettlement(Tick),
    InvalidSnapshot,
    Unpublished,
    StaleCallback,
    DuplicateAgent(AgentId),
}
// Catch inside each scoped future so even the single-thread executor observes completion.
pub(crate) fn run_workers<B: Send>(
    batches: &mut [B],
    run: impl Fn(usize, &mut B) -> Result<(), AiError> + Sync,
) -> Result<(), AiError> {
    let results = nara_app::tasks::compute_pool().scope(|scope| {
        for (index, batch) in batches.iter_mut().enumerate() {
            let run = &run;
            scope.spawn(async move {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _fp = DeterministicFpGuard::enter();
                    run(index, batch)
                }))
                .unwrap_or(Err(AiError::WorkerPanicked))
            });
        }
    });
    // All jobs have joined. A panic invalidates the batch even if an earlier
    // worker reported a recoverable error. Otherwise preserve submission order.
    if results.contains(&Err(AiError::WorkerPanicked)) {
        return Err(AiError::WorkerPanicked);
    }
    results.into_iter().collect()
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
    events: BoundedHistory<TraceEvent>,
    stages: Vec<StageDigestEntry>,
}
impl DecisionTrace {
    /// Native stage digests for the most recent traced kernel commit.
    pub fn stage_digests(&self) -> &[StageDigestEntry] {
        &self.stages
    }
    pub fn events(&self) -> impl ExactSizeIterator<Item = &TraceEvent> {
        self.events.iter()
    }
    /// A nonzero event capacity also enables per-stage digest collection.
    pub fn set_capacity(&mut self, n: usize) {
        self.limit = n;
        self.events = BoundedHistory::new(n);
        self.stages.clear();
    }
    pub(crate) fn clear(&mut self) {
        self.events.clear();
        self.stages.clear();
    }
}
impl TraceSink for DecisionTrace {
    fn is_enabled(&self) -> bool {
        self.limit > 0
    }
    fn record(&mut self, event: TraceEvent) {
        if self.is_enabled() {
            self.events.push(event);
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
    pub deferred: checkpoint::Deferred,
    ledger: BTreeSet<(EffectId, Tick)>,
    pub(crate) ledger_limit: usize,
    ledger_pressure_events: u64,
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
    pressure_events: u64,
}
impl Delivery {
    #[cfg(all(test, feature = "crowd"))]
    pub(crate) fn ledger(&self) -> &BTreeSet<(EffectId, Tick)> {
        &self.ledger
    }

    // Prune on every watermark advance, so routing never scans the ledger or
    // evicts an unsettled edge that may still be replayed on another branch.
    fn settle_through(&mut self, tick: Tick) {
        if self.settled_watermark.is_none_or(|old| tick > old) {
            self.ledger.retain(|&(_, t)| t > tick);
            self.settled_watermark = Some(tick);
        }
    }
    fn prepare_route(&self, tick: Tick, k: &Kernel<'_, '_>) -> PendingDelivery {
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
        if self.settled_watermark.is_some_and(|w| tick <= w) {
            return next;
        }
        let available = self.ledger_limit.saturating_sub(self.ledger.len());
        for &event in k.committed_events() {
            let IntentEvent::Enter(slot, delivery) = event else {
                continue;
            };
            let effect = AiEffect {
                tick,
                slot,
                delivery,
            };
            match delivery {
                EffectDelivery::Continuous => {}
                EffectDelivery::DeferredUntilSettlement => next.deferred.push(effect),
                EffectDelivery::DeduplicatedEdge { effect_id } => {
                    let key = (effect_id, tick);
                    if self.ledger.contains(&key) || next.edges.contains(&key) {
                        continue;
                    }
                    // Admit in commit order. Never present an edge we cannot deduplicate.
                    if next.edges.len() == available {
                        next.pressure_events = next.pressure_events.saturating_add(1);
                        continue;
                    }
                    next.edges.insert(key);
                    next.ready.push(effect);
                }
            }
        }
        next
    }
    fn commit_route(&mut self, next: PendingDelivery) {
        self.ready = next.ready;
        self.registered = next.registered;

        self.ledger.extend(next.edges);
        self.ledger_pressure_events = self
            .ledger_pressure_events
            .saturating_add(next.pressure_events);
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
    deferred_channels: usize,
    deferred_limit: usize,
    #[cfg(test)]
    pub(crate) panic_worker: Option<usize>,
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
        Self::with_deferred_limit(
            brain,
            config,
            workers,
            snapshot_capacity,
            Self::MAX_DEFERRED_EFFECTS,
        )
    }
    /// Set a host-side settlement queue budget that can admit at least one full tick.
    pub fn with_deferred_limit(
        brain: Arc<CompiledBrain<'static>>,
        config: KernelConfig,
        workers: usize,
        snapshot_capacity: usize,
        deferred_limit: usize,
    ) -> Result<Self, AiError> {
        let _fp = DeterministicFpGuard::enter();
        if workers == 0 || snapshot_capacity < 2 {
            return Err(AiError::InvalidConfiguration);
        }
        let deferred_channels = brain
            .actions()
            .iter()
            .filter(|a| a.delivery == ActionDeliveryPolicy::DeferredUntilSettlement)
            .fold(0u32, |mask, a| mask | (1 << a.channel.0))
            .count_ones() as usize;
        if deferred_limit > Self::MAX_DEFERRED_EFFECTS
            || config.max_agents.saturating_mul(deferred_channels) > deferred_limit
        {
            return Err(AiError::InvalidConfiguration);
        }
        let kernel = Kernel::new_shared(brain.clone(), config)?;
        let batches = (0..workers)
            .map(|_| kernel.alloc_batch_output(true))
            .collect();
        let trace = DecisionTrace {
            brain_hash: brain.hash(),
            limit: 0,
            events: BoundedHistory::new(0),
            stages: Vec::new(),
        };
        let mut rt = Self {
            instance_id: NEXT_RUNTIME_INSTANCE_ID
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .map_err(|_| AiError::InvalidConfiguration)?,
            brain,
            kernel,
            #[cfg(test)]
            panic_worker: None,
            batches,
            deferred_channels,
            deferred_limit,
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
    /// window including discarded branches. When full, new deduplicated edges
    /// are skipped locally until settlement frees space.
    pub fn effects(&self) -> &[AiEffect] {
        &self.delivery.ready
    }
    /// Local edge delivery attempts suppressed by capacity, including retries.
    /// This saturating counter survives rollback and is excluded from both digests.
    pub fn ledger_pressure_events(&self) -> u64 {
        self.delivery.ledger_pressure_events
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

        let effects = host
            .deferred
            .drain(horizon)
            .into_iter()
            .filter(|e| previous.is_none_or(|w| e.tick > w))
            .collect();
        let remaining = host.deferred.clone();
        let lease = self.build_lease(host)?;
        self.delivery.settle_through(horizon);
        self.delivery.deferred = remaining;
        self.publish_lease(lease);
        Ok(effects)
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
        inputs
            .events
            .sort_unstable_by_key(|e| (e.agent, e.event_code));
        inputs
            .feedback
            .sort_unstable_by_key(|(c, s)| (c.key, *s as u8));
        inputs
            .invalidations
            .sort_unstable_by_key(|i| (i.agent, i.channel));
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
    /// Backpressure is host-local. Settle older ticks before resuming admission.
    pub const MAX_DEFERRED_EFFECTS: usize = checkpoint::Deferred::LIMIT;
    pub fn pending_deferred_effects(&self) -> usize {
        self.delivery.deferred.len()
    }
    pub(crate) fn htn_identity(&self) -> Option<[u8; 32]> {
        #[cfg(feature = "htn")]
        {
            self.planners.identity()
        }
        #[cfg(not(feature = "htn"))]
        {
            None
        }
    }
    pub(crate) fn check_deferred(&self, count: usize) -> Result<(), AiError> {
        if count.saturating_add(self.reserved_deferred())
            > self.deferred_limit.min(checkpoint::Deferred::LIMIT)
        {
            return Err(AiError::DeferredCapacity);
        }
        Ok(())
    }
    pub(crate) fn check_delivery(&self, agents: usize) -> Result<(), AiError> {
        self.check_deferred(
            self.pending_deferred_effects()
                .saturating_add(agents.saturating_mul(self.deferred_channels)),
        )
    }
    pub(crate) fn admit_step(
        &self,
        reporter: &nara_app::RuntimeFaultReporter,
    ) -> Result<(), AiError> {
        let deferred = self
            .kernel
            .config()
            .max_agents
            .saturating_mul(self.deferred_channels);
        if self.pending_deferred_effects().saturating_add(deferred) > self.deferred_limit {
            return Err(AiError::DeferredCapacity);
        }
        self.admit_fixed(reporter, deferred)
    }
    pub(crate) fn reserve_step(&mut self, agents: usize) -> Result<AiSnapshotLease, AiError> {
        if let Some(e) = &self.fault {
            return Err(e.clone());
        }
        let reserved = self
            .check_step(agents)
            .and_then(|permit| self.materialize_slot(permit));
        // Presentation output belongs only to the last attempted delivery.
        self.clear_ready_effects();
        reserved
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
        let _fp = DeterministicFpGuard::enter();
        let live = self.kernel.live_agent_ids().len();
        let reserved = self.reserve_step(live)?;
        self.step_reserved(reserved, tick, world.read_view(), inputs)
    }
    pub(crate) fn step_reserved(
        &mut self,
        reserved: AiSnapshotLease,
        tick: Tick,
        view: &AiReadView,
        inputs: &mut AiInputs,
    ) -> Result<AiObserveSnapshotSource, AiError> {
        if inputs.feedback.iter().any(|(cb, _)| {
            cb.instance_id != self.instance_id
                || cb.host_branch_epoch != self.delivery.epoch
                || self.callback(cb.key) != Some(*cb)
        }) {
            return Err(AiError::StaleCallback);
        }
        let result = self.advance(reserved, tick, view, inputs);
        if let Err(e) = &result {
            self.clear_ready_effects();
            self.fault = Some(e.clone());
        }
        result
    }
    fn advance(
        &mut self,
        reserved: AiSnapshotLease,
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
        let trace = self.trace.is_enabled();
        let mut stages;
        let mut digests = if trace {
            stages = [StageDigestEntry {
                step_index: 0,
                stage_id: StageId::FreezeValidate,
                digest: [0; 32],
            }; StageDigestBuffer::STAGES_PER_TICK];
            Some(StageDigestBuffer::new(&mut stages))
        } else {
            None
        };
        let plan = k.plan_tick(view, tick, self.optional_budget, trace)?;
        let count = self.batches.len();
        let shared = &*k;
        crate::runtime::run_workers(&mut self.batches, |w, batch| {
            #[cfg(test)]
            assert_ne!(self.panic_worker, Some(w), "injected worker failure");
            batch.clear(trace);
            shared.run_batch(
                &plan,
                plan.worker_range(w, count),
                view,
                SimdMode::Auto,
                ScoringMode::Pruned,
                batch,
            )?;
            Ok(())
        })?;
        let prepared = k.prepare_commit(&plan, &self.batches)?;
        // Arbitration covers both worker and HTN proposals. Retained channels
        // without a fresh winner have no utility sample for this tick.
        let scores: BTreeMap<_, _> = k
            .prepared_verdicts(&prepared)?
            .filter(|v| v.is_accepted())
            .map(|v| ((v.agent, v.channel), v.utility.get()))
            .collect();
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
        k.publish_commit(prepared, &mut self.trace, digests.as_mut());
        if let Some(digests) = digests {
            self.trace.stages.clear();
            self.trace.stages.extend_from_slice(digests.as_slice());
        }
        #[cfg(feature = "htn")]
        self.planners.publish(joint);
        #[cfg(feature = "crowd")]
        if let (Some(c), Some(orders)) = (&mut self.crowd, orders) {
            c.publish_orders(orders)?;
        }
        let routed = self.delivery.prepare_route(tick, k);
        #[cfg(feature = "spatial")]
        if let Some(s) = &mut self.spatial {
            s.stage(tick)?;
        }
        let digest = self.capture_with_edges(reserved, &routed.deferred)?.digest;
        self.delivery.commit_route(routed);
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
                score: scores.get(&(slot.key.agent, slot.key.channel)).copied(),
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
        Ok(
            AiObserveSnapshotSource::new(tick.0, digest, rows, crowd_units)
                .with_ledger_pressure(self.ledger_pressure_events()),
        )
    }
}

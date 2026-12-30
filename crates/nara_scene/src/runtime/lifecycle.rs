use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use nara_app::PluginId;
use nara_core::{AssetId, EntityUuid};
use nara_ecs::{Entity, Message, Resource, SystemSet, World};
use nara_scene_data::RegionId;

/// Plugin identifier for `ScenePlugin`.
pub const SCENE_PLUGIN_ID: PluginId = PluginId::new("nara.scene");

/// Advances scene preloads, activations, and unloads during `TaskUpdate`, including the service
/// poll in [`nara_app::App::step_fixed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct SceneUpdateSet;

/// An instance identifier scoped to the current world. Persist only the authored UUIDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(
    any(feature = "serde", feature = "postcard"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct SceneInstanceId(pub(crate) u64);

impl SceneInstanceId {
    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }

    /// Constructs a candidate instance ID to resolve in the receiving world.
    #[must_use]
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }
}

/// Shared per-tick work budget controlling off-world scene preparation and bounded entity
/// retirement across all pending requests in a single `update_scenes` tick.
#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq)]
pub struct SceneWorkBudget {
    /// Maximum component columns completed across all preparing scenes in one tick.
    pub max_decode_columns_per_step: usize,
    /// Maximum component rows decoded across all preparing scenes in one tick.
    pub max_decode_rows_per_step: usize,
    /// Maximum detached entities despawned across all retiring scenes in one tick.
    pub max_retire_entities_per_step: usize,
    /// Optional wall-clock soft cap per tick (ignored when `deterministic` is `true`).
    pub max_step_time: Option<Duration>,
    /// When `true`, advances strictly in sorted instance order by fixed work units and ignores
    /// wall-clock timing for deterministic simulation and tests.
    pub deterministic: bool,
}

impl Default for SceneWorkBudget {
    fn default() -> Self {
        Self {
            max_decode_columns_per_step: 64,
            max_decode_rows_per_step: 8_192,
            max_retire_entities_per_step: 8_192,
            max_step_time: None,
            deterministic: false,
        }
    }
}

impl SceneWorkBudget {
    /// Returns an unbounded deterministic budget used by synchronous scene activation paths.
    #[must_use]
    pub const fn unlimited() -> Self {
        Self {
            max_decode_columns_per_step: usize::MAX,
            max_decode_rows_per_step: usize::MAX,
            max_retire_entities_per_step: usize::MAX,
            max_step_time: None,
            deterministic: true,
        }
    }

    /// Returns a strictly deterministic budget that ignores wall-clock time.
    #[must_use]
    pub const fn deterministic(
        max_decode_columns_per_step: usize,
        max_decode_rows_per_step: usize,
        max_retire_entities_per_step: usize,
    ) -> Self {
        Self {
            max_decode_columns_per_step,
            max_decode_rows_per_step,
            max_retire_entities_per_step,
            max_step_time: None,
            deterministic: true,
        }
    }
}

#[cfg(feature = "runtime")]
pub(crate) struct StepBudgetTracker {
    columns_remaining: usize,
    rows_remaining: usize,
    retire_remaining: usize,
    max_step_time: Option<Duration>,
    deterministic: bool,
    work_done: usize,
    #[cfg(not(target_arch = "wasm32"))]
    started: Option<std::time::Instant>,
}

#[cfg(feature = "runtime")]
impl StepBudgetTracker {
    pub(crate) fn from_budget(budget: SceneWorkBudget) -> Self {
        Self {
            columns_remaining: budget.max_decode_columns_per_step,
            rows_remaining: budget.max_decode_rows_per_step,
            retire_remaining: budget.max_retire_entities_per_step,
            max_step_time: if budget.deterministic {
                None
            } else {
                budget.max_step_time
            },
            deterministic: budget.deterministic,
            work_done: 0,
            #[cfg(not(target_arch = "wasm32"))]
            started: if !budget.deterministic && budget.max_step_time.is_some() {
                Some(std::time::Instant::now())
            } else {
                None
            },
        }
    }

    pub(crate) const fn unlimited() -> Self {
        Self {
            columns_remaining: usize::MAX,
            rows_remaining: usize::MAX,
            retire_remaining: usize::MAX,
            max_step_time: None,
            deterministic: true,
            work_done: 0,
            #[cfg(not(target_arch = "wasm32"))]
            started: None,
        }
    }

    pub(crate) const fn is_unlimited(&self) -> bool {
        self.retire_remaining == usize::MAX && self.max_step_time.is_none()
    }

    pub(crate) fn wall_time_exceeded(&self) -> bool {
        if self.deterministic {
            return false;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let (Some(limit), Some(started)) = (self.max_step_time, self.started) {
            return started.elapsed() >= limit;
        }
        let _ = self.max_step_time;
        false
    }

    pub(crate) fn time_exceeded(&self) -> bool {
        self.work_done > 0 && self.wall_time_exceeded()
    }

    pub(crate) fn has_decode_budget(&self) -> bool {
        self.columns_remaining > 0 && self.rows_remaining > 0 && !self.time_exceeded()
    }

    pub(crate) const fn columns_remaining(&self) -> usize {
        self.columns_remaining
    }

    pub(crate) const fn rows_remaining(&self) -> usize {
        self.rows_remaining
    }

    pub(crate) fn consume_decode(&mut self, columns: usize, rows: usize) {
        self.columns_remaining = self.columns_remaining.saturating_sub(columns);
        self.rows_remaining = self.rows_remaining.saturating_sub(rows);
        self.work_done = self.work_done.saturating_add(columns.saturating_add(rows));
    }

    pub(crate) fn retire_remaining(&self) -> usize {
        if self.time_exceeded() {
            0
        } else {
            self.retire_remaining
        }
    }

    pub(crate) fn consume_retire(&mut self, entities: usize) {
        self.retire_remaining = self.retire_remaining.saturating_sub(entities);
        self.work_done = self.work_done.saturating_add(entities);
    }
}

/// Lifecycle phase emitted for region-backed scene instances.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SceneChunkLifecyclePhase {
    /// Off-world preparation and validation finished; gated subsystems may mount resources and
    /// acknowledge readiness on [`SceneActivationGate`] before atomic publish.
    PrePublish,
    /// Entities and persisted ledger state have been atomically published and are live.
    Ready,
    /// Instance has been detached from active partition indexes and is retiring. Static
    /// colliders remain alive until gated retirement participants acknowledge teardown.
    Retiring,
    /// All owned entities have finished despawning and asset leases have been released.
    Unloaded,
    /// An unpublished region request was cancelled before reaching `Ready`.
    Cancelled,
    /// An unpublished region request failed validation, activation gating, or pre-publish hooks.
    Failed,
}

/// Lifecycle event emitted for every region-backed scene transition.
#[derive(Message, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SceneChunkLifecycleEvent {
    pub region: RegionId,
    pub instance: SceneInstanceId,
    pub generation: u64,
    pub phase: SceneChunkLifecyclePhase,
}

/// Unique key identifying one region visit across reloads of the same [`RegionId`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SceneActivationKey {
    pub region: RegionId,
    pub instance: SceneInstanceId,
    pub generation: u64,
}

impl SceneActivationKey {
    #[must_use]
    pub const fn new(region: RegionId, instance: SceneInstanceId, generation: u64) -> Self {
        Self {
            region,
            instance,
            generation,
        }
    }
}

/// Prepare/ack/commit/abort barrier synchronizing external subsystems (such as navigation chunk
/// bridges) with region publish (`PrePublish -> Ready`) and teardown (`Retiring -> Unloaded`).
///
/// Runs identically under both `PostUpdate` display frames and deterministic [`nara_app::App::step_fixed`].
#[derive(Default, Resource)]
pub struct SceneActivationGate {
    publish_participants: BTreeSet<String>,
    retire_participants: BTreeSet<String>,
    last_attempt: u64,
    pending_publish: BTreeMap<SceneActivationKey, PublishBarrier>,
    pending_retire: BTreeMap<SceneActivationKey, (u64, BTreeSet<String>)>,
    aborted: BTreeSet<SceneActivationKey>,
    // Only late readers opt in. Ordinary gate users never accumulate receipts.
    cancelled: BTreeMap<String, BTreeSet<(SceneActivationKey, u64)>>,
}

struct PublishBarrier {
    attempt: u64,
    participants: BTreeSet<String>,
    waiting: BTreeSet<String>,
}

impl SceneActivationGate {
    /// Registers a participant that must acknowledge both `PrePublish` and `Retiring`.
    pub fn register_participant(&mut self, participant: impl Into<String>) {
        let name = participant.into();
        self.publish_participants.insert(name.clone());
        self.retire_participants.insert(name);
    }

    /// Register a lifecycle reader that also drains cancelled publishes each batch.
    pub fn register_lifecycle_reader(&mut self, participant: impl Into<String>) {
        let name = participant.into();
        self.register_participant(name.clone());
        self.cancelled.entry(name).or_default();
    }

    /// Registers a participant that gates only `PrePublish -> Ready`.
    pub fn register_publish_participant(&mut self, participant: impl Into<String>) {
        self.publish_participants.insert(participant.into());
    }

    /// Registers a participant that gates only `Retiring -> despawn`.
    pub fn register_retire_participant(&mut self, participant: impl Into<String>) {
        self.retire_participants.insert(participant.into());
    }

    /// Unregisters a participant and releases any in-flight barriers waiting on it.
    pub fn unregister_participant(&mut self, participant: &str) {
        self.cancelled.remove(participant);
        self.publish_participants.remove(participant);
        self.retire_participants.remove(participant);
        for barrier in self.pending_publish.values_mut() {
            barrier.waiting.remove(participant);
        }
        for (_, waiting) in self.pending_retire.values_mut() {
            waiting.remove(participant);
        }
    }

    #[must_use]
    pub fn has_publish_participants(&self) -> bool {
        !self.publish_participants.is_empty()
    }

    #[must_use]
    pub fn has_retire_participants(&self) -> bool {
        !self.retire_participants.is_empty()
    }

    /// Opens a `PrePublish` barrier for `key`. Returns `true` when one or more participants must
    /// acknowledge before publish can proceed.
    pub fn prepare_publish(&mut self, key: SceneActivationKey) -> bool {
        // Keep cancellation receipts until the registered reader consumes them. A new
        // barrier for the same activation key is a distinct attempt and must not erase
        // the old notice before a late reader polls.
        self.aborted.remove(&key);
        if self.publish_participants.is_empty() {
            return false;
        }
        if let std::collections::btree_map::Entry::Vacant(slot) = self.pending_publish.entry(key) {
            let Some(attempt) = self.last_attempt.checked_add(1) else {
                self.aborted.insert(key);
                return true;
            };
            self.last_attempt = attempt;
            slot.insert(PublishBarrier {
                attempt: self.last_attempt,
                participants: self.publish_participants.clone(),
                waiting: self.publish_participants.clone(),
            });
        }
        true
    }

    /// Records a `PrePublish` readiness acknowledgement from `participant`.
    pub fn ack_publish(&mut self, key: SceneActivationKey, participant: &str) -> bool {
        let Some(barrier) = self.pending_publish.get_mut(&key) else {
            return false;
        };
        barrier.waiting.remove(participant)
    }

    #[must_use]
    pub fn publish_attempt(&self, key: SceneActivationKey) -> Option<u64> {
        self.pending_publish.get(&key).map(|b| b.attempt)
    }

    #[must_use]
    pub fn is_publish_pending(&self, key: SceneActivationKey) -> bool {
        self.pending_publish.contains_key(&key)
    }

    #[must_use]
    pub fn is_publish_acked(&self, key: SceneActivationKey) -> bool {
        self.pending_publish
            .get(&key)
            .is_some_and(|barrier| barrier.waiting.is_empty())
            && !self.aborted.contains(&key)
    }

    /// Consumes a satisfied `PrePublish` barrier immediately before atomic publish.
    pub fn commit_publish(&mut self, key: SceneActivationKey) -> bool {
        if self.is_publish_acked(key) {
            self.pending_publish.remove(&key);
            self.aborted.remove(&key);
            true
        } else {
            false
        }
    }

    /// Aborts a pending `PrePublish` barrier, causing `SceneManager` to fail the activation cleanly
    /// without spawning any entities.
    pub fn abort(&mut self, key: SceneActivationKey) {
        self.cancel_publish(key);
        self.aborted.insert(key);
    }

    #[must_use]
    pub fn is_aborted(&self, key: SceneActivationKey) -> bool {
        self.aborted.contains(&key)
    }

    /// Clears a `PrePublish` barrier when `SceneManager` cancels or fails a pending request.
    pub fn cancel_publish(&mut self, key: SceneActivationKey) {
        if let Some(barrier) = self.pending_publish.remove(&key) {
            for participant in barrier.participants {
                if let Some(keys) = self.cancelled.get_mut(&participant) {
                    keys.insert((key, barrier.attempt));
                }
            }
        }
        self.aborted.remove(&key);
    }

    /// Consume cancellations alongside the participant's lifecycle event batch.
    /// Each participant gets its own receipt even if the manager already cleared an abort.
    pub fn take_cancelled_publishes(&mut self, participant: &str) -> BTreeSet<SceneActivationKey> {
        self.take_cancelled_publish_attempts(participant)
            .into_iter()
            .map(|(key, _)| key)
            .collect()
    }

    /// Drain attempt-scoped receipts, including multiple retries of the same visit.
    pub fn take_cancelled_publish_attempts(
        &mut self,
        participant: &str,
    ) -> BTreeSet<(SceneActivationKey, u64)> {
        self.cancelled
            .get_mut(participant)
            .map(std::mem::take)
            .unwrap_or_default()
    }

    /// Opens a `Retiring` barrier for `key`. Returns `true` when one or more participants must
    /// unmount before bounded entity despawning begins.
    pub fn prepare_retire(&mut self, key: SceneActivationKey) -> bool {
        if self.retire_participants.is_empty() {
            return false;
        }
        if let std::collections::btree_map::Entry::Vacant(slot) = self.pending_retire.entry(key) {
            let Some(attempt) = self.last_attempt.checked_add(1) else {
                // Keep the old resources mounted if we cannot issue a fresh barrier.
                return true;
            };
            self.last_attempt = attempt;
            slot.insert((self.last_attempt, self.retire_participants.clone()));
        }
        true
    }

    /// Records a `Retiring` unmount acknowledgement from `participant`.
    pub fn ack_retire(&mut self, key: SceneActivationKey, participant: &str) -> bool {
        let Some((_, waiting)) = self.pending_retire.get_mut(&key) else {
            return false;
        };
        waiting.remove(participant)
    }

    #[must_use]
    pub fn retire_attempt(&self, key: SceneActivationKey) -> Option<u64> {
        self.pending_retire.get(&key).map(|(attempt, _)| *attempt)
    }

    #[must_use]
    pub fn is_retire_pending(&self, key: SceneActivationKey) -> bool {
        self.pending_retire.contains_key(&key)
    }

    #[must_use]
    pub fn is_retire_acked(&self, key: SceneActivationKey) -> bool {
        self.pending_retire
            .get(&key)
            .is_some_and(|(_, waiting)| waiting.is_empty())
    }

    /// Consumes a satisfied `Retiring` barrier right before despawning entities.
    pub fn commit_retire(&mut self, key: SceneActivationKey) -> bool {
        if self.is_retire_acked(key) {
            self.pending_retire.remove(&key);
            true
        } else {
            false
        }
    }
}

/// Metadata supplied to [`ScenePrePublishHook`] callbacks strictly before `Ready` is emitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScenePrePublishContext {
    pub region: Option<RegionId>,
    pub instance: SceneInstanceId,
    pub scene_id: AssetId,
    pub generation: u64,
}

/// Fallible callback executed during atomic publish strictly before `SceneLoadState::Ready`.
pub type ScenePrePublishHook = Box<
    dyn Fn(&mut World, &ScenePrePublishContext, &BTreeMap<EntityUuid, Entity>) -> Result<(), String>
        + Send
        + Sync,
>;

/// Registry of fallible pre-publish hooks invoked atomically before a scene becomes `Ready`.
/// Any error rolls back the staged spawn cleanly before `Ready` or `visit_count` updates occur.
#[derive(Default, Resource)]
pub struct ScenePrePublishHooks {
    hooks: BTreeMap<String, ScenePrePublishHook>,
}

impl ScenePrePublishHooks {
    pub fn register(
        &mut self,
        name: impl Into<String>,
        hook: impl Fn(
            &mut World,
            &ScenePrePublishContext,
            &BTreeMap<EntityUuid, Entity>,
        ) -> Result<(), String>
        + Send
        + Sync
        + 'static,
    ) {
        self.hooks.insert(name.into(), Box::new(hook));
    }

    pub fn unregister(&mut self, name: &str) -> bool {
        self.hooks.remove(name).is_some()
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn run_all(
        world: &mut World,
        ctx: &ScenePrePublishContext,
        entities: &BTreeMap<EntityUuid, Entity>,
    ) -> Result<(), String> {
        if !world.contains_resource::<Self>() {
            return Ok(());
        }
        world.resource_scope(|world, hooks: nara_ecs::Mut<Self>| {
            for hook in hooks.hooks.values() {
                hook(world, ctx, entities)?;
            }
            Ok(())
        })
    }
}

#[test]
fn exhausted_barrier_attempts_cannot_publish_or_ack_a_reused_attempt() {
    let region = RegionId::new(AssetId::try_from_bytes([1; 16]).unwrap(), [0; 3]);
    let key = SceneActivationKey::new(region, SceneInstanceId::from_raw(1), 1);
    let mut gate = SceneActivationGate {
        last_attempt: u64::MAX - 1,
        ..Default::default()
    };
    gate.register_participant("tiles");
    assert!(gate.prepare_publish(key));
    assert_eq!(gate.publish_attempt(key), Some(u64::MAX));
    gate.cancel_publish(key);
    assert!(gate.prepare_publish(key));
    assert!(gate.is_aborted(key));
    assert!(!gate.ack_publish(key, "tiles"));
    assert!(!gate.commit_publish(key));
    assert!(gate.prepare_retire(key));
    assert!(!gate.ack_retire(key, "tiles"));
    assert!(!gate.commit_retire(key));
}

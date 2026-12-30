//! Rollback-safe narrative runtime plugin, async cooked asset loaders, and confirmed effects.
//!
//! ## Honest Rollback Separation
//! - **Asset loading** (`DialogueGraphLoader`, `QuestCatalogLoader`, `sync_narrative_assets`) runs
//!   outside fixed-step simulation (`CoreStage::TaskUpdate`, guarded against `FixedSimulation`).
//! - **Fixed simulation state** (`NarrativeState`) is automatically captured, restored, and
//!   canonically digested via `nara_app::FixedCheckpoint` (`NarrativePlugin` declares
//!   `RollbackCompatibility::Checkpointable`).
//! - **Irreversible commands & quest rewards** stay pending on their simulation branch until
//!   confirmation. The host retains delivery history across restores, including failed replays.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use nara_app::{
    App, ConfirmedEffectQueue, ConfirmedEffectRecord, CoreStage, FixedBytes,
    FixedCapturedComponents, FixedCheckpoint, FixedCheckpointError, FixedRestorePhase,
    FixedSimulation, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
    RollbackCompatibility,
};
use nara_asset::{
    ASSET_PLUGIN_ID, Asset, AssetAppExt, AssetLoadContext, AssetLoadSet, AssetLoader,
    AssetProductRef, AssetServer, AssetSlotRevision, Assets, Handle, NpakEntryKind,
    RuntimeAssetMode,
};
use nara_ecs::{
    Component, Entity, IntoScheduleConfigs, Message, MessageWriter, Res, ResMut, Resource, World,
    not, resource_exists,
};
use thiserror::Error;

use crate::{
    blackboard::{NarrativeBlackboard, NarrativeCommand, NarrativeValue},
    dialogue::{
        DialogueGraphAsset, DialogueSession, DialogueStepOutcome, DialogueWaitState,
        NarrativeStepError,
    },
    digest::ContentDigest,
    limits::{
        DEFAULT_MAX_QUEST_CASCADE_OPS, MAX_CATALOG_RECORDS, MAX_QUEST_REWARD_COMMANDS,
        SnapshotElements,
    },
    quest::{QuestCatalogAsset, QuestError, QuestEvent, QuestState, QuestTracker},
    snapshot::{
        ContentMismatchPolicy, NarrativeRestoreError, NarrativeSnapshot, NarrativeSnapshotError,
        QuestCatalogRecord,
    },
    wire::NarrativeCodecError,
};

/// Stable plugin identifier for [`NarrativePlugin`].
pub const NARRATIVE_PLUGIN_ID: PluginId = PluginId::new("nara.narrative");

const DECLARATION: PluginDeclaration =
    PluginDeclaration::new(NARRATIVE_PLUGIN_ID, PluginCategory::Runtime)
        .with_rollback_compatibility(RollbackCompatibility::Checkpointable);

/// Errors returned by [`DialogueGraphLoader`] and [`QuestCatalogLoader`].
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum NarrativeAssetLoaderError {
    #[error(transparent)]
    Cooked(#[from] NarrativeCodecError),
    #[cfg(feature = "authoring")]
    #[error(transparent)]
    Source(#[from] crate::authoring::NarrativeSourceError),
    #[error("loading authored narrative source files requires the 'authoring' feature")]
    SourceDisabled,
}

/// Async asset loader for cooked `NDLG v1` (and optionally authored `.dialogue.ron`) dialogue graphs.
#[derive(Clone, Copy, Debug, Default)]
pub struct DialogueGraphLoader;

impl AssetLoader for DialogueGraphLoader {
    type Asset = DialogueGraphAsset;
    type Error = NarrativeAssetLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Dialogue)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        match context.mode() {
            RuntimeAssetMode::Cooked => Ok(DialogueGraphAsset::from_cooked(bytes)?),
            #[cfg(feature = "authoring")]
            RuntimeAssetMode::Source => {
                Ok(crate::authoring::DialogueGraphSource::from_bytes(bytes)?.into_asset())
            }
            #[cfg(not(feature = "authoring"))]
            RuntimeAssetMode::Source => Err(NarrativeAssetLoaderError::SourceDisabled),
        }
    }

    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous.content_digest() == candidate.content_digest()
    }
}

/// Async asset loader for cooked `NQST v1` (and optionally authored `.quest.ron`) quest catalogs.
#[derive(Clone, Copy, Debug, Default)]
pub struct QuestCatalogLoader;

impl AssetLoader for QuestCatalogLoader {
    type Asset = QuestCatalogAsset;
    type Error = NarrativeAssetLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Quest)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        match context.mode() {
            RuntimeAssetMode::Cooked => Ok(QuestCatalogAsset::from_cooked(bytes)?),
            #[cfg(feature = "authoring")]
            RuntimeAssetMode::Source => {
                Ok(crate::authoring::QuestCatalogSource::from_bytes(bytes)?.into_asset())
            }
            #[cfg(not(feature = "authoring"))]
            RuntimeAssetMode::Source => Err(NarrativeAssetLoaderError::SourceDisabled),
        }
    }

    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous.content_digest() == candidate.content_digest()
    }
}

/// Deterministic read-only library of resident narrative assets keyed by stable [`AssetProductRef`].
///
/// Outside fixed simulation, mounted handles from `Assets<DialogueGraphAsset>` /
/// `Assets<QuestCatalogAsset>` sync into this library on `CoreStage::TaskUpdate`. Headless and
/// rollback fixtures can populate this library directly before starting fixed ticks.
#[derive(Debug, Default, Resource)]
pub struct NarrativeAssetLibrary {
    dialogues: NarrativeAssets<DialogueGraphAsset>,
    quests: NarrativeAssets<QuestCatalogAsset>,
}

#[derive(Debug)]
struct NarrativeAssets<T> {
    resident: BTreeMap<AssetProductRef, T>,
    mounts: BTreeMap<AssetProductRef, Handle<T>>,
    revision: Option<AssetSlotRevision>,
    dirty: bool,
}

impl<T> Default for NarrativeAssets<T> {
    fn default() -> Self {
        Self {
            resident: BTreeMap::new(),
            mounts: BTreeMap::new(),
            revision: None,
            dirty: false,
        }
    }
}

impl<T: Asset + Clone> NarrativeAssets<T> {
    fn insert(&mut self, product: AssetProductRef, asset: T) {
        self.mounts.remove(&product);
        self.resident.insert(product, asset);
    }

    fn mount(&mut self, product: AssetProductRef, handle: Handle<T>) {
        if self.mounts.insert(product, handle) != Some(handle) {
            self.resident.remove(&product);
            self.dirty = true;
        }
    }

    fn unmount(&mut self, product: AssetProductRef) -> bool {
        if self.mounts.remove(&product).is_none() {
            return false;
        }
        self.resident.remove(&product);
        true
    }

    fn needs_sync(&self, assets: Option<&Assets<T>>) -> bool {
        !self.mounts.is_empty()
            && (self.dirty || self.revision != assets.map(Assets::store_revision))
    }

    fn sync(&mut self, assets: Option<&Assets<T>>, digest: fn(&T) -> ContentDigest) {
        for (&product, &handle) in &self.mounts {
            let Some(asset) = assets.and_then(|store| store.get(handle)) else {
                self.resident.remove(&product);
                continue;
            };
            if self.resident.get(&product).map(digest) != Some(digest(asset)) {
                self.resident.insert(product, asset.clone());
            }
        }
        self.revision = assets.map(Assets::store_revision);
        self.dirty = false;
    }
}

impl NarrativeAssetLibrary {
    pub fn insert_dialogue(&mut self, product: AssetProductRef, graph: DialogueGraphAsset) {
        self.dialogues.insert(product, graph);
    }

    pub fn insert_quest_catalog(&mut self, product: AssetProductRef, catalog: QuestCatalogAsset) {
        self.quests.insert(product, catalog);
    }

    pub fn mount_dialogue(&mut self, product: AssetProductRef, handle: Handle<DialogueGraphAsset>) {
        self.dialogues.mount(product, handle);
    }

    pub fn mount_quest_catalog(
        &mut self,
        product: AssetProductRef,
        handle: Handle<QuestCatalogAsset>,
    ) {
        self.quests.mount(product, handle);
    }

    /// Drops the handle and its resident copy. Directly inserted graphs are unaffected.
    pub fn unmount_dialogue(&mut self, product: AssetProductRef) -> bool {
        self.dialogues.unmount(product)
    }

    /// Drops the handle and its resident copy. Directly inserted catalogs are unaffected.
    pub fn unmount_quest_catalog(&mut self, product: AssetProductRef) -> bool {
        self.quests.unmount(product)
    }

    #[must_use]
    pub fn dialogue(&self, product: AssetProductRef) -> Option<&DialogueGraphAsset> {
        self.dialogues.resident.get(&product)
    }

    #[must_use]
    pub fn quest_catalog(&self, product: AssetProductRef) -> Option<&QuestCatalogAsset> {
        self.quests.resident.get(&product)
    }

    #[must_use]
    pub fn quest_catalog_by_id(
        &self,
        catalog_id: &str,
    ) -> Option<(AssetProductRef, &QuestCatalogAsset)> {
        self.quest_catalogs()
            .find(|(_, catalog)| catalog.catalog_id() == catalog_id)
    }

    pub fn quest_catalogs(&self) -> impl Iterator<Item = (AssetProductRef, &QuestCatalogAsset)> {
        self.quests
            .resident
            .iter()
            .map(|(&product, catalog)| (product, catalog))
    }
}

/// Provenance of an emitted narrative effect or command.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum NarrativeEffectSource {
    DialogueCommand {
        #[serde(with = "graph_identity")]
        graph: AssetProductRef,
        node_id: String,
    },
    QuestReward {
        quest_id: String,
    },
}

// AssetProductRef's authored record uses a map visitor. Binary fixed messages use its
// canonical 32-byte identity so both encoding and decoding work with sequence codecs.
mod graph_identity {
    use super::AssetProductRef;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub(super) fn serialize<S: Serializer>(
        graph: &AssetProductRef,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        graph.to_bytes().serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<AssetProductRef, D::Error> {
        AssetProductRef::from_bytes(<[u8; 32]>::deserialize(deserializer)?)
            .map_err(serde::de::Error::custom)
    }
}

/// Stable deduplication key for [`NarrativeConfirmedEffects`].
///
/// Ordered primarily by monotonic `sequence` so effects emitted on the same fixed tick deliver
/// in exact causal emission order.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NarrativeEffectKey {
    pub sequence: u64,
    pub source: NarrativeEffectSource,
    pub command_id: String,
}

/// Irreversible narrative effect deferred until tick confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NarrativeEffect {
    pub source: NarrativeEffectSource,
    pub sequence: u64,
    pub command: NarrativeCommand,
}

type PendingEffects = BTreeMap<NarrativeEffectKey, (u64, NarrativeEffect)>;

/// Pending commands belong to the fixed checkpoint. The host owns the delivery ledger.
///
/// Call [`Self::confirm_through`] only at a committed boundary. Restoring a branch never
/// reopens confirmed ticks, even after delivery keys have aged out of the replay window.
/// Loading a fresh save slot with [`Self::reset`] invalidates existing checkpoints.
#[derive(Debug, Default, Resource)]
pub struct NarrativeConfirmedEffects {
    pending: Arc<PendingEffects>,
    delivery: ConfirmedEffectQueue<NarrativeEffect, NarrativeEffectKey>,
    confirmed_through: Option<u64>,
    // Distinguish a restored branch from a replacement queue with a fresh ledger.
    ledger_id: Arc<()>,
}

impl NarrativeConfirmedEffects {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn enqueue(
        &mut self,
        speculative_tick: u64,
        key: NarrativeEffectKey,
        payload: NarrativeEffect,
    ) {
        if self
            .confirmed_through
            .is_some_and(|tick| speculative_tick <= tick)
            || self.was_delivered(&key)
            || self
                .pending
                .get(&key)
                .is_some_and(|(tick, _)| *tick < speculative_tick)
        {
            return;
        }
        Arc::make_mut(&mut self.pending).insert(key, (speculative_tick, payload));
    }

    pub fn rollback_from(&mut self, tick: u64) {
        Arc::make_mut(&mut self.pending).retain(|_, (pending_tick, _)| *pending_tick < tick);
    }

    fn restore_pending(&mut self, saved: &Arc<PendingEffects>) {
        self.pending = Arc::clone(saved);
        if let Some(through) = self.confirmed_through {
            let keep = |key: &NarrativeEffectKey, tick: u64| {
                tick > through && !self.delivery.was_delivered(key)
            };
            if self
                .pending
                .iter()
                .any(|(key, (tick, _))| !keep(key, *tick))
            {
                Arc::make_mut(&mut self.pending).retain(|key, (tick, _)| keep(key, *tick));
            }
        }
    }

    #[must_use]
    pub fn confirm_through(
        &mut self,
        confirmed_tick: u64,
    ) -> Vec<ConfirmedEffectRecord<NarrativeEffectKey, NarrativeEffect>> {
        if self
            .confirmed_through
            .is_some_and(|tick| confirmed_tick <= tick)
        {
            return Vec::new();
        }
        if self
            .pending
            .values()
            .any(|(tick, _)| *tick <= confirmed_tick)
        {
            let ready = Arc::make_mut(&mut self.pending)
                .extract_if(.., |_, (tick, _)| *tick <= confirmed_tick);
            for (key, (tick, payload)) in ready {
                self.delivery.enqueue(tick, key, payload);
            }
        }
        self.confirmed_through = Some(confirmed_tick);
        self.delivery.confirm_through(confirmed_tick)
    }

    pub fn retain_confirmed_window(&mut self, min_tick: u64) {
        self.delivery.retain_confirmed_window(min_tick);
    }

    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    #[must_use]
    pub fn confirmed_count(&self) -> usize {
        self.delivery.confirmed_count()
    }

    #[must_use]
    pub fn was_delivered(&self, key: &NarrativeEffectKey) -> bool {
        self.delivery.was_delivered(key)
    }

    /// Clears all pending speculative effects, delivered deduplication keys, and delivery
    /// sequence state (for example when loading a fresh save slot).
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Rollback-safe fixed message published whenever a dialogue command or quest reward fires.
/// Read by tick through `nara_app::FixedEventLog<NarrativeCommandEvent>`.
#[derive(Debug, Clone, PartialEq, Eq, Message, serde::Serialize, serde::Deserialize)]
pub struct NarrativeCommandEvent {
    pub tick: u64,
    pub source: NarrativeEffectSource,
    pub sequence: u64,
    pub command: NarrativeCommand,
}

/// Deterministic, checkpointable fixed-step narrative simulation state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Resource)]
pub struct NarrativeState {
    blackboard: NarrativeBlackboard,
    active_dialogue: Option<DialogueSession>,
    quests: QuestTracker,
    quest_catalog_digests: BTreeMap<String, (AssetProductRef, ContentDigest)>,
    // Derived exclusively from bound catalog contents. Checkpoints share this immutable index.
    bound_quest_ids: Arc<BTreeSet<String>>,
    pub committed_effect_sequence: u64,
    pub last_step_outcome: Option<DialogueStepOutcome>,
}

impl NarrativeState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn quests(&self) -> &QuestTracker {
        &self.quests
    }

    #[must_use]
    pub fn active_dialogue(&self) -> Option<&DialogueSession> {
        self.active_dialogue.as_ref()
    }

    #[must_use]
    pub fn blackboard(&self) -> &NarrativeBlackboard {
        &self.blackboard
    }

    fn catalog_and_dialogue_elements(&self) -> usize {
        self.quest_catalog_digests.len()
            + self.active_dialogue.as_ref().map_or(0, |session| {
                SnapshotElements::dialogue(session.wait_state(), session.pending_commands())
            })
    }

    fn admit_growth(&self, growth: usize) -> Result<(), QuestError> {
        self.quests
            .elements()
            .admit(self.catalog_and_dialogue_elements() + self.blackboard.len() + growth)
            .map(|_| ())
            .map_err(|actual| QuestError::CollectionBudgetExceeded { actual })
    }

    pub fn set_blackboard(
        &mut self,
        key: impl Into<String>,
        value: impl Into<NarrativeValue>,
    ) -> Result<Option<NarrativeValue>, QuestError> {
        let key = key.into();
        self.admit_growth(usize::from(!self.blackboard.contains_key(&key)))?;
        Ok(self.blackboard.set(key, value)?)
    }

    pub fn clear_blackboard(&mut self, key: &str) -> Option<NarrativeValue> {
        self.blackboard.clear(key)
    }

    /// Apply a batch atomically, charging its net change in live entries.
    pub fn apply_blackboard(
        &mut self,
        mutations: &[crate::NarrativeMutation],
    ) -> Result<(), QuestError> {
        let mut undo = Vec::new();
        let result = self
            .blackboard
            .apply_batch_recording_undo(mutations, &mut undo)
            .map_err(QuestError::from)
            .and_then(|()| self.admit_growth(0));
        if result.is_err() {
            self.blackboard.rollback_undo(undo);
        }
        result
    }

    /// Captures an in-memory rollback checkpoint of this resource.
    #[must_use]
    pub fn capture_checkpoint(&self) -> Self {
        self.clone()
    }

    /// Restores this resource from a captured rollback checkpoint.
    pub fn restore_checkpoint(&mut self, saved: &Self) {
        if self != saved {
            self.clone_from(saved);
        }
    }

    /// Enqueues an irreversible effect onto `queue` at speculative `tick`, assigning a
    /// deterministic monotonic sequence number from this simulation state.
    pub fn enqueue_effect(
        &mut self,
        tick: u64,
        source: NarrativeEffectSource,
        command: NarrativeCommand,
        queue: &mut NarrativeConfirmedEffects,
    ) -> Result<u64, QuestError> {
        let next_seq = self
            .committed_effect_sequence
            .checked_add(1)
            .ok_or(QuestError::SequenceOverflow)?;
        self.enqueue_effect_with_sequence(tick, next_seq, source, command, queue);
        Ok(next_seq)
    }

    fn enqueue_effect_with_sequence(
        &mut self,
        tick: u64,
        sequence: u64,
        source: NarrativeEffectSource,
        command: NarrativeCommand,
        queue: &mut NarrativeConfirmedEffects,
    ) {
        self.committed_effect_sequence = self.committed_effect_sequence.max(sequence);
        let key = NarrativeEffectKey {
            source: source.clone(),
            sequence,
            command_id: command.id.clone(),
        };
        queue.enqueue(
            tick,
            key,
            NarrativeEffect {
                source,
                sequence,
                command,
            },
        );
    }

    /// Starts a new active dialogue session at `graph.entry_node()`.
    pub fn start_dialogue(&mut self, graph_ref: AssetProductRef, graph: &DialogueGraphAsset) {
        self.active_dialogue = Some(DialogueSession::start(graph_ref, graph));
        self.last_step_outcome = None;
    }

    /// Advances the active dialogue session by one step. Any emitted `Command` node is routed
    /// through `effects` (speculative at `tick`) and optionally published to `command_events`.
    pub fn step_dialogue(
        &mut self,
        tick: u64,
        graph: &DialogueGraphAsset,
        effects: &mut NarrativeConfirmedEffects,
        command_events: Option<&mut MessageWriter<NarrativeCommandEvent>>,
    ) -> Result<DialogueStepOutcome, NarrativeStepError> {
        let sequence_floor = self.committed_effect_sequence;
        let Some(session) = &mut self.active_dialogue else {
            return Err(NarrativeStepError::SessionFinished);
        };
        let graph_ref = session.graph_ref();
        let outcome = session.step_with_sequence_floor(
            graph,
            &mut self.blackboard,
            sequence_floor,
            self.quests
                .elements()
                .total(0, self.quest_catalog_digests.len(), 0),
        )?;
        if let DialogueStepOutcome::Command {
            node_id,
            sequence,
            command,
        } = &outcome
        {
            let source = NarrativeEffectSource::DialogueCommand {
                graph: graph_ref,
                node_id: node_id.clone(),
            };
            self.enqueue_effect_with_sequence(
                tick,
                *sequence,
                source.clone(),
                command.clone(),
                effects,
            );
            if let Some(writer) = command_events {
                writer.write(NarrativeCommandEvent {
                    tick,
                    source,
                    sequence: *sequence,
                    command: command.clone(),
                });
            }
        }
        self.last_step_outcome = Some(outcome.clone());
        Ok(outcome)
    }

    /// Commits a player choice on the active dialogue session.
    pub fn select_dialogue_choice(
        &mut self,
        graph: &DialogueGraphAsset,
        choice_id: &str,
    ) -> Result<(), NarrativeStepError> {
        let Some(session) = &mut self.active_dialogue else {
            return Err(NarrativeStepError::NotAwaitingChoice);
        };
        session.select_choice(graph, choice_id)
    }

    /// Acknowledges a pending command on the active dialogue session.
    pub fn ack_dialogue_command(
        &mut self,
        sequence: u64,
    ) -> Result<NarrativeCommand, NarrativeStepError> {
        let Some(session) = &mut self.active_dialogue else {
            return Err(NarrativeStepError::NotAwaitingCommandAck);
        };
        session.ack_command(sequence)
    }

    #[must_use]
    pub fn quest_catalog_digests(&self) -> &BTreeMap<String, (AssetProductRef, ContentDigest)> {
        &self.quest_catalog_digests
    }

    /// Quest IDs are global within a simulation. Changing a bound catalog requires snapshot
    /// reconciliation so active progress cannot silently acquire a different meaning.
    pub fn register_quest_catalog(
        &mut self,
        catalog_ref: AssetProductRef,
        catalog: &QuestCatalogAsset,
    ) -> Result<(), QuestError> {
        if self.needs_binding(Some(catalog_ref), catalog)? {
            self.admit_growth(1)?;
            self.bind_catalog(catalog_ref, catalog);
        }
        Ok(())
    }

    fn needs_binding(
        &self,
        catalog_ref: Option<AssetProductRef>,
        catalog: &QuestCatalogAsset,
    ) -> Result<bool, QuestError> {
        if let Some(&(product, digest)) = self.quest_catalog_digests.get(catalog.catalog_id()) {
            if catalog_ref.is_some_and(|id| id != product) || digest != catalog.content_digest() {
                return Err(QuestError::CatalogMismatch {
                    catalog_id: catalog.catalog_id().into(),
                });
            }
            return Ok(false);
        }
        if let Some(product) = catalog_ref
            && self
                .quest_catalog_digests
                .values()
                .any(|&(bound, _)| bound == product)
        {
            return Err(QuestError::CatalogMismatch {
                catalog_id: catalog.catalog_id().into(),
            });
        }
        if self.quest_catalog_digests.len() >= MAX_CATALOG_RECORDS {
            return Err(QuestError::CatalogCapacityExceeded);
        }
        if let Some(quest) = catalog
            .quests()
            .iter()
            .find(|q| self.bound_quest_ids.contains(&q.quest_id))
        {
            return Err(QuestError::QuestIdConflict {
                quest_id: quest.quest_id.clone(),
            });
        }
        Ok(true)
    }

    fn bind_catalog(&mut self, catalog_ref: AssetProductRef, catalog: &QuestCatalogAsset) {
        Arc::make_mut(&mut self.bound_quest_ids)
            .extend(catalog.quests().iter().map(|q| q.quest_id.clone()));
        self.quest_catalog_digests.insert(
            catalog.catalog_id().to_owned(),
            (catalog_ref, catalog.content_digest()),
        );
    }

    /// Explicitly starts a quest and optionally emits its [`QuestEvent`]s.
    pub fn start_quest(
        &mut self,
        catalog_ref: AssetProductRef,
        catalog: &QuestCatalogAsset,
        quest_id: &str,
        quest_events: Option<&mut MessageWriter<QuestEvent>>,
    ) -> Result<Vec<QuestEvent>, QuestError> {
        let bind = self.needs_binding(Some(catalog_ref), catalog)?;
        let other = self.catalog_and_dialogue_elements() + usize::from(bind);
        let events =
            self.quests
                .start_quest_within(catalog, quest_id, &mut self.blackboard, other)?;
        if bind {
            self.bind_catalog(catalog_ref, catalog);
        }
        if let Some(writer) = quest_events {
            writer.write_batch(events.iter().cloned());
        }
        Ok(events)
    }

    /// Records incremental objective progress on an active quest.
    pub fn record_quest_progress(
        &mut self,
        catalog: &QuestCatalogAsset,
        quest_id: &str,
        objective_id: &str,
        delta: i64,
        quest_events: Option<&mut MessageWriter<QuestEvent>>,
    ) -> Result<Option<QuestEvent>, QuestError> {
        self.needs_binding(None, catalog)?;
        let event = self.quests.record_progress_within(
            catalog,
            quest_id,
            objective_id,
            delta,
            self.catalog_and_dialogue_elements() + self.blackboard.len(),
        )?;
        if let (Some(writer), Some(ev)) = (quest_events, &event) {
            writer.write(ev.clone());
        }
        Ok(event)
    }

    /// Evaluates quest progression cascades against `self.blackboard`, routing every quest
    /// completion reward command through `effects` (speculative at `tick`).
    pub fn evaluate_quests(
        &mut self,
        tick: u64,
        catalog_ref: AssetProductRef,
        catalog: &QuestCatalogAsset,
        effects: &mut NarrativeConfirmedEffects,
        mut command_events: Option<&mut MessageWriter<NarrativeCommandEvent>>,
        quest_events: Option<&mut MessageWriter<QuestEvent>>,
    ) -> Result<Vec<QuestEvent>, QuestError> {
        let bind = self.needs_binding(Some(catalog_ref), catalog)?;
        let other = self.catalog_and_dialogue_elements() + usize::from(bind);
        // A quest can complete at most once. Only stage a private evaluation when the
        // upper bound does not fit, so ordinary ticks never clone the whole blackboard.
        let available = u64::MAX - self.committed_effect_sequence;
        let max_rewards = (catalog.quests().len() * MAX_QUEST_REWARD_COMMANDS) as u64;
        let events = if available >= max_rewards {
            self.quests.evaluate_with_limits(
                catalog,
                &mut self.blackboard,
                DEFAULT_MAX_QUEST_CASCADE_OPS,
                other,
            )?
        } else {
            let mut quests = self.quests.clone();
            let mut blackboard = self.blackboard.clone();
            let events = quests.evaluate_with_limits(
                catalog,
                &mut blackboard,
                DEFAULT_MAX_QUEST_CASCADE_OPS,
                other,
            )?;
            let required: u64 = events
                .iter()
                .map(|event| match event {
                    QuestEvent::Completed {
                        reward_commands, ..
                    } => reward_commands.len() as u64,
                    _ => 0,
                })
                .sum();
            if required > available {
                return Err(QuestError::SequenceOverflow);
            }
            self.quests = quests;
            self.blackboard = blackboard;
            events
        };
        if bind {
            self.bind_catalog(catalog_ref, catalog);
        }
        for event in &events {
            if let QuestEvent::Completed {
                quest_id,
                reward_commands,
            } = event
            {
                for command in reward_commands {
                    let source = NarrativeEffectSource::QuestReward {
                        quest_id: quest_id.clone(),
                    };
                    let effect_seq =
                        self.enqueue_effect(tick, source.clone(), command.clone(), effects)?;
                    if let Some(writer) = command_events.as_deref_mut() {
                        writer.write(NarrativeCommandEvent {
                            tick,
                            source,
                            sequence: effect_seq,
                            command: command.clone(),
                        });
                    }
                }
            }
        }
        if let Some(writer) = quest_events {
            writer.write_batch(events.iter().cloned());
        }
        Ok(events)
    }

    /// Captures a persistent `NSAV v1`-compatible [`NarrativeSnapshot`].
    pub fn capture_snapshot(&self) -> Result<NarrativeSnapshot, NarrativeSnapshotError> {
        let catalogs = self
            .quest_catalog_digests
            .iter()
            .map(
                |(catalog_id, &(catalog, content_digest))| QuestCatalogRecord {
                    catalog_id: catalog_id.clone(),
                    catalog,
                    content_digest,
                },
            )
            .collect();
        NarrativeSnapshot::capture_with_effect_sequence(
            &self.blackboard,
            self.active_dialogue.as_ref(),
            &self.quests,
            catalogs,
            self.committed_effect_sequence,
        )
    }

    /// Restores live runtime state from a [`NarrativeSnapshot`] under `policy`.
    /// Supply every saved catalog so its global quest IDs can be reserved before play resumes.
    pub fn restore_snapshot(
        &mut self,
        snapshot: &NarrativeSnapshot,
        dialogue_graph: Option<&DialogueGraphAsset>,
        quest_catalogs: &[&QuestCatalogAsset],
        policy: ContentMismatchPolicy,
    ) -> Result<(), NarrativeRestoreError> {
        snapshot.validate()?;
        let active_dialogue = match (&snapshot.active_dialogue, dialogue_graph) {
            (Some(_), Some(graph)) => snapshot
                .restore_dialogue(graph, policy)?
                .map(|(session, _)| session),
            (Some(saved), None) => {
                return Err(NarrativeRestoreError::MissingResumeNode {
                    node_id: saved.current_node_id.clone(),
                });
            }
            (None, _) => None,
        };
        let restored = snapshot.reconcile_quests(quest_catalogs, policy, false)?;
        let dialogue_seq = active_dialogue
            .as_ref()
            .map_or(0, DialogueSession::sequence);
        let candidate = Self {
            blackboard: snapshot.blackboard.clone(),
            active_dialogue,
            quests: restored.tracker,
            quest_catalog_digests: restored.digests,
            bound_quest_ids: Arc::new(restored.bound_ids),
            committed_effect_sequence: snapshot.committed_effect_sequence.max(dialogue_seq),
            last_step_outcome: None,
        };
        candidate
            .quests
            .elements()
            .admit(candidate.blackboard.len() + candidate.catalog_and_dialogue_elements())
            .map_err(|actual| NarrativeSnapshotError::CollectionBudgetExceeded { actual })?;
        *self = candidate;
        Ok(())
    }

    /// Writes a canonical, deterministic representation into `FixedBytes` for rollback digests.
    pub fn encode_canonical(&self, out: &mut FixedBytes<'_>) {
        // 1. Blackboard (canonical BTreeMap order)
        out.len_prefix(self.blackboard.len());
        for (key, value) in self.blackboard.iter() {
            out.text(key);
            encode_value(out, value);
        }

        // 2. Active dialogue session
        out.option(self.active_dialogue.as_ref(), |out, session| {
            out.bytes(&session.graph_ref().to_bytes());
            out.bytes(session.content_digest().as_bytes());
            out.text(session.current_node_id());
            encode_wait_state(out, session.wait_state());
            out.u64(session.sequence());
            out.len_prefix(session.pending_commands().len());
            for pending in session.pending_commands() {
                out.u64(pending.sequence);
                encode_command(out, &pending.command);
            }
        });

        // 3. Quest tracker (canonical BTreeMap order)
        out.len_prefix(self.quests.states().len());
        for (quest_id, state) in self.quests.states() {
            out.text(quest_id);
            match state {
                QuestState::Inactive => out.tag(0),
                QuestState::Active { stage_id, progress } => {
                    out.tag(1);
                    out.text(stage_id);
                    out.len_prefix(progress.len());
                    for (obj_id, &count) in progress {
                        out.text(obj_id);
                        out.u64(count as u64);
                    }
                }
                QuestState::Completed => out.tag(2),
                QuestState::Failed => out.tag(3),
            }
        }

        // 4. Quest catalog digest bindings
        out.len_prefix(self.quest_catalog_digests.len());
        for (catalog_id, (product_ref, digest)) in &self.quest_catalog_digests {
            out.text(catalog_id);
            out.bytes(&product_ref.to_bytes());
            out.bytes(digest.as_bytes());
        }

        // 5. Committed effect sequence
        out.u64(self.committed_effect_sequence);

        // 6. Last step outcome
        out.option(
            self.last_step_outcome.as_ref(),
            |out, outcome| match outcome {
                DialogueStepOutcome::Line {
                    node_id,
                    speaker_key,
                    text_key,
                    resolved_args,
                    plural_count,
                } => {
                    out.tag(0);
                    out.text(node_id);
                    out.option(speaker_key.as_deref(), FixedBytes::text);
                    out.text(text_key);
                    encode_value_map(out, resolved_args);
                    out.option(*plural_count, |out, n| out.u64(n as u64));
                }
                DialogueStepOutcome::Choices {
                    node_id,
                    prompt_key,
                    prompt_args,
                    prompt_plural_count,
                    options,
                } => {
                    out.tag(1);
                    out.text(node_id);
                    out.option(prompt_key.as_deref(), FixedBytes::text);
                    encode_value_map(out, prompt_args);
                    out.option(*prompt_plural_count, |out, n| out.u64(n as u64));
                    out.len_prefix(options.len());
                    for opt in options {
                        out.text(&opt.choice_id);
                        out.text(&opt.text_key);
                        encode_value_map(out, &opt.resolved_args);
                        out.option(opt.plural_count, |out, n| out.u64(n as u64));
                    }
                }
                DialogueStepOutcome::Command {
                    node_id,
                    sequence,
                    command,
                } => {
                    out.tag(2);
                    out.text(node_id);
                    out.u64(*sequence);
                    encode_command(out, command);
                }
                DialogueStepOutcome::Finished { node_id } => {
                    out.tag(3);
                    out.text(node_id);
                }
            },
        );
    }

    /// Returns the deterministic canonical byte encoding of this state.
    #[must_use]
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let mut out = FixedBytes::new(&|_| None);
        self.encode_canonical(&mut out);
        out.finish()
    }

    /// Returns the canonical BLAKE3 digest of this state for cross-peer rollback comparison.
    #[must_use]
    pub fn canonical_digest(&self) -> ContentDigest {
        ContentDigest::blake3(&self.canonical_bytes())
    }
}

fn encode_value(out: &mut FixedBytes<'_>, value: &NarrativeValue) {
    out.tag(value.wire_tag());
    match value {
        NarrativeValue::Bool(v) => out.flag(*v),
        NarrativeValue::Int(v) => out.u64(*v as u64),
        NarrativeValue::Text(v) => out.text(v),
    }
}

fn encode_value_map(out: &mut FixedBytes<'_>, map: &BTreeMap<String, NarrativeValue>) {
    out.len_prefix(map.len());
    for (k, v) in map {
        out.text(k);
        encode_value(out, v);
    }
}

fn encode_command(out: &mut FixedBytes<'_>, command: &NarrativeCommand) {
    out.text(&command.id);
    encode_value_map(out, &command.args);
}

fn encode_wait_state(out: &mut FixedBytes<'_>, state: &DialogueWaitState) {
    match state {
        DialogueWaitState::Ready => out.tag(0),
        DialogueWaitState::WaitingChoice {
            available_choice_ids,
        } => {
            out.tag(1);
            out.len_prefix(available_choice_ids.len());
            for id in available_choice_ids {
                out.text(id);
            }
        }
        DialogueWaitState::WaitingCommandAck { sequence } => {
            out.tag(2);
            out.u64(*sequence);
        }
        DialogueWaitState::Finished => out.tag(3),
    }
}

/// Captures the complete pending branch so rescue can restore a later checkpoint after replay.
/// Only simulation state enters the digest because confirmation timing varies across peers.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
struct NarrativeCheckpointHook;

impl FixedCheckpoint for NarrativeCheckpointHook {
    const KEY: &'static str = "nara.narrative.state.v1";

    fn encode(&self, _world: &World, _owner: Entity, _out: &mut FixedBytes<'_>) {}

    fn same_fixed_state(&self, saved: &Self) -> bool {
        self == saved
    }

    fn try_capture_components(
        world: &World,
        owners: &[Entity],
    ) -> Result<FixedCapturedComponents, FixedCheckpointError> {
        let missing = |reason| FixedCheckpointError::CaptureFailed {
            component: Self::KEY,
            reason,
        };
        let saved = world
            .get_resource::<NarrativeState>()
            .ok_or_else(|| missing("missing narrative state"))?
            .capture_checkpoint();
        let effects = world
            .get_resource::<NarrativeConfirmedEffects>()
            .ok_or_else(|| missing("missing narrative delivery ledger"))?;
        let pending = Arc::clone(&effects.pending);
        let ledger_id = Arc::clone(&effects.ledger_id);
        let mismatch = FixedCheckpointError::ComponentRestoreMismatch {
            entity: Entity::PLACEHOLDER,
            component: Self::KEY,
        };
        Ok(FixedCapturedComponents {
            preflight: Some(Box::new(move |world| {
                world
                    .get_resource::<NarrativeConfirmedEffects>()
                    .filter(|effects| Arc::ptr_eq(&ledger_id, &effects.ledger_id))
                    .map(|_| ())
                    .ok_or(mismatch)
            })),
            restore: nara_app::capture_fixed_components_with_related::<Self>(
                world,
                owners,
                Box::new(move |world, phase, _| {
                    if phase == FixedRestorePhase::Write {
                        if world.get_resource::<NarrativeState>() != Some(&saved) {
                            world.insert_resource(saved.clone());
                        }
                        world
                            .get_resource_mut::<NarrativeConfirmedEffects>()
                            .ok_or(mismatch)?
                            .restore_pending(&pending);
                    }
                    Ok(())
                }),
            ),
        })
    }

    fn encode_shared(world: &World, out: &mut FixedBytes<'_>) {
        out.option(world.get_resource::<NarrativeState>(), |out, state| {
            state.encode_canonical(out);
        });
    }
}

/// Installs checkpointable narrative simulation state, rollback-safe messages, confirmed effect
/// queue, and (when `AssetPlugin` is present) cooked dialogue/quest asset loaders.
#[derive(Clone, Copy, Debug, Default)]
pub struct NarrativePlugin;

impl Plugin for NarrativePlugin {
    fn declaration() -> &'static PluginDeclaration {
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<NarrativeState>()?
            .init_resource::<NarrativeAssetLibrary>()?
            .init_resource::<NarrativeConfirmedEffects>()?
            .add_rollback_message::<NarrativeCommandEvent>()?
            .add_rollback_message::<QuestEvent>()?
            .register_fixed_checkpoint_for_plugin::<NarrativeCheckpointHook>(NARRATIVE_PLUGIN_ID)
            .map_err(|error| PluginError::SetupFailed {
                plugin: NARRATIVE_PLUGIN_ID,
                message: error.to_string(),
            })?;
        register_loaders_and_sync(app)?;
        Ok(())
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        register_loaders_and_sync(app)?;
        Ok(())
    }
}

#[derive(Resource)]
struct NarrativeAssetSyncInstalled;

fn register_loaders_and_sync(app: &mut App) -> Result<(), PluginError> {
    if !app.has_plugin(ASSET_PLUGIN_ID) {
        return Ok(());
    }
    ensure_loader(app, DialogueGraphLoader)?;
    ensure_loader(app, QuestCatalogLoader)?;
    if !app
        .world()
        .contains_resource::<NarrativeAssetSyncInstalled>()
    {
        app.insert_resource(NarrativeAssetSyncInstalled)?;
        app.add_systems(
            CoreStage::TaskUpdate,
            sync_narrative_assets
                .in_set(AssetLoadSet::Refresh)
                .run_if(not(resource_exists::<FixedSimulation>)),
        )?;
    }
    Ok(())
}

fn ensure_loader<L: AssetLoader>(app: &mut App, loader: L) -> Result<(), PluginError> {
    if !app
        .world()
        .get_resource::<AssetServer>()
        .is_some_and(|server| server.loader_registry().contains::<L::Asset>())
    {
        app.register_asset_loader(loader)?;
    }
    Ok(())
}

fn sync_narrative_assets(
    dialogues: Option<Res<Assets<DialogueGraphAsset>>>,
    quests: Option<Res<Assets<QuestCatalogAsset>>>,
    mut library: ResMut<NarrativeAssetLibrary>,
) {
    if library.dialogues.needs_sync(dialogues.as_deref()) {
        library
            .dialogues
            .sync(dialogues.as_deref(), DialogueGraphAsset::content_digest);
    }
    if library.quests.needs_sync(quests.as_deref()) {
        library
            .quests
            .sync(quests.as_deref(), QuestCatalogAsset::content_digest);
    }
}

use crate::{
    blackboard::{
        EmptyContext, NarrativeBlackboard, NarrativeCommand, NarrativeContextView, NarrativeValue,
    },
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
};
use nara_app::FixedBytes;
use nara_asset::AssetProductRef;
use nara_ecs::{MessageWriter, Resource};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use super::{
    NarrativeCommandEvent, NarrativeConfirmedEffects, NarrativeEffect, NarrativeEffectKey,
    NarrativeEffectSource,
};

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
            .apply_batch_recording_undo(mutations, &mut undo, &EmptyContext)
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
        self.step_dialogue_with_context(tick, graph, effects, command_events, &EmptyContext)
    }

    /// Advance using local state over the supplied host view, preserving effect sequencing.
    pub fn step_dialogue_with_context(
        &mut self,
        tick: u64,
        graph: &DialogueGraphAsset,
        effects: &mut NarrativeConfirmedEffects,
        command_events: Option<&mut MessageWriter<NarrativeCommandEvent>>,
        external: &dyn NarrativeContextView,
    ) -> Result<DialogueStepOutcome, NarrativeStepError> {
        let sequence_floor = self.committed_effect_sequence;
        let Some(session) = &mut self.active_dialogue else {
            return Err(NarrativeStepError::SessionFinished);
        };
        let graph_ref = session.graph_ref();
        let outcome = session.step_with_sequence_floor(
            graph,
            &mut self.blackboard,
            external,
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

    /// Recheck a displayed choice against local and live host state before committing it.
    pub fn select_dialogue_choice_with_context(
        &mut self,
        graph: &DialogueGraphAsset,
        choice_id: &str,
        external: &dyn NarrativeContextView,
    ) -> Result<(), NarrativeStepError> {
        let session = self
            .active_dialogue
            .as_mut()
            .ok_or(NarrativeStepError::NotAwaitingChoice)?;
        session.select_choice_with_context(graph, choice_id, &self.blackboard, external)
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
        self.start_quest_with_context(catalog_ref, catalog, quest_id, quest_events, &EmptyContext)
    }

    /// Start with a fallback host view for conditions and mutations.
    pub fn start_quest_with_context(
        &mut self,
        catalog_ref: AssetProductRef,
        catalog: &QuestCatalogAsset,
        quest_id: &str,
        quest_events: Option<&mut MessageWriter<QuestEvent>>,
        external: &dyn NarrativeContextView,
    ) -> Result<Vec<QuestEvent>, QuestError> {
        let bind = self.needs_binding(Some(catalog_ref), catalog)?;
        let other = self.catalog_and_dialogue_elements() + usize::from(bind);
        let events = self.quests.start_quest_within(
            catalog,
            quest_id,
            &mut self.blackboard,
            external,
            other,
        )?;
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
        command_events: Option<&mut MessageWriter<NarrativeCommandEvent>>,
        quest_events: Option<&mut MessageWriter<QuestEvent>>,
    ) -> Result<Vec<QuestEvent>, QuestError> {
        self.evaluate_quests_with_context(
            tick,
            (catalog_ref, catalog),
            effects,
            command_events,
            quest_events,
            &EmptyContext,
        )
    }

    /// Evaluate using local state over the host and route rewards through confirmed effects.
    pub fn evaluate_quests_with_context(
        &mut self,
        tick: u64,
        (catalog_ref, catalog): (AssetProductRef, &QuestCatalogAsset),
        effects: &mut NarrativeConfirmedEffects,
        mut command_events: Option<&mut MessageWriter<NarrativeCommandEvent>>,
        quest_events: Option<&mut MessageWriter<QuestEvent>>,
        external: &dyn NarrativeContextView,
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
                external,
                DEFAULT_MAX_QUEST_CASCADE_OPS,
                other,
            )?
        } else {
            let mut quests = self.quests.clone();
            let mut blackboard = self.blackboard.clone();
            let events = quests.evaluate_with_limits(
                catalog,
                &mut blackboard,
                external,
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
        self.restore_snapshot_with_context(
            snapshot,
            dialogue_graph,
            quest_catalogs,
            policy,
            &EmptyContext,
        )
    }

    /// Reconcile against restored host state without persisting the external view.
    pub fn restore_snapshot_with_context(
        &mut self,
        snapshot: &NarrativeSnapshot,
        dialogue_graph: Option<&DialogueGraphAsset>,
        quest_catalogs: &[&QuestCatalogAsset],
        policy: ContentMismatchPolicy,
        external: &dyn NarrativeContextView,
    ) -> Result<(), NarrativeRestoreError> {
        snapshot.validate()?;
        let active_dialogue = match (&snapshot.active_dialogue, dialogue_graph) {
            (Some(_), Some(graph)) => snapshot
                .restore_dialogue_with_context(graph, policy, external)?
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

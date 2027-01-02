//! Persistent, stable-identity narrative snapshots (`NarrativeSnapshot`) for `nara_save` `NSAV v1`.
//!
//! Snapshots store ONLY stable asset product references (`AssetProductRef`), BLAKE3 content
//! digests (`ContentDigest`), and stable string IDs (`node_id`, `quest_id`, `stage_id`,
//! `objective_id`). Process-local `Handle`, `Entity`, and raw `Vec` indices are never stored.

use std::collections::{BTreeMap, BTreeSet};

use nara_core::source::AssetProductRef;
use nara_reflect::SchemaValue;
use thiserror::Error;

use crate::{
    blackboard::{
        BlackboardError, EmptyContext, NarrativeBlackboard, NarrativeCommand, NarrativeContextView,
        OverlayContextView,
    },
    dialogue::{DialogueGraphAsset, DialogueSession, DialogueWaitState},
    digest::ContentDigest,
    limits::{
        MAX_CATALOG_RECORDS, MAX_NODE_CHOICES, MAX_OBJECTIVE_TARGET, MAX_PENDING_COMMANDS,
        MAX_QUEST_TRACKER_ENTRIES, MAX_SNAPSHOT_COLLECTION_ELEMENTS, MAX_STAGE_OBJECTIVES,
        NarrativeValidationError, SnapshotElements, validate_identifier,
    },
    quest::{QuestCatalogAsset, QuestState, QuestTracker, initial_stage_progress},
};

/// Alias for persistent quest state in snapshots.
pub type QuestStateSnapshot = QuestState;

/// Unacknowledged dialogue command stored in a [`DialogueSessionSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, SchemaValue)]
#[schema(crate = "nara_reflect")]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PendingNarrativeCommand {
    pub sequence: u64,
    pub command: NarrativeCommand,
}

/// Persistent cursor snapshot of an active [`DialogueSession`].
#[derive(Debug, Clone, PartialEq, Eq, SchemaValue)]
#[schema(crate = "nara_reflect")]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DialogueSessionSnapshot {
    pub graph: AssetProductRef,
    pub content_digest: ContentDigest,
    pub current_node_id: String,
    pub wait_state: DialogueWaitState,
    pub committed_sequence: u64,
    pub pending_commands: Vec<PendingNarrativeCommand>,
}

impl DialogueSessionSnapshot {
    /// Validates identifiers, choice/command budgets, and wait-state consistency.
    pub fn validate(&self) -> Result<(), NarrativeSnapshotError> {
        validate_identifier(&self.current_node_id, "snapshot current_node_id")?;
        if self.pending_commands.len() > MAX_PENDING_COMMANDS {
            return Err(NarrativeSnapshotError::TooManyPendingCommands {
                actual: self.pending_commands.len(),
            });
        }
        let mut last_seq = 0u64;
        for pending in &self.pending_commands {
            if pending.sequence == 0
                || pending.sequence <= last_seq
                || pending.sequence > self.committed_sequence
            {
                return Err(NarrativeSnapshotError::InvalidPendingCommandSequence);
            }
            pending.command.validate()?;
            last_seq = pending.sequence;
        }
        match &self.wait_state {
            DialogueWaitState::WaitingChoice {
                available_choice_ids,
            } => {
                if !self.pending_commands.is_empty() {
                    return Err(NarrativeSnapshotError::InvalidWaitState {
                        reason: "WaitingChoice must have empty pending_commands",
                    });
                }
                if available_choice_ids.is_empty() || available_choice_ids.len() > MAX_NODE_CHOICES
                {
                    return Err(NarrativeSnapshotError::InvalidAvailableChoices {
                        reason: "WaitingChoice requires between 1 and MAX_NODE_CHOICES choice IDs",
                    });
                }
                let mut seen = BTreeSet::new();
                for choice_id in available_choice_ids {
                    validate_identifier(choice_id, "snapshot available_choice_id")?;
                    if !seen.insert(choice_id.as_str()) {
                        return Err(NarrativeSnapshotError::InvalidAvailableChoices {
                            reason: "WaitingChoice contains duplicate choice IDs",
                        });
                    }
                }
            }
            DialogueWaitState::WaitingCommandAck { sequence } => {
                if *sequence == 0 || *sequence > self.committed_sequence {
                    return Err(NarrativeSnapshotError::InvalidPendingCommandSequence);
                }
                if self.pending_commands.len() != 1
                    || self.pending_commands[0].sequence != *sequence
                {
                    return Err(NarrativeSnapshotError::InvalidWaitState {
                        reason: "WaitingCommandAck requires a single matching pending command",
                    });
                }
            }
            DialogueWaitState::Ready | DialogueWaitState::Finished => {
                if !self.pending_commands.is_empty() {
                    return Err(NarrativeSnapshotError::InvalidWaitState {
                        reason: "non-WaitingCommandAck wait_state must have empty pending_commands",
                    });
                }
            }
        }
        Ok(())
    }
}

/// Content version anchor for one loaded [`QuestCatalogAsset`].
#[derive(Debug, Clone, PartialEq, Eq, SchemaValue)]
#[schema(crate = "nara_reflect")]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct QuestCatalogRecord {
    pub catalog_id: String,
    pub catalog: AssetProductRef,
    pub content_digest: ContentDigest,
}

/// Policy controlling how a saved narrative cursor or quest tracker reconciles against an updated
/// dialogue graph or quest catalog whose `content_digest` changed since the save was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentMismatchPolicy {
    /// Reject restoration whenever the loaded asset digest differs from the saved digest.
    Error,
    /// Reset surviving active progress to entry and retire deleted quest IDs.
    /// Terminal history is retained only for surviving IDs.
    ResetToEntry,
    /// Resume at the exact saved stable `node_id` / `stage_id` if it still exists in the updated
    /// asset, or error if the node, active quest, or stage was removed. Deleted
    /// terminal history is retired so a later binding cannot inherit it.
    ResumeIfNodeExists,
}

/// Result of reconciling a [`DialogueSession`] against a loaded [`DialogueGraphAsset`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileOutcome {
    ExactMatch,
    ResetToEntry,
    ResumedAtStableNode { node_id: String },
}

/// Result of reconciling one [`QuestCatalogAsset`] against its saved [`QuestCatalogRecord`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogReconcileOutcome {
    ExactMatch { catalog_id: String },
    ResetToEntry { catalog_id: String },
    ResumedStableStages { catalog_id: String },
    NewCatalog { catalog_id: String },
}

/// Validation errors for [`NarrativeSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NarrativeSnapshotError {
    #[error(transparent)]
    Validation(#[from] NarrativeValidationError),
    #[error(transparent)]
    Blackboard(#[from] BlackboardError),
    #[error("snapshot has {actual} pending commands, exceeding limit {MAX_PENDING_COMMANDS}")]
    TooManyPendingCommands { actual: usize },
    #[error(
        "snapshot pending command sequences must be strictly increasing and <= committed_sequence"
    )]
    InvalidPendingCommandSequence,
    #[error("snapshot dialogue wait_state is inconsistent: {reason}")]
    InvalidWaitState { reason: &'static str },
    #[error("snapshot dialogue available_choice_ids is invalid: {reason}")]
    InvalidAvailableChoices { reason: &'static str },
    #[error("snapshot has {actual} tracked quests, exceeding limit {MAX_QUEST_TRACKER_ENTRIES}")]
    TooManyQuests { actual: usize },
    #[error(
        "snapshot quest '{quest_id}' has {actual} objective entries, exceeding limit {MAX_STAGE_OBJECTIVES}"
    )]
    TooManyObjectiveEntries { quest_id: String, actual: usize },
    #[error(
        "snapshot quest '{quest_id}' objective '{objective_id}' progress {progress} must be in 0..={MAX_OBJECTIVE_TARGET}"
    )]
    InvalidObjectiveProgress {
        quest_id: String,
        objective_id: String,
        progress: i64,
    },
    #[error("snapshot has {actual} catalog records, exceeding limit {MAX_CATALOG_RECORDS}")]
    TooManyCatalogRecords { actual: usize },
    #[error("snapshot contains duplicate quest catalog record '{catalog_id}'")]
    DuplicateCatalogRecord { catalog_id: String },
    #[error(
        "snapshot total collection elements ({actual}) exceeds unified cap {MAX_SNAPSHOT_COLLECTION_ELEMENTS}"
    )]
    CollectionBudgetExceeded { actual: usize },
}

/// Errors returned while restoring live narrative state from a [`NarrativeSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NarrativeRestoreError {
    #[error("missing registered quest catalog '{catalog_id}'")]
    MissingQuestCatalog { catalog_id: String },
    #[error("no bound catalog contains saved quest '{quest_id}'")]
    MissingQuest { quest_id: String },
    #[error("multiple loaded catalogs have id '{catalog_id}'")]
    DuplicateQuestCatalog { catalog_id: String },
    #[error("quest '{quest_id}' belongs to multiple loaded catalogs")]
    QuestIdConflict { quest_id: String },
    #[error(transparent)]
    Snapshot(#[from] NarrativeSnapshotError),
    #[error("content digest mismatch for '{asset_id}' (saved {expected}, loaded {actual})")]
    ContentDigestMismatch {
        asset_id: String,
        expected: ContentDigest,
        actual: ContentDigest,
    },
    #[error("cannot resume narrative session: stable node '{node_id}' no longer exists")]
    MissingResumeNode { node_id: String },
    #[error("saved dialogue wait_state is incompatible with node '{node_id}': {reason}")]
    IncompatibleWaitState {
        node_id: String,
        reason: &'static str,
    },
    #[error(
        "cannot resume quest '{quest_id}': stable stage '{stage_id}' no longer exists in catalog '{catalog_id}'"
    )]
    MissingResumeStage {
        catalog_id: String,
        quest_id: String,
        stage_id: String,
    },
    #[error(
        "saved quest '{quest_id}' stage '{stage_id}' objective '{objective_id}' has invalid progress {progress} in catalog '{catalog_id}'"
    )]
    InvalidQuestProgress {
        catalog_id: String,
        quest_id: String,
        stage_id: String,
        objective_id: String,
        progress: i64,
    },
}

/// Persistent pure-data narrative snapshot suitable for embedding inside any `nara_save`
/// `#[derive(Schema)]` save root (`NSAV v1`).
#[derive(Debug, Clone, Default, PartialEq, Eq, SchemaValue)]
#[schema(crate = "nara_reflect")]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct NarrativeSnapshot {
    pub blackboard: NarrativeBlackboard,
    pub active_dialogue: Option<DialogueSessionSnapshot>,
    pub quests: BTreeMap<String, QuestStateSnapshot>,
    pub quest_catalogs: Vec<QuestCatalogRecord>,
    #[cfg_attr(feature = "serde", serde(default))]
    pub committed_effect_sequence: u64,
}

pub(crate) struct ReconciledQuests {
    pub tracker: QuestTracker,
    pub outcomes: Vec<CatalogReconcileOutcome>,
    #[cfg(feature = "runtime")]
    pub bound_ids: BTreeSet<String>,
    #[cfg(feature = "runtime")]
    pub digests: BTreeMap<String, (AssetProductRef, ContentDigest)>,
}

impl NarrativeSnapshot {
    /// Captures and validates a complete snapshot from live pure-data narrative state.
    pub fn capture(
        blackboard: &NarrativeBlackboard,
        active_dialogue: Option<&DialogueSession>,
        quests: &QuestTracker,
        quest_catalogs: Vec<QuestCatalogRecord>,
    ) -> Result<Self, NarrativeSnapshotError> {
        let committed_effect_sequence = active_dialogue.map_or(0, DialogueSession::sequence);
        Self::capture_with_effect_sequence(
            blackboard,
            active_dialogue,
            quests,
            quest_catalogs,
            committed_effect_sequence,
        )
    }

    /// Captures and validates a complete snapshot including the monotonic `committed_effect_sequence`.
    pub fn capture_with_effect_sequence(
        blackboard: &NarrativeBlackboard,
        active_dialogue: Option<&DialogueSession>,
        quests: &QuestTracker,
        quest_catalogs: Vec<QuestCatalogRecord>,
        committed_effect_sequence: u64,
    ) -> Result<Self, NarrativeSnapshotError> {
        let mut sorted_catalogs = quest_catalogs;
        sorted_catalogs.sort_unstable_by(|a, b| a.catalog_id.cmp(&b.catalog_id));
        let active_dialogue = active_dialogue.map(DialogueSession::to_snapshot);
        let committed_effect_sequence = committed_effect_sequence
            .max(active_dialogue.as_ref().map_or(0, |d| d.committed_sequence));
        let snapshot = Self {
            blackboard: blackboard.clone(),
            active_dialogue,
            quests: quests.states().clone(),
            quest_catalogs: sorted_catalogs,
            committed_effect_sequence,
        };
        snapshot.validate()?;
        Ok(snapshot)
    }

    /// Counts all nested collection elements to enforce the unified `<= 65_536` postcard budget.
    #[must_use]
    pub fn total_collection_elements(&self) -> usize {
        let total = self.active_dialogue.as_ref().map_or(0, |dialogue| {
            SnapshotElements::dialogue(&dialogue.wait_state, &dialogue.pending_commands)
        });
        SnapshotElements::count(self.quests.values()).total(
            self.blackboard.len(),
            self.quest_catalogs.len(),
            total,
        )
    }

    /// Validates all nested identifiers, capacities, command sequences, and the unified
    /// `MAX_SNAPSHOT_COLLECTION_ELEMENTS` (`<= 65_536`) budget.
    pub fn validate(&self) -> Result<(), NarrativeSnapshotError> {
        self.blackboard.validate()?;

        if let Some(dialogue) = &self.active_dialogue {
            dialogue.validate()?;
        }

        if self.quests.len() > MAX_QUEST_TRACKER_ENTRIES {
            return Err(NarrativeSnapshotError::TooManyQuests {
                actual: self.quests.len(),
            });
        }
        for (quest_id, state) in &self.quests {
            validate_identifier(quest_id, "snapshot quest_id")?;
            if let QuestState::Active { stage_id, progress } = state {
                validate_identifier(stage_id, "snapshot stage_id")?;
                if progress.len() > MAX_STAGE_OBJECTIVES {
                    return Err(NarrativeSnapshotError::TooManyObjectiveEntries {
                        quest_id: quest_id.clone(),
                        actual: progress.len(),
                    });
                }
                for (obj_id, &count) in progress {
                    validate_identifier(obj_id, "snapshot objective_id")?;
                    if !(0..=MAX_OBJECTIVE_TARGET).contains(&count) {
                        return Err(NarrativeSnapshotError::InvalidObjectiveProgress {
                            quest_id: quest_id.clone(),
                            objective_id: obj_id.clone(),
                            progress: count,
                        });
                    }
                }
            }
        }

        if self.quest_catalogs.len() > MAX_CATALOG_RECORDS {
            return Err(NarrativeSnapshotError::TooManyCatalogRecords {
                actual: self.quest_catalogs.len(),
            });
        }
        let mut seen_catalogs = BTreeSet::new();
        let mut seen_products = BTreeSet::new();
        for record in &self.quest_catalogs {
            validate_identifier(&record.catalog_id, "snapshot catalog_id")?;
            if !seen_catalogs.insert(record.catalog_id.as_str())
                || !seen_products.insert(record.catalog)
            {
                return Err(NarrativeSnapshotError::DuplicateCatalogRecord {
                    catalog_id: record.catalog_id.clone(),
                });
            }
        }

        SnapshotElements::check(self.total_collection_elements())
            .map_err(|actual| NarrativeSnapshotError::CollectionBudgetExceeded { actual })
    }

    /// Restores the active dialogue session (if any) against `graph` using `policy`.
    pub fn restore_dialogue(
        &self,
        graph: &DialogueGraphAsset,
        policy: ContentMismatchPolicy,
    ) -> Result<Option<(DialogueSession, ReconcileOutcome)>, NarrativeRestoreError> {
        self.restore_dialogue_with_context(graph, policy, &EmptyContext)
    }

    /// Reconcile using the saved blackboard layered over the restored host state.
    pub fn restore_dialogue_with_context(
        &self,
        graph: &DialogueGraphAsset,
        policy: ContentMismatchPolicy,
        external: &dyn NarrativeContextView,
    ) -> Result<Option<(DialogueSession, ReconcileOutcome)>, NarrativeRestoreError> {
        self.validate()?;
        let Some(dialogue) = &self.active_dialogue else {
            return Ok(None);
        };
        let restored = DialogueSession::from_snapshot(
            dialogue,
            graph,
            &OverlayContextView::new(&self.blackboard, external),
            policy,
        )?;
        Ok(Some(restored))
    }

    /// Restores the [`QuestTracker`] and reconciles every loaded catalog against saved digests.
    pub fn restore_quest_tracker(
        &self,
        catalogs: &[&QuestCatalogAsset],
        policy: ContentMismatchPolicy,
    ) -> Result<(QuestTracker, Vec<CatalogReconcileOutcome>), NarrativeRestoreError> {
        let restored = self.reconcile_quests(catalogs, policy, self.quest_catalogs.is_empty())?;
        Ok((restored.tracker, restored.outcomes))
    }

    pub(crate) fn reconcile_quests(
        &self,
        catalogs: &[&QuestCatalogAsset],
        policy: ContentMismatchPolicy,
        standalone: bool,
    ) -> Result<ReconciledQuests, NarrativeRestoreError> {
        self.validate()?;
        let mut loaded = BTreeMap::new();
        let mut quest_ids = BTreeSet::new();
        for &catalog in catalogs {
            if loaded.insert(catalog.catalog_id(), catalog).is_some() {
                return Err(NarrativeRestoreError::DuplicateQuestCatalog {
                    catalog_id: catalog.catalog_id().into(),
                });
            }
            for quest in catalog.quests() {
                if !quest_ids.insert(quest.quest_id.as_str()) {
                    return Err(NarrativeRestoreError::QuestIdConflict {
                        quest_id: quest.quest_id.clone(),
                    });
                }
            }
        }
        // A standalone tracker can be captured without any product records.
        // Runtime state always requires an explicit binding for each retained quest.
        let mut covered = if standalone {
            quest_ids
        } else {
            BTreeSet::new()
        };
        let mut saved_digests = BTreeMap::new();
        #[cfg(feature = "runtime")]
        let mut digests = BTreeMap::new();
        for record in &self.quest_catalogs {
            let catalog = loaded.get(record.catalog_id.as_str()).ok_or_else(|| {
                NarrativeRestoreError::MissingQuestCatalog {
                    catalog_id: record.catalog_id.clone(),
                }
            })?;
            covered.extend(catalog.quests().iter().map(|q| q.quest_id.as_str()));
            saved_digests.insert(record.catalog_id.as_str(), record.content_digest);
            #[cfg(feature = "runtime")]
            digests.insert(
                record.catalog_id.clone(),
                (record.catalog, catalog.content_digest()),
            );
        }

        let mut states = self.quests.clone();
        let mut outcomes = Vec::with_capacity(catalogs.len());

        for &catalog in catalogs {
            let Some(&saved_digest) = saved_digests.get(catalog.catalog_id()) else {
                // A loose tracker without product records still needs stage validation.
                if standalone {
                    validate_active_quests_against_catalog(catalog, &states)?;
                }
                outcomes.push(CatalogReconcileOutcome::NewCatalog {
                    catalog_id: catalog.catalog_id().to_owned(),
                });
                continue;
            };
            if saved_digest == catalog.content_digest() {
                validate_active_quests_against_catalog(catalog, &states)?;
                outcomes.push(CatalogReconcileOutcome::ExactMatch {
                    catalog_id: catalog.catalog_id().to_owned(),
                });
                continue;
            }
            match policy {
                ContentMismatchPolicy::Error => {
                    return Err(NarrativeRestoreError::ContentDigestMismatch {
                        asset_id: catalog.catalog_id().to_owned(),
                        expected: saved_digest,
                        actual: catalog.content_digest(),
                    });
                }
                ContentMismatchPolicy::ResetToEntry => {
                    for quest in catalog.quests() {
                        if let Some(QuestState::Active { .. }) = states.get(&quest.quest_id) {
                            let first = quest.first_stage();
                            states.insert(
                                quest.quest_id.clone(),
                                QuestState::Active {
                                    stage_id: first.stage_id.clone(),
                                    progress: initial_stage_progress(first),
                                },
                            );
                        }
                    }
                    outcomes.push(CatalogReconcileOutcome::ResetToEntry {
                        catalog_id: catalog.catalog_id().to_owned(),
                    });
                }
                ContentMismatchPolicy::ResumeIfNodeExists => {
                    for quest in catalog.quests() {
                        let Some(QuestState::Active { stage_id, progress }) =
                            states.get_mut(&quest.quest_id)
                        else {
                            continue;
                        };
                        let Some(stage) = quest.stage(stage_id) else {
                            return Err(NarrativeRestoreError::MissingResumeStage {
                                catalog_id: catalog.catalog_id().to_owned(),
                                quest_id: quest.quest_id.clone(),
                                stage_id: stage_id.clone(),
                            });
                        };
                        // Preserve surviving objective progress by stable objective_id, clamp to
                        // updated target_count, and initialize any newly added objectives to 0.
                        let mut reconciled = BTreeMap::new();
                        for obj in &stage.objectives {
                            let prev = progress.get(&obj.objective_id).copied().unwrap_or(0);
                            reconciled
                                .insert(obj.objective_id.clone(), prev.clamp(0, obj.target_count));
                        }
                        *progress = reconciled;
                    }
                    outcomes.push(CatalogReconcileOutcome::ResumedStableStages {
                        catalog_id: catalog.catalog_id().to_owned(),
                    });
                }
            }
        }

        // Retain terminal history only for surviving IDs. Resume requires every
        // active quest, while reset retires deleted quests without firing hooks.
        if let Some((id, _)) = states.iter().find(|(id, state)| {
            !covered.contains(id.as_str())
                && (policy == ContentMismatchPolicy::Error
                    || (state.is_active() && policy == ContentMismatchPolicy::ResumeIfNodeExists))
        }) {
            return Err(NarrativeRestoreError::MissingQuest {
                quest_id: id.clone(),
            });
        }
        states.retain(|id, _| covered.contains(id.as_str()));
        let tracker = QuestTracker::from_states(states)
            .map_err(|actual| NarrativeSnapshotError::CollectionBudgetExceeded { actual })?;
        Ok(ReconciledQuests {
            tracker,
            outcomes,
            #[cfg(feature = "runtime")]
            bound_ids: covered.into_iter().map(str::to_owned).collect(),
            #[cfg(feature = "runtime")]
            digests,
        })
    }
}

fn validate_active_quests_against_catalog(
    catalog: &QuestCatalogAsset,
    states: &BTreeMap<String, QuestState>,
) -> Result<(), NarrativeRestoreError> {
    for quest in catalog.quests() {
        let Some(QuestState::Active { stage_id, progress }) = states.get(&quest.quest_id) else {
            continue;
        };
        let Some(stage) = quest.stage(stage_id) else {
            return Err(NarrativeRestoreError::MissingResumeStage {
                catalog_id: catalog.catalog_id().to_owned(),
                quest_id: quest.quest_id.clone(),
                stage_id: stage_id.clone(),
            });
        };
        for (obj_id, &count) in progress {
            let Some(obj) = stage
                .objectives
                .iter()
                .find(|candidate| candidate.objective_id == *obj_id)
            else {
                return Err(NarrativeRestoreError::InvalidQuestProgress {
                    catalog_id: catalog.catalog_id().to_owned(),
                    quest_id: quest.quest_id.clone(),
                    stage_id: stage_id.clone(),
                    objective_id: obj_id.clone(),
                    progress: count,
                });
            };
            if !(0..=obj.target_count).contains(&count) {
                return Err(NarrativeRestoreError::InvalidQuestProgress {
                    catalog_id: catalog.catalog_id().to_owned(),
                    quest_id: quest.quest_id.clone(),
                    stage_id: stage_id.clone(),
                    objective_id: obj_id.clone(),
                    progress: count,
                });
            }
        }
    }
    Ok(())
}

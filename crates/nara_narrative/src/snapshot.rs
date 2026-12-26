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
    blackboard::{BlackboardError, NarrativeBlackboard, NarrativeCommand},
    dialogue::{DialogueGraphAsset, DialogueSession, DialogueWaitState},
    digest::ContentDigest,
    limits::{
        MAX_CATALOG_RECORDS, MAX_PENDING_COMMANDS, MAX_QUEST_TRACKER_ENTRIES,
        MAX_SNAPSHOT_COLLECTION_ELEMENTS, MAX_STAGE_OBJECTIVES, NarrativeValidationError,
        validate_identifier,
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
    /// Reset cursor/active progress for the changed asset back to its entry point.
    ResetToEntry,
    /// Resume at the exact saved stable `node_id` / `stage_id` if it still exists in the updated
    /// asset (immune to inserted/reordered nodes shifting array indices), or error if removed.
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
    #[error("snapshot has {actual} tracked quests, exceeding limit {MAX_QUEST_TRACKER_ENTRIES}")]
    TooManyQuests { actual: usize },
    #[error(
        "snapshot quest '{quest_id}' has {actual} objective entries, exceeding limit {MAX_STAGE_OBJECTIVES}"
    )]
    TooManyObjectiveEntries { quest_id: String, actual: usize },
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
    #[error(
        "cannot resume quest '{quest_id}': stable stage '{stage_id}' no longer exists in catalog '{catalog_id}'"
    )]
    MissingResumeStage {
        catalog_id: String,
        quest_id: String,
        stage_id: String,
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
}

impl NarrativeSnapshot {
    /// Captures and validates a complete snapshot from live pure-data narrative state.
    pub fn capture(
        blackboard: &NarrativeBlackboard,
        active_dialogue: Option<&DialogueSession>,
        quests: &QuestTracker,
        quest_catalogs: Vec<QuestCatalogRecord>,
    ) -> Result<Self, NarrativeSnapshotError> {
        let mut sorted_catalogs = quest_catalogs;
        sorted_catalogs.sort_by(|a, b| a.catalog_id.cmp(&b.catalog_id));
        let snapshot = Self {
            blackboard: blackboard.clone(),
            active_dialogue: active_dialogue.map(DialogueSession::to_snapshot),
            quests: quests.states().clone(),
            quest_catalogs: sorted_catalogs,
        };
        snapshot.validate()?;
        Ok(snapshot)
    }

    /// Counts all nested collection elements to enforce the unified `<= 65_536` postcard budget.
    #[must_use]
    pub fn total_collection_elements(&self) -> usize {
        let mut total = self.blackboard.len();
        if let Some(dialogue) = &self.active_dialogue {
            if let DialogueWaitState::WaitingChoice {
                available_choice_ids,
            } = &dialogue.wait_state
            {
                total = total.saturating_add(available_choice_ids.len());
            }
            total = total.saturating_add(dialogue.pending_commands.len());
            for pending in &dialogue.pending_commands {
                total = total.saturating_add(pending.command.args.len());
            }
        }
        total = total.saturating_add(self.quests.len());
        for state in self.quests.values() {
            if let QuestState::Active { progress, .. } = state {
                total = total.saturating_add(progress.len());
            }
        }
        total = total.saturating_add(self.quest_catalogs.len());
        total
    }

    /// Validates all nested identifiers, capacities, command sequences, and the unified
    /// `MAX_SNAPSHOT_COLLECTION_ELEMENTS` (`<= 65_536`) budget.
    pub fn validate(&self) -> Result<(), NarrativeSnapshotError> {
        self.blackboard.validate()?;

        if let Some(dialogue) = &self.active_dialogue {
            validate_identifier(&dialogue.current_node_id, "snapshot current_node_id")?;
            if let DialogueWaitState::WaitingChoice {
                available_choice_ids,
            } = &dialogue.wait_state
            {
                for choice_id in available_choice_ids {
                    validate_identifier(choice_id, "snapshot available_choice_id")?;
                }
            }
            if dialogue.pending_commands.len() > MAX_PENDING_COMMANDS {
                return Err(NarrativeSnapshotError::TooManyPendingCommands {
                    actual: dialogue.pending_commands.len(),
                });
            }
            let mut last_seq = 0u64;
            for pending in &dialogue.pending_commands {
                if pending.sequence == 0
                    || pending.sequence <= last_seq
                    || pending.sequence > dialogue.committed_sequence
                {
                    return Err(NarrativeSnapshotError::InvalidPendingCommandSequence);
                }
                pending.command.validate()?;
                last_seq = pending.sequence;
            }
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
                for obj_id in progress.keys() {
                    validate_identifier(obj_id, "snapshot objective_id")?;
                }
            }
        }

        if self.quest_catalogs.len() > MAX_CATALOG_RECORDS {
            return Err(NarrativeSnapshotError::TooManyCatalogRecords {
                actual: self.quest_catalogs.len(),
            });
        }
        let mut seen_catalogs = BTreeSet::new();
        for record in &self.quest_catalogs {
            validate_identifier(&record.catalog_id, "snapshot catalog_id")?;
            if !seen_catalogs.insert(record.catalog_id.as_str()) {
                return Err(NarrativeSnapshotError::DuplicateCatalogRecord {
                    catalog_id: record.catalog_id.clone(),
                });
            }
        }

        let total = self.total_collection_elements();
        if total > MAX_SNAPSHOT_COLLECTION_ELEMENTS {
            return Err(NarrativeSnapshotError::CollectionBudgetExceeded { actual: total });
        }
        Ok(())
    }

    /// Restores the active dialogue session (if any) against `graph` using `policy`.
    pub fn restore_dialogue(
        &self,
        graph: &DialogueGraphAsset,
        policy: ContentMismatchPolicy,
    ) -> Result<Option<(DialogueSession, ReconcileOutcome)>, NarrativeRestoreError> {
        self.validate()?;
        let Some(dialogue) = &self.active_dialogue else {
            return Ok(None);
        };
        let restored = DialogueSession::from_snapshot(dialogue, graph, policy)?;
        Ok(Some(restored))
    }

    /// Restores the [`QuestTracker`] and reconciles every loaded catalog against saved digests.
    pub fn restore_quest_tracker(
        &self,
        catalogs: &[&QuestCatalogAsset],
        policy: ContentMismatchPolicy,
    ) -> Result<(QuestTracker, Vec<CatalogReconcileOutcome>), NarrativeRestoreError> {
        self.validate()?;
        let saved_digests: BTreeMap<&str, ContentDigest> = self
            .quest_catalogs
            .iter()
            .map(|r| (r.catalog_id.as_str(), r.content_digest))
            .collect();

        let mut states = self.quests.clone();
        let mut outcomes = Vec::with_capacity(catalogs.len());

        for &catalog in catalogs {
            let Some(&saved_digest) = saved_digests.get(catalog.catalog_id()) else {
                outcomes.push(CatalogReconcileOutcome::NewCatalog {
                    catalog_id: catalog.catalog_id().to_owned(),
                });
                continue;
            };
            if saved_digest == catalog.content_digest() {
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

        Ok((QuestTracker::from_states(states), outcomes))
    }
}

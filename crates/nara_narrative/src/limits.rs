//! Shared narrative budgets and identifier/string validation rules.

use thiserror::Error;

/// Maximum number of entries in a [`crate::NarrativeBlackboard`].
pub const MAX_BLACKBOARD_ENTRIES: usize = 4_096;

/// Maximum UTF-8 byte length of a narrative text value.
pub const MAX_STRING_BYTES: usize = 4_096;

/// Maximum UTF-8 byte length of a stable narrative identifier or localization key.
pub const MAX_ID_BYTES: usize = 256;

/// Maximum nesting depth of a [`crate::NarrativeCondition`] tree.
pub const MAX_CONDITION_DEPTH: usize = 16;

/// Maximum direct children in a single `All` or `Any` condition node.
pub const MAX_CONDITION_CHILDREN: usize = 64;

/// Maximum number of nodes in a [`crate::DialogueGraphAsset`].
pub const MAX_DIALOGUE_NODES: usize = 4_096;

/// Maximum number of options in a single `Choice` node.
pub const MAX_NODE_CHOICES: usize = 64;

/// Maximum number of format arguments bound to a single line, choice, or objective.
pub const MAX_NODE_ARGS: usize = 32;

/// Maximum number of mutations in a single `Mutate` node or quest lifecycle hook.
pub const MAX_MUTATIONS_PER_NODE: usize = 64;

/// Maximum number of key-value arguments on a single [`crate::NarrativeCommand`].
pub const MAX_COMMAND_ARGS: usize = 32;

/// Maximum number of quests in a [`crate::QuestCatalogAsset`].
pub const MAX_QUESTS: usize = 2_048;

/// Maximum number of prerequisites declared by a single quest.
pub const MAX_QUEST_PREREQUISITES: usize = 32;

/// Maximum number of stages declared by a single quest.
pub const MAX_QUEST_STAGES: usize = 64;

/// Maximum number of objectives declared by a single quest stage.
pub const MAX_STAGE_OBJECTIVES: usize = 32;

/// Maximum objective target count (must be `>= 1`).
pub const MAX_OBJECTIVE_TARGET: i64 = 1_000_000_000;

/// Maximum number of reward commands emitted on quest completion.
pub const MAX_QUEST_REWARD_COMMANDS: usize = 32;

/// Maximum number of tracked quests in a [`crate::QuestTracker`].
pub const MAX_QUEST_TRACKER_ENTRIES: usize = 2_048;

/// Maximum number of unacknowledged commands stored in a session snapshot.
pub const MAX_PENDING_COMMANDS: usize = 256;

/// Maximum number of quest catalog digest records in a [`crate::NarrativeSnapshot`].
pub const MAX_CATALOG_RECORDS: usize = 256;

/// Unified collection element cap across an entire [`crate::NarrativeSnapshot`], strictly
/// matching `nara_reflect::DEFAULT_MAX_POSTCARD_ELEMENTS` (`65_536`).
pub const MAX_SNAPSHOT_COLLECTION_ELEMENTS: usize = 65_536;

// Pure data builds validate the same budget without pulling in the cooked codec.
#[cfg(feature = "cooked")]
const _: () =
    assert!(MAX_SNAPSHOT_COLLECTION_ELEMENTS == nara_reflect::DEFAULT_MAX_POSTCARD_ELEMENTS);

/// Default deterministic per-`step()` operation budget for [`crate::DialogueSession`].
pub const DEFAULT_MAX_STEP_OPS: u32 = 256;

/// Default deterministic cascade operation budget for [`crate::QuestTracker::evaluate`].
pub const DEFAULT_MAX_QUEST_CASCADE_OPS: u32 = 1_024;

/// Independent cap on quest, prerequisite, objective and condition visits per evaluation.
pub const MAX_QUEST_SCAN_OPS: usize = 262_144;

/// Maximum size of a cooked `NDLG v1` payload in bytes (8 MiB).
pub const MAX_NDLG_BYTES: usize = 8 * 1024 * 1024;

/// Maximum size of a cooked `NQST v1` payload in bytes (8 MiB).
pub const MAX_NQST_BYTES: usize = 8 * 1024 * 1024;

/// Maximum size of an authored `.dialogue.ron` or `.quest.ron` file in bytes (4 MiB).
pub const MAX_NARRATIVE_SOURCE_BYTES: usize = 4 * 1024 * 1024;

/// Validation errors shared across blackboard values, conditions, mutations, and commands.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NarrativeValidationError {
    #[error("{kind} must not be empty")]
    EmptyIdentifier { kind: &'static str },
    #[error("{kind} '{value}' contains control characters")]
    ControlCharacters { kind: &'static str, value: String },
    #[error("{kind} exceeds maximum length of {limit} bytes (got {actual})")]
    TextTooLong {
        kind: &'static str,
        limit: usize,
        actual: usize,
    },
    #[error("condition nesting depth exceeds maximum of {MAX_CONDITION_DEPTH}")]
    ConditionTooDeep,
    #[error("condition combinator has {actual} children, exceeding limit {MAX_CONDITION_CHILDREN}")]
    TooManyConditionChildren { actual: usize },
    #[error("command '{command_id}' has {actual} args, exceeding limit {MAX_COMMAND_ARGS}")]
    TooManyCommandArgs { command_id: String, actual: usize },
    #[error("plural_count literal must be Int, found {found}")]
    InvalidPluralCountLiteral { found: &'static str },
}

/// Validates a non-empty stable identifier (node ID, quest ID, key, localization key).
pub fn validate_identifier(
    value: &str,
    kind: &'static str,
) -> Result<(), NarrativeValidationError> {
    if value.is_empty() {
        return Err(NarrativeValidationError::EmptyIdentifier { kind });
    }
    if value.len() > MAX_ID_BYTES {
        return Err(NarrativeValidationError::TextTooLong {
            kind,
            limit: MAX_ID_BYTES,
            actual: value.len(),
        });
    }
    if value.chars().any(char::is_control) {
        return Err(NarrativeValidationError::ControlCharacters {
            kind,
            value: value.to_owned(),
        });
    }
    Ok(())
}

/// Validates a bounded UTF-8 text value.
pub fn validate_text(value: &str, kind: &'static str) -> Result<(), NarrativeValidationError> {
    if value.len() > MAX_STRING_BYTES {
        return Err(NarrativeValidationError::TextTooLong {
            kind,
            limit: MAX_STRING_BYTES,
            actual: value.len(),
        });
    }
    Ok(())
}

/// Cached quest contribution. All other live counts come from the current transaction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SnapshotElements(usize);

impl SnapshotElements {
    pub(crate) fn quest(state: &crate::QuestState) -> usize {
        match state {
            crate::QuestState::Active { progress, .. } => 1 + progress.len(),
            _ => 1,
        }
    }

    pub(crate) fn count<'a>(states: impl Iterator<Item = &'a crate::QuestState>) -> Self {
        Self(states.map(Self::quest).sum())
    }

    pub(crate) fn total(self, board: usize, catalogs: usize, dialogue: usize) -> usize {
        self.0
            .saturating_add(board)
            .saturating_add(catalogs)
            .saturating_add(dialogue)
    }

    pub(crate) fn dialogue(
        wait: &crate::DialogueWaitState,
        pending: &[crate::PendingNarrativeCommand],
    ) -> usize {
        let choices = match wait {
            crate::DialogueWaitState::WaitingChoice {
                available_choice_ids,
            } => available_choice_ids.len(),
            _ => 0,
        };
        pending.iter().fold(choices, |count, item| {
            count.saturating_add(1 + item.command.args.len())
        })
    }

    pub(crate) fn replace(self, old: usize, new: usize) -> Self {
        Self(self.0 - old + new)
    }

    pub(crate) fn admit(self, other: usize) -> Result<Self, usize> {
        Self::check(self.0.saturating_add(other))?;
        Ok(self)
    }

    pub(crate) fn check(total: usize) -> Result<(), usize> {
        if total > MAX_SNAPSHOT_COLLECTION_ELEMENTS {
            Err(total)
        } else {
            Ok(())
        }
    }
}

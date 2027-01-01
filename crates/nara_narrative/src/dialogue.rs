//! Pure-data dialogue graphs (`DialogueGraphAsset`) and deterministic stepping (`DialogueSession`).

use crate::{
    blackboard::{BlackboardError, NarrativeCommand, NarrativeValue},
    digest::ContentDigest,
    limits::MAX_PENDING_COMMANDS,
};
use nara_reflect::SchemaValue;
use std::collections::BTreeMap;
use thiserror::Error;

mod asset;
mod session;

pub use asset::{
    DialogueChoiceOption, DialogueGraphAsset, DialogueNode, DialogueNodeKind,
    DialogueValidationError, NarrativeArgSource,
};
pub use session::DialogueSession;

/// Explicit wait state of a [`DialogueSession`].
#[derive(Debug, Clone, PartialEq, Eq, SchemaValue)]
#[schema(crate = "nara_reflect")]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum DialogueWaitState {
    #[schema(discriminant = 0)]
    Ready,
    #[schema(discriminant = 1)]
    WaitingChoice { available_choice_ids: Vec<String> },
    #[schema(discriminant = 2)]
    WaitingCommandAck { sequence: u64 },
    #[schema(discriminant = 3)]
    Finished,
}

/// One resolved choice option returned by [`DialogueStepOutcome::Choices`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedChoiceOption {
    pub choice_id: String,
    pub text_key: String,
    pub resolved_args: BTreeMap<String, NarrativeValue>,
    pub plural_count: Option<i64>,
}

/// Observable deterministic output of [`DialogueSession::step`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialogueStepOutcome {
    Line {
        node_id: String,
        speaker_key: Option<String>,
        text_key: String,
        resolved_args: BTreeMap<String, NarrativeValue>,
        plural_count: Option<i64>,
    },
    Choices {
        node_id: String,
        prompt_key: Option<String>,
        prompt_args: BTreeMap<String, NarrativeValue>,
        prompt_plural_count: Option<i64>,
        options: Vec<ResolvedChoiceOption>,
    },
    Command {
        node_id: String,
        sequence: u64,
        command: NarrativeCommand,
    },
    Finished {
        node_id: String,
    },
}

/// Errors returned while stepping, choosing, or acknowledging commands in a [`DialogueSession`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NarrativeStepError {
    #[error("dialogue step requires {actual} snapshot elements")]
    CollectionBudgetExceeded { actual: usize },
    #[error(
        "dialogue graph content digest mismatch (session expects {expected}, asset has {actual})"
    )]
    ContentDigestMismatch {
        expected: ContentDigest,
        actual: ContentDigest,
    },
    #[error("dialogue session is waiting for a player choice")]
    AwaitingChoice,
    #[error("dialogue session is waiting for command ack sequence {sequence}")]
    AwaitingCommandAck { sequence: u64 },
    #[error("dialogue session is not currently waiting for a choice")]
    NotAwaitingChoice,
    #[error("dialogue session is not currently waiting for a command ack")]
    NotAwaitingCommandAck,
    #[error("dialogue session has already finished")]
    SessionFinished,
    #[error("choice '{choice_id}' is unavailable or invalid at node '{node_id}'")]
    InvalidChoice { node_id: String, choice_id: String },
    #[error("command ack sequence mismatch (expected {expected}, got {actual})")]
    UnexpectedCommandAck { expected: u64, actual: u64 },
    #[error("node '{node_id}' does not exist in dialogue graph")]
    UnknownNode { node_id: String },
    #[error("choice node '{node_id}' has zero available choices under the current blackboard")]
    NoAvailableChoices { node_id: String },
    #[error("node '{node_id}' format arg '{arg_name}' references missing blackboard key '{key}'")]
    MissingBlackboardArg {
        node_id: String,
        arg_name: String,
        key: String,
    },
    #[error("node '{node_id}' plural count expects an Int value, found {found}")]
    InvalidPluralCountType {
        node_id: String,
        found: &'static str,
    },
    #[error("step work budget of {limit} operations exceeded; mutations rolled back")]
    WorkBudgetExceeded { limit: u32 },
    #[error("dialogue command sequence counter exhausted")]
    SequenceOverflow,
    #[error("pending command buffer exceeded limit {MAX_PENDING_COMMANDS}")]
    PendingCommandBufferFull,
    #[error(transparent)]
    Blackboard(#[from] BlackboardError),
}

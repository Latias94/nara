//! Pure-data quest catalogs (`QuestCatalogAsset`) and deterministic progression (`QuestTracker`).
//!
//! ## Deterministic Conflict & Terminal Rules
//! - **Terminal-state immutability**: Once a quest transitions to [`QuestState::Completed`] or
//!   [`QuestState::Failed`], all subsequent `start_quest`, `record_progress`, and `evaluate` calls
//!   leave it unchanged and never re-emit events or rewards.
//! - **Failure-before-Completion precedence**: If both a failure condition (quest-level or active
//!   stage-level) and completion criteria hold on the same evaluation pass, **Failure takes
//!   deterministic precedence over Completion**.

mod catalog;
mod tracker;

pub use catalog::{
    QuestCatalogAsset, QuestDef, QuestObjectiveDef, QuestStageDef, QuestValidationError,
};
pub(crate) use tracker::initial_stage_progress;
pub use tracker::{QuestError, QuestEvent, QuestState, QuestTracker};

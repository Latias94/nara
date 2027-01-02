#![forbid(unsafe_code)]

//! Pure-data dialogue graphs (`NDLG v1`), quest catalogs (`NQST v1`), `NSAV v1`-compatible
//! [`NarrativeSnapshot`] persistence, rollback-safe runtime state, and localization validation.
//!
//! This crate is `std`, Wasm-safe, and GPU/window/renderer-free. Core types compile standalone
//! with `--no-default-features` without `serde`, `ron`, `nara_ecs`, `nara_app`, `nara_asset`, or
//! `nara_content`.

#[cfg(feature = "authoring")]
pub mod authoring;
pub mod blackboard;
#[cfg(feature = "cook")]
pub mod cook;
pub mod dialogue;
pub mod digest;
pub mod limits;
#[cfg(feature = "localization")]
pub mod localization;
pub mod quest;
#[cfg(feature = "runtime")]
pub mod runtime;
pub mod snapshot;
pub mod wire;

#[cfg(feature = "authoring")]
pub use authoring::{
    CompiledDialogueScript, DialogueDslError, DialogueDslErrorKind, DialogueGraphSource,
    DialoguePresentation, NarrativeSourceError, QuestCatalogSource, compile_dialogue_markdown,
    compile_dialogue_markdown_to_ron, glossary_terms,
};
pub use blackboard::{
    BlackboardError, CompareOp, NarrativeBlackboard, NarrativeCommand, NarrativeCondition,
    NarrativeContextView, NarrativeMutation, NarrativeValue, OverlayContextView,
};
#[cfg(feature = "cook")]
pub use cook::{
    DIALOGUE_IMPORTER_VERSION, QUEST_IMPORTER_VERSION, register_dialogue_importer,
    register_quest_importer,
};
pub use dialogue::{
    DialogueChoiceOption, DialogueGraphAsset, DialogueNode, DialogueNodeKind, DialogueSession,
    DialogueStepOutcome, DialogueValidationError, DialogueWaitState, NarrativeArgSource,
    NarrativeStepError, ResolvedChoiceOption,
};
pub use digest::ContentDigest;
pub use limits::{
    DEFAULT_MAX_QUEST_CASCADE_OPS, DEFAULT_MAX_STEP_OPS, MAX_BLACKBOARD_ENTRIES,
    MAX_CATALOG_RECORDS, MAX_COMMAND_ARGS, MAX_CONDITION_CHILDREN, MAX_CONDITION_DEPTH,
    MAX_DIALOGUE_NODES, MAX_ID_BYTES, MAX_MUTATIONS_PER_NODE, MAX_NARRATIVE_SOURCE_BYTES,
    MAX_NDLG_BYTES, MAX_NODE_ARGS, MAX_NODE_CHOICES, MAX_NQST_BYTES, MAX_OBJECTIVE_TARGET,
    MAX_PENDING_COMMANDS, MAX_QUEST_PREREQUISITES, MAX_QUEST_REWARD_COMMANDS, MAX_QUEST_SCAN_OPS,
    MAX_QUEST_STAGES, MAX_QUEST_TRACKER_ENTRIES, MAX_QUESTS, MAX_SNAPSHOT_COLLECTION_ELEMENTS,
    MAX_STAGE_OBJECTIVES, MAX_STRING_BYTES, NarrativeValidationError,
};
#[cfg(feature = "localization")]
pub use localization::{
    BOOL_FALSE_TEXT, BOOL_TRUE_TEXT, FormattedChoiceOption, FormattedDialogueOutput,
    NarrativeBoolFormat, NarrativeLocDiagnostic, NarrativeLocError, NarrativeLocIssueKind,
    NarrativeLocReport, format_dialogue_outcome, narrative_value_to_loc_arg,
    validate_dialogue_localization, validate_dialogue_localization_with_options,
    validate_quest_localization, validate_quest_localization_with_options,
};
pub use quest::{
    QuestCatalogAsset, QuestDef, QuestError, QuestEvent, QuestObjectiveDef, QuestStageDef,
    QuestState, QuestTracker, QuestValidationError,
};
#[cfg(feature = "runtime")]
pub use runtime::{
    DialogueGraphLoader, NARRATIVE_PLUGIN_ID, NarrativeAssetLibrary, NarrativeAssetLoaderError,
    NarrativeCommandEvent, NarrativeConfirmedEffects, NarrativeEffect, NarrativeEffectKey,
    NarrativeEffectSource, NarrativePlugin, NarrativeState, QuestCatalogLoader,
};
pub use snapshot::{
    CatalogReconcileOutcome, ContentMismatchPolicy, DialogueSessionSnapshot, NarrativeRestoreError,
    NarrativeSnapshot, NarrativeSnapshotError, PendingNarrativeCommand, QuestCatalogRecord,
    QuestStateSnapshot, ReconcileOutcome,
};
pub use wire::{NARRATIVE_WIRE_VERSION, NDLG_MAGIC, NQST_MAGIC, NarrativeCodecError};

/// Validates cooked `NDLG` v1 dialogue graph bytes.
#[cfg(feature = "cooked")]
pub fn validate_cooked_dialogue(bytes: &[u8]) -> Result<(), NarrativeCodecError> {
    DialogueGraphAsset::from_cooked(bytes).map(|_| ())
}

/// Validates cooked `NQST` v1 quest catalog bytes.
#[cfg(feature = "cooked")]
pub fn validate_cooked_quest(bytes: &[u8]) -> Result<(), NarrativeCodecError> {
    QuestCatalogAsset::from_cooked(bytes).map(|_| ())
}

/// Common narrative types enabled according to active crate features.
pub mod prelude {
    #[cfg(feature = "authoring")]
    pub use crate::authoring::{
        CompiledDialogueScript, DialogueGraphSource, QuestCatalogSource, compile_dialogue_markdown,
        compile_dialogue_markdown_to_ron, glossary_terms,
    };
    pub use crate::blackboard::{
        CompareOp, NarrativeBlackboard, NarrativeCommand, NarrativeCondition, NarrativeContextView,
        NarrativeMutation, NarrativeValue, OverlayContextView,
    };
    pub use crate::dialogue::{
        DialogueChoiceOption, DialogueGraphAsset, DialogueNode, DialogueNodeKind, DialogueSession,
        DialogueStepOutcome, DialogueWaitState, NarrativeArgSource,
    };
    pub use crate::digest::ContentDigest;
    #[cfg(feature = "localization")]
    pub use crate::localization::{
        NarrativeBoolFormat, NarrativeLocReport, format_dialogue_outcome,
        validate_dialogue_localization, validate_quest_localization,
    };
    pub use crate::quest::{
        QuestCatalogAsset, QuestDef, QuestEvent, QuestObjectiveDef, QuestStageDef, QuestState,
        QuestTracker,
    };
    #[cfg(feature = "runtime")]
    pub use crate::runtime::{
        NarrativeAssetLibrary, NarrativeCommandEvent, NarrativeConfirmedEffects, NarrativeEffect,
        NarrativeEffectKey, NarrativeEffectSource, NarrativePlugin, NarrativeState,
    };
    pub use crate::snapshot::{ContentMismatchPolicy, NarrativeSnapshot, QuestCatalogRecord};
}

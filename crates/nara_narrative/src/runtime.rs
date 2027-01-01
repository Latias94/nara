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

mod effects;
mod loaders;
mod plugin;
mod state;

pub use effects::{
    NarrativeCommandEvent, NarrativeConfirmedEffects, NarrativeEffect, NarrativeEffectKey,
    NarrativeEffectSource,
};
pub use loaders::{
    DialogueGraphLoader, NarrativeAssetLibrary, NarrativeAssetLoaderError, QuestCatalogLoader,
};
pub use plugin::{NARRATIVE_PLUGIN_ID, NarrativePlugin};
pub use state::NarrativeState;

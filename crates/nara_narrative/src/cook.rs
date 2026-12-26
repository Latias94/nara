//! Cook importers for `.dialogue.ron` (`NDLG v1`) and `.quest.ron` (`NQST v1`).

use nara_asset::{
    DIALOGUE_EXTENSIONS, DIALOGUE_IMPORTER, ImportError, ImportedBundle, ImporterRegistry,
    NpakEntryKind, QUEST_EXTENSIONS, QUEST_IMPORTER,
};

use crate::{
    authoring::{DialogueGraphSource, QuestCatalogSource},
    limits::MAX_NARRATIVE_SOURCE_BYTES,
};

/// Stable cook importer version string for `NDLG v1` dialogue graphs.
pub const DIALOGUE_IMPORTER_VERSION: &str = "nara.dialogue.ndlg.v1";

/// Stable cook importer version string for `NQST v1` quest catalogs.
pub const QUEST_IMPORTER_VERSION: &str = "nara.quest.nqst.v1";

/// Registers the `.dialogue.ron` -> `NDLG v1` importer on `registry`.
pub fn register_dialogue_importer(registry: &mut ImporterRegistry) -> Result<(), ImportError> {
    registry.register_limited_path_independent_adapter_with_extensions(
        DIALOGUE_IMPORTER,
        DIALOGUE_IMPORTER_VERSION,
        MAX_NARRATIVE_SOURCE_BYTES,
        DIALOGUE_EXTENSIONS,
        |bytes, context| {
            let asset = DialogueGraphSource::from_bytes(bytes)
                .map_err(ImportError::adapter)?
                .into_asset();
            let cooked = asset.encode_cooked().map_err(ImportError::adapter)?;
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                NpakEntryKind::Dialogue,
                cooked,
                Vec::new(),
            ))
        },
    )
}

/// Registers the `.quest.ron` -> `NQST v1` importer on `registry`.
pub fn register_quest_importer(registry: &mut ImporterRegistry) -> Result<(), ImportError> {
    registry.register_limited_path_independent_adapter_with_extensions(
        QUEST_IMPORTER,
        QUEST_IMPORTER_VERSION,
        MAX_NARRATIVE_SOURCE_BYTES,
        QUEST_EXTENSIONS,
        |bytes, context| {
            let asset = QuestCatalogSource::from_bytes(bytes)
                .map_err(ImportError::adapter)?
                .into_asset();
            let cooked = asset.encode_cooked().map_err(ImportError::adapter)?;
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                NpakEntryKind::Quest,
                cooked,
                Vec::new(),
            ))
        },
    )
}

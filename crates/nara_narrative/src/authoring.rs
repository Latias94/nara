//! Authored `.dialogue.ron` and `.quest.ron` parsers sharing exact validation with `NDLG`/`NQST`.

use serde::{Deserialize, Serialize};
use thiserror::Error;

mod dsl;
pub use dsl::{
    CompiledDialogueScript, DialogueDslError, DialogueDslErrorKind, DialoguePresentation,
    compile_dialogue_markdown, compile_dialogue_markdown_to_ron, glossary_terms,
};

use crate::{
    dialogue::{DialogueGraphAsset, DialogueNode, DialogueValidationError},
    limits::MAX_NARRATIVE_SOURCE_BYTES,
    quest::{QuestCatalogAsset, QuestDef, QuestValidationError},
};

const SOURCE_VERSION: u16 = 1;
// A choice guard sits inside the document, node and option containers. RON also
// charges four visits per nested All/Any (enum, payload, sequence, element).
const DIALOGUE_RON_DEPTH: usize = 20 + 4 * crate::MAX_CONDITION_DEPTH;
// Stage guards also pass through the stages sequence and its QuestStageDef.
const QUEST_RON_DEPTH: usize = 24 + 4 * crate::MAX_CONDITION_DEPTH;

/// Errors returned while parsing authored `.dialogue.ron` or `.quest.ron` documents.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum NarrativeSourceError {
    #[error("narrative source exceeds {MAX_NARRATIVE_SOURCE_BYTES} bytes")]
    SourceTooLarge,
    #[error("unsupported narrative source version {0}")]
    UnsupportedVersion(u16),
    #[error("narrative source is not valid UTF-8")]
    Utf8(#[from] std::str::Utf8Error),
    #[error("narrative RON parse error: {0}")]
    Ron(#[from] ron::error::SpannedError),
    #[error(transparent)]
    Dialogue(#[from] DialogueValidationError),
    #[error(transparent)]
    Quest(#[from] QuestValidationError),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DialogueDocument<S = String, N = Vec<DialogueNode>> {
    version: u16,
    graph_id: S,
    entry_node: S,
    nodes: N,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuestCatalogDocument {
    version: u16,
    catalog_id: String,
    quests: Vec<QuestDef>,
}

/// Validated `.dialogue.ron` source document.
#[derive(Debug, Clone)]
pub struct DialogueGraphSource(DialogueGraphAsset);

impl DialogueGraphSource {
    /// Canonical Nara importer ID for authored dialogue sources (`"nara.dialogue"`).
    pub const IMPORTER_ID: &'static str = nara_asset::DIALOGUE_IMPORTER;
    /// Canonical filename suffixes recognized for authored dialogue sources.
    pub const EXTENSIONS: &'static [&'static str] = nara_asset::DIALOGUE_EXTENSIONS;

    pub fn from_ron(source: &str) -> Result<Self, NarrativeSourceError> {
        Self::from_bytes(source.as_bytes())
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, NarrativeSourceError> {
        if bytes.len() > MAX_NARRATIVE_SOURCE_BYTES {
            return Err(NarrativeSourceError::SourceTooLarge);
        }
        let doc: DialogueDocument = ron::Options::default()
            .with_recursion_limit(DIALOGUE_RON_DEPTH)
            .from_str(std::str::from_utf8(bytes)?)?;
        if doc.version != SOURCE_VERSION {
            return Err(NarrativeSourceError::UnsupportedVersion(doc.version));
        }
        Ok(Self(DialogueGraphAsset::new(
            doc.graph_id,
            doc.entry_node,
            doc.nodes,
        )?))
    }

    #[must_use]
    pub const fn asset(&self) -> &DialogueGraphAsset {
        &self.0
    }

    #[must_use]
    pub fn into_asset(self) -> DialogueGraphAsset {
        self.0
    }
}

/// Validated `.quest.ron` source document.
#[derive(Debug, Clone)]
pub struct QuestCatalogSource(QuestCatalogAsset);

impl QuestCatalogSource {
    /// Canonical Nara importer ID for authored quest catalog sources (`"nara.quest"`).
    pub const IMPORTER_ID: &'static str = nara_asset::QUEST_IMPORTER;
    /// Canonical filename suffixes recognized for authored quest catalog sources.
    pub const EXTENSIONS: &'static [&'static str] = nara_asset::QUEST_EXTENSIONS;

    pub fn from_ron(source: &str) -> Result<Self, NarrativeSourceError> {
        Self::from_bytes(source.as_bytes())
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, NarrativeSourceError> {
        if bytes.len() > MAX_NARRATIVE_SOURCE_BYTES {
            return Err(NarrativeSourceError::SourceTooLarge);
        }
        let doc: QuestCatalogDocument = ron::Options::default()
            .with_recursion_limit(QUEST_RON_DEPTH)
            .from_str(std::str::from_utf8(bytes)?)?;
        if doc.version != SOURCE_VERSION {
            return Err(NarrativeSourceError::UnsupportedVersion(doc.version));
        }
        Ok(Self(QuestCatalogAsset::new(doc.catalog_id, doc.quests)?))
    }

    #[must_use]
    pub const fn asset(&self) -> &QuestCatalogAsset {
        &self.0
    }

    #[must_use]
    pub fn into_asset(self) -> QuestCatalogAsset {
        self.0
    }
}

#![forbid(unsafe_code)]

//! Pure-data dialogue graphs, quest catalogs, and rollback-safe narrative runtime for Nara.

/// Wire magic for cooked dialogue graphs (`NDLG` v1).
pub const NDLG_MAGIC: &[u8; 4] = b"NDLG";

/// Wire magic for cooked quest catalogs (`NQST` v1).
pub const NQST_MAGIC: &[u8; 4] = b"NQST";

/// Errors returned while validating cooked narrative payloads.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NarrativeCodecError {
    #[error("invalid narrative payload: {0}")]
    Invalid(&'static str),
}

/// Validates cooked `NDLG` v1 dialogue graph bytes.
#[cfg(feature = "cooked")]
pub fn validate_cooked_dialogue(bytes: &[u8]) -> Result<(), NarrativeCodecError> {
    if bytes.len() < 6 || &bytes[..4] != NDLG_MAGIC {
        return Err(NarrativeCodecError::Invalid("missing NDLG v1 header"));
    }
    Err(NarrativeCodecError::Invalid(
        "dialogue codec pending Track 107-D implementation",
    ))
}

/// Validates cooked `NQST` v1 quest catalog bytes.
#[cfg(feature = "cooked")]
pub fn validate_cooked_quest(bytes: &[u8]) -> Result<(), NarrativeCodecError> {
    if bytes.len() < 6 || &bytes[..4] != NQST_MAGIC {
        return Err(NarrativeCodecError::Invalid("missing NQST v1 header"));
    }
    Err(NarrativeCodecError::Invalid(
        "quest codec pending Track 107-D implementation",
    ))
}

#[cfg(feature = "localization")]
#[doc(hidden)]
pub use nara_content::loc::LocalizationCatalog as _LocalizationCatalogSpineRef;

//! Native import adapters and shared importer contracts.

pub use nara_asset_formats::authoring::importer::*;

#[cfg(any(feature = "cook", feature = "runtime"))]
#[derive(Debug, thiserror::Error)]
pub(crate) enum AdmissionError {
    #[error("{kind:?} product exceeds {limit} bytes")]
    Product {
        kind: crate::NpakEntryKind,
        limit: usize,
    },
    #[cfg(feature = "cook")]
    #[error("cooked pack entry budget exceeded")]
    Entries,
    #[cfg(feature = "cook")]
    #[error("cooked pack payload byte budget exceeded")]
    Payload,
}

#[cfg(any(feature = "cook", feature = "runtime"))]
impl From<AdmissionError> for std::io::Error {
    fn from(error: AdmissionError) -> Self {
        Self::new(std::io::ErrorKind::FileTooLarge, error)
    }
}

/// The kind ceiling is mandatory even when a caller supplies a looser budget.
#[cfg(any(feature = "cook", feature = "runtime"))]
pub(crate) fn check_product_size(
    kind: crate::NpakEntryKind,
    bytes: usize,
    caller_limit: Option<usize>,
) -> std::io::Result<()> {
    let limit = kind
        .default_max_product_bytes()
        .into_iter()
        .chain(caller_limit)
        .min();
    if let Some(limit) = limit
        && bytes > limit
    {
        return Err(AdmissionError::Product { kind, limit }.into());
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/project_dependencies.rs"]
mod tests;

/// Registers the built-in importer for source bytes stored directly as raw products.
#[cfg(all(feature = "cooked-portable", any(unix, windows)))]
pub fn register_raw_importer(importers: &mut ImporterRegistry) -> Result<(), ImportError> {
    importers.register_limited_path_independent_adapter_with_extensions(
        crate::RAW_IMPORTER,
        "nara.raw.v1",
        crate::cooked::MAX_NPAK_ENTRY_BYTES,
        crate::RAW_EXTENSIONS,
        |bytes, context| {
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                crate::NpakEntryKind::Raw,
                bytes.to_vec(),
                Vec::new(),
            ))
        },
    )
}

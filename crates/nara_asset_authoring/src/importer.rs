//! Native import adapters and shared importer contracts.

pub use nara_asset_formats::authoring::importer::*;

/// Importer-owned context shared by the preview and persistent cache keys.
#[cfg(any(feature = "cook", feature = "runtime"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ImportIdentity {
    pub version: String,
    pub uses_source_path: bool,
    pub settings: Option<u64>,
    pub settings_inputs: Option<project_dependencies::DependencyManifest>,
}

#[cfg(any(feature = "cook", feature = "runtime"))]
impl ImportIdentity {
    pub fn resolve(
        importer: &dyn AssetImporter,
        context: &ImportContext<'_>,
    ) -> Result<Self, ImportError> {
        let (settings, settings_inputs) =
            context.observe_dependencies(|ctx| importer.cache_settings_fingerprint(ctx));
        Ok(Self {
            version: importer.version().to_owned(),
            uses_source_path: importer.uses_source_path(),
            settings: settings?,
            settings_inputs,
        })
    }
}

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

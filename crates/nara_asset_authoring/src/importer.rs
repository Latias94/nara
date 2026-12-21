//! Native import adapters and shared importer contracts.

pub use nara_asset_formats::authoring::importer::*;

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

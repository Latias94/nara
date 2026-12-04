//! CPU import and local cooked artifact caching for authoring tools.

#[cfg(any(unix, windows))]
mod cache;

pub use crate::image::{ImageImportError, ImageImportFilter, ImageImportSettings};
#[cfg(any(unix, windows))]
pub use crate::importer::project_dependencies::{
    ContentFingerprint, DependencyFingerprint, DependencyManifest,
};
#[cfg(any(unix, windows))]
pub use cache::{
    ImportCache, ImportCacheError, ImportCacheGcPolicy, ImportCacheGcReport, ImportCacheKey,
};

use crate::{
    AssetMeta, ImportError, ImportedBundle, ImporterRegistry, NpakEntryKind,
    image::{MAX_PNG_BYTES, decode_png_source},
    meta::IMAGE_IMPORTER,
};

/// Version of the PNG-to-NIMG importer, for cache keys.
pub const IMAGE_IMPORTER_VERSION: &str = "nara.image.png-rgba8.v1";

/// Returns the native import target shared by host Cook and development mounts.
#[must_use]
pub fn host_import_target() -> String {
    let environment = if cfg!(target_env = "msvc") {
        "msvc"
    } else if cfg!(target_env = "musl") {
        "musl"
    } else if cfg!(target_env = "gnu") {
        "gnu"
    } else {
        "native"
    };
    format!(
        "{}-{}-{environment}",
        std::env::consts::ARCH,
        std::env::consts::OS
    )
}

/// Registers the built-in PNG-to-NIMG importer.
pub fn register_png_importer(importers: &mut ImporterRegistry) -> Result<(), ImportError> {
    importers.register_limited_path_independent_adapter(
        IMAGE_IMPORTER,
        IMAGE_IMPORTER_VERSION,
        MAX_PNG_BYTES,
        |bytes, context| {
            let cooked = cook_png(bytes, context.meta()).map_err(ImportError::adapter)?;
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                NpakEntryKind::Image,
                cooked,
                Vec::new(),
            ))
        },
    )
}

/// Decodes source PNG bytes and encodes base pixels and any generated mips as NIMG.
pub fn cook_png(source: &[u8], meta: &AssetMeta) -> Result<Vec<u8>, ImageImportError> {
    Ok(decode_png_source(source, meta)?.encode_cooked()?)
}

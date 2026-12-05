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
    AssetMeta, IMAGE_IMPORTER, ImportError, ImportedBundle, ImporterRegistry, NpakEntryKind,
    image::{MAX_PNG_BYTES, decode_png_source},
};

/// Version of the PNG-to-NIMG importer, for cache keys.
pub const IMAGE_IMPORTER_VERSION: &str = "nara.image.png-rgba8.v1";

const PNG_EXTENSIONS: &[&str] = &["png"];
const KTX2_IDENTIFIER: &[u8; 12] = b"\xabKTX 20\xbb\r\n\x1a\n";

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

/// Registers the built-in PNG image importer. Leaves `.ktx2` unregistered so projects can install
/// a dedicated KTX2 decoder until native KTX2 transcoding lands.
pub fn register_png_importer(importers: &mut ImporterRegistry) -> Result<(), ImportError> {
    importers.register_limited_path_independent_adapter_with_extensions(
        IMAGE_IMPORTER,
        IMAGE_IMPORTER_VERSION,
        MAX_PNG_BYTES,
        PNG_EXTENSIONS,
        |bytes, context| {
            if bytes.starts_with(KTX2_IDENTIFIER) {
                return Err(ImportError::adapter(
                    "KTX2 image decoding is not supported by the built-in PNG importer yet; register a custom KTX2 importer or convert to PNG",
                ));
            }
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

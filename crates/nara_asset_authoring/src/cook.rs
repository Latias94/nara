//! CPU import and local cooked artifact caching for authoring tools.

pub use crate::hash;

#[cfg(all(feature = "cook", any(unix, windows)))]
mod cache;
#[cfg(all(feature = "runtime", feature = "cook", any(unix, windows)))]
mod idle_gc;
#[cfg(all(feature = "runtime", feature = "cook", any(unix, windows)))]
pub use idle_gc::IdleCacheGc;

#[cfg(feature = "cook")]
pub use crate::image::{
    ImageContainerCompression, ImageImportCompression, ImageImportError, ImageImportFilter,
    ImageImportSettings,
};
#[cfg(all(feature = "cook", any(unix, windows)))]
pub use crate::importer::project_dependencies::{
    ContentFingerprint, DependencyFingerprint, DependencyManifest,
};
#[cfg(all(feature = "cook", any(unix, windows)))]
pub use cache::{
    CacheHitTier, DEFAULT_MAX_CACHE_BYTES, ImportCache, ImportCacheError, ImportCacheGcPolicy,
    ImportCacheGcReport, ImportCacheKey, ImportCacheOptions, ImportCacheStats, RenameEvidence,
    SharedDdcConfig, SharedDdcMode, prune_shared_ddc,
};

#[cfg(feature = "cook")]
use crate::{
    AssetMeta, AssetProductRef, IMAGE_IMPORTER, ImportError, ImportedBundle, ImportedProduct,
    ImporterRegistry, NpakEntryKind,
    image::{ImageAsset, MAX_PNG_BYTES, NimgEncodeOptions, decode_png_with_settings},
};

/// Version of the PNG-to-NIMG importer, for cache keys.
#[cfg(feature = "cook")]
pub const IMAGE_IMPORTER_VERSION: &str = "nara.image.nimg.v1";

#[cfg(feature = "cook")]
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

/// Registers the built-in PNG image importer.
#[cfg(feature = "cook")]
pub fn register_png_importer(importers: &mut ImporterRegistry) -> Result<(), ImportError> {
    importers.register_limited_path_independent_adapter_with_extensions(
        IMAGE_IMPORTER,
        IMAGE_IMPORTER_VERSION,
        MAX_PNG_BYTES,
        &["png"],
        |bytes, context| {
            if bytes.starts_with(KTX2_IDENTIFIER) {
                return Err(ImportError::adapter(
                    "KTX2 image decoding is not supported by the built-in PNG importer yet; register a custom KTX2 importer or convert to PNG",
                ));
            }
            let cooked = cook_png(bytes, context.meta()).map_err(ImportError::adapter)?;
            let compression = ImageAsset::inspect_cooked(&cooked)
                .map_err(ImportError::adapter)?
                .recommended_product_compression();
            let primary = ImportedProduct::new(
                AssetProductRef::primary(context.source_id()),
                NpakEntryKind::Image,
                cooked,
                Vec::new(),
            )
            .with_compression(compression);
            ImportedBundle::new(primary, Vec::new())
        },
    )
}

/// Decodes source PNG bytes and encodes base pixels and any generated mips as NIMG.
#[cfg(feature = "cook")]
pub fn cook_png(source: &[u8], meta: &AssetMeta) -> Result<Vec<u8>, ImageImportError> {
    let settings = ImageImportSettings::from_meta(meta)?;
    let image = decode_png_with_settings(source, settings)?;
    Ok(image.encode_cooked_with(NimgEncodeOptions {
        compression: settings.container_compression.into(),
        ..NimgEncodeOptions::default()
    })?)
}

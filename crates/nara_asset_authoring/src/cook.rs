//! CPU import and local cooked artifact caching for authoring tools.

pub use crate::hash;

#[cfg(all(feature = "cook", any(unix, windows)))]
mod cache;
#[cfg(all(test, feature = "runtime", feature = "cook", any(unix, windows)))]
pub(crate) use cache::advance_lock_clock;
#[cfg(all(feature = "runtime", feature = "cook", any(unix, windows)))]
mod idle_gc;
#[cfg(all(feature = "runtime", feature = "cook", any(unix, windows)))]
pub use idle_gc::IdleCacheGc;

#[cfg(feature = "cook")]
pub use crate::image::{
    HdrImageImportError, HdrImageImportSettings, ImageContainerCompression, ImageImportCompression,
    ImageImportError, ImageImportFilter, ImageImportSettings,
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
    AssetMeta, AssetProductRef, HDR_IMAGE_EXTENSIONS, HDR_IMAGE_IMPORTER, IMAGE_IMPORTER,
    ImportError, ImportedBundle, ImportedProduct, ImporterRegistry, NpakEntryKind,
    image::{
        ImageAsset, MAX_HDR_BYTES, MAX_PNG_BYTES, NimgEncodeOptions, TextureProfile,
        decode_hdr_with_settings, decode_image_with_coverage,
    },
};

/// Version of the raster image-to-NIMG importer, for cache keys.
#[cfg(feature = "cook")]
pub const IMAGE_IMPORTER_VERSION: &str = "nara.image.nimg.v1.raster.3";

/// Version of the HDR/EXR-to-NIMG importer, for cache keys.
#[cfg(feature = "cook")]
pub const HDR_IMAGE_IMPORTER_VERSION: &str = "nara.hdr-image.nimg.v1";

#[cfg(feature = "cook")]
const KTX2_IDENTIFIER: &[u8; 12] = b"\xabKTX 20\xbb\r\n\x1a\n";

#[cfg(feature = "cook")]
const BUILTIN_RASTER_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp"];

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

/// Registers PNG, JPEG and WebP importers, leaving KTX2 unclaimed for custom importers.
#[cfg(feature = "cook")]
pub fn register_image_importer(importers: &mut ImporterRegistry) -> Result<(), ImportError> {
    importers.register_limited_path_independent_adapter_with_extensions(
        IMAGE_IMPORTER,
        IMAGE_IMPORTER_VERSION,
        MAX_PNG_BYTES,
        BUILTIN_RASTER_EXTENSIONS,
        |bytes, context| {
            if bytes.starts_with(KTX2_IDENTIFIER) {
                return Err(ImportError::adapter(
                    "KTX2 image decoding is not supported by the built-in raster importer; register a custom KTX2 importer or convert to PNG/JPEG/WebP",
                ));
            }
            let primary = AssetProductRef::primary(context.source_id());
            let mut settings = ImageImportSettings::from_meta(context.meta()).map_err(ImportError::adapter)?;
            let constraints = context.texture_constraints();
            let profile = context.resolve_texture_profile(primary, settings.allows_cutout_compression());
            let cutoff = if constraints.is_some_and(|c| c.rgba8.contains(&primary)) {
                // Exact readers may use RGB even where alpha is zero.
                settings.alpha_edge_dilation = None;
                settings.alpha_cutoff = None;
                None
            } else {
                constraints.and_then(|c| c.alpha_cutoff())
            };
            let cooked = cook_image_for_profile(bytes, settings, profile, cutoff)
                .map_err(ImportError::adapter)?;
            let compression = ImageAsset::inspect_cooked(&cooked)
                .map_err(ImportError::adapter)?
                .recommended_product_compression();
            let primary = ImportedProduct::new(
                primary,
                NpakEntryKind::Image,
                cooked,
                Vec::new(),
            )
            .with_compression(compression);
            ImportedBundle::new(primary, Vec::new())
        },
    )
}

/// Registers the built-in raster image importer (`nara.image`).
#[cfg(feature = "cook")]
pub fn register_png_importer(importers: &mut ImporterRegistry) -> Result<(), ImportError> {
    register_image_importer(importers)
}

/// Registers the built-in HDR/EXR environment importer (`nara.hdr-image`) on `.hdr` and `.exr`.
#[cfg(feature = "cook")]
pub fn register_hdr_image_importer(importers: &mut ImporterRegistry) -> Result<(), ImportError> {
    importers.register_limited_path_independent_adapter_with_extensions(
        HDR_IMAGE_IMPORTER,
        HDR_IMAGE_IMPORTER_VERSION,
        MAX_HDR_BYTES,
        HDR_IMAGE_EXTENSIONS,
        |bytes, context| {
            let cooked = cook_hdr(bytes, context.meta()).map_err(ImportError::adapter)?;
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

/// Decodes source raster bytes (PNG/JPEG/WebP) and encodes base pixels and generated mips as NIMG.
#[cfg(feature = "cook")]
pub fn cook_image(source: &[u8], meta: &AssetMeta) -> Result<Vec<u8>, ImageImportError> {
    cook_image_for_profile(
        source,
        ImageImportSettings::from_meta(meta)?,
        TextureProfile::Default,
        None,
    )
}

#[cfg(feature = "cook")]
fn cook_image_for_profile(
    source: &[u8],
    settings: ImageImportSettings,
    profile: TextureProfile,
    alpha_cutoff: Option<u8>,
) -> Result<Vec<u8>, ImageImportError> {
    let image = decode_image_with_coverage(source, settings, profile, alpha_cutoff)?;
    Ok(image.encode_cooked_with(NimgEncodeOptions {
        compression: settings.container_compression.into(),
        ..NimgEncodeOptions::default()
    })?)
}

/// Decodes source raster bytes and encodes base pixels and any generated mips as NIMG.
#[cfg(feature = "cook")]
pub fn cook_png(source: &[u8], meta: &AssetMeta) -> Result<Vec<u8>, ImageImportError> {
    cook_image(source, meta)
}

/// Decodes a Radiance `.hdr` or OpenEXR `.exr` source and encodes linear RGBA16F mips as NIMG v1.
#[cfg(feature = "cook")]
pub fn cook_hdr(source: &[u8], meta: &AssetMeta) -> Result<Vec<u8>, HdrImageImportError> {
    let settings = HdrImageImportSettings::from_meta(meta)?;
    let image = decode_hdr_with_settings(source, &settings)?;
    Ok(image.encode_cooked_with(NimgEncodeOptions {
        compression: settings.container_compression.into(),
        ..NimgEncodeOptions::default()
    })?)
}

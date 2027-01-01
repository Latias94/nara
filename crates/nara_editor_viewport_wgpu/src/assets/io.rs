use super::*;
use crate::{ViewportImageDecodeError, ViewportKtx2DecodeError};
use nara_asset::{
    IMAGE_IMPORTER,
    image::{ImageColorSpace, MAX_PNG_BYTES, decode_image_source},
};
use std::io::{self, Read as _};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewImageKind {
    Raster,
    Ktx2,
}

fn classify_preview_image(path: &str) -> Option<PreviewImageKind> {
    match classify_authoring_filename(path) {
        Some(SuffixClassification::Importer {
            importer: IMAGE_IMPORTER,
            primary_kind: Some(NpakEntryKind::Image),
            suffix: "png" | "jpg" | "jpeg" | "webp",
            ..
        }) => Some(PreviewImageKind::Raster),
        Some(SuffixClassification::UnsupportedDiscovery { suffix: "ktx2" }) => {
            Some(PreviewImageKind::Ktx2)
        }
        _ => None,
    }
}

pub fn supports_image(path: &str) -> bool {
    classify_preview_image(path).is_some()
}

pub(super) fn image_byte_limit(path: &str) -> usize {
    match classify_preview_image(path) {
        Some(PreviewImageKind::Ktx2) => ktx2::MAX_KTX2_BYTES,
        _ => MAX_PNG_BYTES,
    }
}

/// Decodes raw preview image bytes (PNG, JPEG, WebP, or KTX2) for thumbnail generation.
pub fn decode_thumbnail_image(path: &str, bytes: &[u8]) -> Result<ImageAsset, io::Error> {
    let image = match classify_preview_image(path) {
        Some(PreviewImageKind::Raster) => {
            ImageAsset::from_encoded(bytes, ImageColorSpace::Srgb).map_err(io::Error::other)?
        }
        Some(PreviewImageKind::Ktx2) => ktx2::decode_ktx2(bytes, None).map_err(io::Error::other)?,
        None => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("unsupported image preview format: {path}"),
            ));
        }
    };
    image.materialize_base_rgba8().map_err(io::Error::other)
}

fn reuse_cached_image(
    previous: &PreviewAssets,
    same_root: bool,
    id: AssetId,
    image: ImageAsset,
) -> ImageAsset {
    previous
        .images
        .get(&id)
        .filter(|cached| same_root && cached.content_hash() == image.content_hash())
        .cloned()
        .unwrap_or(image)
}

pub(super) fn load_sprite_image(
    images: &mut HashMap<AssetId, ImageAsset>,
    errors: &mut std::collections::BTreeMap<AssetProductRef, Arc<PreviewError>>,
    source: &DirAssetSource,
    database: &ProjectAssetDatabase,
    previous: &PreviewAssets,
    same_root: bool,
    id: AssetId,
) -> Result<(), PreviewError> {
    let key = AssetProductRef::primary(id);
    if images.contains_key(&id) || errors.contains_key(&key) {
        return Ok(());
    }
    let record = image_record(database, id)?;
    match classify_preview_image(record.path().as_str()) {
        Some(PreviewImageKind::Raster) => {
            let image = read_raster(source, record)?;
            let image = reuse_cached_image(previous, same_root, id, image);
            images.insert(id, image);
            Ok(())
        }
        Some(PreviewImageKind::Ktx2) => match read_ktx2(source, record) {
            Ok(image) => {
                let image = reuse_cached_image(previous, same_root, id, image);
                images.insert(id, image);
                Ok(())
            }
            Err(error) => {
                errors.insert(key, Arc::new(error));
                if same_root && let Some(cached) = previous.images.get(&id) {
                    images.insert(id, cached.clone());
                }
                Ok(())
            }
        },
        None => Err(PreviewError::UnsupportedImage(record.path().to_string())),
    }
}

/// Loads a tileset backing image (PNG, JPEG, WebP, or KTX2), keeping the last valid image and
/// recording a structured diagnostic on failure.
pub(super) fn load_image_diagnostic_fallback(
    images: &mut HashMap<AssetId, ImageAsset>,
    errors: &mut std::collections::BTreeMap<AssetProductRef, Arc<PreviewError>>,
    source: &DirAssetSource,
    database: &ProjectAssetDatabase,
    previous: &PreviewAssets,
    same_root: bool,
    id: AssetId,
) -> Result<(), PreviewError> {
    if images.contains_key(&id) {
        return Ok(());
    }
    let key = AssetProductRef::primary(id);
    if let Some(existing_error) = errors.get(&key) {
        return Err(PreviewError::Tilemap(existing_error.to_string()));
    }
    let result = image_record(database, id).and_then(|record| read_image_record(source, record));
    match result {
        Ok(image) => {
            let image = reuse_cached_image(previous, same_root, id, image);
            images.insert(id, image);
            Ok(())
        }
        Err(error) => {
            if same_root && let Some(cached) = previous.images.get(&id) {
                errors.insert(key, Arc::new(error));
                images.insert(id, cached.clone());
                Ok(())
            } else {
                let message = error.to_string();
                errors.insert(key, Arc::new(error));
                Err(PreviewError::Tilemap(message))
            }
        }
    }
}

fn image_record(
    database: &ProjectAssetDatabase,
    id: AssetId,
) -> Result<&AssetRecord, PreviewError> {
    let record = database
        .record_for_stable_id(id)
        .ok_or(PreviewError::MissingImageAsset { id })?;
    if record.source_kind() != &AssetSourceKind::Image {
        return Err(PreviewError::InvalidImageAssetKind {
            id,
            path: record.path().to_string(),
            kind: record.source_kind().clone(),
        });
    }
    if !supports_image(record.path().as_str()) {
        return Err(PreviewError::UnsupportedImage(record.path().to_string()));
    }
    Ok(record)
}

pub(super) fn material_path<'a>(
    database: &'a ProjectAssetDatabase,
    id: AssetId,
    importer: &'static str,
) -> Result<&'a AssetSourcePath, PreviewError> {
    database
        .record_for_stable_id(id)
        .filter(|record| matches!(record.source_kind(), AssetSourceKind::Other(kind) if kind == importer))
        .map(AssetRecord::path)
        .ok_or(PreviewError::MaterialSource { id, importer })
}

/// Reads a bounded authoring source using the same animation importers as Cook.
pub fn read_flipbook(
    source: &DirAssetSource,
    path: &AssetSourcePath,
    importer: &str,
    id: AssetId,
) -> Result<SpriteAnimationSet, PreviewError> {
    if !matches!(
        importer,
        nara_asset::SPRITE_ANIMATION_IMPORTER | nara_asset::ASEPRITE_IMPORTER
    ) {
        return Err(PreviewError::MaterialSource {
            id,
            importer: nara_asset::SPRITE_ANIMATION_IMPORTER,
        });
    }
    let read_error = |source| PreviewError::ReadMaterial {
        path: path.to_string(),
        source,
    };
    let bytes = read_bytes(
        source,
        path,
        MAX_SPRITE_ANIMATION_SOURCE_BYTES as u64,
        read_error,
    )?;
    if importer == nara_asset::ASEPRITE_IMPORTER {
        return nara_cook::import_2d::preview_animation(path.as_str(), &bytes)
            .map_err(|error| read_error(io::Error::other(error)));
    }
    SpriteAnimationSet::from_ron_bytes(&bytes).map_err(|error| read_error(io::Error::other(error)))
}

fn read_image_record(
    source: &DirAssetSource,
    record: &AssetRecord,
) -> Result<ImageAsset, PreviewError> {
    match classify_preview_image(record.path().as_str()) {
        Some(PreviewImageKind::Raster) => read_raster(source, record),
        Some(PreviewImageKind::Ktx2) => read_ktx2(source, record),
        None => Err(PreviewError::UnsupportedImage(record.path().to_string())),
    }
}

pub(crate) fn decode_primary_image_bytes(
    path: &str,
    bytes: &[u8],
    meta: &AssetMeta,
) -> Result<ImageAsset, PreviewError> {
    match classify_preview_image(path) {
        Some(PreviewImageKind::Raster) => decode_image_source(bytes, meta).map_err(|source| {
            PreviewError::DecodeImage(Box::new(ViewportImageDecodeError {
                path: path.to_owned(),
                source,
            }))
        }),
        Some(PreviewImageKind::Ktx2) => ktx2::decode_ktx2(bytes, Some(meta)).map_err(|source| {
            PreviewError::DecodeKtx2(Box::new(ViewportKtx2DecodeError {
                path: path.to_owned(),
                source,
            }))
        }),
        None => Err(PreviewError::UnsupportedImage(path.to_owned())),
    }
}

fn read_raster(source: &DirAssetSource, record: &AssetRecord) -> Result<ImageAsset, PreviewError> {
    let path = record.path();
    let bytes = read_bytes(source, path, MAX_PNG_BYTES as u64, |source| {
        PreviewError::ReadImage {
            path: path.to_string(),
            source,
        }
    })?;
    let decoded = match record.meta() {
        Some(meta) => decode_image_source(&bytes, meta),
        None => ImageAsset::from_encoded(&bytes, ImageColorSpace::Srgb).map_err(Into::into),
    };
    decoded.map_err(|source| {
        PreviewError::DecodeImage(Box::new(ViewportImageDecodeError {
            path: path.to_string(),
            source,
        }))
    })
}

fn read_ktx2(source: &DirAssetSource, record: &AssetRecord) -> Result<ImageAsset, PreviewError> {
    let path = record.path();
    let bytes = read_bytes(source, path, ktx2::MAX_KTX2_BYTES as u64, |source| {
        PreviewError::ReadImage {
            path: path.to_string(),
            source,
        }
    })?;
    ktx2::decode_ktx2(&bytes, record.meta()).map_err(|source| {
        PreviewError::DecodeKtx2(Box::new(ViewportKtx2DecodeError {
            path: path.to_string(),
            source,
        }))
    })
}

pub(super) fn read_text(
    source: &DirAssetSource,
    path: &AssetSourcePath,
    limit: u64,
) -> Result<String, PreviewError> {
    let read_error = |source| PreviewError::ReadMaterial {
        path: path.to_string(),
        source,
    };
    let bytes = read_bytes(source, path, limit, read_error)?;
    String::from_utf8(bytes).map_err(|error| read_error(io::Error::other(error)))
}

pub(crate) fn read_bytes(
    source: &DirAssetSource,
    path: &AssetSourcePath,
    limit: u64,
    read_error: impl FnOnce(io::Error) -> PreviewError,
) -> Result<Vec<u8>, PreviewError> {
    let mut bytes = Vec::new();
    VfsPath::new(path.as_str())
        .and_then(|path| source.open(&path))
        .and_then(|file| file.take(limit + 1).read_to_end(&mut bytes))
        .map_err(read_error)?;
    if bytes.len() as u64 > limit {
        return Err(PreviewError::SourceTooLarge {
            path: path.to_string(),
            limit,
        });
    }
    Ok(bytes)
}

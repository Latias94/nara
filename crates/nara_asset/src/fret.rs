//! Cooked Fret packages and atlas metadata. Compilation and rendering live in the UI adapter.

use std::collections::{BTreeMap, TryReserveError};
use std::sync::Arc;

use crate::{
    AssetPathError, AssetProductIdentityError, AssetProductRef, AssetSourcePath, NpakEntryKind,
};

mod atlas;
mod cooked;
#[cfg(feature = "runtime")]
mod loader;
#[cfg(test)]
mod tests;

pub use atlas::{FretAtlasAsset, FretAtlasPage, FretAtlasSprite};
#[cfg(feature = "runtime")]
pub use loader::{FretAssetLoaderError, FretAtlasAssetLoader, FretShaderAssetLoader};

pub const MAX_FRET_DOCUMENT_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_FRET_DOCUMENT_FILES: usize = 256;
pub const MAX_FRET_SHADER_BYTES: usize = 1024 * 1024;
pub const MAX_FRET_PRODUCT_BYTES: usize = 32 * 1024 * 1024;
const MAX_FRET_PATH_BYTES: usize = 4_096;
const MAX_FRET_LINKS: usize = 1_024;

/// The complete cooked WGSL module for an authored UI material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FretShaderAsset(Arc<str>);

impl FretShaderAsset {
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, FretAssetError> {
        check_limit(bytes.len(), MAX_FRET_SHADER_BYTES, "shader bytes")?;
        let text = std::str::from_utf8(bytes)?;
        if text.trim().is_empty() {
            return Err(FretAssetError::Invalid("empty shader"));
        }
        Ok(Self(Arc::from(text)))
    }

    pub fn wgsl(&self) -> &str {
        &self.0
    }
}

/// A stable asset URI associated with the exact product and kind used by Fret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FretAssetLink {
    pub product: AssetProductRef,
    pub kind: NpakEntryKind,
}

/// Fret package inputs and typed links to independently loaded runtime resources.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FretDocumentAsset {
    entry: AssetSourcePath,
    files: BTreeMap<AssetSourcePath, Arc<[u8]>>,
    resources: BTreeMap<AssetSourcePath, FretAssetLink>,
}

impl FretDocumentAsset {
    pub fn new(
        entry: AssetSourcePath,
        files: BTreeMap<AssetSourcePath, Arc<[u8]>>,
        resources: BTreeMap<AssetSourcePath, FretAssetLink>,
    ) -> Result<Self, FretAssetError> {
        if !files.contains_key(&entry) {
            return Err(FretAssetError::MissingEntry(entry));
        }
        check_limit(
            files.len(),
            MAX_FRET_DOCUMENT_FILES,
            "Fret package file count",
        )?;
        check_limit(resources.len(), MAX_FRET_LINKS, "resource count")?;
        for (path, bytes) in &files {
            check_limit(
                path.as_str().len(),
                MAX_FRET_PATH_BYTES,
                "Fret package path bytes",
            )?;
            if path == &entry || is_fret_source(path.as_str()) {
                check_limit(bytes.len(), MAX_FRET_DOCUMENT_BYTES, "document bytes")?;
                std::str::from_utf8(bytes)?;
            }
        }
        for (path, link) in &resources {
            check_limit(
                path.as_str().len(),
                MAX_FRET_PATH_BYTES,
                "resource path bytes",
            )?;
            if is_fret_source(path.as_str()) && files.contains_key(path) {
                return Err(FretAssetError::DuplicateUri(path.clone()));
            }
            if !matches!(
                link.kind,
                NpakEntryKind::Image
                    | NpakEntryKind::Font
                    | NpakEntryKind::Audio
                    | NpakEntryKind::FretAtlas
                    | NpakEntryKind::FretShader
            ) {
                return Err(FretAssetError::UnsupportedLink(link.kind));
            }
        }
        let asset = Self {
            entry,
            files,
            resources,
        };
        check_limit(asset.encoded_len(), MAX_FRET_PRODUCT_BYTES, "product bytes")?;
        Ok(asset)
    }

    pub const fn entry(&self) -> &AssetSourcePath {
        &self.entry
    }

    pub fn document(&self, uri: &str) -> Option<&Arc<[u8]>> {
        (uri == self.entry.as_str() || is_fret_source(uri))
            .then(|| self.files.get(uri))
            .flatten()
    }

    pub fn files(&self) -> impl Iterator<Item = (&AssetSourcePath, &[u8])> {
        self.files
            .iter()
            .map(|(path, bytes)| (path, bytes.as_ref()))
    }

    pub fn resource(&self, uri: &str) -> Option<FretAssetLink> {
        self.resources.get(uri).copied()
    }

    pub fn resources(&self) -> impl Iterator<Item = (&AssetSourcePath, FretAssetLink)> {
        self.resources.iter().map(|(path, &link)| (path, link))
    }

    pub fn dependencies(&self) -> impl Iterator<Item = (AssetProductRef, NpakEntryKind)> + '_ {
        self.resources
            .values()
            .map(|link| (link.product, link.kind))
    }
}

fn is_fret_source(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("fret"))
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FretAssetError {
    #[error("UI document bundle is missing its entry document '{0}'")]
    MissingEntry(AssetSourcePath),
    #[error("duplicate UI asset URI '{0}'")]
    DuplicateUri(AssetSourcePath),
    #[error("unsupported UI asset dependency kind {0:?}")]
    UnsupportedLink(NpakEntryKind),
    #[error("invalid cooked UI asset: {0}")]
    Invalid(&'static str),
    #[error("unsupported cooked UI asset version {0}")]
    UnsupportedVersion(u16),
    #[error("UI asset {what} exceeds the limit of {maximum}")]
    Limit { what: &'static str, maximum: usize },
    #[error(transparent)]
    Path(#[from] AssetPathError),
    #[error(transparent)]
    Text(#[from] std::str::Utf8Error),
    #[error(transparent)]
    Product(#[from] AssetProductIdentityError),
    #[error(transparent)]
    Capacity(#[from] TryReserveError),
}

fn check_limit(value: usize, maximum: usize, what: &'static str) -> Result<(), FretAssetError> {
    if value > maximum {
        return Err(FretAssetError::Limit { what, maximum });
    }
    Ok(())
}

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
#[path = "../tests/unit/fret.rs"]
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

/// Host names and record field order supplied to a precompiled Fret image.
///
/// Extern privacy comes from the image's host ABI. A `Secret<T>` extern binds
/// to a private store path and is omitted from public observations and snapshots.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FretHostBindings {
    pub externs: Vec<String>,
    pub actions: Vec<String>,
    /// Record field names in ABI ordinal order, keyed by the bundle-local type ID.
    pub record_fields: BTreeMap<u16, Vec<String>>,
}

/// A verified-at-load Fret image, embedded kit resources, and typed product links.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FretDocumentAsset {
    fretb: Arc<[u8]>,
    bindings: FretHostBindings,
    internal_row_entries: Vec<String>,
    embedded: BTreeMap<AssetSourcePath, Arc<[u8]>>,
    resources: BTreeMap<AssetSourcePath, FretAssetLink>,
}

impl FretDocumentAsset {
    pub fn new(
        fretb: Arc<[u8]>,
        bindings: FretHostBindings,
        embedded: BTreeMap<AssetSourcePath, Arc<[u8]>>,
        resources: BTreeMap<AssetSourcePath, FretAssetLink>,
    ) -> Result<Self, FretAssetError> {
        if !fretb.starts_with(b"FRETB\0\x01\0") {
            return Err(FretAssetError::Invalid("expected a Fret v1 image"));
        }
        check_limit(
            embedded.len(),
            MAX_FRET_DOCUMENT_FILES,
            "embedded file count",
        )?;
        check_limit(resources.len(), MAX_FRET_LINKS, "resource count")?;
        check_limit(
            bindings.record_fields.len(),
            MAX_FRET_LINKS,
            "host record count",
        )?;
        for names in [&bindings.externs, &bindings.actions]
            .into_iter()
            .chain(bindings.record_fields.values())
        {
            check_limit(names.len(), MAX_FRET_LINKS, "host name count")?;
            for name in names {
                check_limit(name.len(), MAX_FRET_PATH_BYTES, "host name bytes")?;
                if name.is_empty() {
                    return Err(FretAssetError::Invalid("empty host name"));
                }
            }
        }
        for path in embedded.keys() {
            check_limit(
                path.as_str().len(),
                MAX_FRET_PATH_BYTES,
                "embedded path bytes",
            )?;
        }
        for (path, link) in &resources {
            check_limit(
                path.as_str().len(),
                MAX_FRET_PATH_BYTES,
                "resource path bytes",
            )?;
            if embedded.contains_key(path) {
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
            fretb,
            bindings,
            internal_row_entries: Vec::new(),
            embedded,
            resources,
        };
        check_limit(asset.encoded_len(), MAX_FRET_PRODUCT_BYTES, "product bytes")?;
        Ok(asset)
    }

    pub fn fretb(&self) -> &[u8] {
        &self.fretb
    }

    pub const fn bindings(&self) -> &FretHostBindings {
        &self.bindings
    }

    /// Records compiler-emitted entries reserved for control row templates.
    pub fn with_internal_row_entries(
        mut self,
        entries: Vec<String>,
    ) -> Result<Self, FretAssetError> {
        check_limit(entries.len(), MAX_FRET_LINKS, "internal row entry count")?;
        for name in &entries {
            check_limit(
                name.len(),
                MAX_FRET_PATH_BYTES,
                "internal row entry name bytes",
            )?;
            if name.is_empty() {
                return Err(FretAssetError::Invalid("empty internal row entry name"));
            }
        }
        self.internal_row_entries = entries;
        check_limit(self.encoded_len(), MAX_FRET_PRODUCT_BYTES, "product bytes")?;
        Ok(self)
    }

    pub fn internal_row_entries(&self) -> &[String] {
        &self.internal_row_entries
    }

    pub fn embedded(&self) -> impl Iterator<Item = (&AssetSourcePath, &[u8])> {
        self.embedded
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

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FretAssetError {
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

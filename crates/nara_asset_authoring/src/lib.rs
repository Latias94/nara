//! Native asset authoring, project indexing, imports and change observation.
#![cfg(any(unix, windows))]

#[cfg(any(feature = "authoring", feature = "hot-reload"))]
pub(crate) const ASSET_IGNORE_FILENAME: &str = ".naraignore";

#[cfg(feature = "authoring")]
use nara_asset_core::*;
#[cfg(feature = "authoring")]
use nara_asset_formats::authoring::MAX_META_BYTES;
#[cfg(feature = "authoring")]
pub use nara_asset_formats::authoring::{
    AssetMeta, AssetMetaError, authoring_refs, import_settings_serde, parse_authoring_ron,
};
#[cfg(all(feature = "authoring", feature = "cooked-portable"))]
use nara_asset_npak::cooked;
#[cfg(feature = "heightfield-import")]
pub mod cook;
#[cfg(feature = "authoring")]
mod database;
pub mod hash;
#[cfg(feature = "authoring")]
pub mod heightfield;
pub mod image;
#[cfg(feature = "authoring")]
pub mod importer;
#[cfg(feature = "authoring")]
pub mod scan;
#[cfg(feature = "authoring")]
pub mod source;
#[cfg(all(feature = "authoring", any(unix, windows)))]
pub mod transaction;
#[cfg(feature = "hot-reload")]
pub mod watch;
#[cfg(feature = "authoring")]
pub use database::{AssetRecord, AssetReferenceResolver, ProjectAssetDatabase};
pub use hash::{PARALLEL_HASH_THRESHOLD_BYTES, hash_bytes};
#[cfg(feature = "authoring")]
pub use importer::*;
#[cfg(feature = "authoring")]
pub use scan::{AssetScanError, AssetScanMode, AssetScanOptions, AssetScanReport};

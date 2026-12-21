//! NPAK archive, distribution and bounded compression support.

pub use nara_asset_core::NpakEntryKind;
#[cfg(feature = "cooked-portable")]
use nara_asset_core::{AssetProductRef, AssetSourcePath, ImportedProductId, source};
#[cfg(feature = "cooked-portable")]
pub mod cooked;
#[cfg(feature = "cooked-portable")]
pub mod zstd_frame;

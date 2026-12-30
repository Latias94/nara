//! CPU asset values and their domain codecs.
pub use nara_asset_core::MODEL_EXTENSIONS;
use nara_asset_core::*;
#[cfg(feature = "cooked-portable")]
use nara_asset_npak::{cooked, zstd_frame};
mod alpha;
mod asset_slot;
#[cfg(feature = "authoring")]
pub mod authoring;
#[cfg(all(feature = "project-import", any(unix, windows)))]
use authoring::AssetRecord;
#[cfg(feature = "authoring")]
use authoring::{AssetMeta, parse_authoring_ron};
#[path = "font/bmfont.rs"]
pub mod bmfont;
pub mod convex_hull;
#[cfg(feature = "font")]
pub mod font;
pub mod fret;
pub mod heightfield;
pub mod image;
pub mod model;
pub mod spine2d;
pub use spine2d::{CookedSpine2d, CookedSpineError, CookedSpinePage};
mod texture_ref;
pub mod tilemap;
pub use tilemap::{HexAxial, TileCoord, TileGridProjection2d, TileStaggerAxis, TileStaggerIndex};
pub mod vfx;
pub mod video;
pub mod vox;
pub use alpha::{AlphaMode, BlendMode};
#[cfg(feature = "runtime")]
pub use asset_slot::resolve_slot;
pub use asset_slot::{AssetResolution, AssetResolutionState, AssetSlot};
pub use texture_ref::{RenderImage2d, TextureRef};
pub use vfx::*;

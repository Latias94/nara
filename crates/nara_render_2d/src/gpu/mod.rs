//! WGPU view rendering for sprites, tilemaps, and 2D lights.

#[cfg(feature = "sprite-render")]
mod lighting;
#[cfg(feature = "sprite-render")]
mod sprite_tile;
#[cfg(feature = "sprite-render")]
pub use lighting::LightPass2d;
#[cfg(feature = "sprite-render")]
pub(crate) use sprite_tile::TILE_VIEW_BYTES;
#[cfg(feature = "sprite-render")]
pub use sprite_tile::{
    MaterialDrawDiagnostic2d, MaterialDrawDiagnostics2d, MaterialDrawStage2d, SpriteTilePass,
};

#[cfg(feature = "sprite-render")]
use nara_render_core::gpu::{RenderPassContext, RenderTargetView, WgpuRenderError};

#[cfg(all(test, feature = "sprite-render", not(target_family = "wasm")))]
pub(crate) mod tests;

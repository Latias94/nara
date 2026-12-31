//! WGPU view rendering for sprites, tilemaps, and 2D lights.

#[cfg(feature = "sprite-render")]
mod admission;
#[cfg(all(test, feature = "sprite-render"))]
mod binding_budget;
#[cfg(feature = "sprite-render")]
mod frame_cache;
#[cfg(feature = "sprite-render")]
mod lighting;
#[cfg(feature = "sprite-render")]
mod sprite_tile;
#[cfg(feature = "sprite-render")]
pub use lighting::LightPass2d;
#[cfg(feature = "sprite-render")]
pub use sprite_tile::{
    GpuParticlePlayback, MAX_CANVAS_GROUP_DEPTH, MaterialDrawDiagnostic2d,
    MaterialDrawDiagnostics2d, MaterialDrawStage2d, MeshMaterialFailure2d, MsaaDowngrade2d,
    SpriteTilePass, ViewRasterDiagnostics2d,
};
#[cfg(feature = "sprite-render")]
pub(crate) use sprite_tile::{TILE_VIEW_BYTES, install_gpu_particles};

#[cfg(feature = "sprite-render")]
use nara_render_core::gpu::{RenderPassContext, RenderTargetView, WgpuRenderError};

#[cfg(all(test, feature = "sprite-render", not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/tests.rs"]
pub(crate) mod tests;

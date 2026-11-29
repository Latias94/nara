//! Two-dimensional cameras, drawing, and optional runtime integration.
//!
//! The `runtime` feature enables camera extraction and plugins.

#[cfg(feature = "animation")]
pub mod animation;
#[cfg(feature = "runtime")]
pub mod camera;
#[cfg(feature = "wgpu")]
pub mod gpu;
#[cfg(feature = "sprite-render")]
pub mod lighting;
#[cfg(feature = "material")]
pub mod material;
#[cfg(feature = "sprites")]
pub mod particles;
#[cfg(feature = "sprites")]
pub mod sprite;
#[cfg(feature = "sprite-render")]
pub mod sprite_render;
#[cfg(feature = "tiles")]
pub mod tilemap;

#[cfg(feature = "runtime")]
pub use camera::{CAMERA_2D_PLUGIN_ID, Camera2d, Camera2dPlugin};
pub use nara_render_core::*;

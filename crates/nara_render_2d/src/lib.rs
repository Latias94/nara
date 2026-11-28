//! Renderer-facing values and optional runtime integration.
//!
//! The `runtime` feature enables App/ECS extraction, frame packets and plugins.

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
mod runtime;
#[cfg(feature = "runtime")]
mod world_pointer;

#[cfg(feature = "runtime")]
pub use camera::Camera2d;
pub use nara_render_core::*;
#[cfg(feature = "runtime")]
pub use runtime::*;
#[cfg(feature = "runtime")]
pub use world_pointer::{WorldInputMapping2d, WorldPointer};

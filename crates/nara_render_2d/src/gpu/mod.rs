//! WGPU rendering into a window attachment or a shared offscreen image.

mod canvas;
#[cfg(feature = "debug-draw")]
mod debug;
#[cfg(all(
    feature = "winit",
    any(
        target_os = "windows",
        target_os = "macos",
        target_os = "linux",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    )
))]
pub mod desktop;
#[cfg(feature = "sprite-render")]
mod lighting;
mod renderer;
#[cfg(feature = "sprite-render")]
mod sprite_tile;
#[cfg(feature = "debug-draw")]
pub use debug::DebugDrawPlugin;
#[cfg(feature = "sprite-render")]
pub use lighting::LightPass2d;
pub use nara_render_core::gpu::post_process::{Bloom2d, PostProcess2d, ScreenFade2d, Vignette2d};
pub use nara_render_core::gpu::*;
pub use renderer::{RenderFrameOutput, RenderInput, RenderReport, Renderer};
#[cfg(feature = "sprite-render")]
pub use sprite_tile::SpriteTilePass;

//! WebCodecs is provided by the browser. Native hosts install their own decoder.
#![forbid(unsafe_code)]
/// The persistent destination shared by browser and native presentation code.
pub use nara_video_render::VideoTexture;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod browser;
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub use browser::*;

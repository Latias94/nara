//! Frozen scene capture for native development tools (ADR-011 §4).
#![forbid(unsafe_code)]
#![cfg(any(target_os = "linux", target_os = "macos", windows))]

pub use nara_dev_protocol::capture::*;

#[cfg(feature = "wgpu-capture")]
mod aovs;
#[cfg(feature = "wgpu-capture")]
mod contact_sheet;
#[cfg(feature = "wgpu-capture")]
mod snapshot;
#[cfg(feature = "wgpu-capture")]
mod som;
#[cfg(feature = "wgpu-capture")]
mod why;
#[cfg(feature = "wgpu-capture")]
pub use {
    aovs::*,
    contact_sheet::*,
    snapshot::FrozenCaptureSnapshot,
    why::{classify_black_screen, diagnose_why_invisible},
};

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("diagnostic capture cancelled")]
    Cancelled,
    #[error("invalid capture input: {0}")]
    Invalid(&'static str),
    #[error("capture setup failed: {0}")]
    Setup(String),
    #[cfg(feature = "wgpu-capture")]
    #[error(transparent)]
    Renderer(#[from] nara_render_core::gpu::WgpuRenderError),
}

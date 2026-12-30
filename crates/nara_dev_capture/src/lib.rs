//! Frozen scene capture and standalone UI previews for native development tools (ADR-011 §4).
//! Enable the optional shot feature for cooked scene rendering or diff for CPU image comparisons.
#![forbid(unsafe_code)]
#![cfg(any(target_os = "linux", target_os = "macos", windows))]

pub use nara_dev_protocol::capture::*;

#[cfg(feature = "diff")]
pub mod diff;
#[cfg(feature = "shot")]
pub mod shot;

#[cfg(feature = "wgpu-capture")]
mod aovs;
#[cfg(feature = "wgpu-capture")]
mod contact_sheet;
#[cfg(feature = "wgpu-capture")]
mod snapshot;
#[cfg(feature = "wgpu-capture")]
mod som;
#[cfg(feature = "ui")]
mod ui_preview;
#[cfg(feature = "wgpu-capture")]
mod why;
#[cfg(feature = "ui")]
pub use ui_preview::*;
#[cfg(feature = "wgpu-capture")]
pub use {
    aovs::*,
    contact_sheet::*,
    snapshot::FrozenCaptureSnapshot,
    som::multi_mesh_instance_address,
    why::{classify_black_screen, diagnose_why_invisible, diagnose_with_depth},
};

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("diagnostic capture cancelled")]
    Cancelled,
    #[error("invalid capture input: {0}")]
    Invalid(&'static str),
    #[error("capture setup failed: {0}")]
    Setup(String),
    #[cfg(any(feature = "wgpu-capture", feature = "ui"))]
    #[error(transparent)]
    Renderer(#[from] nara_render_core::gpu::WgpuRenderError),
}

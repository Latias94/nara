//! Shader validation and optional WESL compilation shared by Nara renderers.

#[cfg(feature = "wesl")]
pub mod build;
pub mod compute;
#[cfg(feature = "wesl")]
mod dedup;
#[cfg(feature = "wesl")]
pub mod lowering;
pub mod post_process;
pub mod uniformity;
#[cfg(feature = "wesl")]
pub mod wesl;
pub mod wgsl;

mod dispatch;
mod float_literals;

pub use dispatch::{dispatch_workgroups_1d, dispatch_workgroups_2d, dispatch_workgroups_3d};
pub use float_literals::assert_wgsl_float_literals_fit_f32;

/// Maximum size in bytes of an authored or lowered shader module.
pub const MAX_SHADER_SOURCE_BYTES: usize = 1024 * 1024;

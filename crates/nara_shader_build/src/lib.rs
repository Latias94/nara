//! Shader validation and optional WESL compilation shared by Nara renderers.

#[cfg(feature = "wesl")]
pub mod build;
#[cfg(feature = "wesl")]
pub mod lowering;
pub mod uniformity;

mod float_literals;

pub use float_literals::assert_wgsl_float_literals_fit_f32;

//! Build-time stock shaders, GPU validation, and optional WESL authoring.

#[doc(hidden)]
pub mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
}

#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
mod native_pipeline_job;
#[cfg(feature = "wgpu")]
mod validation;

pub use nara_render_frame::shader::*;
#[cfg(not(any(feature = "material", feature = "shader-wesl")))]
pub use nara_shader_build::{MAX_SHADER_SOURCE_BYTES, uniformity, wgsl};

#[doc(hidden)]
#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
pub use self::native_pipeline_job::NativePipelineJob;
#[cfg(feature = "wgpu")]
pub use validation::{PipelineScope, PipelineValidation};

#[cfg(feature = "wgpu")]
pub(crate) use nara_shader_build::post_process::{
    POST_VIEW_BINDING, POST_VIEW_SIZE, PostProcessSceneInputs, PostProcessSceneTexture,
};

#[cfg(test)]
#[path = "../../tests/unit/shader/mod.rs"]
mod tests;

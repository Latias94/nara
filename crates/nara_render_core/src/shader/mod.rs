//! Build-time stock shaders and optional WESL authoring.

#[doc(hidden)]
pub mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
}

#[cfg(all(
    feature = "authoring",
    feature = "material",
    feature = "shader-wesl",
    any(unix, windows)
))]
mod import;
#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
mod native_pipeline_job;
#[cfg(feature = "material")]
mod post_process;
#[cfg(feature = "runtime")]
mod reload;
#[cfg(any(feature = "material", feature = "shader-wesl"))]
pub use nara_shader_build::uniformity;
#[cfg(feature = "shader-wesl")]
mod wesl;
#[cfg(any(feature = "material", feature = "shader-wesl"))]
pub mod wgsl;

#[cfg(any(feature = "material", feature = "shader-wesl"))]
const MAX_SHADER_SOURCE_BYTES: usize = 1024 * 1024;

#[cfg(all(
    feature = "authoring",
    feature = "material-3d",
    feature = "shader-wesl",
    any(unix, windows)
))]
pub use self::import::register_material_3d_wesl_importer;
#[cfg(all(
    feature = "authoring",
    feature = "material",
    feature = "shader-wesl",
    any(unix, windows)
))]
pub use self::import::{lower_project_wesl, register_post_process_wesl_importer};
#[doc(hidden)]
#[cfg(all(feature = "wgpu", not(target_family = "wasm")))]
pub use self::native_pipeline_job::NativePipelineJob;
#[cfg(all(feature = "material", feature = "runtime"))]
pub use self::post_process::PostProcessShaderLoader;
#[cfg(feature = "wgpu")]
pub(crate) use self::post_process::{
    POST_VIEW_BINDING, POST_VIEW_SIZE, PostProcessSceneInputs, PostProcessSceneTexture,
};
#[cfg(feature = "material")]
pub use self::post_process::{
    PostProcessShaderAsset, PostProcessShaderError, validate_post_process_wgsl,
};
#[cfg(feature = "runtime")]
pub use self::reload::ShaderAssetFailure;
#[cfg(feature = "shader-wesl")]
pub use self::wesl::{
    LoweredWesl, WeslError, WeslSource, compile_wesl, lower_wesl, lower_wesl_modules,
    validate_shader_wgsl, wesl_library_fingerprint,
};
#[cfg(all(feature = "material", feature = "shader-wesl"))]
pub use self::wesl::{compile_post_process_wesl, compile_post_process_wesl_modules};
#[cfg(feature = "shader-wesl")]
pub use self::wgsl::{parse_wgsl, validate_wgsl};

#[cfg(test)]
#[path = "../../tests/unit/shader/mod.rs"]
mod tests;

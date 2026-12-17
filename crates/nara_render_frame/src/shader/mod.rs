//! CPU-only shader validation, reload status, and optional WESL authoring.

#[cfg(all(
    feature = "authoring",
    feature = "material",
    feature = "shader-wesl",
    any(unix, windows)
))]
mod import;
#[cfg(feature = "material")]
mod post_process;
#[cfg(feature = "runtime")]
mod reload;
#[cfg(feature = "shader-wesl")]
mod wesl;

#[cfg(any(feature = "material", feature = "shader-wesl"))]
pub use nara_shader_build::{MAX_SHADER_SOURCE_BYTES, uniformity, wgsl};

#[cfg(all(
    feature = "authoring",
    feature = "material",
    feature = "shader-wesl",
    any(unix, windows)
))]
pub use self::import::{
    lower_project_wesl, lower_project_wesl_with, register_post_process_wesl_importer,
};
#[cfg(all(feature = "material", feature = "runtime"))]
pub use self::post_process::PostProcessShaderLoader;
#[cfg(feature = "material")]
pub use self::post_process::{
    PostProcessShaderAsset, PostProcessShaderError, validate_post_process_wgsl,
};
#[cfg(feature = "runtime")]
pub use self::reload::ShaderAssetFailure;
#[cfg(feature = "shader-wesl")]
pub use self::wesl::{
    LoweredWesl, WeslError, WeslSource, compile_wesl, lower_wesl, lower_wesl_modules,
    validate_shader_wgsl, wesl_library_fingerprint, wesl_library_fingerprint_with,
};
#[cfg(all(feature = "material", feature = "shader-wesl"))]
pub use self::wesl::{compile_post_process_wesl, compile_post_process_wesl_modules};
#[cfg(feature = "shader-wesl")]
pub use self::wgsl::{parse_wgsl, validate_wgsl};

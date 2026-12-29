//! CPU-only shader validation, reload status, and optional WESL authoring.

mod compute;
#[cfg(all(feature = "authoring", feature = "shader-wesl", any(unix, windows)))]
mod import;
#[cfg(feature = "material")]
mod post_process;
#[cfg(feature = "runtime")]
mod reload;
#[cfg(feature = "shader-wesl")]
mod wesl;

#[cfg(feature = "shader-reflect")]
pub use nara_shader_build::{MAX_SHADER_SOURCE_BYTES, uniformity, wgsl};

/// Maximum WGSL module size shared by Cook and the runtime.
#[cfg(not(feature = "shader-reflect"))]
pub const MAX_SHADER_SOURCE_BYTES: usize = 1024 * 1024;

#[cfg(feature = "runtime")]
pub use self::compute::ComputeShaderLoader;
pub use self::compute::{
    ComputeShaderAsset, ComputeShaderBinding, ComputeShaderBindingKind, ComputeShaderEntry,
    ComputeShaderError, ComputeShaderStorageAccess,
};
#[cfg(all(
    feature = "authoring",
    feature = "material",
    feature = "shader-wesl",
    any(unix, windows)
))]
pub use self::import::register_post_process_wesl_importer;
#[cfg(all(feature = "authoring", feature = "shader-wesl", any(unix, windows)))]
pub use self::import::{
    lower_project_wesl, lower_project_wesl_with, register_compute_wesl_importer,
};
#[cfg(all(feature = "material", feature = "runtime"))]
pub use self::post_process::PostProcessShaderLoader;
#[cfg(all(feature = "material", feature = "shader-reflect"))]
pub use self::post_process::validate_post_process_wgsl;
#[cfg(feature = "material")]
pub use self::post_process::{
    POST_VIEW_BINDING, POST_VIEW_SIZE, PostProcessSceneInputs, PostProcessSceneTexture,
    PostProcessShaderAsset, PostProcessShaderError,
};
#[cfg(feature = "runtime")]
pub use self::reload::ShaderAssetFailure;
#[cfg(feature = "shader-wesl")]
pub use self::wesl::{
    LoweredWesl, WeslError, WeslSource, compile_compute_wesl, compile_compute_wesl_modules,
    compile_wesl, lower_wesl, lower_wesl_modules, validate_shader_wgsl, wesl_library_fingerprint,
    wesl_library_fingerprint_with,
};
#[cfg(all(feature = "material", feature = "shader-wesl"))]
pub use self::wesl::{compile_post_process_wesl, compile_post_process_wesl_modules};
#[cfg(feature = "shader-wesl")]
pub use self::wgsl::{parse_wgsl, validate_wgsl};

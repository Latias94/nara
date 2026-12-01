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
#[cfg(feature = "shader-wesl")]
mod lowering;
#[cfg(feature = "material")]
mod post_process;
#[cfg(feature = "shader-wesl")]
mod wesl;
#[cfg(any(feature = "material", feature = "shader-wesl"))]
pub(crate) mod wgsl;

#[cfg(any(feature = "material", feature = "shader-wesl"))]
const MAX_SHADER_SOURCE_BYTES: usize = 1024 * 1024;

#[cfg(all(
    feature = "authoring",
    feature = "material",
    feature = "shader-wesl",
    any(unix, windows)
))]
pub use self::import::{lower_project_wesl, register_post_process_wesl_importer};
#[cfg(all(feature = "material", feature = "runtime"))]
pub use self::post_process::PostProcessShaderLoader;
#[cfg(feature = "material")]
pub use self::post_process::{
    PostProcessShaderAsset, PostProcessShaderError, validate_post_process_wgsl,
};
#[cfg(all(feature = "material", feature = "shader-wesl"))]
pub use self::wesl::compile_post_process_wesl;
#[cfg(feature = "shader-wesl")]
pub use self::wesl::{
    LoweredWesl, WeslError, WeslSource, compile_wesl, lower_wesl, validate_shader_wgsl,
    wesl_library_fingerprint,
};
#[cfg(feature = "shader-wesl")]
pub use self::wgsl::{parse_wgsl, validate_wgsl};

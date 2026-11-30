//! Build-time stock shaders and optional WESL authoring.

#[doc(hidden)]
pub mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
}

#[cfg(feature = "shader-wesl")]
mod lowering;
#[cfg(feature = "shader-wesl")]
mod wesl;
#[cfg(any(feature = "material", feature = "shader-wesl"))]
pub(crate) mod wgsl;

#[cfg(feature = "shader-wesl")]
pub use self::wesl::{
    LoweredWesl, WeslError, WeslSource, compile_wesl, lower_wesl, validate_shader_wgsl,
    wesl_library_fingerprint,
};
#[cfg(feature = "shader-wesl")]
pub use self::wgsl::{parse_wgsl, validate_wgsl};

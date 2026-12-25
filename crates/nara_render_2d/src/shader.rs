//! Compiled stock shaders owned by this renderer.

#[cfg_attr(not(feature = "wgpu"), allow(dead_code))]
pub(crate) mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
}

#[cfg(all(test, feature = "wgpu"))]
#[path = "../tests/unit/shader/tests.rs"]
mod tests;

//! Compiled stock shaders owned by this renderer.

pub(crate) mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
}

#[cfg(test)]
#[path = "../tests/unit/shader.rs"]
mod tests;

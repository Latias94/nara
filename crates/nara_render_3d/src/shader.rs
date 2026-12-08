//! Compiled stock shaders owned by this renderer.

pub(crate) mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
}

#[cfg(test)]
mod tests {
    #[test]
    fn builtin_float_literals_fit_f32() {
        for &(name, wgsl) in super::builtin::ALL_BUILTINS {
            nara_shader_build::assert_wgsl_float_literals_fit_f32(name, wgsl);
        }
    }

    #[test]
    fn stock_ibl_bake_strips_unused_helpers() {
        assert!(!super::builtin::IBL_BAKE.contains("fn unit("));
    }
}

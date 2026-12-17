//! Compiled stock shaders owned by image-based lighting.

// Keep `nara_pbr_shader` linked as a direct dependency so Cargo exports its shader root
// (`DEP_NARA_PBR_SHADER_SHADERS_SHADERS_DIR`) to `build.rs` for `ibl_bake.wesl`.
use nara_pbr_shader as _;

pub(crate) mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
}

#[cfg(test)]
mod tests {
    #[test]
    fn builtin_float_literals_fit_f32() {
        for (name, wgsl) in super::builtin::all_builtins() {
            nara_shader_build::assert_wgsl_float_literals_fit_f32(name, wgsl);
        }
    }

    #[test]
    fn stock_ibl_bake_strips_unused_helpers() {
        assert!(!super::builtin::IBL_BAKE().contains("fn unit("));
    }
}

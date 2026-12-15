#[test]
fn builtin_float_literals_fit_f32() {
    for &(name, wgsl) in super::builtin::ALL_BUILTINS {
        nara_shader_build::assert_wgsl_float_literals_fit_f32(name, wgsl);
    }
}

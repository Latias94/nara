#[test]
fn builtin_float_literals_fit_f32() {
    for (name, wgsl) in super::builtin::all_builtins() {
        nara_shader_build::assert_wgsl_float_literals_fit_f32(name, wgsl);
    }
}

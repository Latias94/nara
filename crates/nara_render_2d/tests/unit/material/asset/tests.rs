use super::*;

#[test]
fn sprite_material_binds_the_stock_wgsl_interface() {
    let material = Material2dAsset::from_ron(
        r#"Material2d(shader: "0193a100-1111-7000-8000-000000000001", parameters: {"color": Vec4((1.0,1.0,1.0,1.0))})"#,
    )
    .unwrap();
    let shader = "fn material_fragment(sampled: vec4<f32>, tint: vec4<f32>, uv: vec2<f32>) -> vec4<f32> { return sampled * tint * material_parameters.color; }";
    assert_eq!(material.bind(shader).unwrap().uniform_bytes().len(), 16);
    assert!(material.bind("invalid WGSL").is_err());
}

#[test]
fn parameterless_hooks_have_no_synthetic_uniform_and_require_a_matching_proof() {
    let data =
        Material2dAsset::from_ron(r#"Material2d(shader: "0193a100-1111-7000-8000-000000000001")"#)
            .unwrap();
    let hook = b"fn material_fragment(c:vec4f, t:vec4f, uv:vec2f)->vec4f { return c*t; }";
    let cooked = data
        .cook(Shader2dAsset::from_cooked(hook).unwrap())
        .unwrap();
    let binding = Material2dAsset::from_cooked(&cooked)
        .unwrap()
        .bind_cooked_shader(hook)
        .unwrap();
    assert!(binding.parameters().is_empty());
    assert!(binding.uniform_bytes().is_empty());
    assert!(
        !binding
            .generation()
            .shader()
            .source()
            .contains("material_parameters")
    );
    assert!(data.bind_cooked_shader(hook).is_err());
    for offset in (0..6).map(|i| cooked.len() - 32 * (i + 1)).chain([24]) {
        let mut changed = cooked.clone();
        changed[offset] ^= 1;
        assert!(
            Material2dAsset::from_cooked(&changed)
                .unwrap()
                .bind_cooked_shader(hook)
                .is_err()
        );
    }
}

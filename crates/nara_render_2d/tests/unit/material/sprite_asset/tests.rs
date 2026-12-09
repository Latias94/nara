use super::*;

#[test]
fn sprite_material_binds_the_stock_wgsl_interface() {
    let material = SpriteMaterialAsset::from_ron(
        r#"SpriteMaterial(shader: "0193a100-1111-7000-8000-000000000001")"#,
    )
    .unwrap();
    let shader = "fn material_fragment(sampled: vec4<f32>, tint: vec4<f32>, uv: vec2<f32>) -> vec4<f32> { return sampled * tint * material_parameters.color; }";
    assert_eq!(material.bind(shader).unwrap().uniform_bytes().len(), 16);
    assert!(material.bind("invalid WGSL").is_err());
}

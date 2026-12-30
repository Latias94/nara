mod pso_manifest;
#[cfg(feature = "graph-authoring")]
mod shader_graph;

#[test]
fn material_field_alias_does_not_shadow_the_generated_writer() {
    use nara_render_frame::material::MaterialParameters;
    type B = nara_core::Vec4;
    #[derive(MaterialParameters)]
    struct Palette {
        #[material(id = "palette.tint")]
        tint: B,
    }
    let values = Palette { tint: B::ONE }.parameter_values().unwrap();
    assert_eq!(
        Palette::from_parameter_values(&values).unwrap().tint,
        B::ONE
    );
}

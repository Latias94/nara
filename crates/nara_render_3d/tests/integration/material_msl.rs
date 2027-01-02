include!("../common/msl.rs");

#[test]
fn material_bases_and_view_variants_lower_to_msl() {
    use nara_pbr_shader::{Material3dOptions, MaterialLayoutTier::*, compile_material_3d};

    // PBR_MATERIAL_* and PBR_VIEW_* are incomplete until linked with material hooks.
    const LIGHTING: &str =
        "fn lighting_custom(i: LightingCustomInput) -> vec3f { return i.shaded_color; }";
    const DIRECT: &str = "fn direct_light_custom(i: DirectLightingInput) -> DirectLightingOutput {
        return DirectLightingOutput(i.stock_diffuse, i.stock_specular); }";
    const INDIRECT: &str =
        "fn indirect_light_custom(i: IndirectLightingInput) -> IndirectLightingOutput {
        return IndirectLightingOutput(i.stock_diffuse, i.stock_specular); }";
    const COVERAGE: &str =
        "fn shadow_coverage(i: ShadowCoverageInput) -> f32 { return i.base_color_alpha; }";
    const WIND: &str = "fn vertex_displace(i: VertexDisplaceInput) -> VertexDisplacement {
        let w = textureSampleLevel(world_wind_noise, world_wind_sampler, i.wind_uv, 0.0).r;
        return VertexDisplacement(vec3f(w, 0.0, 0.0), i.world_normal, i.world_tangent); }";
    for (tier, uses_scene_color) in [
        (FullPbr, false),
        (FullPbr, true),
        (LeanPbr, false),
        (UnlitCustom, false),
    ] {
        let options = Material3dOptions {
            tier,
            uses_scene_color,
            vertex_bounds_padding: 1.0,
        };
        let lighting = [("", ""), (DIRECT, ""), ("", INDIRECT), (DIRECT, INDIRECT)];
        let unlit = tier == UnlitCustom;
        for coverage in ["", COVERAGE] {
            let base = format!(
                "{tier:?} scene={uses_scene_color} coverage={}",
                !coverage.is_empty()
            );
            for (index, &(direct, indirect)) in
                lighting.iter().take(if unlit { 1 } else { 4 }).enumerate()
            {
                for wind in ["", WIND] {
                    let hooks = [LIGHTING, coverage, direct, indirect, wind].join("\n");
                    let material = compile_material_3d(&hooks, None, options).unwrap();
                    if index == 0 && wind.is_empty() {
                        assert_msl(&base, material.source());
                    }
                    assert_eq!(material.view_resources().wind_field, !wind.is_empty());
                    for cloud in [false, true].into_iter().take(if unlit { 1 } else { 2 }) {
                        let name = format!(
                            "{base} lighting={index} wind={} cloud={cloud}",
                            !wind.is_empty()
                        );
                        assert_msl(&name, &material.gpu_source(cloud));
                    }
                }
            }
        }
    }
}

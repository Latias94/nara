use super::*;
use nara_pbr_shader::{
    Material3dBinding, Material3dBindingKind, Material3dHooks, MaterialLayoutTier,
};

#[test]
fn merged_canopy_cards_have_distinct_thresholds_and_shared_wind() {
    let params = TreeParams::from_species(TreeSpecies3d::Yamazakura, 141);
    let tree = ProceduralTree3d::generate(&params).unwrap();
    assert!(tree.skeleton.clusters.len() > 120);
    for (mesh, (count, cards)) in tree.canopy()[1..].iter().zip([(120, 4), (60, 3)]) {
        let uv = mesh.attributes().tex_coords_1.as_ref().unwrap();
        let aux = mesh.aux().unwrap();
        let mut groups = std::collections::HashMap::new();
        for triangle in mesh.draw_triangles() {
            let [a, b, c] = triangle.map(|i| i as usize);
            let threshold = uv[a].x.floor() as u32;
            assert!(threshold < 4096);
            for i in [b, c] {
                assert_eq!(uv[i].x.floor() as u32, threshold);
                assert_eq!(aux[i].wind_phase, aux[a].wind_phase);
            }
            groups
                .entry((aux[a].part_flags, aux[a].wind_phase.to_bits()))
                .or_insert_with(std::collections::HashSet::new)
                .insert(threshold);
        }
        assert_eq!(groups.len(), count);
        assert!(groups.values().all(|thresholds| thresholds.len() == cards));
    }
}

#[test]
fn builtin_tree_wind_shader_loads_with_typed_phenology() {
    let asset = ProceduralTree3d::wind_sway_shader().unwrap();
    assert!(Arc::ptr_eq(
        &asset,
        &ProceduralTree3d::wind_sway_shader().unwrap()
    ));

    let shader = asset.compiled();
    let layout = TreePhenologyParameters::parameter_layout().unwrap();
    assert_eq!(shader.parameter_layout(), Some(&layout));
    assert!(shader.generated_parameters());
    assert_eq!(
        shader.resource_layout().bindings(),
        &[Material3dBinding {
            binding: 0,
            kind: Material3dBindingKind::Uniform {
                min_size: u64::from(layout.byte_size()),
            },
        }],
    );
    assert_eq!(
        shader.hooks(),
        Material3dHooks {
            vertex_displace: true,
            surface_override: true,
            direct_light_custom: true,
            shadow_coverage: true,
            ..Default::default()
        },
    );
    assert_eq!(shader.options().tier, MaterialLayoutTier::LeanPbr);
    assert!(shader.view_resources().wind_field);
    assert_eq!(shader.previous_parameters_binding(), None);
    assert_eq!(shader.options().vertex_bounds_padding, WIND_BOUNDS_PADDING);

    let tree =
        ProceduralTree3d::generate(&TreeParams::from_species(TreeSpecies3d::Pine, 8)).unwrap();
    let material = tree.wind_sway_material().unwrap();
    assert_eq!(material.digest(), shader.digest());
    assert!(
        material
            .read_parameters::<TreePhenologyParameters>()
            .is_ok()
    );
}

#[cfg(feature = "shader-reflect")]
#[test]
fn builtin_tree_wind_shader_matches_dynamic_compilation() {
    let builtin = ProceduralTree3d::wind_sway_shader().unwrap();
    let dynamic = nara_pbr_shader::compile_material_3d(
        include_str!("../../src/trees/seasonal.3d.wesl"),
        Some(&TreePhenologyParameters::parameter_layout().unwrap()),
        nara_pbr_shader::Material3dOptions {
            tier: MaterialLayoutTier::LeanPbr,
            vertex_bounds_padding: WIND_BOUNDS_PADDING,
            ..Default::default()
        },
    )
    .unwrap();

    let shader = builtin.compiled();
    assert_eq!(shader.digest(), dynamic.digest());
    assert_eq!(shader.view_resources(), dynamic.view_resources());
    assert_eq!(
        shader.previous_parameters_binding(),
        dynamic.previous_parameters_binding()
    );
    for cloud in [false, true] {
        let source = shader.gpu_source(cloud);
        assert_eq!(source, dynamic.gpu_source(cloud));
        nara_pbr_shader::binding_budget::assert_webgpu_core("seasonal", &source, true);
    }
    let dynamic = Shader3dAsset::from_compiled(dynamic);
    assert_eq!(
        builtin.encode_cooked().unwrap(),
        dynamic.encode_cooked().unwrap()
    );
}

#[test]
fn seasonal_shadow_coverage_validates_in_nonuniform_fragment_flow() {
    use nara_render_core::shader::wgsl::{parse_wgsl, validate_wgsl};

    let shader = ProceduralTree3d::wind_sway_shader().unwrap();
    let mut source = shader.compiled().source().to_owned();
    source.push_str(
        r#"
        @fragment fn check_seasonal_shadow_coverage(@location(0) uv: vec2f) -> @location(0) f32 {
            var input: ShadowCoverageInput;
            input.uv0 = uv;
            input.uv1 = vec2f(10.5, 4.0625);
            input.base_color_alpha = 1.0;
            if uv.x > 0.0 { return shadow_coverage(input); }
            return 0.0;
        }
        "#,
    );
    validate_wgsl(&parse_wgsl(&source).unwrap(), &source).unwrap();
}

#[test]
fn tree_products_canonicalize_signed_zero() {
    let mut params = TreeParams::from_species(TreeSpecies3d::Oak, 42);
    params.gnarliness = 0.0;
    params.leaf_color.r = 0.0;
    params.bark_color.b = 0.0;
    let expected = (params.mesh_products(), params.image_products());
    params.gnarliness = -0.0;
    params.leaf_color.r = -0.0;
    params.bark_color.b = -0.0;
    assert_eq!((params.mesh_products(), params.image_products()), expected);
}

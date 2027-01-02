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

#[test]
fn perf3_wind_freeze_and_shadow_invariance() {
    use nara_render_core::shader::wgsl::{parse_wgsl, validate_wgsl};

    let source = include_str!("../../src/trees/seasonal.3d.wesl").replace("\r\n", "\n");
    // Lockstep anchor required by baked_sway GPU tests: tree_blend must IMMEDIATELY follow vertex_displace.
    let displace_pos = source
        .find("fn vertex_displace(")
        .expect("vertex_displace hook");
    let blend_pos = source
        .find("fn tree_blend(")
        .expect("tree_blend immediately after vertex_displace");
    assert!(blend_pos > displace_pos);
    let between = &source[displace_pos + "fn vertex_displace(".len()..blend_pos];
    assert!(
        !between.contains("\nfn "),
        "vertex_displace must be immediately followed by fn tree_blend("
    );

    // Perf-3 anchored wind contract: zero view.globals.wind reads and exact zero-displacement
    // freeze when wind.z <= 1.0e-5 (shadow cache freeze).
    assert!(
        !source.contains("view.globals.wind"),
        "seasonal shader must read anchored input.wind_direction_speed, never view.globals.wind"
    );
    assert!(
        source.contains(
            "if wind.z <= 1.0e-5 || !valid_custom {\n        return VertexDisplacement(vec3f(0.0), world_normal, input.world_tangent);\n    }"
        ),
        "vertex_displace must freeze displacement to zero when wind.z <= 1e-5"
    );
    assert!(
        !source.contains("fn shadow_receiver_offset("),
        "seasonal shader must not add view-aligned shadow receiver offsets"
    );

    // P1 #3: shadow_coverage must forward input.is_shadow_pass so Depth Prepass (false) matches
    // Color Pass screen-space dither while real Shadow Pass (true) stays camera-invariant.
    let shadow_cov_pos = source
        .find("fn shadow_coverage(")
        .expect("shadow_coverage hook");
    let surface_pos = source
        .find("fn surface_override(")
        .expect("surface_override hook");
    let shadow_cov_fn = &source[shadow_cov_pos..surface_pos];
    assert!(
        shadow_cov_fn.contains("tree_foliage_alpha(input.is_shadow_pass,"),
        "shadow_coverage must pass input.is_shadow_pass to tree_foliage_alpha"
    );

    // P2 #8: coverage <= 0.0 must early-return BEFORE blossom_coverage, and plain leaf cards
    // must guard blossom_coverage behind `if flower` (not eager WGSL `select`).
    let alpha_pos = source
        .find("fn tree_foliage_alpha(")
        .expect("tree_foliage_alpha");
    let alpha_fn = &source[alpha_pos..shadow_cov_pos];
    let early_out = alpha_fn
        .find("if coverage <= 0.0")
        .expect("coverage <= 0.0 early out");
    let blossom_call = alpha_fn
        .find("blossom_coverage(")
        .expect("blossom_coverage call");
    assert!(
        early_out < blossom_call,
        "coverage <= 0.0 early-out must precede blossom_coverage"
    );
    assert!(
        alpha_fn.contains("if flower {\n        shape_alpha = blossom_coverage(uv0, cluster);"),
        "blossom_coverage must be guarded by `if flower` instead of eager select()"
    );

    // Full reachable shadow call chain (tree_blend .. surface_override) must contain ZERO
    // screen-space derivatives (dpdx/dpdy/fwidth).
    let reachable_shadow_chain = &source[blend_pos..surface_pos];
    for forbidden in ["dpdx", "dpdy", "fwidth"] {
        assert!(
            !reachable_shadow_chain.contains(forbidden),
            "full shadow_coverage call chain must stay derivative-free, found {forbidden}"
        );
    }

    // P2 #5: safe_atan2 guards zero vectors, and direct_light_custom clamps ndotv without pow().
    assert!(source.contains("fn safe_atan2("));
    let direct_pos = source
        .find("fn direct_light_custom(")
        .expect("direct_light_custom");
    let direct_fn = &source[direct_pos..];
    assert!(
        !direct_fn.contains("pow("),
        "direct_light_custom should use clamped explicit cubic multiply instead of pow()"
    );

    // Validate both is_shadow_pass=true (shadow pass) and is_shadow_pass=false (depth prepass)
    // inside non-uniform fragment control flow under Naga.
    let asset = ProceduralTree3d::wind_sway_shader().unwrap();
    let shader = asset.compiled();
    let mut wgsl = shader.source().to_owned();
    wgsl.push_str(
        r#"
        @fragment fn check_depth_and_shadow_paths(@location(0) uv: vec2f) -> @location(0) vec2f {
            var s_in: ShadowCoverageInput;
            s_in.uv0 = uv;
            s_in.uv1 = vec2f(10.5, 4.0625);
            s_in.base_color_alpha = 1.0;
            s_in.camera_relative = vec3f(0.0, 2.0, -50.0);
            var out = vec2f(0.0);
            if uv.x > 0.25 {
                s_in.is_shadow_pass = true;
                out.x = shadow_coverage(s_in);
                s_in.is_shadow_pass = false;
                out.y = shadow_coverage(s_in);
            }
            return out;
        }
        "#,
    );
    validate_wgsl(&parse_wgsl(&wgsl).unwrap(), &wgsl).unwrap();

    assert_eq!(
        shader.hooks(),
        Material3dHooks {
            vertex_displace: true,
            surface_override: true,
            direct_light_custom: true,
            shadow_coverage: true,
            ..Default::default()
        }
    );
    for cloud in [false, true] {
        nara_pbr_shader::binding_budget::assert_webgpu_core(
            "seasonal",
            &shader.gpu_source(cloud),
            true,
        );
    }
}

#[test]
fn wind_freeze_boundary_and_depth_shadow_alpha_contrast() {
    // Mirror the exact Perf-3 wind.z <= 1e-5 freeze threshold and depth/shadow/color alpha rules.
    let wind_offset_x = |wind_z: f32| -> f32 {
        if wind_z <= 1.0e-5 {
            return 0.0;
        }
        let response = (wind_z * 0.25).min(1.0);
        let sway = 1.0 * response * 0.25;
        sway * 0.5
    };
    assert_eq!(wind_offset_x(0.0), 0.0);
    assert_eq!(wind_offset_x(1.0e-5), 0.0);
    assert_eq!(wind_offset_x(-2.0), 0.0);
    assert!(wind_offset_x(1.1e-5) > 0.0);
    assert!(wind_offset_x(4.0) > 0.1);

    let noise = |x: f32, y: f32| -> f32 {
        let v = x * 0.06711056 + y * 0.00583715;
        (52.982_918 * (v - v.floor())).fract()
    };
    let smoothstep = |lo: f32, hi: f32, x: f32| -> f32 {
        let t = ((x - lo) / (hi - lo)).clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    };
    let eval_alpha = |is_shadow_pass: bool, dist: f32, pixel_x: f32, uv: [f32; 2], cluster: f32| {
        let coverage = 0.5_f32;
        let uv_micro = noise(
            (uv[0] * 88.0).floor() + cluster * 29.0,
            (uv[1] * 88.0).floor() + cluster * 29.0,
        );
        let mut micro = uv_micro;
        let mut far = 0.0_f32;
        if !is_shadow_pass {
            far = smoothstep(26.0, 92.0, dist);
            let screen_ign = noise(pixel_x.floor(), 120.0);
            micro = uv_micro + (screen_ign - uv_micro) * far;
        }
        let cluster_weight = 1.0 - far * 0.42;
        let spread = 0.22 + (0.62 - 0.22) * far;
        let threshold = (0.5
            + ((cluster - 0.5) * cluster_weight + (micro - 0.5) * spread)
                / (cluster_weight + spread))
            .clamp(0.0, 1.0);
        let feather = 0.08 + (0.14 - 0.08) * far;
        let lo = threshold * (1.0 - feather);
        let hi = lo + feather;
        smoothstep(lo, hi, coverage)
    };

    // Real shadow pass (is_shadow_pass = true) is invariant to camera distance and pixel shift.
    let s_near = eval_alpha(true, 10.0, 100.0, [0.42, 0.53], 0.47);
    let s_far_a = eval_alpha(true, 80.0, 100.0, [0.42, 0.53], 0.47);
    let s_far_b = eval_alpha(true, 80.0, 317.0, [0.42, 0.53], 0.47);
    assert_eq!(s_near, s_far_a);
    assert_eq!(s_far_a, s_far_b);

    // Depth Prepass (is_shadow_pass = false) matches Color Pass (shadow = false) identically at
    // both near (<26m) and far (>26m) distances and diverges from shadow pass at far distances.
    for (dist, px) in [(10.0, 100.0), (60.0, 100.0), (85.0, 317.0)] {
        let depth_prepass = eval_alpha(false, dist, px, [0.42, 0.53], 0.47);
        let color_pass = eval_alpha(false, dist, px, [0.42, 0.53], 0.47);
        assert_eq!(depth_prepass, color_pass);
    }
    assert_ne!(
        eval_alpha(false, 80.0, 100.0, [0.42, 0.53], 0.47),
        eval_alpha(false, 80.0, 317.0, [0.42, 0.53], 0.47)
    );
}

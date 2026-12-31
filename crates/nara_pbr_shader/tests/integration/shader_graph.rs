use nara_core::{Vec2, Vec3, Vec4};
use nara_pbr_shader::{
    MATERIAL_3D_HOOK_ABI_VERSION,
    shader_graph::{ShaderNodeOp::*, *},
};
#[cfg(feature = "shader-reflect")]
use nara_pbr_shader::{Material3dOptions, binding_budget::assert_webgpu_core, compile_material_3d};
fn p(i: u32) -> ShaderPortRef {
    ShaderNodeId(i).into()
}
fn swizzle(i: u32, mask: &str) -> ShaderNodeOp {
    Swizzle {
        value: p(i),
        mask: mask.into(),
    }
}
fn graph(ops: impl IntoIterator<Item = ShaderNodeOp>) -> ShaderGraphIr {
    ShaderGraphIr {
        nodes: ops
            .into_iter()
            .enumerate()
            .map(|(i, op)| (ShaderNodeId(i as u32), op))
            .collect(),
    }
}
fn stylized() -> ShaderGraphIr {
    graph([
        Uv,
        SampleTexture2d { slot: 0, uv: p(0) },
        SampleTexture2d { slot: 1, uv: p(0) },
        WorldNormal,
        ViewDir,
        ConstFloat(5.),
        Fresnel {
            normal: p(3),
            view_dir: p(4),
            power: p(5),
        },
        Mix(p(1), p(2), p(6)),
        swizzle(7, "rgb"),
        swizzle(7, "a"),
        UniformParam(0),
        swizzle(10, "x"),
        ConstFloat(0.),
        ConstFloat(1.),
        ConstVec3(Vec3::new(0.2, 0.4, 0.8)),
        Mul(p(14), p(6)),
        SurfaceOutput {
            base_color: p(8),
            roughness: p(11),
            metallic: p(12),
            emissive: p(15),
            normal_strength: p(13),
            alpha: p(9),
        },
        WindPhase,
        ConstFloat(std::f32::consts::TAU),
        Mul(p(17), p(18)),
        WorldPos,
        swizzle(20, "x"),
        Add(p(19), p(21)),
        Sin(p(22)),
        InstanceData,
        swizzle(24, "w"),
        Mul(p(23), p(25)),
        Mul(p(26), p(11)),
        ComposeVec3(p(27), p(12), p(12)),
        VertexDisplaceOutput {
            world_offset: p(28),
        },
        UniformParam(31),
        ConstVec4(Vec4::splat(1234.)),
        Time,
    ])
}
#[cfg(feature = "shader-reflect")]
fn compile(source: &str) -> nara_pbr_shader::CompiledMaterial3d {
    let options = Material3dOptions {
        vertex_bounds_padding: 1.,
        ..Default::default()
    };
    let compiled =
        compile_material_3d(source, None, options).unwrap_or_else(|e| panic!("{e}\n{source}"));
    for cloud in [false, true] {
        assert_webgpu_core("graph", &compiled.gpu_source(cloud), true);
    }
    compiled
}
#[test]
fn webgpu_core_wind_fresnel_two_texture_graph() {
    assert_eq!(MATERIAL_3D_HOOK_ABI_VERSION, 1);
    let graph = stylized();
    let text = graph.emit_wesl().unwrap();
    assert_eq!(text, graph.emit_wesl().unwrap());
    assert!(!text.contains("p31") && !text.contains("1234") && !text.contains("time_seconds"));
    assert_eq!(text.matches("let n6:").count(), 1);
    #[cfg(feature = "shader-reflect")]
    {
        let shader = compile(&text);
        assert!(shader.hooks().surface_override && shader.hooks().vertex_displace);
        assert_eq!(shader.resource_layout().bindings().len(), 4);
        assert_eq!(shader.resource_layout().uniform_size(), Some(16));
        assert!(shader.previous_parameters_binding().is_some());
    }
}
#[cfg(feature = "shader-wesl")]
#[test]
fn webgpu_core_real_wesl_lowering_and_naga_validation() {
    use nara_render_frame::shader::WeslSource;
    for g in [stylized(), math_graph()] {
        let text = g.emit_wesl().unwrap();
        let compiled = nara_pbr_shader::compile_material_3d_wesl(
            WeslSource::new("materials/stylized.3d.wesl", &text),
            None,
            Material3dOptions {
                vertex_bounds_padding: 1.,
                ..Default::default()
            },
            |_, _| unreachable!(),
        )
        .unwrap_or_else(|e| panic!("{e}\n{text}"));
        for cloud in [false, true] {
            assert_webgpu_core("lowered", &compiled.gpu_source(cloud), true);
        }
        assert!(compiled.hooks().vertex_displace);
    }
}
fn math_graph() -> ShaderGraphIr {
    graph([
        ConstVec2(Vec2::ONE),
        SampleTexture2d { slot: 1, uv: p(0) },
        swizzle(1, "xyz"),
        WorldNormal,
        Cross(p(2), p(3)),
        Normalize(p(4)),
        Dot(p(5), p(3)),
        Length(p(4)),
        Time,
        Cos(p(8)),
        Sub(p(7), p(6)),
        Div(p(10), p(9)),
        ConstFloat(0.),
        ConstFloat(1.),
        Clamp(p(11), p(12), p(13)),
        Smoothstep(p(12), p(13), p(14)),
        Saturate(p(15)),
        Pow(p(16), p(13)),
        ComposeVec4(p(17), p(17), p(17), p(12)),
        ConstVec4(Vec4::ONE),
        ConstBool(true),
        Select {
            condition: p(20),
            yes: p(18),
            no: p(19),
        },
        swizzle(21, "zyx"),
        VertexDisplaceOutput {
            world_offset: p(22),
        },
    ])
}
#[test]
fn vertex_samples_use_explicit_lod_and_all_math_is_typed() {
    let text = math_graph().emit_wesl().unwrap();
    assert!(text.contains("textureSampleLevel"));
    #[cfg(feature = "shader-reflect")]
    assert!(!compile(&text).hooks().surface_override);
}
#[test]
fn forward_edges_are_sorted_and_equivalent_subexpressions_shared() {
    let g = graph([
        VertexDisplaceOutput { world_offset: p(1) },
        Add(p(2), p(3)),
        Sin(p(4)),
        Sin(p(5)),
        WorldPos,
        WorldPos,
        UniformParam(3),
    ]);
    let text = g.emit_wesl().unwrap();
    assert_eq!(text.matches("sin(").count(), 1);
    assert_eq!(text.matches("input.world_position").count(), 1);
    assert!(text.contains("n2 + n2"));
    #[cfg(feature = "shader-reflect")]
    assert!(compile(&text).resource_layout().bindings().is_empty());
}
#[test]
fn graph_rejects_invalid_ports_types_cycles_stages_and_limits() {
    use ShaderGraphError::*;
    let id = ShaderNodeId(0);
    let bad = ShaderPortRef {
        node: ShaderNodeId(1),
        output: 1,
    };
    for (ops, error) in [
        (vec![Sin(p(8))], MissingNode(ShaderNodeId(8))),
        (vec![Sin(p(1)), Cos(p(0))], Cycle(id)),
        (vec![Time], InvalidOutputs),
        (vec![Sin(bad), Time], InvalidPort(bad)),
        (vec![Add(p(1), p(2)), Time, Uv], TypeMismatch(id)),
        (vec![ConstFloat(f32::NAN)], NonFinite(id)),
        (vec![ConstVec3(Vec3::splat(f32::INFINITY))], NonFinite(id)),
        (vec![UniformParam(32)], InvalidSlot(id)),
        (
            vec![SampleTexture2d { slot: 2, uv: p(1) }, Uv],
            InvalidSlot(id),
        ),
        (vec![swizzle(1, "z"), Uv], InvalidSwizzle(id)),
        (vec![swizzle(1, "x);"), WorldPos], InvalidSwizzle(id)),
        (
            vec![
                ViewDir,
                Normalize(p(0)),
                VertexDisplaceOutput { world_offset: p(1) },
            ],
            VertexViewDirection(id),
        ),
        (vec![Time; MAX_SHADER_NODES + 1], TooManyNodes),
        (
            vec![
                WorldPos,
                VertexDisplaceOutput { world_offset: p(0) },
                VertexDisplaceOutput { world_offset: p(0) },
            ],
            InvalidOutputs,
        ),
        (
            vec![
                WorldPos,
                VertexDisplaceOutput { world_offset: p(0) },
                Sin(p(1)),
            ],
            InvalidPort(p(1)),
        ),
    ] {
        let g = graph(ops);
        assert_eq!(g.validate(), Err(error.clone()));
        assert_eq!(g.emit_wesl(), Err(error));
    }
    let mut g = stylized();
    g.nodes.insert(ShaderNodeId(100), Sin(p(100)));
    assert_eq!(g.validate(), Err(Cycle(ShaderNodeId(100))));
}

#[test]
fn constant_domains_are_checked_per_lane_in_topological_order() {
    use ShaderGraphError::{InvalidDomain, NonFinite};
    for (mut ops, error) in [
        (
            vec![Div(p(1), p(2)), Time, Sub(p(3), p(3)), ConstFloat(2.)],
            InvalidDomain(ShaderNodeId(0)),
        ),
        (
            vec![
                Time,
                ConstFloat(-0.),
                ComposeVec3(p(0), p(1), p(0)),
                Div(p(2), p(2)),
            ],
            InvalidDomain(ShaderNodeId(3)),
        ),
        (
            vec![ConstFloat(-2.), ConstFloat(0.5), Pow(p(0), p(1))],
            InvalidDomain(ShaderNodeId(2)),
        ),
        (
            vec![ConstFloat(-2.), ConstFloat(-0.), Pow(p(0), p(1))],
            InvalidDomain(ShaderNodeId(2)),
        ),
        (
            vec![ConstFloat(0.), ConstFloat(-1.), Pow(p(0), p(1))],
            InvalidDomain(ShaderNodeId(2)),
        ),
        (
            vec![ConstFloat(0.), Pow(p(0), p(0))],
            InvalidDomain(ShaderNodeId(1)),
        ),
        (
            vec![
                ConstVec3(Vec3::X),
                Cross(p(0), p(0)),
                Normalize(p(1)),
                Div(p(0), p(2)),
            ],
            InvalidDomain(ShaderNodeId(3)),
        ),
        (
            vec![
                ConstVec2(Vec2::Y),
                ConstVec2(Vec2::ONE),
                Uv,
                Smoothstep(p(0), p(1), p(2)),
            ],
            InvalidDomain(ShaderNodeId(3)),
        ),
        (
            vec![
                ConstFloat(2.),
                ConstFloat(1.),
                Time,
                Smoothstep(p(0), p(1), p(2)),
            ],
            InvalidDomain(ShaderNodeId(3)),
        ),
        (
            vec![ConstFloat(f32::MAX), Add(p(0), p(0))],
            NonFinite(ShaderNodeId(1)),
        ),
    ] {
        let world_offset = p(ops.len() as u32);
        ops.extend([WorldPos, VertexDisplaceOutput { world_offset }]);
        let g = graph(ops);
        assert_eq!(g.validate(), Err(error.clone()));
        assert_eq!(g.emit_wesl(), Err(error));
    }
    let valid = graph([
        ConstVec3(Vec3::splat(-2.)),
        ConstVec3(Vec3::splat(3.)),
        Pow(p(0), p(1)),
        VertexDisplaceOutput { world_offset: p(2) },
    ]);
    let source = valid.emit_wesl().unwrap();
    #[cfg(feature = "shader-reflect")]
    compile(&source);
    #[cfg(not(feature = "shader-reflect"))]
    assert!(source.contains("vertex_displace"));
}
fn dynamic_math() -> ShaderGraphIr {
    graph([
        WorldNormal,
        ViewDir,
        Div(p(0), p(1)),
        Pow(p(2), p(0)),
        Normalize(p(3)),
        Time,
        ConstFloat(0.5),
        SurfaceOutput {
            base_color: p(4),
            roughness: p(5),
            metallic: p(5),
            emissive: p(1),
            normal_strength: p(6),
            alpha: p(6),
        },
    ])
}
#[test]
fn webgpu_core_dynamic_domains_and_opposite_normal_fallback() {
    let text = dynamic_math().emit_wesl().unwrap();
    assert!(text.contains("select(n1, vec3<f32>(1.0), n1 == vec3<f32>(0.0))"));
    assert!(text.contains("pow(base, y)") && text.contains("trunc(y) == y"));
    assert!(text.contains("len2 > bitcast<f32>(0x2b8cbcccu) && (!large || len2 < 1.0)"));
    assert!(text.contains("let unit = v / sqrt(len2);") && text.contains("return fallback;"));
    assert!(text.contains("graph_normalize3(mix(input.geometric_normal, input.world_normal, n6), input.geometric_normal)"));
    assert!(text.contains("view.eye.w != 0.0), -view.forward.xyz)"));
    #[cfg(feature = "shader-reflect")]
    compile(&text);
}

#[cfg(feature = "shader-wesl")]
fn lower_and_compile(g: ShaderGraphIr) -> String {
    use nara_render_frame::shader::{WeslSource, lower_wesl};
    let text = g.emit_wesl().unwrap();
    let source = || WeslSource::new("materials/audit.3d.wesl", &text);
    let lowered = lower_wesl(source(), |_, _| unreachable!()).unwrap();
    let compiled = nara_pbr_shader::compile_material_3d_wesl(
        source(),
        None,
        Material3dOptions {
            vertex_bounds_padding: 1.,
            ..Default::default()
        },
        |_, _| unreachable!(),
    )
    .unwrap();
    for cloud in [false, true] {
        assert_webgpu_core("audit", &compiled.gpu_source(cloud), true);
    }
    lowered.wgsl().to_owned()
}
#[cfg(feature = "shader-wesl")]
#[test]
fn webgpu_core_lowered_extremes_avoid_out_of_range_tint_literals() {
    let g = graph([
        ConstFloat(f32::MAX),
        ConstVec4(Vec4::splat(f32::MAX)),
        swizzle(1, "rgb"),
        ConstFloat(f32::MIN),
        SurfaceOutput {
            base_color: p(2),
            roughness: p(0),
            metallic: p(3),
            emissive: p(2),
            normal_strength: p(0),
            alpha: p(0),
        },
    ]);
    let raw = g.emit_wesl().unwrap();
    assert_eq!(raw.matches("bitcast<f32>(0x7f7fffffu)").count(), 2);
    assert!(raw.contains("bitcast<f32>(0xff7fffffu)"));
    let lowered = lower_and_compile(g);
    assert!(
        lowered.contains("bitcast<f32>")
            && !lowered.contains("3.4028235e38")
            && !lowered.contains("34028235")
    );
    let dynamic = lower_and_compile(dynamic_math());
    assert!(dynamic.contains("graph_normalize3") && dynamic.contains("graph_pow3"));
}
#[cfg(feature = "shader-wesl")]
#[test]
fn webgpu_core_full_dual_stage_graph_stays_under_lowered_source_limit() {
    let mut ops: Vec<_> = (0..167)
        .map(|i| {
            ConstVec4(Vec4::from_array(std::array::from_fn(|j| {
                f32::from_bits(1e-37f32.to_bits() + 4 * i + j as u32)
            })))
        })
        .collect();
    // Each ternary consumes two more distinct constants. Both stages use the entire chain.
    let mut last = p(0);
    for i in 0..83 {
        ops.push(Mix(last, p(2 * i + 1), p(2 * i + 2)));
        last = p(ops.len() as u32 - 1);
    }
    ops.extend([
        swizzle(249, "rgb"),
        swizzle(249, "a"),
        swizzle(249, "bgr"),
        swizzle(249, "x"),
        VertexDisplaceOutput {
            world_offset: p(250),
        },
        SurfaceOutput {
            base_color: p(250),
            roughness: p(251),
            metallic: p(253),
            emissive: p(252),
            normal_strength: p(251),
            alpha: p(253),
        },
    ]);
    assert_eq!(ops.len(), MAX_SHADER_NODES);
    let lowered = lower_and_compile(graph(ops));
    assert!(lowered.contains("vertex_displace") && lowered.contains("surface_override"));
    eprintln!("Lowered dual-stage hooks occupy {} bytes", lowered.len());
    assert!(lowered.len() < 56 * 1024, "{} bytes", lowered.len());
}

#[test]
fn document_motion_requires_no_uniform_history() {
    use nara_pbr_shader::{Shader3dAsset, compile_material_3d_wesl};
    use nara_render_frame::shader::WeslSource;
    let mut doc = ShaderGraphDocument {
        schema: 1,
        domain: ShaderGraphDomain::Surface3d,
        tier: ShaderGraphTier::LeanPbr,
        parameters: Default::default(),
        textures: Default::default(),
        subgraphs: Default::default(),
        vertex_bounds_padding: 1.,
        nodes: graph([
            Time,
            WindPhase,
            WorldPos,
            Uv,
            InstanceData,
            swizzle(3, "x"),
            swizzle(4, "y"),
            Add(p(0), p(1)),
            Add(p(5), p(6)),
            Add(p(7), p(8)),
            Mul(p(2), p(9)),
            VertexDisplaceOutput {
                world_offset: p(10),
            },
        ])
        .nodes,
    };
    let hook = doc.emit_wesl().unwrap();
    let compiled = compile_material_3d_wesl(
        WeslSource::new("wind.3d.wesl", &hook.source),
        hook.layout.as_ref(),
        hook.options,
        |_, _| unreachable!(),
    )
    .unwrap();
    let cooked = Shader3dAsset::from_compiled(compiled)
        .encode_cooked()
        .unwrap();
    let shader = Shader3dAsset::from_cooked(&cooked).unwrap();
    assert!(shader.compiled().hooks().vertex_displace);
    assert_eq!(shader.compiled().previous_parameters_binding(), None);
    doc.nodes.insert(ShaderNodeId(0), UniformParam(7));
    doc.parameters.insert(
        "wind".into(),
        ShaderParameter {
            slot: 7,
            default: ShaderDefault::Float(1.),
        },
    );
    assert!(matches!(
        doc.emit_wesl(),
        Err(ShaderGraphError::DisplacementHistoryUnsupported(
            ShaderNodeId(0)
        ))
    ));
}

#[test]
fn stage_sinks_never_provide_value_ports() {
    let surface = SurfaceOutput {
        base_color: p(0),
        roughness: p(1),
        metallic: p(1),
        emissive: p(0),
        normal_strength: p(1),
        alpha: p(1),
    };
    for op in [surface, VertexDisplaceOutput { world_offset: p(0) }] {
        assert!(!op.provides_output(0));
        assert!(
            graph([ConstVec3(Vec3::ONE), ConstFloat(1.0), op, Sin(p(2))])
                .validate()
                .is_err()
        );
    }
    assert!(Uv.provides_output(0));
    assert!(!Uv.provides_output(1));
}

#[test]
fn normalize_fallback_controls_constant_divisors() {
    for x in [0., 1e-7, 1e-6, 2e-6, f32::MAX] {
        let g = graph([
            ConstVec3(Vec3::X * x),
            Normalize(p(0)),
            swizzle(1, "x"),
            ConstVec3(Vec3::ONE),
            Div(p(3), p(2)),
            VertexDisplaceOutput { world_offset: p(4) },
        ]);
        if x == 2e-6 {
            let source = g.emit_wesl().unwrap();
            assert!(source.contains("vec3f(1.0f, 0.0f, 0.0f)"));
            assert!(!source.contains("graph_normalize"));
            #[cfg(feature = "shader-reflect")]
            compile(&source);
        } else {
            assert_eq!(
                g.validate(),
                Err(ShaderGraphError::InvalidDomain(ShaderNodeId(4)))
            );
        }
    }
}

#[test]
fn normalize_emits_the_exact_constant_used_for_domain_checks() {
    for (value, literal) in [
        (Vec3::new(1e-6, 2e-10, 2e-10), "vec3f(0.0f, 0.0f, 0.0f)"),
        (Vec3::splat(f32::MAX), "vec3f(0.0f, 0.0f, 0.0f)"),
        (Vec3::X * f32::MAX, "vec3f(0.0f, 0.0f, 0.0f)"),
        (Vec3::new(1e-40, 1e-5, 0.), "vec3f(0.0f, 1.0f, 0.0f)"),
    ] {
        let source = graph([
            ConstVec3(value),
            Normalize(p(0)),
            VertexDisplaceOutput { world_offset: p(1) },
        ])
        .emit_wesl()
        .unwrap();
        assert!(!source.contains("graph_normalize"));
        assert!(source.contains(literal), "{source}");
        #[cfg(feature = "shader-reflect")]
        compile(&source);
    }
    let dynamic = dynamic_math().emit_wesl().unwrap();
    assert!(dynamic.find("0x7f800000u").unwrap() < dynamic.find("dot(v, v)").unwrap());
    assert!(dynamic.find("0x5f800000u").unwrap() < dynamic.find("dot(v, v)").unwrap());
    assert!(dynamic.contains("0x1f800000u") && dynamic.contains("0x00800000u"));
}

#[test]
fn dynamic_domains_are_guarded_per_lane_after_cse() {
    for (a, b, width) in [
        (Time, WindPhase, 1),
        (Uv, ConstVec2(Vec2::ONE), 2),
        (WorldNormal, ViewDir, 3),
        (InstanceData, UniformParam(0), 4),
    ] {
        let g = graph([
            a.clone(),
            a,
            b,
            Smoothstep(p(0), p(1), p(0)),
            Smoothstep(p(0), p(2), p(3)),
            Clamp(p(4), p(2), p(0)),
            if width == 1 {
                Saturate(p(5))
            } else {
                swizzle(5, "x")
            },
            WorldNormal,
            ViewDir,
            Time,
            Fresnel {
                normal: p(7),
                view_dir: p(8),
                power: p(9),
            },
            SurfaceOutput {
                base_color: p(7),
                roughness: p(6),
                metallic: p(10),
                emissive: p(8),
                normal_strength: p(6),
                alpha: p(10),
            },
        ]);
        let source = g.emit_wesl().unwrap();
        assert!(source.contains("step(n0, n0)") && !source.contains("smoothstep("));
        assert!(source.contains(&format!("fn graph_smooth{width}(")));
        assert!(
            source.contains("safe_span = select(half_span,")
                && source.contains("saturate((x * 0.5 - half0) / safe_span)")
        );
        assert!(source.contains("clamp(n4, min(n2, n0), max(n2, n0))"));
        assert!(source.contains("if base == 0.0") && source.contains("max(0.0, select(exponent"));
        assert!(
            source
                .contains("(view.eye.xyz - view.camera_world_origin.xyz) - input.camera_relative")
        );
        assert!(!source.contains("- input.world_position"));
        lower_and_compile(g);
    }

    // P2-06: extreme finite bounds [-f32::MAX, +f32::MAX] must fold without span overflow.
    for (x, expected) in [(0.0, "0.5"), (f32::MAX, "1.0"), (-f32::MAX, "0.0")] {
        let g = graph([
            ConstFloat(-f32::MAX),
            ConstFloat(f32::MAX),
            ConstFloat(x),
            Smoothstep(p(0), p(1), p(2)),
            WorldNormal,
            SurfaceOutput {
                base_color: p(4),
                roughness: p(3),
                metallic: p(3),
                emissive: p(4),
                normal_strength: p(3),
                alpha: p(3),
            },
        ]);
        let source = g.emit_wesl().unwrap();
        assert!(
            source.contains(expected),
            "smoothstep(-MAX, MAX, {x}) expected {expected} in:\n{source}"
        );
        lower_and_compile(g);
    }
}

#[test]
fn lit_graph_roughness_reaches_guarded_full_tier2_and_lean_brdf() {
    use nara_pbr_shader::{MaterialLayoutTier::*, compile_material_3d_wesl};
    use nara_render_frame::shader::WeslSource;
    for roughness in [ConstFloat(0.0), ConstFloat(0.001), Time] {
        let graph = graph([
            roughness,
            WorldNormal,
            ConstFloat(1.),
            SurfaceOutput {
                base_color: p(1),
                roughness: p(0),
                metallic: p(2),
                emissive: p(1),
                normal_strength: p(2),
                alpha: p(2),
            },
        ]);
        let text = graph.emit_wesl().unwrap();
        for tier in [FullPbr, LeanPbr] {
            let compiled = compile_material_3d_wesl(
                WeslSource::new("rough.3d.wesl", &text),
                None,
                Material3dOptions {
                    tier,
                    ..Default::default()
                },
                |_, _| unreachable!(),
            )
            .unwrap();
            let source = compiled.gpu_source(false);
            assert_webgpu_core("roughness", &source, true);
            let compact: String = source.split_whitespace().collect();
            assert!(compact.contains("sanitize_surface(surface,facing,lit)"));
            assert!(compact.contains("surface.roughness=surface_roughness(raw.roughness)"));
            assert!(compact.contains("clamp(finite_scalar(value,1.0),0.045,1.0)"));
            assert!(compact.contains("one_minus_no_h2+no_h*no_h*a2"));
            assert!(compact.contains("a2/max(PI*d*d,"));
            assert_eq!(
                compact.matches("ggx_distribution(no_h,a2)").count(),
                if tier == FullPbr { 2 } else { 1 }
            );
            assert!(!compact.contains("(no_h*a2-no_h)*no_h"));
        }
    }
}

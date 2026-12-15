use nara_core::{Vec2, Vec3, Vec4};
use nara_pbr_shader::{
    MATERIAL_3D_HOOK_ABI_VERSION, Material3dOptions,
    binding_budget::assert_webgpu_core,
    compile_material_3d,
    shader_graph::{ShaderNodeOp::*, *},
};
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
    let shader = compile(&text);
    assert!(shader.hooks().surface_override && shader.hooks().vertex_displace);
    assert_eq!(shader.resource_layout().bindings().len(), 4);
    assert_eq!(shader.resource_layout().uniform_size(), Some(16));
    assert!(shader.previous_parameters_binding().is_some());
}
#[cfg(feature = "shader-wesl")]
#[test]
fn webgpu_core_real_wesl_lowering_and_naga_validation() {
    use nara_render_core::shader::WeslSource;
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

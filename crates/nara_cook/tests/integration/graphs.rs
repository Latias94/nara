use nara_asset::{SHADER_GRAPH_IMPORTER, VFX_GRAPH_IMPORTER};
use nara_cook::graphs;
use nara_pbr_shader::Shader3dAsset;
include!("../fixtures/shader_graph.rs");

#[test]
fn shader_document_canonicalization_and_displacement_history() {
    let a = "(schema:1,domain:Surface3d,tier:FullPbr,nodes:{1:ConstVec3((0.0,0.0,1.0)),2:VertexDisplaceOutput(world_offset:(node:1))})";
    let b = "(domain:Surface3d,schema:1,tier:FullPbr,nodes:{2:VertexDisplaceOutput(world_offset:(node:1)),/* same */1:ConstVec3((-0.0,0.0,1.0))})";
    let compile = |s: &str| {
        graphs::compile(
            SHADER_GRAPH_IMPORTER,
            "wind.shadergraph.ron",
            s.as_bytes(),
            None,
        )
    };
    let first = compile(a).unwrap();
    let second = compile(b).unwrap();
    assert_eq!(first.semantic_digest, second.semantic_digest);
    assert_eq!(first.bytes, second.bytes);
    assert_eq!(&first.bytes[..4], b"NM3S");
    assert!(compile(&a.replace("schema:1", "schema:1,x:0")).is_err());
    assert!(compile(&a.replace("nodes:{", "nodes:{1:Time,")).is_err());
    let bad = SHADER.replace(
        "nodes:{",
        "nodes:{4:VertexDisplaceOutput(world_offset:(node:1)),",
    );
    let err = compile(&bad).unwrap_err();
    assert_eq!(err.code, "nara.graph.displacement_history_unsupported");
    assert_eq!(err.node_id.as_deref(), Some("1"));
    let tex=SHADER.replace("nodes:{",r#"textures:{"albedo":(slot:1)},nodes:{4:Uv,5:SampleTexture2d(slot:1,uv:(node:4)),6:Swizzle(value:(node:5),mask:"rgb"),"#).replace("base_color:(node:1)","base_color:(node:6)");
    let product = compile(&tex).unwrap();
    assert_eq!(product.parameters["tint"], "p9");
    let shader = Shader3dAsset::from_cooked(&product.bytes).unwrap();
    assert!(
        shader
            .compiled()
            .resource_layout()
            .bindings()
            .iter()
            .any(|b| b.binding == 6 && b.kind == nara_pbr_shader::Material3dBindingKind::Sampler)
    );
}

#[test]
fn vfx_bounded_typed_dag_and_events() {
    let compile =
        |s: &str| graphs::compile(VFX_GRAPH_IMPORTER, "spark.vfxgraph.ron", s.as_bytes(), None);
    let a = r#"(schema:1,emitters:{"a":(expressions:{1:Vec3((0.0,-1.0,0.0)),2:Float(2.0),3:Scale(force:1,factor:2)},update:(force_expression:Some(3)),events:[(target:"b",trigger:OnDeath,spawn_count:1)]),"b":()})"#;
    let p = compile(a).unwrap();
    let effect = nara_asset::VfxEffect3dAsset::from_cooked(&p.bytes).unwrap();
    assert_eq!(effect.descriptor().emitters[0].gravity, [0., -2., 0.]);
    assert_eq!(p.payload_digest, effect.payload_digest());
    assert_eq!(
        p.bytes,
        compile(&a.replace("0.0,-1.0", "-0.0,-1.0")).unwrap().bytes
    );
    for bad in [
        a.replace(r#"target:"b""#, r#"target:"a""#),
        a.replace(r#"target:"b""#, r#"target:"z""#),
        a.replace("force:1", "force:3"),
        a.replace("2.0", "NaN"),
        a.replace("schema:1", "schema:2"),
    ] {
        assert!(compile(&bad).is_err())
    }
    assert!(
        compile(&a.replace(
            "emitters:",
            "budget:(max_particles:512,max_event_depth:1),emitters:"
        ))
        .is_ok()
    );
    let chain = a.replace(
        r#""b":()"#,
        r#""b":(events:[(target:"c",trigger:OnDeath,spawn_count:1)]),"c":()"#,
    );
    assert!(compile(&chain).is_ok());
    let depth =
        compile(&chain.replace("emitters:", "budget:(max_event_depth:1),emitters:")).unwrap_err();
    assert_eq!(depth.code, "nara.graph.event_depth");
    assert_eq!(depth.node_id.as_deref(), Some("b"));
    let cycle = compile(&chain.replace(r#"target:"c""#, r#"target:"a""#)).unwrap_err();
    assert_eq!(cycle.code, "nara.graph.event_cycle");
    for budget in [
        "max_particles:131073",
        "max_event_depth:5",
        "max_event_depth:0",
        "events_per_tick:4097",
        "max_sub_emitter_rules:17",
    ] {
        assert!(compile(&a.replace("emitters:", &format!("budget:({budget}),emitters:"))).is_err())
    }
}

#[test]
fn absolute_probe_uses_a_relative_wesl_entry() {
    let product = graphs::compile(
        SHADER_GRAPH_IMPORTER,
        "/abs/path/test.shadergraph.ron",
        SHADER.as_bytes(),
        None,
    )
    .unwrap();
    assert_eq!(&product.bytes[..4], b"NM3S");
}

#[test]
fn vfx_wire_validation_locates_policy_and_resource_errors() {
    for (body, port) in [
        ("outputs:(renderer:Mesh)", "outputs"),
        ("outputs:(renderer:Atlas)", "outputs"),
        ("outputs:(renderer:Ribbon)", "outputs"),
        (
            "outputs:(renderer:Ribbon,trail:Some((max_trails:1,samples_per_trail:2,lifetime:1.0,width:1.0)))",
            "outputs",
        ),
        ("spawn:(capacity:4097)", "spawn"),
        ("update:(collision:(depth:true))", "update"),
        (
            r#"events:[(trigger:OnDeath,target:"a",spawn_count:1)]"#,
            "events",
        ),
    ] {
        let source = format!(
            r#"(schema:1,simulation:CpuFixedDeterministic,emitters:{{"a":(),"b":({body})}})"#
        );
        let d = graphs::compile(
            VFX_GRAPH_IMPORTER,
            "bad.vfxgraph.ron",
            source.as_bytes(),
            None,
        )
        .unwrap_err();
        assert_eq!(d.node_id.as_deref(), Some("b"), "{d}");
        assert_eq!(d.port.as_deref(), Some(port), "{d}");
    }
}

#[test]
fn vfx_bursts_are_canonical_and_parameters_fold_offline() {
    let compile =
        |s: &str| graphs::compile(VFX_GRAPH_IMPORTER, "spark.vfxgraph.ron", s.as_bytes(), None);
    let source = r#"(schema:1,parameters:{"intensity":Float(value:10.0),"a.spawn_rate":Float(value:42.0)},emitters:{"a":(expressions:{1:Parameter("intensity")},spawn:(rate_expression:Some(1),bursts:[(time:1.0,count:3),(time:0.0,count:1),(time:1.0,count:2)]))})"#;
    let p = compile(source).unwrap();
    let q = compile(&source.replace(
        "(time:1.0,count:3),(time:0.0,count:1),(time:1.0,count:2)",
        "(time:1.0,count:2),(time:1.0,count:3),(time:-0.0,count:1)",
    ))
    .unwrap();
    assert_eq!(p.semantic_digest, q.semantic_digest);
    assert_eq!(p.bytes, q.bytes);
    let effect = nara_asset::VfxEffect3dAsset::from_cooked(&p.bytes).unwrap();
    assert_eq!(effect.descriptor().emitters[0].spawn_rate, 10.0);
    assert_eq!(p.parameters["a.spawn_rate"], "float");
    for bad in [
        source.replace(r#"Parameter("intensity")"#, r#"Parameter("missing")"#),
        source.replace("a.spawn_rate", "unknown.spawn_rate"),
        source.replace("Float(value:42.0)", "Bool(value:true)"),
    ] {
        assert!(compile(&bad).is_err());
    }
}

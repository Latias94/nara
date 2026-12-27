use super::*;
use crate::{graphs, process::ProjectTrust, project::AuthoringSession};
use nara_asset::{SHADER_GRAPH_IMPORTER, VFX_GRAPH_IMPORTER};
use nara_pbr_shader::{MaterialLayoutTier, PsoManifest, Shader3dAsset};
use std::fs;

const ROOT: &str = "0193f300-657f-7000-8000-000000000501";
const CHILD: &str = "0193f300-657f-7000-8000-000000000502";
const LEAF: &str = "0193f300-657f-7000-8000-000000000503";
const SHADER: &str = r#"(schema:1,domain:Surface3d,tier:LeanPbr,parameters:{"tint":(slot:9,default:Vec3((1.0,1.0,1.0)))},nodes:{1:UniformParam(9),2:ConstFloat(1.0),3:SurfaceOutput(base_color:(node:1),roughness:(node:2),metallic:(node:2),emissive:(node:1),normal_strength:(node:2),alpha:(node:2))})"#;
struct Fixture(tempfile::TempDir);
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("assets/parts")).unwrap();
        fs::write(
            dir.path().join("nara.toml"),
            "[project]\nname='GraphTest'\nversion='1.0.0'\n",
        )
        .unwrap();
        Self(dir)
    }
    fn put(&self, name: &str, id: &str, importer: &str, text: &str) {
        let path = self.0.path().join("assets");
        fs::write(path.join(name), text).unwrap();
        fs::write(
            path.join(format!("{name}.meta")),
            format!(r#"(id:"{id}",importer:"{importer}",settings:())"#),
        )
        .unwrap();
    }
    fn open(&self) -> Cooker {
        let session = AuthoringSession::open(self.0.path()).unwrap();
        let mut policy: crate::delivery::CookPolicy = ProjectTrust::Untrusted.into();
        policy.use_import_cache = true;
        Cooker::open(
            &session,
            None,
            policy,
            nara_reflect::ComponentSchemaCatalog::default(),
        )
        .unwrap()
    }
    fn cook(&self, id: &str) -> Result<(Pack, usize), DeliveryError> {
        let mut cooker = self.open();
        let pack = cooker.build_pack(&[], &[id.parse().unwrap()], &mut || false)?;
        Ok((pack, cooker.cache_hits))
    }
}
fn reference(id: &str) -> AssetProductRef {
    AssetProductRef::primary(id.parse().unwrap())
}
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
fn two_level_nic1_changes_and_rollback_keep_child_locations() {
    let f = Fixture::new();
    let root = r#"(schema:1,domain:Surface3d,tier:FullPbr,subgraphs:["parts/middle.inc"],nodes:{3:VertexDisplaceOutput(world_offset:(node:2))})"#;
    let put_root = |s: &str| f.put("wind.shadergraph.ron", ROOT, SHADER_GRAPH_IMPORTER, s);
    f.put("parts/middle.inc",CHILD,"nara.raw",r#"(schema:1,domain:Surface3d,tier:FullPbr,subgraphs:["leaf.inc"],nodes:{2:Normalize((node:1))})"#);
    let leaf = "(schema:1,domain:Surface3d,tier:FullPbr,nodes:{1:ConstVec3((1.0,0.0,0.0))})";
    let write = |s: &str| f.put("parts/leaf.inc", LEAF, "nara.raw", s);
    write(leaf);
    let cook = || {
        f.cook(ROOT)
            .map(|(p, h)| (p.products[&reference(ROOT)].bytes.clone(), h))
    };
    for padding in ["NaN", "-1.0"] {
        put_root(&root.replace("nodes:", &format!("vertex_bounds_padding:{padding},nodes:")));
        assert_eq!(
            crate::diagnostics::extract_delivery_diagnostics(&cook().unwrap_err())[0].code,
            "nara.graph.declaration"
        );
    }
    put_root(root);
    let (cold, h) = cook().unwrap();
    assert_eq!(h, 0);
    assert_eq!(cook().unwrap(), (cold.clone(), 1));
    let meta = f.0.path().join("assets/parts/leaf.inc.meta");
    fs::write(
        &meta,
        format!("{} // change", fs::read_to_string(&meta).unwrap()),
    )
    .unwrap();
    assert_eq!(cook().unwrap(), (cold.clone(), 0));
    let changed = leaf.replace("1.0,0.0", "0.0,1.0");
    write(&changed);
    let (good, h) = cook().unwrap();
    assert_eq!(h, 0);
    assert_ne!(cold, good);
    write(&leaf.replace("ConstVec3((1.0,0.0,0.0))", "Normalize((node:90))"));
    let err = cook().unwrap_err();
    let ds = crate::diagnostics::extract_delivery_diagnostics(&err);
    assert_eq!(ds[0].path.as_deref(), Some("assets/parts/leaf.inc"));
    assert_eq!(ds[0].node_id.as_deref(), Some("1"));
    assert!(ds[0].port.is_some());
    write(&changed);
    assert_eq!(cook().unwrap(), (good, 1));
    write(&leaf.replace("nodes:", r#"subgraphs:["middle.inc"],nodes:"#));
    assert!(
        cook()
            .unwrap_err()
            .to_string()
            .contains("nara.graph.subgraph_cycle")
    );
}
#[test]
fn exact_material_proof_and_pso_on_cold_and_cached_products() {
    let f = Fixture::new();
    f.put("paint.shadergraph.ron", ROOT, SHADER_GRAPH_IMPORTER, SHADER);
    let mat = format!(
        r#"(custom_shader:Some((shader:(source:"{ROOT}",product:(kind:"primary")),parameters:{{"tint":Vec3((1.0,0.5,0.2))}})))"#
    );
    let write = |s: &str| f.put("paint.mat3d.ron", CHILD, "nara.material-3d", s);
    write(&mat);
    for expected in [0, 2] {
        let (pack, h) = f.cook(CHILD).unwrap();
        assert_eq!(h, expected);
        let manifest =
            PsoManifest::from_cooked(pack.pso_manifest_cooked.as_ref().unwrap()).unwrap();
        let shader = Shader3dAsset::from_cooked(&pack.products[&reference(ROOT)].bytes).unwrap();
        assert_eq!(manifest.entries().len(), 1);
        let entry = &manifest.entries()[0];
        assert_eq!(entry.tier, MaterialLayoutTier::LeanPbr);
        assert_eq!(entry.custom_shader, Some(reference(ROOT)));
        assert_eq!(entry.shader_digest, Some(shader.compiled().digest()));
    }
    for bad in [
        mat.replace("tint", "unknown"),
        mat.replace("Vec3((1.0,0.5,0.2))", "F32(1.0)"),
        mat.replace("custom_shader:", "shading_model:Unlit,custom_shader:"),
        mat.replace(
            "parameters:",
            &format!("interface_digest:Some({:?}),parameters:", [0; 32])
                .replace('[', "(")
                .replace(']', ")"),
        ),
    ] {
        write(&bad);
        for _ in 0..2 {
            let e = f.cook(CHILD).err().unwrap();
            assert!(e.to_string().contains("custom shader"), "{e}");
        }
    }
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
fn vfx_scoped_resources_and_nested_files_invalidate_nic1() {
    let f = Fixture::new();
    f.put(
        "fire.vfxgraph.ron",
        ROOT,
        VFX_GRAPH_IMPORTER,
        r#"(schema:1,subgraphs:["parts/fire.inc"],emitters:{})"#,
    );
    f.put("parts/fire.inc",CHILD,"nara.raw",&format!(r#"(schema:1,emitters:{{"flame":(outputs:(shader:Some((source:"{LEAF}",product:(kind:"primary")))))}})"#));
    f.put("shade.shadergraph.ron", LEAF, SHADER_GRAPH_IMPORTER, SHADER);
    let (pack, cold) = f.cook(ROOT).unwrap();
    assert_eq!(cold, 0);
    let effect = &pack.products[&reference(ROOT)];
    assert_eq!(effect.kind, NpakEntryKind::VfxEffect3d);
    assert_eq!(effect.dependencies, [reference(LEAF)]);
    let (hot, hits) = f.cook(ROOT).unwrap();
    assert_eq!(hits, 2);
    assert_eq!(hot.products[&reference(ROOT)].bytes, effect.bytes);
    f.put(
        "shade.shadergraph.ron",
        LEAF,
        SHADER_GRAPH_IMPORTER,
        &format!("// change\n{SHADER}"),
    );
    assert_eq!(f.cook(ROOT).unwrap().1, 0);
    fs::remove_file(f.0.path().join("assets/shade.shadergraph.ron")).unwrap();
    fs::remove_file(f.0.path().join("assets/shade.shadergraph.ron.meta")).unwrap();
    f.put("shade.bin", LEAF, "nara.raw", "wrong kind");
    for _ in 0..2 {
        assert!(matches!(
            f.cook(ROOT),
            Err(DeliveryError::WrongProductKind {
                expected: NpakEntryKind::Shader3d,
                ..
            })
        ));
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
fn child_declarations_and_sink_edges_report_the_consumer() {
    let f = Fixture::new();
    let root = SHADER.replace(
        "nodes:",
        r#"textures:{"paint":(slot:0)},subgraphs:["parts/leaf.inc"],nodes:"#,
    );
    f.put("paint.shadergraph.ron", ROOT, SHADER_GRAPH_IMPORTER, &root);
    for (body, id, port) in [
        (
            r#"parameters:{"another":(slot:9,default:Float(1.0))},nodes:{}"#,
            "another",
            "slot",
        ),
        (
            r#"textures:{"another":(slot:0)},nodes:{}"#,
            "another",
            "slot",
        ),
        (r#"textures:{"tint":(slot:1)},nodes:{}"#, "tint", "name"),
        ("nodes:{5:Sin((node:3))}", "5", "input[0]"),
        (
            "nodes:{5:Sin((node:6)),6:VertexDisplaceOutput(world_offset:(node:1))}",
            "5",
            "input[0]",
        ),
    ] {
        f.put(
            "parts/leaf.inc",
            LEAF,
            "nara.raw",
            &format!("(schema:1,domain:Surface3d,tier:LeanPbr,{body})"),
        );
        let err = f.cook(ROOT).err().unwrap();
        let d = &crate::diagnostics::extract_delivery_diagnostics(&err)[0];
        assert_eq!(d.path.as_deref(), Some("assets/parts/leaf.inc"), "{err}");
        assert_eq!(d.node_id.as_deref(), Some(id), "{err}");
        assert_eq!(d.port.as_deref(), Some(port));
    }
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
fn only_root_can_declare_vfx_budget() {
    let f = Fixture::new();
    f.put(
        "fire.vfxgraph.ron",
        ROOT,
        VFX_GRAPH_IMPORTER,
        r#"(schema:1,subgraphs:["parts/leaf.inc"],emitters:{})"#,
    );
    f.put(
        "parts/leaf.inc",
        LEAF,
        "nara.raw",
        r#"(schema:1,budget:(max_particles:16),emitters:{"fire":()})"#,
    );
    let err = f.cook(ROOT).err().unwrap();
    let d = &crate::diagnostics::extract_delivery_diagnostics(&err)[0];
    assert_eq!(d.code, "nara.graph.budget");
    assert_eq!(d.path.as_deref(), Some("assets/parts/leaf.inc"));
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

#[test]
fn material_proof_uses_runtime_slot_and_sampler_pairing() {
    use nara_asset::model::{
        CustomShaderBinding3d, CustomShaderTexture3d, Material3dAsset, Material3dDescriptor,
    };
    let prove = |textures: &[u32], samplers: &[u32], slots: &[u32]| {
        let mut source =
            "fn lighting_custom(input: LightingCustomInput) -> vec3f {return input.shaded_color;}"
                .to_owned();
        for binding in textures {
            source.push_str(&format!(
                "@group(3) @binding({binding}) var tex{binding}: texture_2d<f32>;"
            ));
        }
        for binding in samplers {
            source.push_str(&format!(
                "@group(3) @binding({binding}) var smp{binding}: sampler;"
            ));
        }
        let shader =
            nara_pbr_shader::compile_material_3d(&source, None, Default::default()).unwrap();
        let bytes = Shader3dAsset::from_compiled(shader)
            .encode_cooked()
            .unwrap();
        let mat = Material3dAsset::new(Material3dDescriptor {
            custom_shader: Some(Box::new(CustomShaderBinding3d {
                shader: reference(ROOT),
                parameters: Default::default(),
                interface_digest: None,
                textures: slots
                    .iter()
                    .map(|&slot| CustomShaderTexture3d {
                        slot,
                        texture: reference(LEAF).into(),
                        sampler: Default::default(),
                    })
                    .collect(),
            })),
            ..Default::default()
        })
        .unwrap();
        crate::delivery::prove_material_3d(&mat, &bytes)
    };
    assert!(prove(&[], &[6], &[]).is_err());
    assert!(prove(&[8], &[9], &[4]).is_ok());
    assert!(prove(&[8], &[9], &[8]).is_err());
    assert!(prove(&[4, 5], &[6, 7], &[0, 1]).is_ok());
    assert!(prove(&[4, 5], &[6, 7, 8], &[0, 1]).is_err());
}

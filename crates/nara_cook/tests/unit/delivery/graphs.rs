use super::*;
use crate::{process::ProjectTrust, project::AuthoringSession};
use nara_asset::{SHADER_GRAPH_IMPORTER, VFX_GRAPH_IMPORTER};
use nara_pbr_shader::{MaterialLayoutTier, PsoManifest, Shader3dAsset};
use std::fs;

const ROOT: &str = "0193f300-657f-7000-8000-000000000501";
const CHILD: &str = "0193f300-657f-7000-8000-000000000502";
const LEAF: &str = "0193f300-657f-7000-8000-000000000503";
include!("../../fixtures/shader_graph.rs");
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

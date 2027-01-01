#![cfg(feature = "workflow")]
#![cfg(any(windows, target_os = "linux", target_os = "macos"))]

use nara_asset_core::{self as asset, AssetSourcePath, SuffixClassification};
use nara_project::dev_session::catalog::{
    FindQuery, FindTopic, all_explain_codes, explain_code, extract_public_rust_items, query_catalog,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
}
fn source(file: &str) -> String {
    fs::read_to_string(root().join(file))
        .unwrap()
        .replace("\r\n", "\n")
}
fn items(topic: FindTopic) -> Vec<Value> {
    query_catalog(&FindQuery {
        topic: Some(topic),
        ..Default::default()
    })["items"]
        .as_array()
        .unwrap()
        .clone()
}
fn one(topic: FindTopic, query: &str) -> Value {
    let result = query_catalog(&FindQuery {
        topic: Some(topic),
        query: Some(query.into()),
        limit: Some(1),
    });
    assert_eq!(result["items"].as_array().unwrap().len(), 1, "{result}");
    result["items"][0].clone()
}
fn string<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| panic!("missing {key} in {value}"))
}

#[test]
fn llms_txt_is_bounded_clean_and_accurate() {
    let bytes = fs::read(root().join("llms.txt")).unwrap();
    assert!(bytes.len() <= 8192);
    let guide = String::from_utf8(bytes)
        .unwrap()
        .to_lowercase()
        .replace('\\', "/");
    for pattern in [
        "file://",
        "/home/",
        "/users/",
        "_agent-scratch",
        "agent_scratch",
        ":/",
    ] {
        assert!(!guide.contains(pattern), "private path {pattern}");
    }
    let words = guide
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();
    for verb in [
        "new", "check", "build", "run", "verify", "session", "capture", "find", "explain",
        "inspect", "asset", "mcp",
    ] {
        assert!(
            words.windows(2).any(|pair| pair == ["nara", verb]),
            "{verb}"
        );
    }
    for name in [
        "find",
        "inspect",
        "session",
        "observe",
        "run",
        "patch",
        "sync",
        "capture",
        "events",
        "read",
        "edit",
        "asset",
        "verify",
        "checkpoint",
    ] {
        assert!(words.contains(&format!("nara_{name}").as_str()), "{name}");
    }
    for topic in FindTopic::ALL {
        assert!(guide.contains(&format!("nara find {}", topic.as_str())));
    }
}

// Resolve the facade's glob exports against definitions and named re-exports in
// their actual owners. The separate rustc consumer also checks cfg and visibility.
fn extract_public_api_from_workspace(
    dir: &Path,
    wanted: &BTreeSet<String>,
    found: &mut BTreeSet<String>,
) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            extract_public_api_from_workspace(&path, wanted, found);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let src = fs::read_to_string(&path).unwrap();
            if wanted.iter().any(|name| src.contains(name)) {
                found.extend(
                    extract_public_rust_items(&src)
                        .unwrap_or_else(|e| panic!("{} {e}", path.display())),
                );
            }
        }
    }
}

#[test]
fn syn_extractor_parses_real_facade_and_matches_catalog() {
    let facade = source("src/lib.rs");
    let names = extract_public_rust_items(&facade).unwrap();
    assert!(names.contains(&"DefaultPlugins".into()));
    let prelude = if root().join("src/prelude.rs").exists() {
        source("src/prelude.rs")
    } else {
        let start = facade.find("\npub mod prelude {").unwrap();
        facade[start..].to_owned()
    };
    let exports = extract_public_rust_items(&prelude).unwrap();
    for name in [
        "App",
        "Camera",
        "Transform",
        "nara_ui::prelude::*",
        "nara_ecs::prelude::*",
    ] {
        assert!(exports.contains(&name.to_owned()), "{name}");
    }
    let ui_lib = source("crates/nara_ui/src/lib.rs");
    let ui_prelude_start = ui_lib.find("\npub mod prelude {").unwrap();
    let ui_prelude_exports = extract_public_rust_items(&ui_lib[ui_prelude_start..]).unwrap();
    assert!(
        ui_prelude_exports.contains(&"UiBindable".to_owned()),
        "nara_ui::prelude::UiBindable"
    );
    let data = extract_public_rust_items(&source("crates/nara_render_data/src/lib.rs")).unwrap();
    assert!(data.contains(&"MultiMesh2d".into()));
    let data_3d =
        extract_public_rust_items(&source("crates/nara_render_data_3d/src/lib.rs")).unwrap();
    assert!(data_3d.contains(&"MultiMesh3d".into()));
    for name in [
        "TemporalUpscaler",
        "RenderScalePolicy",
        "UpscalerPreference",
        "AdmissionPolicy",
    ] {
        assert!(data_3d.contains(&name.to_owned()), "{name}");
        assert_eq!(one(FindTopic::Prelude, name)["name"], name);
    }
    let symbols = items(FindTopic::Prelude);
    let mut owners: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for row in &symbols {
        let name = string(row, "name");
        assert_eq!(one(FindTopic::Api, name), *row);
        owners
            .entry(string(row, "owner"))
            .or_default()
            .insert(name.into());
    }
    let manifest = source("Cargo.toml");
    let mut profiles = BTreeSet::new();
    for row in items(FindTopic::Api) {
        if row["kind"] == "symbol" {
            assert!(symbols.contains(&row));
            continue;
        }
        let name = string(&row, "name");
        profiles.insert(name.to_owned());
        let line = manifest
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{name} = ")))
            .unwrap();
        assert_eq!(
            row["includes"],
            serde_json::from_str::<Value>(line).unwrap()
        );
    }
    assert_eq!(profiles.len(), 7);
    for (owner, wanted) in owners {
        let dir = if owner == "nara" {
            root().join("src")
        } else {
            root().join("crates").join(owner).join("src")
        };
        let mut found = BTreeSet::new();
        extract_public_api_from_workspace(&dir, &wanted, &mut found);
        for name in wanted {
            assert!(found.contains(&name), "{owner}::{name}");
            if owner == "nara_ecs" {
                continue;
            } // World methods come from Bevy.
            for method in one(FindTopic::Prelude, &name)["methods"]
                .as_array()
                .unwrap()
            {
                let pair = format!("{name}::{}", method.as_str().unwrap());
                assert!(found.contains(&pair), "{owner}::{pair}");
            }
        }
    }
    let synthetic = "pub use a::{X as Y,n::{Z,self}}; pub struct A; pub enum B{} pub trait C{} pub type D=A; pub fn f(){} impl A{pub fn g(){} fn h(){}} pub(crate) struct Hidden;";
    assert_eq!(
        extract_public_rust_items(synthetic).unwrap(),
        ["A", "A::g", "B", "C", "D", "Y", "Z", "f", "n"]
    );
}

#[test]
fn capabilities_matrix_matches_classification_ssot() {
    let mut seen = BTreeSet::new();
    for item in items(FindTopic::Capabilities) {
        let suffix = string(&item, "suffix");
        assert!(seen.insert(suffix.to_owned()));
        let path = AssetSourcePath::new(format!("sample{suffix}")).unwrap();
        let rule = asset::classify_authoring_filename(path.as_str()).unwrap();
        assert_eq!(suffix, format!(".{}", rule.suffix()));
        assert_eq!(
            item["requires_cooked_importer"],
            asset::requires_cooked_importer(&path)
        );
        match rule {
            SuffixClassification::Importer {
                importer,
                primary_kind,
                ..
            } => {
                assert_eq!(item["supported"], true);
                assert_eq!(item["importer"], importer);
                assert_eq!(
                    asset::authoring_importer_primary_kind(importer),
                    primary_kind
                );
                assert_eq!(
                    item["primary_kind"],
                    json!(primary_kind.map(|v| format!("{v:?}")))
                );
                assert_eq!(
                    item["direct_source_kind"],
                    json!(asset::direct_source_kind(importer, &path).map(|v| format!("{v:?}")))
                );
            }
            SuffixClassification::RequiresExplicitMeta { .. } => {
                assert_eq!(item["requires_meta"], true);
                assert_eq!(item["supported"], false);
            }
            SuffixClassification::UnsupportedDiscovery { .. } => {
                assert_eq!(item["supported"], false);
                assert_eq!(item["requires_meta"], false);
            }
        }
    }
    let table = source("crates/nara_asset_core/src/classification.rs");
    let rules = table
        .split_once("suffix_table! {")
        .unwrap()
        .1
        .split_once("\n}")
        .unwrap()
        .0;
    let expected = rules
        .split('"')
        .skip(1)
        .step_by(2)
        .filter(|s| !s.starts_with("nara.") && !s.contains(' '))
        .map(|s| format!(".{s}"))
        .collect::<BTreeSet<_>>();
    assert_eq!(seen, expected);
    let gameplay = one(FindTopic::Capabilities, ".gameplay.ron");
    assert_eq!(
        gameplay["requires_feature"].as_str(),
        Some("nara_cook/gameplay")
    );
    assert_eq!(gameplay["delivery"], "import-only");
    assert_eq!(
        one(FindTopic::Capabilities, ".ktx2")["builtin_decoder"],
        false
    );
}

// Build the locked authoring graph separately from the project workflow tests,
// then link a real external binary to the exact artifacts Cargo reports.
// No generated manifest, lockfile update, nightly rustdoc or GPU is needed.
fn checked(command: &mut Command) -> Vec<u8> {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{command:?}\n{}\n{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    output.stdout
}

fn build_target() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && exe.starts_with(path))
        .or_else(|| {
            exe.ancestors()
                .find(|dir| dir.join("CACHEDIR.TAG").is_file())
                .map(Path::to_owned)
        })
        .expect("Cargo target directory")
}

fn consumer(dir: &Path, code: &str) {
    build_consumer(
        dir,
        code,
        &[
            "-p",
            "nara",
            "-p",
            "nara_cook",
            "--no-default-features",
            "--features",
            "nara/dev-2d,nara/dev-3d,nara_cook/2d,nara_cook/3d",
        ],
    );
}

fn build_consumer(dir: &Path, code: &str, packages: &[&str]) {
    let target = build_target();
    let lock = fs::File::create(target.join("contracts-consumer.lock")).unwrap();
    lock.lock().unwrap();
    let build = checked(
        Command::new(env!("CARGO"))
            .current_dir(root())
            .args(["build", "--locked", "--target-dir"])
            .arg(&target)
            .args(packages)
            .arg("--message-format=json-render-diagnostics"),
    );
    let mut libs = BTreeMap::new();
    let mut search = BTreeSet::new();
    for line in build.split(|b| *b == b'\n').filter(|line| !line.is_empty()) {
        let event: Value = serde_json::from_slice(line).unwrap();
        if let Some(files) = event["filenames"].as_array() {
            for path in files.iter().filter_map(Value::as_str) {
                search.insert(format!(
                    "-Ldependency={}",
                    Path::new(path).parent().unwrap().display()
                ));
            }
        }
        if let Some(paths) = event["linked_paths"].as_array() {
            for path in paths.iter().filter_map(Value::as_str) {
                search.insert(format!("-L{path}"));
            }
        }
        if let Some(name @ ("nara" | "nara_cook" | "fret_render" | "nara_pbr_shader")) =
            event["target"]["name"].as_str()
            && let Some(files) = event["filenames"].as_array()
            && let Some(path) = files
                .iter()
                .filter_map(Value::as_str)
                .find(|f| f.ends_with(".rlib"))
        {
            if name == "nara_pbr_shader" {
                if !packages.contains(&name) {
                    continue;
                }
                assert_eq!(event["features"], json!(["default"]));
            }
            libs.insert(name.to_owned(), PathBuf::from(path));
        }
    }
    let exe = dir.join(format!("consumer{}", std::env::consts::EXE_SUFFIX));
    fs::write(dir.join("consumer.rs"), code).unwrap();
    // Cargo can store each dependency in its own directory. A response file
    // avoids the Windows command length limit even for combined 2D/3D graphs.
    fs::write(
        dir.join("search.args"),
        search.into_iter().collect::<Vec<_>>().join("\n"),
    )
    .unwrap();
    let mut rustc = Command::new("rustc");
    rustc
        .current_dir(dir)
        .env("CARGO_MANIFEST_DIR", root().join("reference-game"))
        .env("CARGO_CRATE_NAME", "consumer")
        .args(["@search.args", "--edition=2024", "consumer.rs", "-o"])
        .arg(&exe);
    for (name, path) in libs {
        rustc
            .arg("--extern")
            .arg(format!("{name}={}", path.display()));
    }
    checked(&mut rustc);
    drop(lock);
    checked(Command::new(exe).current_dir(dir));
}

fn scratch() -> tempfile::TempDir {
    tempfile::tempdir_in(build_target()).unwrap()
}

fn blocks<'a>(guide: &'a str, lang: &str) -> Vec<&'a str> {
    guide
        .split("```")
        .skip(1)
        .step_by(2)
        .filter_map(|b| {
            let (tag, body) = b.split_once('\n')?;
            (tag == lang).then(|| body.trim())
        })
        .collect()
}

#[test]
fn shader_abi_scaffolds_and_beacon_doc_validate_both_inline_and_cook() {
    let guide = source("docs/guides/shaders-and-rendering.md");
    let wesl = blocks(&guide, "wesl");
    let ron = blocks(&guide, "ron");
    let rust = blocks(&guide, "rust");
    assert_eq!((wesl.len(), ron.len(), rust.len()), (2, 2, 6));
    let temp = scratch();
    let dir = temp.path();
    let assets = dir.join("assets");
    fs::create_dir(&assets).unwrap();
    let mut roots = Vec::new();
    let mut write = |file: &str, index: u8, data: &[u8], meta: Option<&str>| {
        let id = format!("0193a100-1111-7000-8000-{index:012}");
        let Some(SuffixClassification::Importer { importer, .. }) =
            asset::classify_authoring_filename(file)
        else {
            panic!("{file}")
        };
        let default = format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#);
        fs::write(assets.join(file), data).unwrap();
        fs::write(
            assets.join(format!("{file}.meta")),
            meta.unwrap_or(&default),
        )
        .unwrap();
        roots.push(format!("'{id}'"));
    };
    assert_eq!(items(FindTopic::ShaderAbi).len(), 6);
    for (role, id) in [("shader-graph", 13), ("vfx-graph", 14)] {
        let item = one(FindTopic::ShaderAbi, role);
        assert_eq!(item["role"], role);
        write(
            string(&item, "filename"),
            id,
            string(&item, "scaffold").as_bytes(),
            None,
        );
    }
    for (role, id) in [("2d", 5), ("3d", 6), ("post", 7), ("ui", 8)] {
        let item = one(FindTopic::ShaderAbi, role);
        assert_eq!(item["role"], role);
        let file = string(&item, "filename");
        let shader = string(&item, "scaffold");
        if role == "3d" {
            assert_eq!(shader, wesl[0]);
            assert_eq!(string(&item, "meta"), ron[1]);
        }
        if role == "2d" {
            write(
                "dissolve.mat2d.ron",
                9,
                string(&item, "material").as_bytes(),
                None,
            );
            write("guide.mat2d.ron", 10, ron[0].as_bytes(), None);
            write(
                "noise.png",
                3,
                &fs::read(root().join("reference-game/assets/power-cell.png")).unwrap(),
                None,
            );
        }
        write(file, id, shader.as_bytes(), item["meta"].as_str());
        let meta = item["meta"]
            .as_str()
            .map(|m| m.replace("000000000006", "000000000016"));
        write(
            &file.replace(".wesl", ".wgsl"),
            id + 10,
            shader.as_bytes(),
            meta.as_deref(),
        );
    }
    write("scan.post.wesl", 11, wesl[1].as_bytes(), None);
    let panel = format!(
        "@fret(1)\nexport component Panel() {{\n    {}\n}}",
        one(FindTopic::Fret, "@fret(1)")["material"]
            .as_str()
            .unwrap()
    );
    write("panel.fret", 12, panel.as_bytes(), None);
    fs::write(
        dir.join("nara.toml"),
        format!(
            "[project]\nname='Contracts'\nversion='0.1.0'\n[delivery]\nassets=[{}]\n",
            roots.join(",")
        ),
    )
    .unwrap();
    let mut code = rust[0].to_owned();
    for (index, block) in rust.iter().enumerate().skip(1) {
        let body = block
            .lines()
            .map(|l| l.strip_prefix("# ").unwrap_or(l))
            .collect::<Vec<_>>()
            .join("\n");
        code.push_str(&format!("\nmod guide_{index} {{\n{body}\n}}\n"));
    }
    for (index, block) in [rust[2], rust[5]].into_iter().enumerate() {
        let wgsl = block
            .split_once("r\"")
            .unwrap()
            .1
            .split_once('"')
            .unwrap()
            .0;
        fs::write(dir.join(format!("embedded{index}.wgsl")), wgsl).unwrap();
    }
    let tiers = &one(FindTopic::ShaderAbi, "3d")["tiers"];
    code.push_str("\nconst LIMITS: &[(MaterialLayoutTier,usize,usize,usize)] = &[\n");
    for tier in ["FullPbr", "LeanPbr", "UnlitCustom"] {
        let limits = &tiers[tier];
        code.push_str(&format!(
            "(MaterialLayoutTier::{tier},{},{},{}),\n",
            limits["group3_textures"], limits["group3_samplers"], limits["material_maps"]
        ));
    }
    code.push_str("];\n");
    code.push_str(SHADER_CONSUMER);
    consumer(dir, &code);
    // A separate build keeps Cargo feature unification with the authoring consumer
    // from hiding a dependency on reflection in the shipping motion path.
    build_consumer(
        dir,
        r#"
fn main() {
    let asset = nara_pbr_shader::Shader3dAsset::from_cooked(include_bytes!("wind.nm3s")).unwrap();
    let shader = asset.compiled();
    assert!(shader.hooks().vertex_displace);
    assert!(shader.previous_parameters_binding().is_none());
    for cloud in [false, true] {
        assert!(shader.gpu_source(cloud).contains("fn vertex_displace"));
    }
}
"#,
        &["-p", "nara_pbr_shader"],
    );
}

const SHADER_CONSUMER: &str = r##"
use nara::render2d::material::{Material2dAsset,Material2dGeneration};
use nara::render_core::shader::{parse_wgsl,validate_wgsl};
use nara::asset::{cooked::NpakArchive,fret::FretShaderAsset};
fn check_budgets() {
    use nara::pbr_shader::{compile_material_3d,ShaderCompileError};
    for &(tier,textures,samplers,maps) in LIMITS {
        assert_eq!(tier.material_texture_slots(),maps);
        for uses_scene_color in [false,true] {
            let opts=Material3dOptions{tier,uses_scene_color,..Default::default()};
            let scene=usize::from(uses_scene_color);
            for (extra_image,extra_sampler) in [(0,0),(1,0),(0,1)] {
                let mut hook=String::from("fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.shaded_color; }\n");
                for i in 0..textures-scene+extra_image {
                    hook.push_str(&format!("@group(3) @binding({}) var image_{i}: texture_2d<f32>;\n",4+i));
                }
                for i in 0..samplers-scene+extra_sampler {
                    hook.push_str(&format!("@group(3) @binding({}) var sampler_{i}: sampler;\n",32+i));
                }
                let compiled=compile_material_3d(&hook,None,opts);
                if extra_image+extra_sampler==0 {
                    let layout=compiled.unwrap();
                    assert_eq!(layout.view_resources().cloud_slot_occupied,tier==MaterialLayoutTier::LeanPbr);
                } else {
                    assert!(matches!(compiled,Err(ShaderCompileError::BindingBudget{max,count,..}) if count==max+1));
                }
            }
        }
    }
}
fn main() -> Result<(),Box<dyn std::error::Error>> {
    check_budgets();
    let sprite=include_str!("assets/dissolve.2d.wesl");
    for ron in [include_str!("assets/dissolve.mat2d.ron"),include_str!("assets/guide.mat2d.ron")] {
        let mat=Material2dAsset::from_ron(ron)?;
        Material2dGeneration::from_wesl(mat.declaration()?,WeslSource::new("dissolve.2d.wesl",sprite),|p,_|Err(p.into()))?;
        Material2dGeneration::from_shader_source(mat.declaration()?,sprite)?;
    }
    let source=include_str!("assets/beacon.3d.wesl");
    beacon(&mut World::new(),source)?;
    let opts=Material3dOptions{tier:MaterialLayoutTier::LeanPbr,vertex_bounds_padding:0.05,..Default::default()};
    let inline=compile_material_3d_wesl(WeslSource::new("beacon.3d.wesl",source),None,opts,|p,_|Err(p.into()))?;
    assert!(nara::pbr_shader::compile_material_3d(source,Some(&BeaconParams::parameter_layout()?),opts).is_err());
    PostProcessShaderAsset::from_wesl(WeslSource::new("rim.post.wesl",include_str!("assets/rim.post.wesl")))?;
    PostProcessShaderAsset::from_wesl(WeslSource::new("scan.post.wesl",include_str!("assets/scan.post.wesl")))?;
    PostProcessShaderAsset::from_wgsl(include_str!("embedded0.wgsl"))?;
    let compute=include_str!("embedded1.wgsl");
    validate_wgsl(&parse_wgsl(compute)?,compute)?;
    let quad=format!("{}\n{}",fret_render::QUAD_SHADER_PRELUDE,include_str!("assets/panel.ui.wgsl"));
    nara::ui::authoring::validate_fret_shader(&quad)?;
    let dir=std::env::current_dir()?;
    let report=nara_cook::delivery::cook_project(&dir,nara_cook::process::ProjectTrust::Untrusted,||false,|_|{})?;
    let archive=NpakArchive::open(report.archive)?;
    let read=|id:u8|archive.read(format!("0193a100-1111-7000-8000-{id:012}").parse().unwrap());
    std::fs::write("wind.nm3s",read(13)?)?;
    assert_eq!(&read(14)?[..4], b"NVFX");
    for id in [6,16]{
        let asset=Shader3dAsset::from_cooked(&read(id)?)?;
        assert_eq!(asset.compiled().options(),inline.options());
        assert_eq!(asset.compiled().parameter_layout(),inline.parameter_layout());
        ShaderMaterial3d::from_cooked_parameters(&asset,&BeaconParams{glow:0.8})?;
    }
    for id in [8,18]{
        let shader=FretShaderAsset::from_cooked(&read(id)?)?;
        nara::ui::authoring::validate_fret_shader(shader.wgsl())?;
    }
    for id in [7,11,17]{PostProcessShaderAsset::from_cooked(&read(id)?)?;}
    for id in [9,10]{Material2dAsset::from_cooked(&read(id)?)?.bind_cooked_shader(&read(5)?)?;}
    Ok(())
}
"##;

#[test]
fn fret_contract_and_cookbook_snippets_validate() {
    let fret = one(FindTopic::Fret, "@fret(1)");
    let snippet = string(&fret, "snippet");
    assert!(snippet.starts_with("@fret(1)"));
    let temp = scratch();
    fs::write(temp.path().join("hud.fret"), snippet).unwrap();
    let mut code = String::new();
    let recipes = items(FindTopic::Cookbook);
    assert_eq!(recipes.len(), 8);
    for (index, id) in [
        "minimal-2d",
        "minimal-3d",
        "shader-2d",
        "shader-3d",
        "post-process",
        "fret-hud",
        "fixed-physics-replay",
        "agent-loop",
    ]
    .iter()
    .enumerate()
    {
        let row = one(FindTopic::Cookbook, id);
        assert_eq!(row["id"], *id);
        string(&row, "title");
        if let Some(body) = row["rust"].as_str() {
            code.push_str(&format!("mod recipe_{index} {{\n{body}\n}}\n"));
        } else {
            assert!(row["steps"].as_array().unwrap().len() >= 2);
        }
        if *id == "fret-hud" {
            assert_eq!(row["files"]["hud.fret"], snippet);
        }
        if let Some(role) = id
            .strip_prefix("shader-")
            .or_else(|| (*id == "post-process").then_some("post"))
        {
            let abi = one(FindTopic::ShaderAbi, role);
            assert_eq!(row["files"][string(&abi, "filename")], abi["scaffold"]);
        }
    }
    // Compare against the producers, including Cook's dynamically prefixed codes.
    let emitters = [
        "nara_cook/src/check.rs",
        "nara_cook/src/check/identity.rs",
        "nara_cook/src/diagnostics/delivery.rs",
        "nara_cook/src/source.rs",
        "nara_cli/src/bin/nara/cli.rs",
        "nara_cli/src/bin/nara/session.rs",
        "nara_cli/src/bin/nara/check.rs",
        "nara_cli/src/bin/nara/tools.rs",
        "nara_project/src/workflow/asset.rs",
        "nara_project/src/workflow/operation.rs",
        "nara_project/src/workflow/session.rs",
        "nara_project/src/dev_session/probe.rs",
        "nara_project/src/dev_session/probe/animation.rs",
        "nara_project/src/dev_session/probe/audio.rs",
        "nara_project/src/dev_session/probe/gltf.rs",
        "nara_project/src/dev_session/probe/image.rs",
        "nara_project/src/dev_session/probe/mesh.rs",
        "nara_project/src/dev_session/probe/model.rs",
        "nara_project/src/dev_session/probe/plan.rs",
        "nara_project/src/dev_session/probe/report.rs",
        "nara_project/src/dev_session/probe/target.rs",
        "nara_project/src/dev_session/probe/worker.rs",
        "nara_project/src/workflow/mcp/control.rs",
        "nara_project/src/workflow/mcp/calls.rs",
        "nara_project/src/workflow/mcp/tools.rs",
        "nara_project/src/workflow/mcp/tools/delivery.rs",
        "nara_project/src/workflow/mcp/tools/inspect.rs",
        "nara_project/src/workflow/mcp/tools/verify.rs",
        "nara_project/src/workflow/verify.rs",
        "nara_project/src/workflow/verify/budget.rs",
    ]
    .map(|path| source(&format!("crates/{path}")));
    // Keep classification tables (failure_kind_with_policy and infrastructure_failure)
    // out of the producer set. Both would otherwise mask a deleted timeout emitter.
    let cook = source("crates/nara_cook/src/diagnostics.rs");
    let (_, conversions) = cook.split_once("impl From<&ProjectCheckError>").unwrap();
    let output = source("crates/nara_project/src/workflow/mcp/output.rs");
    let (_, constructors) = output.split_once("pub(super) fn report(").unwrap();
    let mcp = source("crates/nara_project/src/workflow/mcp.rs");
    let runtime = source("crates/nara_project/src/workflow/mcp/control/runtime.rs");
    for emitter in [&mcp, &runtime] {
        assert!(
            emitter.contains(r#""nara.mcp.timeout""#),
            "missing MCP timeout emitter"
        );
    }
    let mut codes = BTreeSet::new();
    for entry in all_explain_codes() {
        let code = &entry.code;
        let (family, suffix) = code.rsplit_once('.').unwrap();
        assert!(
            emitters
                .iter()
                .map(String::as_str)
                .chain([conversions, constructors, mcp.as_str(), runtime.as_str()])
                .any(|src| {
                    src.contains(&format!("\"{code}\""))
                        || (src.contains(&format!("\"{family}.{{code}}\""))
                            && src.contains(&format!("\"{suffix}\"")))
                        || (suffix == "*" && src.contains(&format!("\"{family}.{{}}\"")))
                }),
            "no producer for {code}"
        );
        assert!(codes.insert(code.clone()));
        let row = one(FindTopic::Explain, code);
        assert_eq!(row, json!(entry));
        assert_eq!(row, json!(explain_code(code).unwrap()));
        for key in ["title", "cause", "fix", "example", "doc_ref"] {
            string(&row, key);
        }
        assert!(root().join(&entry.doc_ref).is_file(), "{}", entry.doc_ref);
    }
    assert!(codes.len() >= 25);
    for family in [
        "assets", "manifest", "scene", "ui.fret", "delivery", "probe", "mcp", "cli", "verify",
        "build",
    ] {
        assert!(
            codes
                .iter()
                .any(|c| c.starts_with(&format!("nara.{family}.")))
        );
    }
    assert_eq!(
        explain_code("nara.ui.fret.E101").unwrap().code,
        "nara.ui.fret.E101"
    );
    assert!(explain_code("nara.ui.fret.").is_none());
    assert_eq!(
        one(FindTopic::Explain, "nara.ui.fret.E101")["code"],
        "nara.ui.fret.E101"
    );
    assert!(explain_code("nara.unknown").is_none());
    for topic in FindTopic::ALL {
        assert!(!items(topic).is_empty());
        for (query, limit) in [(None, 0), (Some("__absent__".to_owned()), 1)] {
            let row = query_catalog(&FindQuery {
                topic: Some(topic),
                query,
                limit: Some(limit),
            });
            assert_eq!(row["items"], json!([]));
        }
    }
    for symbol in items(FindTopic::Prelude) {
        code.push_str(&format!("use {} as _;\n", string(&symbol, "path")));
    }
    code.push_str(
        r#"fn main(){
        let bytes=nara::ui::compile_fretb(include_str!("hud.fret")).unwrap();
        assert!(!bytes.is_empty());
        nara::ui::UiDocument::from_fretb_with_bindings(&bytes,"Hud",nara::ui::FretHostBindings{
            externs:vec!["hud.pulses".into()],actions:vec!["hud.pulse".into()],..Default::default()
        }).unwrap();
    }"#,
    );
    consumer(temp.path(), &code);
}

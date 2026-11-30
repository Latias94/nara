use std::{fs, path::Path};

use nara_asset::{
    AssetSourcePath,
    cooked::{NpakArchive, NpakEntryKind},
};
use nara_render_2d::material::SpriteMaterialAsset;
use nara_render_core::shader::{validate_shader_wgsl, wesl_library_fingerprint};

use super::{
    DeliveryError, MATERIAL, ProjectTrust, SHADER, cook_project, default_importers, export_project,
    fixture,
};

const POST_SHADER: &str = "0193a100-1111-7000-8000-000000000007";
const SHARED_MODULE: &str = "0193a100-1111-7000-8000-000000000008";
const GAIN: &str = "fn gain() -> f32 { return 0.25; }";
const SPRITE: &str = r#"import package::shaders::tuning::gain;

@if(USE_LIBRARY)
fn effect_gain() -> f32 { return gain(); }
@else
fn effect_gain() -> f32 { return 1.0; }

fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {
    return sampled * tint * material_parameters.color * effect_gain();
}
"#;
const POST_PROCESS: &str = r#"import package::shaders::tuning::gain;

@vertex
fn vs_fullscreen(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
    let x = f32((index << 1u) & 2u);
    let y = f32(index & 2u);
    return vec4f(x * 2.0 - 1.0, y * 2.0 - 1.0, 0.0, 1.0);
}

@fragment
fn fs_fullscreen() -> @location(0) vec4f { return vec4f(gain(), 0.0, 0.0, 1.0); }
"#;

fn shader_fixture(project: &Path) {
    fixture(project);
    let root = project.join("assets");
    fs::create_dir(root.join("shaders")).unwrap();
    fs::create_dir(root.join("effects")).unwrap();
    fs::remove_file(root.join("effect.wgsl")).unwrap();
    fs::remove_file(root.join("effect.wgsl.meta")).unwrap();
    let write_shader = |name: &str, id, importer, settings, source| {
        fs::write(root.join(name), source).unwrap();
        fs::write(
            root.join(format!("{name}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: {settings})"#),
        )
        .unwrap();
    };
    write_shader(
        "effect.wesl",
        SHADER,
        "nara.shader-wesl",
        r#"(features: {"USE_LIBRARY": true})"#,
        SPRITE,
    );
    write_shader(
        "effects/filter.post.wesl",
        POST_SHADER,
        "nara.post-process-shader",
        "()",
        POST_PROCESS,
    );
    write_shader(
        "shaders/tuning.wesl",
        SHARED_MODULE,
        "nara.shader-wesl",
        "()",
        GAIN,
    );
    let manifest = project.join("nara.toml");
    let source = fs::read_to_string(&manifest).unwrap();
    fs::write(manifest, format!("{source}assets = ['{POST_SHADER}']\n")).unwrap();
}

fn read_shaders(bytes: Vec<u8>) -> [String; 2] {
    let archive = NpakArchive::from_bytes(bytes).unwrap();
    assert_eq!(archive.entries().len(), 5);
    assert!(archive.entry(SHARED_MODULE.parse().unwrap()).is_none());
    let [sprite, post] = [
        (SHADER, NpakEntryKind::Shader),
        (POST_SHADER, NpakEntryKind::PostProcessShader),
    ]
    .map(|(id, kind)| {
        String::from_utf8(archive.read_kind(id.parse().unwrap(), kind).unwrap()).unwrap()
    });
    for shader in [&sprite, &post] {
        assert!(!shader.contains("import "), "{shader}");
        assert!(!shader.contains("@if"), "{shader}");
    }
    let material = archive
        .read_kind(MATERIAL.parse().unwrap(), NpakEntryKind::Material)
        .unwrap();
    SpriteMaterialAsset::from_cooked(&material)
        .unwrap()
        .bind(&sprite)
        .unwrap();
    validate_shader_wgsl(&post).unwrap();
    [sprite, post]
}

#[test]
fn cook_does_not_pack_raw_wesl() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    shader_fixture(project);
    fs::write(
        project.join("assets/effects/filter.post.wesl.meta"),
        format!(r#"AssetMeta(id: "{POST_SHADER}", importer: "nara.raw", settings: ())"#),
    )
    .unwrap();

    let error = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap_err();
    assert!(matches!(error, DeliveryError::Asset { id, message, .. }
        if id == POST_SHADER.parse().unwrap() && message.contains("require a cooked importer")));
}

#[test]
fn cook_lowers_wesl_and_revalidates_companion_contents_and_sidecars() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    shader_fixture(project);
    let registry = default_importers().unwrap();
    let post_path = AssetSourcePath::new("assets/effects/filter.POST.WESL").unwrap();
    assert_eq!(
        registry.importer_for_path(&post_path),
        Some("nara.post-process-shader")
    );
    let version = format!("nara.wesl.wgsl.v1.{}", wesl_library_fingerprint());
    for id in ["nara.shader-wesl", "nara.post-process-shader"] {
        assert_eq!(registry.get(id).unwrap().version(), version);
    }
    assert_eq!(NpakEntryKind::PostProcessShader as u64, 15);

    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let first = cook();
    assert_eq!((first.cache_hits, first.cache_misses), (0, 5));
    let first_bytes = fs::read(&first.archive).unwrap();
    let [sprite, post] = read_shaders(first_bytes.clone());
    assert!(sprite.contains("0.25") && !sprite.contains("return 1.0;"));
    assert!(post.contains("0.25"));

    let warm = cook();
    assert_eq!((warm.cache_hits, warm.cache_misses), (5, 0));
    assert_eq!(fs::read(&warm.archive).unwrap(), first_bytes);

    let companion = project.join("assets/shaders/tuning.wesl");
    fs::write(&companion, GAIN.replace("0.25", "0.5")).unwrap();
    let edited = cook();
    assert_eq!((edited.cache_hits, edited.cache_misses), (3, 2));
    let edited_bytes = fs::read(&edited.archive).unwrap();
    for shader in read_shaders(edited_bytes.clone()) {
        assert!(shader.contains("0.5") && !shader.contains("0.25"));
    }

    let sidecar = companion.with_extension("wesl.meta");
    fs::write(
        &sidecar,
        format!("{}\n", fs::read_to_string(&sidecar).unwrap()),
    )
    .unwrap();
    let metadata_edit = cook();
    assert_eq!(
        (metadata_edit.cache_hits, metadata_edit.cache_misses),
        (3, 2)
    );
    assert_eq!(fs::read(&metadata_edit.archive).unwrap(), edited_bytes);

    let entry = project.join("assets/effect.wesl.meta");
    fs::write(
        &entry,
        fs::read_to_string(&entry).unwrap().replace("true", "false"),
    )
    .unwrap();
    let feature_edit = cook();
    assert_eq!((feature_edit.cache_hits, feature_edit.cache_misses), (4, 1));
    let [sprite, _] = read_shaders(fs::read(&feature_edit.archive).unwrap());
    assert!(sprite.contains("return 1.0;"));
}

#[test]
fn wesl_type_errors_keep_the_last_archive_and_abort_export_before_building() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    shader_fixture(project);
    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
    let report = cook().unwrap();
    let archive = fs::read(&report.archive).unwrap();

    let companion = project.join("assets/shaders/tuning.wesl");
    fs::write(&companion, "\nfn gain() -> f32 { return vec2f(0.5); }").unwrap();
    let error = cook().unwrap_err();
    assert!(
        matches!(&error, DeliveryError::Asset { id, message, .. }
        if *id == SHADER.parse().unwrap() && message.contains("shaders/tuning.wesl:2:")),
        "{error}"
    );
    assert_eq!(fs::read(&report.archive).unwrap(), archive);

    fs::write(companion, GAIN).unwrap();
    fs::write(
        project.join("Cargo.toml"),
        "[package]\nname = 'fixture'\nversion = '0.1.0'\nautobins = false\n",
    )
    .unwrap();
    fs::write(
        project.join("assets/effects/filter.post.wesl"),
        "@fragment fn filter() -> @location(0) vec4f { return 1.0; }",
    )
    .unwrap();
    let output = project.join("export");
    let error = export_project(
        project,
        &output,
        ProjectTrust::Trusted,
        || false,
        |_| {
            panic!("export built a game with an invalid shader");
        },
    )
    .unwrap_err();
    assert!(
        matches!(&error, DeliveryError::Asset { id, message, .. }
        if *id == POST_SHADER.parse().unwrap() && message.contains("effects/filter.post.wesl:1:")),
        "{error}"
    );
    assert!(!output.exists());
    assert_eq!(fs::read(&report.archive).unwrap(), archive);
}

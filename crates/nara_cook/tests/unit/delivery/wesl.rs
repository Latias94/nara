mod material_3d;

use std::{fs, path::Path, sync::Arc};

use nara_asset::{
    AssetProductRef, AssetScanMode, AssetSourcePath, ImportedBundle, POST_PROCESS_SHADER_IMPORTER,
    ProjectAssetDatabase, RuntimeAssetSource, SHADER_2D_IMPORTER, SHADER_3D_IMPORTER,
    SHADER_LIB_IMPORTER,
    cooked::{NpakArchive, NpakEntryKind},
    prepare_asset,
};
use nara_pbr_shader::{
    Material3dOptions, MaterialLayoutTier, PSO_MANIFEST, PSO_MANIFEST_COOKED, PsoAlphaMode,
    PsoManifest, PsoManifestEntry, PsoPassMask, Shader3dAsset, stock_shader_digest,
};
use nara_render_2d::material::Material2dAsset;
use nara_render_frame::shader::{
    PostProcessShaderAsset, PostProcessShaderLoader, wesl_library_fingerprint,
};

use super::{
    DeliveryError, ExportTarget, MATERIAL, ProjectTrust, SHADER, cook_project,
    cook_project_with_importers, default_importers, export_project_for_target, fixture,
};

const POST_SHADER: &str = "0193a100-1111-7000-8000-000000000007";
const SHARED_MODULE: &str = "0193a100-1111-7000-8000-000000000008";
const SHADER_3D: &str = "0193a100-1111-7000-8000-000000000009";
const GAIN: &str = "fn gain() -> f32 { return 0.25; }";
const LIGHTING_3D: &str = r#"
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return input.shaded_color;
}
"#;
const WESL_3D: &str = r#"import package::shaders::tuning::gain;
import nara::core::math::unit as safe_unit;

struct MaterialParameters { strength: f32, }
@group(3) @binding(0) var<uniform> material_parameters: MaterialParameters;

@if(USE_LIBRARY)
fn effect_gain() -> f32 { return gain(); }
@else
fn effect_gain() -> f32 { return 1.0; }

fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return safe_unit(input.shaded_color, vec3f(1.0)) * effect_gain() * material_parameters.strength;
}
"#;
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

@group(0) @binding(0) var scene: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;

@fragment
fn fs_main(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let uv = position.xy / vec2f(textureDimensions(scene));
    let color = textureSample(scene, linear_sampler, uv);
    return vec4f(color.rgb * gain(), color.a);
}
"#;

fn shader_fixture(project: &Path) {
    fixture(project);
    let root = project.join("assets");
    fs::create_dir(root.join("shaders")).unwrap();
    fs::create_dir(root.join("effects")).unwrap();
    fs::remove_file(root.join("effect.2d.wgsl")).unwrap();
    fs::remove_file(root.join("effect.2d.wgsl.meta")).unwrap();
    let write_shader = |name: &str, id, importer, settings, source| {
        fs::write(root.join(name), source).unwrap();
        fs::write(
            root.join(format!("{name}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: {settings})"#),
        )
        .unwrap();
    };
    write_shader(
        "effect.2d.wesl",
        SHADER,
        SHADER_2D_IMPORTER,
        r#"(features: {"USE_LIBRARY": true})"#,
        SPRITE,
    );
    write_shader(
        "effects/filter.post.wesl",
        POST_SHADER,
        POST_PROCESS_SHADER_IMPORTER,
        "()",
        POST_PROCESS,
    );
    write_shader(
        "shaders/tuning.wesl",
        SHARED_MODULE,
        SHADER_LIB_IMPORTER,
        "()",
        GAIN,
    );
    let manifest = project.join("nara.toml");
    let source = fs::read_to_string(&manifest).unwrap();
    fs::write(manifest, format!("{source}assets = ['{POST_SHADER}']\n")).unwrap();
}

fn read_shaders(bytes: Vec<u8>) -> [String; 2] {
    let archive = NpakArchive::from_bytes(bytes).unwrap();
    assert_eq!(archive.entries().len(), 6);
    assert!(archive.entry(SHARED_MODULE.parse().unwrap()).is_none());
    let shader = archive
        .read_kind(SHADER.parse().unwrap(), NpakEntryKind::Shader2d)
        .unwrap();
    assert!(
        std::str::from_utf8(&shader)
            .unwrap()
            .contains("material_fragment")
    );
    let material = archive
        .read_kind(MATERIAL.parse().unwrap(), NpakEntryKind::Material2d)
        .unwrap();
    let binding = Material2dAsset::from_cooked(&material)
        .unwrap()
        .bind_cooked_shader(&shader)
        .unwrap();
    let sprite = binding.generation().shader().user_source().to_owned();
    let cooked_post = archive
        .read_kind(
            POST_SHADER.parse().unwrap(),
            NpakEntryKind::PostProcessShader,
        )
        .unwrap();
    assert!(cooked_post.starts_with(b"NPPS"));
    let post = PostProcessShaderAsset::from_cooked(&cooked_post)
        .unwrap()
        .wgsl()
        .to_owned();
    for shader in [&sprite, &post] {
        assert!(!shader.contains("import "), "{shader}");
        assert!(!shader.contains("@if"), "{shader}");
    }
    let source = RuntimeAssetSource::from_npak_archive(Arc::new(archive));
    let loaded = prepare_asset(
        &source,
        POST_SHADER.parse().unwrap(),
        &PostProcessShaderLoader,
    )
    .unwrap();
    assert_eq!(loaded.value().wgsl(), post);
    [sprite, post]
}

fn write_asset(assets: &Path, name: &str, id: &str, importer: &str, settings: &str, source: &str) {
    fs::write(assets.join(name), source).unwrap();
    fs::write(
        assets.join(format!("{name}.meta")),
        format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: {settings})"#),
    )
    .unwrap();
}

fn declare_assets(project: &Path, ids: &[&str]) {
    fs::write(
        project.join("nara.toml"),
        format!(
            "[project]\nname = 'Material Cook'\nversion = '0.1.0'\n[delivery]\nassets = {ids:?}\n"
        ),
    )
    .unwrap();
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
fn cook_refuses_to_publish_a_shader_library_as_a_standalone_asset() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    shader_fixture(project);
    let manifest = project.join("nara.toml");
    let source = fs::read_to_string(&manifest).unwrap();
    fs::write(&manifest, source.replace(POST_SHADER, SHARED_MODULE)).unwrap();

    let error = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap_err();
    assert!(matches!(error, DeliveryError::Asset { id, message, .. }
        if id == SHARED_MODULE.parse().unwrap()
            && message == "shader library modules are compiled through entry shaders during Cook"));
}

#[test]
fn cook_discovers_and_validates_post_process_wgsl_as_an_entry_shader() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    fixture(project);
    let entry = AssetSourcePath::new("assets/filter.POST.WGSL").unwrap();
    let shader = POST_PROCESS.replace("import package::shaders::tuning::gain;", GAIN);
    fs::write(project.join(entry.as_str()), &shader).unwrap();
    let assets = AssetSourcePath::new("assets").unwrap();
    let database = ProjectAssetDatabase::scan_with_importers(
        project,
        &[assets],
        AssetScanMode::Discover,
        &default_importers().unwrap(),
    )
    .unwrap();
    let meta = database.record_for_path(&entry).unwrap().meta().unwrap();
    assert_eq!(meta.importer(), POST_PROCESS_SHADER_IMPORTER);
    let id = meta.id();
    let manifest = project.join("nara.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(&manifest, format!("{text}assets = ['{id}']\n")).unwrap();

    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
    let report = cook().unwrap();
    let archive = NpakArchive::from_bytes(fs::read(&report.archive).unwrap()).unwrap();
    let bytes = archive
        .read_kind(id, NpakEntryKind::PostProcessShader)
        .unwrap();
    assert!(bytes.starts_with(b"NPPS"));
    let asset = PostProcessShaderAsset::from_cooked(&bytes).unwrap();
    assert_eq!(asset.wgsl(), shader);

    let sidecar = project.join(entry.meta_path());
    fs::write(
        &sidecar,
        format!(r#"AssetMeta(id: "{id}", importer: "{POST_PROCESS_SHADER_IMPORTER}", settings: (features: {{"FLAG": true}}))"#),
    )
    .unwrap();
    assert!(matches!(cook(), Err(DeliveryError::Asset { id: rejected, .. }) if rejected == id));
    fs::write(&sidecar, meta.as_ron()).unwrap();

    for (source, expected) in [
        (&[0xff][..], "utf-8"),
        (
            b"@compute @workgroup_size(1) fn compute_only() {}",
            "invalid post-process shader ABI",
        ),
    ] {
        fs::write(project.join(entry.as_str()), source).unwrap();
        let error = cook().unwrap_err();
        assert!(
            matches!(&error, DeliveryError::Asset { id: rejected, message, .. }
            if *rejected == id && message.contains(expected)),
            "{error}"
        );
    }
}

#[test]
fn post_process_import_revalidates_uncalled_helpers_from_pre_uniformity_nic1_entries() {
    use nara_asset::{AssetMeta, ImportContext, ImporterRegistry, cook::ImportCache};

    let temp = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(temp.path()).unwrap();
    let mut source = POST_PROCESS.replace("import package::shaders::tuning::gain;", GAIN);
    source.push_str(
        "\nfn unused(value: f32) -> f32 {
        if dpdx(value) > 0.0 { return dpdy(value); }
        return value;
    }",
    );
    let mut previous = ImporterRegistry::default();
    previous
        .register_adapter(
            POST_PROCESS_SHADER_IMPORTER,
            format!("nara.post-process.wgsl.v1.{}", wesl_library_fingerprint()),
            |bytes, context| {
                Ok(ImportedBundle::primary_only(
                    context.source_id(),
                    NpakEntryKind::PostProcessShader,
                    bytes.to_vec(),
                    Vec::new(),
                ))
            },
        )
        .unwrap();
    let meta = AssetMeta::from_ron(format!(
        r#"AssetMeta(id: "{POST_SHADER}", importer: "{POST_PROCESS_SHADER_IMPORTER}", settings: ())"#
    ))
    .unwrap();
    let path = AssetSourcePath::new("filter.post.wgsl").unwrap();
    let context = ImportContext::new(&meta, "test").with_source_path(&path);
    for expected_hit in [false, true] {
        let (_, hit) = cache
            .get_or_import_bundle(&previous, source.as_bytes(), &context)
            .unwrap();
        assert_eq!(hit, expected_hit);
    }
    let current = default_importers().unwrap();
    let error = cache
        .get_or_import_bundle(&current, source.as_bytes(), &context)
        .unwrap_err();
    assert!(
        error.to_string().contains("dpdy requires uniform"),
        "{error}"
    );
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
        Some(POST_PROCESS_SHADER_IMPORTER)
    );
    assert_eq!(
        registry.get(SHADER_2D_IMPORTER).unwrap().version(),
        format!("nara.shader-2d.wgsl.v1.{}", wesl_library_fingerprint())
    );
    assert_eq!(
        registry
            .get(POST_PROCESS_SHADER_IMPORTER)
            .unwrap()
            .version(),
        format!(
            "nara.post-process.wgsl.v1.uniformity1.{}",
            wesl_library_fingerprint()
        )
    );
    assert_eq!(NpakEntryKind::PostProcessShader.to_wire(), 15);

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

    let entry = project.join("assets/effect.2d.wesl.meta");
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
fn standalone_sprite_hooks_require_valid_syntax_without_assuming_a_uniform_layout() {
    for extension in ["wgsl", "wesl"] {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path();
        fixture(project);
        let path = project.join(format!("assets/solo.2d.{extension}"));
        fs::write(
            path.with_extension(format!("{extension}.meta")),
            format!(
                r#"AssetMeta(id: "{POST_SHADER}", importer: "{SHADER_2D_IMPORTER}", settings: ())"#
            ),
        )
        .unwrap();
        let manifest = project.join("nara.toml");
        let text = fs::read_to_string(&manifest).unwrap();
        fs::write(manifest, format!("{text}assets = ['{POST_SHADER}']")).unwrap();
        let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
        let valid = super::VALID_SHADER
            .replace("material_parameters.color", "material_parameters.strength");
        fs::write(&path, &valid).unwrap();
        let report = cook().unwrap();
        let original = fs::read(&report.archive).unwrap();
        for invalid in [
            format!("{valid} fn broken( {{"),
            format!("enable f16; {valid}"),
            format!("/* fn material_fragment() {{}} */ {GAIN}"),
        ] {
            fs::write(&path, invalid).unwrap();
            let error = cook().unwrap_err();
            assert!(
                matches!(error.root_error(), DeliveryError::Asset { id, .. }
                if *id == POST_SHADER.parse().unwrap()),
                "{error}"
            );
            assert_eq!(fs::read(&report.archive).unwrap(), original);
        }
    }
}

#[test]
fn cook_rejects_sprite_shader_colliding_with_the_normal_coverage_entry_point() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    shader_fixture(project);
    fs::write(
        project.join("assets/effect.2d.wesl"),
        format!("{SPRITE}\nfn fs_coverage_main() {{}}\n"),
    )
    .unwrap();

    let error = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap_err();
    assert!(
        matches!(error.root_error(), DeliveryError::Asset { id, message, .. }
        if *id == SHADER.parse().unwrap() && message.contains("fs_coverage_main") && message.contains(MATERIAL)),
        "{error}"
    );
}

#[test]
fn cook_rejects_invalid_post_process_interfaces_from_wesl_and_custom_importers() {
    const COMPUTE: &str = "@compute @workgroup_size(1) fn compute_only() {}";
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    shader_fixture(project);
    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
    let report = cook().unwrap();
    let archive = fs::read(&report.archive).unwrap();

    fs::write(project.join("assets/effects/filter.post.wesl"), COMPUTE).unwrap();
    let error = cook().unwrap_err();
    assert!(
        matches!(&error, DeliveryError::Asset { id, message, .. }
        if *id == POST_SHADER.parse().unwrap() && message.contains("invalid post-process shader ABI")),
        "{error}"
    );

    let mut importers = default_importers().unwrap();
    importers
        .register_adapter("fixture.post-process", "1", |_, context| {
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                NpakEntryKind::PostProcessShader,
                COMPUTE.as_bytes().to_vec(),
                Vec::new(),
            ))
        })
        .unwrap();
    fs::write(
        project.join("assets/effects/filter.post.wesl.meta"),
        format!(
            r#"AssetMeta(id: "{POST_SHADER}", importer: "fixture.post-process", settings: ())"#
        ),
    )
    .unwrap();
    let error = cook_project_with_importers(
        project,
        ProjectTrust::Untrusted,
        importers,
        || false,
        |_| {},
    )
    .unwrap_err();
    assert!(
        matches!(&error, DeliveryError::Asset { id, message, .. }
        if *id == POST_SHADER.parse().unwrap() && message.contains("invalid post-process shader ABI")),
        "{error}"
    );
    assert_eq!(fs::read(report.archive).unwrap(), archive);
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
        matches!(error.root_error(), DeliveryError::Asset { id, message, .. }
        if *id == POST_SHADER.parse().unwrap() && message.contains("shaders/tuning.wesl:2:")),
        "{error}"
    );
    assert_eq!(fs::read(&report.archive).unwrap(), archive);

    fs::write(companion, GAIN).unwrap();
    fs::write(
        project.join("Cargo.toml"),
        "[workspace]\n[package]\nname = 'fixture'\nversion = '0.1.0'\nautobins = false\n",
    )
    .unwrap();
    fs::create_dir(project.join("src")).unwrap();
    fs::write(project.join("src/lib.rs"), "").unwrap();
    fs::write(
        project.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = 'fixture'\nversion = '0.1.0'\n",
    )
    .unwrap();
    fs::write(
        project.join("assets/effects/filter.post.wesl"),
        "@fragment fn filter() -> @location(0) vec4f { return 1.0; }",
    )
    .unwrap();
    let output = project.join("export");
    let error = export_project_for_target(
        project,
        &output,
        crate::delivery::ExportOptions {
            target: Some(ExportTarget::Host),
            ..Default::default()
        },
        ProjectTrust::Trusted,
        || false,
        |_| {},
    )
    .unwrap_err();
    assert!(
        matches!(error.root_error(), DeliveryError::Asset { id, message, .. }
        if *id == POST_SHADER.parse().unwrap() && message.contains("effects/filter.post.wesl:1:")),
        "{error}"
    );
    assert!(!output.exists());
    assert_eq!(fs::read(&report.archive).unwrap(), archive);
}

#[test]
fn cook_resolves_wgsl_and_case_preserved_shader_libs_and_rejects_ambiguous_pairs() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    shader_fixture(project);
    let root = project.join("assets");

    // Replace shaders/tuning.wesl with a bare .wgsl library module (nara.shader-lib).
    fs::rename(
        root.join("shaders/tuning.wesl"),
        root.join("shaders/tuning.wgsl"),
    )
    .unwrap();
    fs::rename(
        root.join("shaders/tuning.wesl.meta"),
        root.join("shaders/tuning.wgsl.meta"),
    )
    .unwrap();

    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let first = cook();
    assert_eq!((first.cache_hits, first.cache_misses), (0, 5));
    let [sprite, post] = read_shaders(fs::read(&first.archive).unwrap());
    assert!(sprite.contains("0.25") && post.contains("0.25"));

    let warm = cook();
    assert_eq!((warm.cache_hits, warm.cache_misses), (5, 0));

    // Edit the .wgsl companion and confirm cache invalidation + updated lowered WGSL.
    fs::write(
        root.join("shaders/tuning.wgsl"),
        GAIN.replace("0.25", "0.75"),
    )
    .unwrap();
    let edited = cook();
    assert_eq!((edited.cache_hits, edited.cache_misses), (3, 2));
    for shader in read_shaders(fs::read(&edited.archive).unwrap()) {
        assert!(shader.contains("0.75") && !shader.contains("0.25"));
    }

    // Syntax/type error inside .wgsl reports the actual shaders/tuning.wgsl display filename.
    fs::write(
        root.join("shaders/tuning.wgsl"),
        "\nfn gain() -> f32 { return vec2f(0.5); }",
    )
    .unwrap();
    let error = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap_err();
    assert!(
        matches!(error.root_error(), DeliveryError::Asset { id, message, .. }
            if *id == POST_SHADER.parse().unwrap() && message.contains("shaders/tuning.wgsl:2:")),
        "{error}"
    );
    fs::write(root.join("shaders/tuning.wgsl"), GAIN).unwrap();

    // Ambiguous companion pair (.wesl + .wgsl for the same module stem) fails deterministically.
    const SECOND_MODULE: &str = "0193a200-1111-7000-8000-000000000098";
    fs::write(root.join("shaders/tuning.wesl"), GAIN).unwrap();
    fs::write(
        root.join("shaders/tuning.wesl.meta"),
        format!(r#"AssetMeta(id: "{SECOND_MODULE}", importer: "nara.shader-lib", settings: ())"#),
    )
    .unwrap();
    let error = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap_err();
    assert!(
        matches!(error.root_error(), DeliveryError::Asset { message, .. }
            if message.contains("ambiguous module 'shaders/tuning'")
                && message.contains("shaders/tuning.wesl")
                && message.contains("shaders/tuning.wgsl")),
        "{error}"
    );

    // Uppercase .WESL single module resolves cleanly after removing the .wgsl sibling.
    fs::remove_file(root.join("shaders/tuning.wgsl")).unwrap();
    fs::remove_file(root.join("shaders/tuning.wgsl.meta")).unwrap();
    fs::rename(
        root.join("shaders/tuning.wesl"),
        root.join("shaders/tuning.WESL"),
    )
    .unwrap();
    fs::rename(
        root.join("shaders/tuning.wesl.meta"),
        root.join("shaders/tuning.WESL.meta"),
    )
    .unwrap();
    let upper = cook();
    let [sprite, post] = read_shaders(fs::read(&upper.archive).unwrap());
    assert!(sprite.contains("0.25") && post.contains("0.25"));
}

#[test]
fn warm_cook_reports_the_same_ambiguity_as_cold_cook_after_adding_a_shader_lib() {
    const SIBLING: &str = "0193a200-1111-7000-8000-000000000098";
    let warm = tempfile::tempdir().unwrap();
    let cold = tempfile::tempdir().unwrap();
    for project in [&warm, &cold] {
        shader_fixture(project.path());
    }
    let cook = |project: &Path| cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
    let report = cook(warm.path()).unwrap();
    let archive = fs::read(&report.archive).unwrap();
    assert_eq!(cook(warm.path()).unwrap().cache_hits, 5);

    for project in [&warm, &cold] {
        let shaders = project.path().join("assets/shaders");
        fs::write(shaders.join("tuning.wgsl"), GAIN).unwrap();
        fs::write(
            shaders.join("tuning.wgsl.meta"),
            format!(
                r#"AssetMeta(id: "{SIBLING}", importer: "{SHADER_LIB_IMPORTER}", settings: ())"#
            ),
        )
        .unwrap();
    }
    let diagnostic = |project: &Path| {
        let error = cook(project).unwrap_err();
        match error.root_error() {
            DeliveryError::Asset { id, message, .. } => (*id, message.clone()),
            error => panic!("expected a shader import error, got {error}"),
        }
    };
    let cold_error = diagnostic(cold.path());
    assert!(
        cold_error.1.contains(
            "ambiguous module 'shaders/tuning': matches shaders/tuning.wesl, shaders/tuning.wgsl"
        ),
        "{}",
        cold_error.1
    );
    assert_eq!(diagnostic(warm.path()), cold_error);
    assert_eq!(fs::read(report.archive).unwrap(), archive);
}

#[test]
fn default_importers_leave_ktx2_open_for_custom_decoders_and_report_clear_unsupported_error() {
    use nara_asset::{AssetImporter, ImportContext, ImportError};

    struct CustomKtx2Importer;
    impl AssetImporter for CustomKtx2Importer {
        fn id(&self) -> &str {
            "test.ktx2"
        }
        fn version(&self) -> &str {
            "1"
        }
        fn extensions(&self) -> &[&str] {
            &["ktx2"]
        }
        fn import(
            &self,
            _bytes: &[u8],
            _ctx: &ImportContext<'_>,
        ) -> Result<ImportedBundle, ImportError> {
            unreachable!("only testing registration and suffix routing")
        }
    }

    let mut importers = default_importers().unwrap();
    importers.register(CustomKtx2Importer).unwrap();
    assert_eq!(
        importers.importer_for_path(&AssetSourcePath::new("assets/albedo.ktx2").unwrap()),
        Some("test.ktx2")
    );

    let stock = default_importers().unwrap();
    let meta = nara_asset::AssetMeta::from_ron(
        r#"AssetMeta(id: "0193a200-1111-7000-8000-000000000097", importer: "nara.image", settings: ())"#,
    )
    .unwrap();
    let context = ImportContext::new(&meta, "test");
    let error = stock
        .import(b"\xabKTX 20\xbb\r\n\x1a\n\0\0\0\0", &context)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("KTX2 image decoding is not supported by the built-in raster importer"),
        "{error}"
    );
}

#[test]
fn shared_dissolve_hook_proves_each_layout_and_loads_only_linked_images() {
    use nara_asset::TextureRef;
    use nara_render_2d::material::{Material2dLoader, MaterialParameterValue};
    const OTHER: &str = "0193a100-1111-7000-8000-000000000011";
    const SECOND_IMAGE: &str = "0193a100-1111-7000-8000-000000000012";
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    shader_fixture(project);
    let assets = project.join("assets");
    declare_assets(project, &[MATERIAL, OTHER]);
    fs::write(assets.join("effect.2d.wesl"),r#"
fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {
    let noise_value = textureSample(noise, sprite_sampler, uv).r;
    let edge = smoothstep(material_parameters.progress, material_parameters.progress + 0.1, noise_value);
    return mix(material_parameters.edge_color, sampled * tint, edge);
}"#).unwrap();
    fs::copy(assets.join("pixel.png"), assets.join("noise.png")).unwrap();
    fs::write(
        assets.join("noise.png.meta"),
        format!(r#"(id: "{SECOND_IMAGE}", importer: "nara.image", settings: ())"#),
    )
    .unwrap();
    for (name, id, progress, image, extra) in [
        ("effect.mat2d.ron", MATERIAL, 0.45, super::PNG, ""),
        (
            "second.mat2d.ron",
            OTHER,
            0.8,
            SECOND_IMAGE,
            r#", "phase": U32(4)"#,
        ),
    ] {
        write_asset(
            &assets,
            name,
            id,
            "nara.material-2d",
            "()",
            &format!(
                r#"Material2d(shader: "{SHADER}", parameters: {{"progress": F32({progress}),"edge_color": Color((1.0,0.0,0.0,1.0)){extra}}},textures: {{"noise": "{image}"}})"#
            ),
        );
    }
    let preview = RuntimeAssetSource::from_project_dir_with_importers(
        project,
        "assets",
        crate::preview::project_preview_importers(
            &nara_reflect::ComponentSchemaCatalog::from_components(vec![]).unwrap(),
        )
        .unwrap(),
        "development",
    )
    .unwrap();
    let live = prepare_asset(&preview, MATERIAL.parse().unwrap(), &Material2dLoader).unwrap();
    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
    let report = cook().unwrap();
    let archive = NpakArchive::open(&report.archive).unwrap();
    assert_eq!(archive.entries().len(), 5);
    let source = RuntimeAssetSource::from_npak_archive(Arc::new(archive));
    let load = |id: &str| prepare_asset(&source, id.parse().unwrap(), &Material2dLoader).unwrap();
    let first = load(MATERIAL);
    let second = load(OTHER);
    let product = |id: &str| AssetProductRef::primary(id.parse().unwrap());
    for (material, image) in [(&first, super::PNG), (&second, SECOND_IMAGE)] {
        assert_eq!(material.dependencies().len(), 2);
        assert!(material.dependencies().contains(&product(SHADER)));
        assert!(material.dependencies().contains(&product(image)));
    }
    let mut a = first.value().0.clone();
    let b = &second.value().0;
    assert_eq!(a.uniform_bytes(), live.value().0.uniform_bytes());
    assert_eq!(a.textures(), live.value().0.textures());
    assert_ne!(
        a.generation().declaration().binding_digest(),
        b.generation().declaration().binding_digest()
    );
    assert_eq!(
        a.parameters()["progress"],
        MaterialParameterValue::F32(0.45)
    );
    assert_eq!(b.parameters()["progress"], MaterialParameterValue::F32(0.8));
    let texture = |id: &str| TextureRef::product(AssetProductRef::primary(id.parse().unwrap()));
    assert_eq!(a.get_texture("noise"), Some(&texture(super::PNG)));
    assert_eq!(b.get_texture("noise"), Some(&texture(SECOND_IMAGE)));
    assert!(a.set_texture("noise", texture(SECOND_IMAGE)).unwrap());
    assert_eq!(a.get_texture("noise"), b.get_texture("noise"));
    assert_ne!(a.get_texture("noise"), first.value().0.get_texture("noise"));
    drop(source);
    // A cached descriptor must be re-proved against a changed hook.
    fs::write(assets.join("effect.2d.wesl"), SPRITE).unwrap();
    assert!(cook().is_err());
}

#[test]
fn compute_delivery_embeds_reflection_and_tracks_feature_selected_companions() {
    use crate::delivery::product_validation;
    use nara_asset::COMPUTE_SHADER_IMPORTER;
    use nara_render_frame::shader::ComputeShaderAsset;

    let dir = tempfile::tempdir().unwrap();
    let project = dir.path();
    let assets = project.join("assets");
    fs::create_dir(&assets).unwrap();
    declare_assets(project, &[SHADER]);
    write_asset(
        &assets,
        "tuning.wesl",
        SHARED_MODULE,
        SHADER_LIB_IMPORTER,
        "()",
        GAIN,
    );
    write_asset(
        &assets,
        "scale.compute.wesl",
        SHADER,
        COMPUTE_SHADER_IMPORTER,
        r#"(features: {"USE_LIBRARY": true})"#,
        r"import package::tuning::gain;
        @group(1) @binding(2) var<storage,read_write> data: array<f32>;
        @if(USE_LIBRARY) fn factor() -> f32 { return gain(); }
        @else fn factor() -> f32 { return 1.0; }
        @compute @workgroup_size(8, 2) fn scale() { data[0] = factor(); }",
    );
    let kind = NpakEntryKind::ComputeShader;
    assert_eq!(kind.to_wire(), 40);
    assert!(crate::check::is_shader_importer(COMPUTE_SHADER_IMPORTER));
    let id = SHADER.parse().unwrap();
    let cook = || {
        let report = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
        let archive = NpakArchive::from_bytes(fs::read(report.archive).unwrap()).unwrap();
        assert!(archive.entry(SHARED_MODULE.parse().unwrap()).is_none());
        let bytes = archive.read_kind(id, kind).unwrap();
        assert!(bytes.starts_with(b"NCSP"));
        let reference = AssetProductRef::primary(id);
        let (_, refs) = product_validation::decode(reference, kind, &bytes, &[]).unwrap();
        assert!(refs.all().next().is_none());
        let shader = ComputeShaderAsset::from_cooked(&bytes).unwrap();
        assert!(
            product_validation::decode(reference, kind, shader.wgsl().as_bytes(), &[]).is_err()
        );
        assert_eq!(shader.primary_entry().entry_point, "scale");
        assert_eq!(shader.primary_entry().workgroup_size, [8, 2, 1]);
        assert_eq!(shader.primary_entry().bindings[0].group, 1);
        shader
    };
    let first = cook();
    assert!(first.wgsl().contains("0.25"));
    assert_eq!(first.content_hash(), cook().content_hash());
    fs::write(assets.join("tuning.wesl"), GAIN.replace("0.25", "0.75")).unwrap();
    let changed = cook();
    assert_ne!(first.content_hash(), changed.content_hash());
    assert!(changed.wgsl().contains("0.75"));
}

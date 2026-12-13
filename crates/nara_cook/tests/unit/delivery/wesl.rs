use std::{fs, path::Path, sync::Arc};

use nara_asset::{
    AssetProductRef, AssetScanMode, AssetSourcePath, ImportedBundle, POST_PROCESS_SHADER_IMPORTER,
    ProjectAssetDatabase, RuntimeAssetSource, SHADER_3D_IMPORTER, SHADER_LIB_IMPORTER,
    WESL_SHADER_IMPORTER,
    cooked::{NpakArchive, NpakEntryKind},
    prepare_asset,
};
use nara_pbr_shader::{
    Material3dOptions, Material3dShaderAsset, MaterialLayoutTier, PSO_MANIFEST,
    PSO_MANIFEST_COOKED, PsoAlphaMode, PsoManifest, PsoManifestEntry, PsoPassMask,
    stock_shader_digest,
};
use nara_render_2d::material::SpriteMaterialAsset;
use nara_render_core::shader::{PostProcessShaderLoader, wesl_library_fingerprint};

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
        WESL_SHADER_IMPORTER,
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
fn cook_imports_3d_wgsl_and_wesl_and_invalidates_settings_and_helpers() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let assets = project.join("assets");
    fs::create_dir_all(assets.join("shaders")).unwrap();
    let raw = AssetSourcePath::new("assets/simple.3d.WGSL").unwrap();
    fs::write(project.join(raw.as_str()), LIGHTING_3D).unwrap();
    write_asset(
        &assets,
        "shaders/tuning.wesl",
        SHARED_MODULE,
        SHADER_LIB_IMPORTER,
        "()",
        GAIN,
    );
    let settings = r#"(features: {"USE_LIBRARY": true}, tier: LeanPbr, vertex_bounds_padding: 0.25, uses_scene_color: true)"#;
    write_asset(
        &assets,
        "effect.3d.wesl",
        SHADER_3D,
        SHADER_3D_IMPORTER,
        settings,
        WESL_3D,
    );
    let importers = default_importers().unwrap();
    let version = importers.get(SHADER_3D_IMPORTER).unwrap().version();
    let (library, bases) = version
        .strip_prefix("nara.material3d.nm3s.v1.abi1.uniformity1.")
        .unwrap()
        .split_once('.')
        .unwrap();
    assert_eq!((library.len(), bases.len()), (64, 64));
    assert_eq!(NpakEntryKind::Material3dShader.to_wire(), 22);
    let database = ProjectAssetDatabase::scan_with_importers(
        project,
        &[AssetSourcePath::new("assets").unwrap()],
        AssetScanMode::Discover,
        &importers,
    )
    .unwrap();
    let meta = database.record_for_path(&raw).unwrap().meta().unwrap();
    assert_eq!(meta.importer(), SHADER_3D_IMPORTER);
    let raw_id = meta.id();
    let wesl_id = SHADER_3D.parse().unwrap();
    declare_assets(project, &[SHADER_3D, &raw_id.to_string()]);

    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let first = cook();
    assert_eq!((first.cache_hits, first.cache_misses), (0, 2));
    let first_bytes = fs::read(&first.archive).unwrap();
    let archive = NpakArchive::from_bytes(first_bytes.clone()).unwrap();
    assert!(archive.entry(SHARED_MODULE.parse().unwrap()).is_none());
    let decoded = |archive: &NpakArchive, id| {
        let bytes = archive
            .read_kind(id, NpakEntryKind::Material3dShader)
            .unwrap();
        assert_eq!(&bytes[..12], b"NM3S\x01\0\0\0\x01\0\0\0");
        let mut unsupported_abi = bytes.clone();
        unsupported_abi[8] = 2;
        assert!(Material3dShaderAsset::from_cooked(&unsupported_abi).is_err());
        Material3dShaderAsset::from_cooked(&bytes).unwrap()
    };
    assert_eq!(
        decoded(&archive, raw_id).compiled().options(),
        Material3dOptions::default()
    );
    let shader = decoded(&archive, wesl_id);
    let compiled = shader.compiled();
    assert_eq!(
        compiled.options(),
        Material3dOptions {
            tier: MaterialLayoutTier::LeanPbr,
            vertex_bounds_padding: 0.25,
            uses_scene_color: true,
        }
    );
    assert!(compiled.hooks().lighting_custom);
    let parameters = compiled.parameter_layout().unwrap();
    assert_eq!(parameters.fields()[0].name(), "strength");
    assert_eq!(parameters.fields()[0].offset(), 0);
    assert!(!compiled.source().contains("import "));
    assert!(compiled.source().contains("return 0.25;"));
    let warm = cook();
    assert_eq!((warm.cache_hits, warm.cache_misses), (2, 0));
    assert_eq!(fs::read(&warm.archive).unwrap(), first_bytes);
    let first_digest = compiled.digest();
    let helper = assets.join("shaders/tuning.wesl");
    fs::write(&helper, GAIN.replace("0.25", "0.75")).unwrap();
    let edited = cook();
    assert_eq!((edited.cache_hits, edited.cache_misses), (1, 1));
    let archive = NpakArchive::open(&edited.archive).unwrap();
    let shader = decoded(&archive, wesl_id);
    assert_ne!(shader.compiled().digest(), first_digest);
    assert!(shader.compiled().source().contains("return 0.75;"));
    drop(archive);

    let sidecar = assets.join("effect.3d.wesl.meta");
    let sidecar_text = fs::read_to_string(&sidecar).unwrap();
    let mut settings = sidecar_text.clone();
    let mut previous = shader.compiled().digest();
    for (before, after, options, use_library) in [
        (
            "0.25",
            "0.5",
            Material3dOptions {
                tier: MaterialLayoutTier::LeanPbr,
                vertex_bounds_padding: 0.5,
                uses_scene_color: true,
            },
            true,
        ),
        (
            "LeanPbr",
            "UnlitCustom",
            Material3dOptions {
                tier: MaterialLayoutTier::UnlitCustom,
                vertex_bounds_padding: 0.5,
                uses_scene_color: true,
            },
            true,
        ),
        (
            "uses_scene_color: true",
            "uses_scene_color: false",
            Material3dOptions {
                tier: MaterialLayoutTier::UnlitCustom,
                vertex_bounds_padding: 0.5,
                uses_scene_color: false,
            },
            true,
        ),
        (
            "\"USE_LIBRARY\": true",
            "\"USE_LIBRARY\": false",
            Material3dOptions {
                tier: MaterialLayoutTier::UnlitCustom,
                vertex_bounds_padding: 0.5,
                uses_scene_color: false,
            },
            false,
        ),
    ] {
        assert!(settings.contains(before));
        settings = settings.replace(before, after);
        fs::write(&sidecar, &settings).unwrap();
        let settings_edit = cook();
        assert_eq!(
            (settings_edit.cache_hits, settings_edit.cache_misses),
            (1, 1),
            "{after}"
        );
        let archive = NpakArchive::open(&settings_edit.archive).unwrap();
        let shader = decoded(&archive, wesl_id);
        let compiled = shader.compiled();
        assert_eq!(compiled.options(), options);
        assert_eq!(compiled.source().contains("return 0.75;"), use_library);
        assert_ne!(compiled.digest(), previous);
        previous = compiled.digest();
    }

    fs::write(
        &sidecar,
        sidecar_text.replace("uses_scene_color", "use_scene_color"),
    )
    .unwrap();
    let error = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap_err();
    assert!(matches!(error, DeliveryError::Asset { id, message, .. }
        if id == wesl_id && message.contains("use_scene_color")));
}

#[test]
fn cook_rejects_3d_uniformity_errors_and_corrupt_products_before_publication() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let assets = project.join("assets");
    fs::create_dir(&assets).unwrap();
    declare_assets(project, &[SHADER_3D]);
    let name = "effect.3d.wesl";
    write_asset(
        &assets,
        name,
        SHADER_3D,
        SHADER_3D_IMPORTER,
        "()",
        LIGHTING_3D,
    );
    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
    let report = cook().unwrap();
    let manifest = report.segmented.as_ref().unwrap().manifest.clone();
    let files = [
        report.archive,
        manifest,
        report.pso_manifest.clone().unwrap(),
        report.pso_manifest_cooked.clone().unwrap(),
    ];
    let published = files.each_ref().map(|path| fs::read(path).unwrap());

    let divergent = LIGHTING_3D.replace(
        "return input.shaded_color;",
        "if input.uv0.x > 0.5 { return vec3f(dpdx(input.uv0.x)); }\nreturn input.shaded_color;",
    );
    fs::write(assets.join(name), divergent).unwrap();
    let error = cook().unwrap_err();
    assert!(
        matches!(&error, DeliveryError::Asset { id, message, .. }
        if *id == SHADER_3D.parse().unwrap() && message.contains("dpdx") && message.contains("uniform")),
        "{error}"
    );

    let archive = NpakArchive::from_bytes(published[0].clone()).unwrap();
    let mut invalid = archive
        .read_kind(SHADER_3D.parse().unwrap(), NpakEntryKind::Material3dShader)
        .unwrap();
    *invalid.last_mut().unwrap() ^= 1;
    let mut importers = default_importers().unwrap();
    importers
        .register_adapter("fixture.corrupt_nm3s", "1", move |_, context| {
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                NpakEntryKind::Material3dShader,
                invalid.clone(),
                Vec::new(),
            ))
        })
        .unwrap();
    write_asset(
        &assets,
        name,
        SHADER_3D,
        "fixture.corrupt_nm3s",
        "()",
        LIGHTING_3D,
    );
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
        if *id == SHADER_3D.parse().unwrap() && message.contains("NM3S BLAKE3 digest mismatch")),
        "{error}"
    );
    assert_eq!(files.map(|path| fs::read(path).unwrap()), published);
}

#[test]
fn cook_synthesizes_canonical_pso_manifests_from_model_draws_and_shader_products() {
    use nara_asset::{
        ImportedProduct,
        model::{
            AlphaMode, Indices, Material3dAsset, Material3dDescriptor, MeshAsset, MeshTopology,
            ModelAsset, ModelNode, ModelPrimitive,
        },
    };
    use nara_core::{Affine3A, Vec3};

    const MODEL: &str = "0193a100-1111-7000-8000-00000000000a";
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let assets = project.join("assets");
    fs::create_dir(&assets).unwrap();
    declare_assets(project, &[MODEL]);
    write_asset(
        &assets,
        "example.shape",
        MODEL,
        "fixture.pso_model",
        "()",
        "mesh model",
    );
    write_asset(
        &assets,
        "effect.3d.wgsl",
        SHADER_3D,
        SHADER_3D_IMPORTER,
        "(tier: LeanPbr, uses_scene_color: true)",
        LIGHTING_3D,
    );
    let shader_ref = AssetProductRef::primary(SHADER_3D.parse().unwrap());
    let mut importers = default_importers().unwrap();
    importers
        .register_adapter("fixture.pso_model", "1", move |_, context| {
            let triangle = context.named_subproduct("triangle")?;
            let line = context.named_subproduct("line")?;
            let mask = context.named_subproduct("mask")?;
            let blend = context.named_subproduct("blend")?;
            let model = ModelAsset::new(vec![ModelNode {
                id: "0193a100-1111-7000-8000-000000000070".parse().unwrap(),
                name: "Draws".into(),
                parent: None,
                local_transform: Affine3A::IDENTITY,
                primitives: [
                    (triangle, Some(mask)),
                    (line, Some(blend)),
                    (line, None),
                    (triangle, None),
                ]
                .into_iter()
                .map(|(mesh, material)| ModelPrimitive { mesh, material })
                .collect(),
                skin: None,
                morph_weights: None,
                camera: None,
                light: None,
            }])
            .unwrap();
            let mut products = Vec::new();
            for (reference, topology, indices) in [
                (triangle, MeshTopology::TriangleList, vec![0, 1, 2]),
                (line, MeshTopology::LineList, vec![0, 1]),
            ] {
                let mesh = MeshAsset::from_streams(
                    vec![Vec3::ZERO, Vec3::X, Vec3::Y],
                    Indices::U32(indices),
                    Default::default(),
                    topology,
                    Vec::new(),
                )
                .unwrap();
                products.push(ImportedProduct::new(
                    reference,
                    NpakEntryKind::Mesh,
                    mesh.encode_cooked().unwrap(),
                    Vec::new(),
                ));
            }
            for (reference, alpha_mode, double_sided, dependencies) in [
                (
                    mask,
                    AlphaMode::Mask { cutoff: 0.5 },
                    true,
                    vec![shader_ref],
                ),
                (
                    blend,
                    AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
                    false,
                    Vec::new(),
                ),
            ] {
                let material = Material3dAsset::new(Material3dDescriptor {
                    alpha_mode,
                    double_sided,
                    ..Default::default()
                })
                .unwrap();
                products.push(ImportedProduct::new(
                    reference,
                    NpakEntryKind::Material3d,
                    material.encode_cooked().unwrap(),
                    dependencies,
                ));
            }
            ImportedBundle::new(
                ImportedProduct::new(
                    AssetProductRef::primary(context.source_id()),
                    NpakEntryKind::Model,
                    model.encode_cooked().unwrap(),
                    vec![triangle, line, mask, blend],
                ),
                products,
            )
            .map_err(nara_asset::ImportError::adapter)
        })
        .unwrap();
    let cook = || {
        cook_project_with_importers(
            project,
            ProjectTrust::Untrusted,
            importers.clone(),
            || false,
            |_| {},
        )
        .unwrap()
    };
    let report = cook();
    let assets_manifest = &report.segmented.as_ref().unwrap().manifest;
    assert_eq!(
        report.pso_manifest.clone().unwrap(),
        assets_manifest.with_file_name(PSO_MANIFEST)
    );
    assert_eq!(
        report.pso_manifest_cooked.clone().unwrap(),
        assets_manifest.with_file_name(PSO_MANIFEST_COOKED)
    );
    let archive = NpakArchive::open(&report.archive).unwrap();
    let shader_bytes = archive
        .read_product_kind(shader_ref, NpakEntryKind::Material3dShader)
        .unwrap();
    let shader = Material3dShaderAsset::from_cooked(&shader_bytes).unwrap();
    drop(archive);

    let json = fs::read(report.pso_manifest.as_ref().unwrap()).unwrap();
    let binary = fs::read(report.pso_manifest_cooked.as_ref().unwrap()).unwrap();
    let manifest = super::super::assets::pso::decode_pso_manifest_json(&json).unwrap();
    assert_eq!(PsoManifest::from_cooked(&binary).unwrap(), manifest);
    let text = std::str::from_utf8(&json).unwrap();
    assert!(text.starts_with(r#"{"schema":"nara.pso-manifest.v1","version":1,"entries":["#));
    for (expected, invalid) in [
        ("nara.pso-manifest.v1", "other.pso-manifest.v1"),
        (r#""schema":"nara.pso-manifest.v1","#, ""),
        (r#""version":1"#, r#""version":2"#),
        (r#""version":1"#, r#""version":1,"unknown":true"#),
        (r#""custom_shader":null,"#, ""),
    ] {
        assert!(text.contains(expected), "{text}");
        let replaced = text.replacen(expected, invalid, 1);
        assert!(
            super::super::assets::pso::decode_pso_manifest_json(replaced.as_bytes()).is_err(),
            "{replaced}"
        );
    }
    assert!(
        super::super::assets::pso::decode_pso_manifest_json(br#"["nara.pso-manifest.v1",1,[]]"#)
            .is_err()
    );
    let color = PsoPassMask::MESH | PsoPassMask::OUTLINE | PsoPassMask::WIREFRAME;
    let stock = PsoManifestEntry {
        tier: MaterialLayoutTier::FullPbr,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: None,
        shader_digest: Some(stock_shader_digest(MaterialLayoutTier::FullPbr)),
        passes: color | PsoPassMask::DEPTH | PsoPassMask::SHADOW,
    };
    assert_eq!(
        manifest.entries(),
        &[
            stock,
            PsoManifestEntry {
                topology: MeshTopology::LineList,
                passes: color | PsoPassMask::DEPTH,
                ..stock
            },
            PsoManifestEntry {
                alpha: PsoAlphaMode::Mask,
                double_sided: true,
                ..stock
            },
            PsoManifestEntry {
                alpha: PsoAlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
                topology: MeshTopology::LineList,
                passes: color,
                ..stock
            },
            PsoManifestEntry {
                tier: MaterialLayoutTier::LeanPbr,
                alpha: PsoAlphaMode::Mask,
                topology: MeshTopology::TriangleList,
                double_sided: true,
                uses_scene_color: true,
                custom_shader: Some(shader_ref),
                shader_digest: Some(shader.compiled().digest()),
                passes: color | PsoPassMask::SHADOW,
            },
        ]
    );
    let warm = cook();
    assert_eq!((warm.cache_hits, warm.cache_misses), (2, 0));
    assert_eq!(fs::read(warm.pso_manifest.as_ref().unwrap()).unwrap(), json);
    assert_eq!(
        fs::read(warm.pso_manifest_cooked.as_ref().unwrap()).unwrap(),
        binary
    );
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
    assert_eq!(
        archive
            .read_kind(id, NpakEntryKind::PostProcessShader)
            .unwrap(),
        shader.as_bytes()
    );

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
        registry.get(WESL_SHADER_IMPORTER).unwrap().version(),
        format!("nara.wesl.wgsl.v1.{}", wesl_library_fingerprint())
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
        matches!(&error, DeliveryError::Asset { id, message, .. }
        if *id == SHADER.parse().unwrap() && message.contains("fs_coverage_main")),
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
            target: ExportTarget::Host,
            ..Default::default()
        },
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
        matches!(&error, DeliveryError::Asset { id, message, .. }
            if *id == SHADER.parse().unwrap() && message.contains("shaders/tuning.wgsl:2:")),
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
        matches!(&error, DeliveryError::Asset { message, .. }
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
    let diagnostic = |project: &Path| match cook(project).unwrap_err() {
        DeliveryError::Asset { id, message, .. } => (id, message),
        error => panic!("expected a shader import error, got {error}"),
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
            .contains("KTX2 image decoding is not supported by the built-in PNG importer"),
        "{error}"
    );
}

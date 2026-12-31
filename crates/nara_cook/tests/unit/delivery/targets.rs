use std::io::Cursor;

use nara_asset::{ImportedBundle, ImportedProduct};
use nara_reflect::{
    ComponentFieldId, ComponentFieldPath, ComponentFieldSchema, ComponentValueKind,
    ComponentValueShape,
};

use super::*;

#[test]
fn release_catalog_paths_include_the_target_even_with_equal_features() {
    let path = |target, features: &[&str]| schema_cache_path(target, "fixture", "game", features);
    let host = path(ExportTarget::Host, &["runtime", "schema"]);
    let web = path(ExportTarget::Web, &["runtime", "schema"]);
    assert_ne!(host, web);
    assert_eq!(
        web,
        path(ExportTarget::Web, &["schema", "runtime", "schema"])
    );
    assert_ne!(
        web,
        path(ExportTarget::Web, &["browser", "runtime", "schema"])
    );
}

#[test]
fn host_web_host_delivery_keeps_release_catalogs_and_cached_bundles_separate() {
    let directory = tempfile::tempdir().unwrap();
    let project = directory.path();
    fixture(project);
    fs::write(
        project.join("Cargo.toml"),
        r#"
        [package]
        name = "fixture"
        [[bin]]
        name = "game"
        required-features = ["runtime"]
        [[bin]]
        name = "nara_schema"
        required-features = ["schema", "runtime"]
    "#,
    )
    .unwrap();
    let manifest = nara_manifest::ProjectManifest::parse_toml(&format!(
        r#"
        [project]
        name = "Fixture"
        version = "0.1.0"
        [delivery]
        scenes = ["{ENTRY}"]
        assets = ["{UNUSED}"]
        features = ["desktop", "schema"]
        web_features = ["browser", "runtime"]
        [delivery.presets.mobile]
        target = "web"
        features = ["lite"]
        feature_tags = ["mobile", "gpu.astc"]
        texture_profile = "astc"
        audio_profile = "opus"
        max_segment_mib = 8
    "#
    ))
    .unwrap();
    let profile = manifest.delivery.as_ref().unwrap();
    fs::write(project.join("assets/entry.scene.ron"), format!(r#"
        Scene(version: 1, id: "{ENTRY}", entities: [(id: "{PREFAB}", name: "Marker", components: {{"fixture.Marker": ()}})])
    "#)).unwrap();
    fs::write(
        project.join("assets/unused.txt.meta"),
        format!(
            r#"
        AssetMeta(id: "{UNUSED}", importer: "fixture.target", settings: ())
    "#
        ),
    )
    .unwrap();
    let mut importers = default_importers().unwrap();
    importers
        .register_path_independent_adapter("fixture.target", "v1", |bytes, ctx| {
            let platform = ctx.named_subproduct("platform")?;
            ImportedBundle::new(
                ImportedProduct::new(
                    AssetProductRef::primary(ctx.source_id()),
                    NpakEntryKind::Raw,
                    bytes.to_vec(),
                    vec![platform],
                ),
                vec![ImportedProduct::new(
                    platform,
                    NpakEntryKind::Raw,
                    ctx.target().as_bytes().to_vec(),
                    Vec::new(),
                )],
            )
        })
        .unwrap();

    let host_catalog = marker_catalog(17);
    let web_catalog = marker_catalog(42);
    let host_cache = schema_cache_path(
        ExportTarget::Host,
        "fixture",
        "game",
        &["desktop", "runtime", "schema"],
    );
    let web_cache = schema_cache_path(
        ExportTarget::Web,
        "fixture",
        "game",
        &["browser", "runtime", "schema"],
    );
    let mobile_cache = schema_cache_path(
        ExportTarget::Web,
        "fixture",
        "game",
        &["lite", "runtime", "schema", "#tag:mobile", "#tag:gpu.astc"],
    );
    let mobile_catalog = marker_catalog(61);
    fs::create_dir_all(ProjectWorkspaceLayout::new(project).schema_dir()).unwrap();
    fs::write(
        project.join(mobile_cache),
        mobile_catalog.to_json_string().unwrap(),
    )
    .unwrap();
    for (path, catalog) in [(&host_cache, &host_catalog), (&web_cache, &web_catalog)] {
        fs::write(project.join(path), catalog.to_json_string().unwrap()).unwrap();
    }
    fs::write(
        project.join(SCHEMA_CACHE_PATH),
        host_catalog.to_json_string().unwrap(),
    )
    .unwrap();

    let run = |target,
               preset: Option<&str>,
               expected_catalog: &ComponentSchemaCatalog,
               expected_platform: &str,
               hits| {
        let plan = ExportPlan::resolve(profile, preset, Some(target)).unwrap();
        let trust = ProjectTrust::Untrusted;
        let mut emit = |_| panic!("cached delivery must not run Cargo");
        assert_eq!(
            load_schemas(
                project,
                &plan.profile.features,
                &plan.profile.feature_tags,
                target,
                &trust.into(),
                &mut || false,
                &mut emit
            )
            .unwrap(),
            *expected_catalog
        );
        let mut cooker = prepare(
            &crate::project::AuthoringSession::with_importers(
                project,
                manifest.clone(),
                importers.clone(),
            )
            .unwrap(),
            Some(&plan),
            trust.into(),
            &mut || false,
            &mut emit,
        )
        .unwrap();
        let roots = cooker.resolve_roots(profile, &mut || false).unwrap();
        let pack = cooker
            .build_pack(&roots.scenes, &roots.assets, &mut || false)
            .unwrap();
        let report = cooker.report(
            PathBuf::new(),
            nara_asset::image::TexturePackageKind::NpakArchive,
            blake3::hash(&[]),
            None,
            0,
            pack.len(),
        );
        assert_eq!(
            (report.assets, report.cache_hits, report.cache_misses),
            (3, hits, 2 - hits)
        );
        let mut archive = Cursor::new(Vec::new());
        pack.write(
            &mut archive,
            None,
            &[],
            crate::delivery::assets::ArchiveKind::Standalone,
        )
        .unwrap();
        let archive = NpakArchive::from_bytes(archive.into_inner()).unwrap();
        let product = AssetProductRef::named(UNUSED.parse().unwrap(), "platform").unwrap();
        assert_eq!(
            archive
                .read_product_kind(product, NpakEntryKind::Raw)
                .unwrap(),
            expected_platform.as_bytes()
        );
        archive
            .read_kind(ENTRY.parse().unwrap(), NpakEntryKind::Scene)
            .unwrap()
    };
    let host_platform = assets::host_platform();
    let first_host = run(ExportTarget::Host, None, &host_catalog, &host_platform, 0);
    let web = run(
        ExportTarget::Web,
        None,
        &web_catalog,
        "wasm32-unknown-unknown",
        0,
    );
    assert_ne!(web, first_host);
    assert_eq!(
        run(ExportTarget::Host, None, &host_catalog, &host_platform, 2),
        first_host
    );
    assert_eq!(
        run(
            ExportTarget::Web,
            None,
            &web_catalog,
            "wasm32-unknown-unknown",
            2
        ),
        web
    );

    let mobile_target = r#"wasm32-unknown-unknown#{"audio_profile":"opus","feature_tags":["gpu.astc","mobile"],"texture_profile":"astc"}"#;
    let mobile = run(
        ExportTarget::Web,
        Some("mobile"),
        &mobile_catalog,
        mobile_target,
        0,
    );
    assert_ne!(mobile, web);
    assert_eq!(
        run(
            ExportTarget::Web,
            Some("mobile"),
            &mobile_catalog,
            mobile_target,
            2
        ),
        mobile
    );
    fs::remove_file(project.join(web_cache)).unwrap();
    assert_eq!(
        load_schemas(
            project,
            profile.web_features.as_ref().unwrap(),
            &[],
            ExportTarget::Web,
            &ProjectTrust::Untrusted.into(),
            &mut || false,
            &mut |_| {}
        )
        .unwrap(),
        ComponentSchemaCatalog::default(),
    );
}

fn marker_catalog(value: u64) -> ComponentSchemaCatalog {
    ComponentSchemaCatalog::from_components([ComponentSchema::new(
        ComponentTypeId::new("fixture.Marker"),
        "Marker",
        ComponentSchemaVersion::ONE,
    )
    .with_capabilities(ComponentCapability::SCENE_AUTHORING)
    .with_postcard_codec()
    .with_fields([ComponentFieldSchema::required(
        ComponentFieldId::new("value"),
        "value",
        ComponentFieldPath::from_fields(["value"]),
        ComponentValueShape::scalar(ComponentValueKind::U64),
    )
    .with_default_value(ComponentValue::U64(value))])])
    .unwrap()
}

#[test]
fn preset_drives_texture_encoding_and_rejects_incompatible_audio() {
    use nara_asset::image::{ImageAsset, ImageFormat};
    let root = tempfile::tempdir().unwrap();
    let project = root.path();
    fixture(project);
    const CLIP: &str = "0193a100-1111-7000-8000-000000000007";
    fs::write(
        project.join("assets/cue.wav"),
        include_bytes!("../../fixtures/cue.wav"),
    )
    .unwrap();
    fs::write(
        project.join("assets/cue.wav.meta"),
        format!(r#"AssetMeta(id: "{CLIP}", importer: "nara.audio", settings: ())"#),
    )
    .unwrap();
    let make_pack = |texture, audio| {
        let manifest = ProjectManifest::parse_toml(&format!(
            r#"
            [project]
            name = "Profile"
            version = "1.0.0"
            [delivery]
            assets = ["{PNG}", "{CLIP}"]
            default_preset = "site"
            [delivery.presets.site]
            target = "web"
            texture_profile = "{texture}"
            audio_profile = "{audio}"
            max_segment_mib = 7
        "#
        ))
        .unwrap();
        let session = AuthoringSession::from_manifest(project, manifest).unwrap();
        let delivery = session.manifest().delivery.as_ref().unwrap();
        let plan = ExportPlan::resolve(delivery, None, None).unwrap();
        let mut cooker = prepare(
            &session,
            Some(&plan),
            ProjectTrust::Untrusted.into(),
            &mut || false,
            &mut |_| unreachable!(),
        )
        .unwrap();
        let roots = cooker.resolve_roots(delivery, &mut || false).unwrap();
        let pack = cooker.build_pack(&roots.scenes, &roots.assets, &mut || false)?;
        assert_eq!(pack.limits.max_pack_bytes, 7 << 20);
        let report = cooker.report(
            PathBuf::new(),
            nara_asset::image::TexturePackageKind::NpakArchive,
            blake3::hash(&[]),
            None,
            0,
            pack.len(),
        );
        assert_eq!(report.export_profile.as_ref(), Some(&plan.profile));
        let image = &pack.products[&AssetProductRef::primary(PNG.parse().unwrap())];
        Ok::<_, DeliveryError>(ImageAsset::from_cooked(&image.bytes).unwrap().format())
    };
    assert_eq!(make_pack("rgba8", "pcm").unwrap(), ImageFormat::Rgba8);
    assert_eq!(make_pack("bc7", "pcm").unwrap(), ImageFormat::Bc7);
    assert_eq!(
        make_pack("astc", "pcm").unwrap(),
        ImageFormat::Astc4x4UnormSrgb
    );
    assert_eq!(
        make_pack("etc2", "pcm").unwrap(),
        ImageFormat::Etc2Rgba8UnormSrgb
    );
    let error = make_pack("rgba8", "opus").unwrap_err();
    assert!(error.to_string().contains("audio profile opus"), "{error}");
}

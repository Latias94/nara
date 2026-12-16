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
    fs::create_dir(project.join(PROJECT_STATE)).unwrap();
    for (path, catalog) in [(&host_cache, &host_catalog), (&web_cache, &web_catalog)] {
        fs::write(project.join(path), catalog.to_json_string().unwrap()).unwrap();
    }
    fs::write(
        project.join(SCHEMA_CACHE_PATH),
        host_catalog.to_json_string().unwrap(),
    )
    .unwrap();

    let run = |target, expected_catalog: &ComponentSchemaCatalog, expected_platform: &str, hits| {
        let trust = ProjectTrust::Untrusted;
        let mut emit = |_| panic!("cached delivery must not run Cargo");
        assert_eq!(
            load_schemas(
                project,
                profile,
                target,
                trust.into(),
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
            target,
            trust.into(),
            &mut || false,
            &mut emit,
        )
        .unwrap();
        let roots = cooker.resolve_roots(profile, &mut || false).unwrap();
        let pack = cooker
            .build_pack(&roots.scenes, &roots.assets, &mut || false)
            .unwrap();
        let report = cooker.report(PathBuf::new(), None, 0, pack.len());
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
    let first_host = run(ExportTarget::Host, &host_catalog, &host_platform, 0);
    let web = run(ExportTarget::Web, &web_catalog, "wasm32-unknown-unknown", 0);
    assert_ne!(web, first_host);
    assert_eq!(
        run(ExportTarget::Host, &host_catalog, &host_platform, 2),
        first_host
    );
    assert_eq!(
        run(ExportTarget::Web, &web_catalog, "wasm32-unknown-unknown", 2),
        web
    );

    fs::remove_file(project.join(web_cache)).unwrap();
    assert_eq!(
        load_schemas(
            project,
            profile,
            ExportTarget::Web,
            ProjectTrust::Untrusted.into(),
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

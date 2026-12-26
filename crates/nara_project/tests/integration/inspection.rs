use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use nara_project::workflow::{
    SCHEMA_CACHE_PATH,
    inspect::{inspect_asset, inspect_project, inspect_scene},
};
use nara_reflect::{
    ComponentSchema, ComponentSchemaCatalog, ComponentSchemaVersion, ComponentTypeId,
};

const FIRST: &str = "f2ccaa32-1010-7000-8000-000000000001";
const SECOND: &str = "f2ccaa32-1010-7000-8000-000000000002";
const THIRD: &str = "f2ccaa32-1010-7000-8000-000000000003";

fn project(root: &Path) {
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(root.join("nara.toml"), format!(
        "[project]\nname = 'Inspection fixture'\nversion = '1.0.0'\n[editor]\nplay = 'snapshot'\n[delivery]\nscenes = ['{FIRST}']\nassets = ['{SECOND}']\nfeatures = ['desktop']\nweb_features = ['browser']\n"
    )).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = 'inspection-fixture'\nversion = '1.0.0'\ndefault-run = 'example'\n",
    )
    .unwrap();
}

fn asset(root: &Path, path: &str, id: &str, importer: &str, bytes: impl AsRef<[u8]>) {
    fs::write(root.join(path), bytes).unwrap();
    fs::write(
        root.join(format!("{path}.meta")),
        format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
    )
    .unwrap();
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn visit(root: &Path, dir: &Path, entries: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            let content = kind.is_file().then(|| fs::read(&path).unwrap());
            entries.insert(path.strip_prefix(root).unwrap().to_owned(), content);
            if kind.is_dir() && !kind.is_symlink() {
                visit(root, &path, entries);
            }
        }
    }
    let mut entries = BTreeMap::new();
    visit(root, root, &mut entries);
    entries
}

#[test]
fn metadata_inspection_skips_unavailable_external_importers() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    let path = root.join("nara.toml");
    fs::write(&path,
        "[project]\nname = 'Fixture'\nversion = '1.0.0'\n[plugins.external_importers]\ntools = [{tool_id = 'vendor.tool', executable = 'missing-helper', extensions = ['foo'], version = '1'}]\n"
    ).unwrap();
    let before = snapshot(root);
    let inspection = inspect_project(root).unwrap();
    assert!(inspection.ok, "{:?}", inspection.diagnostics);
    assert!(inspection.external_importers_skipped);
    assert_eq!(inspection.plugin_ids, ["external_importers"]);
    assert_eq!(snapshot(root), before);
}

#[test]
fn project_inspection_lists_plugin_ids_in_order() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    let path = root.join("nara.toml");
    let manifest = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        format!(
            "{manifest}\n[plugins.'vendor.tool']\n[plugins.'vendor.csharp']\nfeature = 'dotnet'\n"
        ),
    )
    .unwrap();
    let report = serde_json::to_value(inspect_project(root).unwrap()).unwrap();
    assert_eq!(
        report["plugin_ids"],
        serde_json::json!(["vendor.csharp", "vendor.tool"])
    );
    assert_eq!(report["delivery"]["web_features"][0], "browser");
}

#[test]
fn project_inspection_omits_unset_delivery_extension_paths() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    let report = serde_json::to_value(inspect_project(root).unwrap()).unwrap();
    assert!(report["delivery"].get("web_static_dir").is_none());
    assert!(report["delivery"].get("extra_files").is_none());
    assert!(report["delivery"].get("web_boot_module").is_none());
    assert_eq!(report["delivery"]["web_features"][0], "browser");

    let path = root.join("nara.toml");
    let manifest = fs::read_to_string(&path).unwrap();
    fs::write(
        &path,
        format!("{manifest}web_static_dir = 'public'\nweb_boot_module = 'scripts/start.js'\nextra_files = ['deploy/plugin.dll', 'deploy/data']\n"),
    )
    .unwrap();
    let report = serde_json::to_value(inspect_project(root).unwrap()).unwrap();
    assert_eq!(report["delivery"]["web_static_dir"], "public");
    assert_eq!(
        report["delivery"]["extra_files"],
        serde_json::json!(["deploy/plugin.dll", "deploy/data"])
    );
    assert_eq!(report["delivery"]["web_boot_module"], "./scripts/start.js");
}

#[test]
fn project_inspection_collects_asset_errors_without_changes() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    asset(root, "assets/good.bin", THIRD, "nara.raw", b"useful");
    asset(root, "assets/duplicate-a.bin", FIRST, "nara.raw", b"a");
    asset(root, "assets/duplicate-b.bin", FIRST, "nara.raw", b"b");
    asset(root, "assets/orphan.bin", SECOND, "nara.raw", b"orphan");
    fs::remove_file(root.join("assets/orphan.bin")).unwrap();
    for path in [
        "missing-a.bin",
        "missing-b.bin",
        "bad.bin",
        "large.bin",
        ".hidden",
    ] {
        fs::write(root.join("assets").join(path), []).unwrap();
    }
    fs::write(root.join("assets/bad.bin.meta"), "invalid RON").unwrap();
    fs::write(
        root.join("assets/large.bin.meta"),
        vec![b' '; 64 * 1024 + 1],
    )
    .unwrap();

    let before = snapshot(root);
    let report = inspect_project(root).unwrap();
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["ok"], false);
    assert_eq!(json["schema_version"], 1);
    assert_eq!(json["default_binary"], "example");
    assert_eq!(json["editor"]["play"], "snapshot");
    assert_eq!(json["delivery"]["scenes"][0], FIRST);
    assert_eq!(json["delivery"]["assets"][0], SECOND);
    assert_eq!(json["delivery"]["features"][0], "desktop");
    assert_eq!(json["delivery"]["web_features"][0], "browser");
    assert_eq!(json["schema_cache"]["path"], SCHEMA_CACHE_PATH);
    assert_eq!(json["schema_cache"]["available"], false);
    assert_eq!(report.assets.len(), 1);
    assert_eq!(report.assets[0].path, "assets/good.bin");
    assert_eq!(report.assets[0].byte_size, 6);
    let findings: Vec<_> = report
        .diagnostics
        .iter()
        .map(|diagnostic| {
            (
                diagnostic.code.as_str(),
                diagnostic.path.as_deref().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        findings,
        [
            ("nara.assets.orphan_sidecar", "assets/orphan.bin.meta"),
            ("nara.assets.invalid_sidecar", "assets/bad.bin.meta"),
            ("nara.assets.duplicate_asset_id", "assets/duplicate-b.bin"),
            ("nara.assets.invalid_sidecar", "assets/large.bin.meta"),
            ("nara.assets.missing_sidecar", "assets/missing-a.bin"),
            ("nara.assets.missing_sidecar", "assets/missing-b.bin"),
            ("nara.manifest.unknown_delivery_asset", "nara.toml"),
            ("nara.manifest.unknown_delivery_asset", "nara.toml"),
        ]
    );
    assert_eq!(report.diagnostics[1].line, Some(1));
    assert_eq!(
        json,
        serde_json::to_value(inspect_project(root).unwrap()).unwrap()
    );
    let duplicate = inspect_asset(root, FIRST).unwrap_err();
    assert_eq!(
        duplicate.diagnostics()[0].code,
        "nara.inspect.asset_not_found"
    );
    assert!(
        duplicate
            .diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.code == "nara.assets.duplicate_asset_id")
    );
    assert_eq!(snapshot(root), before);
    assert!(!root.join(".nara").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn case_collisions_and_links_do_not_enter_the_inventory() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    asset(root, "assets/Data.bin", FIRST, "nara.raw", b"first");
    asset(root, "assets/data.bin", SECOND, "nara.raw", b"second");
    std::os::unix::fs::symlink(root.join("nara.toml"), root.join("assets/link.bin")).unwrap();
    let before = snapshot(root);
    let report = inspect_project(root).unwrap();
    assert!(report.assets.is_empty());
    assert!(
        report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "nara.assets.case_collision")
    );
    assert!(
        report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "nara.assets.invalid_entry"
                && diagnostic.path.as_deref() == Some("assets/link.bin"))
    );
    assert_eq!(snapshot(root), before);
}

#[test]
fn cached_schemas_resolve_known_components_and_keep_unknown_records() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    asset(
        root,
        "assets/level.scene.ron",
        FIRST,
        "nara.scene",
        format!(
            r#"
Scene(version: 1, id: "{FIRST}", entities: [
    (id: "{THIRD}", name: "Child", parent: Some("{SECOND}"),
        components: {{"fixture.Opaque": (payload: "kept")}},
        component_versions: {{"fixture.Opaque": 3}}),
    (id: "{SECOND}", name: "Root", components: {{"fixture.Known": ()}}),
])"#
        ),
    );
    let cache = root.join(SCHEMA_CACHE_PATH);
    fs::create_dir_all(cache.parent().unwrap()).unwrap();
    let schema = ComponentSchema::new(
        ComponentTypeId::new("fixture.Known"),
        "Known",
        ComponentSchemaVersion::ONE,
    );
    let catalog = ComponentSchemaCatalog::from_components([schema]).unwrap();
    fs::write(cache, catalog.to_json_string().unwrap()).unwrap();

    let before = snapshot(root);
    let report = inspect_project(root).unwrap();
    assert!(report.schema_cache.available);
    assert_eq!(report.schema_cache.component_count, 1);
    let report = inspect_scene(root, "level.scene.ron").unwrap();
    assert!(report.diagnostics.is_empty());
    let [parent, child] = report.entities.as_slice() else {
        panic!("expected a parent and child");
    };
    assert_eq!(child.parent, Some(parent.id));
    assert_eq!(parent.components[0].type_id.as_str(), "fixture.Known");
    assert!(!parent.components[0].unknown);
    assert_eq!(child.components[0].type_id.as_str(), "fixture.Opaque");
    assert_eq!(child.components[0].schema_version, 3);
    assert!(child.components[0].unknown);
    assert_eq!(snapshot(root), before);
}

#[test]
fn scene_reports_missing_and_cyclic_prefabs() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    asset(
        root,
        "assets/level.scene.ron",
        FIRST,
        "nara.scene",
        format!(
            r#"
Scene(version: 1, id: "{FIRST}", entities: [(id: "{THIRD}", name: "Mount", prefab: "{SECOND}")])"#
        ),
    );
    let missing = inspect_scene(root, FIRST).unwrap();
    assert!(!missing.ok);
    assert_eq!(missing.prefab_expansion.expanded_entity_count, None);
    assert_eq!(missing.diagnostics[0].code, "nara.scene.missing_prefab");
    assert_eq!(missing.diagnostics[0].asset_id.unwrap().to_string(), SECOND);
    assert_eq!(
        missing.diagnostics[0].document_id,
        Some(missing.document_id)
    );

    asset(
        root,
        "assets/loop.prefab.ron",
        SECOND,
        "nara.prefab",
        format!(
            r#"
Prefab(version: 1, id: "{SECOND}", entities: [(id: "{THIRD}", name: "Loop", prefab: "{SECOND}")])"#
        ),
    );
    let before = snapshot(root);
    let cycle = inspect_scene(root, "assets/level.scene.ron").unwrap();
    assert_eq!(cycle.prefab_expansion.expanded_entity_count, None);
    assert_eq!(cycle.diagnostics[0].code, "nara.scene.prefab_cycle");
    assert_eq!(
        cycle.diagnostics[0].path.as_deref(),
        Some("assets/loop.prefab.ron")
    );
    assert_eq!(
        cycle.diagnostics[0].owner_path.as_deref(),
        Some("assets/level.scene.ron")
    );
    assert_eq!(snapshot(root), before);
}

fn reference_game(root: &Path, files: &[&str]) {
    let reference = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../reference-game-3d");
    fs::create_dir(root.join("assets")).unwrap();
    for path in ["Cargo.toml", "nara.toml"]
        .into_iter()
        .chain(files.iter().copied())
    {
        fs::copy(reference.join(path), root.join(path)).unwrap();
    }
}

#[test]
fn reference_scene_resolves_by_path_and_uuid_and_expands_the_work_light() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    reference_game(
        root,
        &[
            "assets/vault-lighting.scene.ron",
            "assets/vault-lighting.scene.ron.meta",
            "assets/work-light.prefab.ron",
            "assets/work-light.prefab.ron.meta",
        ],
    );
    let before = snapshot(root);
    let scene = inspect_scene(root, "assets/vault-lighting.scene.ron").unwrap();
    assert!(scene.diagnostics.is_empty());
    let payload = serde_json::to_vec(&scene).unwrap();
    for target in [
        "0193f300-657f-7000-8000-000000000101",
        "vault-lighting.scene.ron",
    ] {
        assert_eq!(
            serde_json::to_vec(&inspect_scene(root, target).unwrap()).unwrap(),
            payload
        );
    }
    let declared = &scene.declared_assets[0];
    assert_eq!(declared.alias, "work_light");
    assert_eq!(declared.hint, "work-light.prefab.ron");
    assert_eq!(
        declared.resolved_path.as_deref(),
        Some("assets/work-light.prefab.ron")
    );
    assert_eq!(scene.entities.len(), 6);
    assert!(
        scene
            .entities
            .windows(2)
            .all(|pair| pair[0].id < pair[1].id)
    );
    assert!(
        scene
            .entities
            .iter()
            .any(|entity| entity.name == "Relay work light" && entity.prefab == Some(declared.id))
    );
    assert_eq!(scene.prefab_expansion.expanded_entity_count, Some(6));
    let prefab = inspect_scene(root, &declared.id.to_string()).unwrap();
    assert_eq!(prefab.importer, "nara.prefab");
    assert_eq!(prefab.entities[0].name, "Work light");
    assert_eq!(snapshot(root), before);
}

#[test]
fn reference_robot_asset_reports_products_when_baozi_is_enabled() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    reference_game(
        root,
        &["assets/relay-robot.glb", "assets/relay-robot.glb.meta"],
    );
    let before = snapshot(root);
    let report = inspect_asset(root, "assets/relay-robot.glb").unwrap();
    assert_eq!(
        report.asset_id.to_string(),
        "0193f300-657f-7000-8000-000000000001"
    );
    assert_eq!(report.sidecar_path, "assets/relay-robot.glb.meta");
    assert_eq!(report.importer, "nara.baozi");
    assert_eq!(report.settings_ron, "()");
    #[cfg(feature = "baozi-importer")]
    {
        use nara_asset::NpakEntryKind;

        assert_eq!(report.products[0].kind, NpakEntryKind::Model);
        assert!(report.products[0].reference.is_primary());
        let model = report.model.as_ref().unwrap();
        assert!(
            model
                .nodes
                .iter()
                .any(|node| node.skin.is_some() && !node.primitives.is_empty())
        );
        assert!(model.nodes.iter().any(|node| node.parent.is_some()));
        let mut names: Vec<_> = model
            .animations
            .iter()
            .map(|animation| animation.name.as_deref().unwrap())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["Idle", "Jump", "Run"]);
        for animation in &model.animations {
            assert!(report.products[0].dependencies.contains(&animation.clip));
            assert!(
                report
                    .products
                    .iter()
                    .any(|product| product.reference == animation.clip
                        && product.kind == NpakEntryKind::PropertyAnimation)
            );
        }
        let by_uuid = inspect_asset(root, &report.asset_id.to_string()).unwrap();
        assert_eq!(
            serde_json::to_vec(&report).unwrap(),
            serde_json::to_vec(&by_uuid).unwrap()
        );
    }
    #[cfg(not(feature = "baozi-importer"))]
    {
        assert!(report.products.is_empty());
        assert!(report.model.is_none());
        assert_eq!(report.diagnostics[0].code, "nara.inspect.baozi_unavailable");
    }
    assert_eq!(snapshot(root), before);
}

#[cfg(feature = "baozi-importer")]
#[test]
fn gltf_duplicate_names_report_exact_material_and_node_identities() {
    use nara_asset::NpakEntryKind;
    use nara_project::workflow::diagnostics::DiagnosticSeverity;
    use serde_json::{Value, json};

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    project(root);
    let mut document: Value =
        serde_json::from_str(include_str!("../fixtures/baozi_extended/materials.gltf")).unwrap();
    for index in 0..2 {
        document["materials"][index]["name"] = json!("Duplicate material");
        document["nodes"][index]["name"] = json!("Duplicate node");
    }
    asset(
        root,
        "assets/duplicate.gltf",
        FIRST,
        "nara.baozi",
        serde_json::to_vec(&document).unwrap(),
    );
    asset(
        root,
        "assets/pixel.png",
        SECOND,
        "nara.image",
        include_bytes!("../fixtures/baozi_extended/pixel.png"),
    );

    let before = snapshot(root);
    let report = inspect_asset(root, "duplicate.gltf").unwrap();
    let model = report.model.as_ref().unwrap();
    for (code, count) in [
        ("nara.import.duplicate_material_name", 2),
        ("nara.import.duplicate_node_name", 2),
    ] {
        let warnings: Vec<_> = report
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code == code)
            .collect();
        assert_eq!(warnings.len(), count, "{code}");
        for warning in warnings {
            assert_eq!(warning.severity, DiagnosticSeverity::Warning);
            assert_eq!(warning.path.as_deref(), Some("assets/duplicate.gltf"));
            assert_eq!(warning.asset_id, Some(report.asset_id));
            if let Some(product) = warning.product_ref {
                assert!(
                    report
                        .products
                        .iter()
                        .any(|entry| entry.reference == product
                            && entry.kind == NpakEntryKind::Material3d)
                );
            } else {
                let node = warning.entity_id.unwrap();
                assert!(
                    model
                        .nodes
                        .iter()
                        .any(|entry| entry.id == node && entry.name == "Duplicate node")
                );
            }
        }
    }
    assert_eq!(snapshot(root), before);
    assert!(!root.join(".nara").exists());
}

#[test]
fn project_inspection_rejects_symlinked_manifest_and_schema_cache() {
    fn try_symlink_file(original: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        let result = std::os::unix::fs::symlink(original, link);
        #[cfg(windows)]
        let result = std::os::windows::fs::symlink_file(original, link);
        match result {
            Ok(()) => true,
            #[cfg(windows)]
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => false,
            Err(error) => panic!("failed to create test symlink: {error}"),
        }
    }

    let outside = tempfile::tempdir().unwrap();
    let external_manifest = outside.path().join("external.toml");
    fs::write(
        &external_manifest,
        "[project]\nname = 'Outside'\nversion = '1.0.0'\n",
    )
    .unwrap();
    let external_cache = outside.path().join("schema_cache.json");
    let catalog = ComponentSchemaCatalog::from_components([]).unwrap();
    fs::write(&external_cache, catalog.to_json_string().unwrap()).unwrap();

    // 1. Symlinked nara.toml must be rejected before reading external content.
    let dir1 = tempfile::tempdir().unwrap();
    let root1 = dir1.path();
    project(root1);
    fs::remove_file(root1.join("nara.toml")).unwrap();
    if !try_symlink_file(&external_manifest, &root1.join("nara.toml")) {
        return;
    }
    assert!(inspect_project(root1).is_err());

    // 2. Symlinked authoring schema cache must be rejected.
    let dir2 = tempfile::tempdir().unwrap();
    let root2 = dir2.path();
    project(root2);
    let cache = root2.join(SCHEMA_CACHE_PATH);
    fs::create_dir_all(cache.parent().unwrap()).unwrap();
    assert!(try_symlink_file(&external_cache, &cache));
    let report = inspect_project(root2).unwrap();
    assert!(
        report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == "nara.schema.cache_io"
                && diagnostic.path.as_deref() == Some(SCHEMA_CACHE_PATH)),
        "expected symlinked schema_cache.json diagnostic, got: {:?}",
        report.diagnostics
    );
}

#[cfg(feature = "delivery")]
#[test]
fn export_profile_inspection_reads_only_the_manifest() {
    use nara_project::workflow::{ExportTarget, resolve_export_profile};
    let root = tempfile::tempdir().unwrap();
    let text = "[project]\nname='Test'\nversion='1.0.0'\n[delivery]\ndefault_preset='fast'\n[delivery.presets.fast]\ntarget='host'\nfeatures=['fast']\naudio_profile='pcm'";
    fs::write(root.path().join("nara.toml"), text).unwrap();
    let expected = nara_manifest::ProjectManifest::parse_toml(text)
        .unwrap()
        .delivery
        .unwrap()
        .resolve_export_profile(Some("fast"), None)
        .unwrap();
    assert_eq!(
        resolve_export_profile(root.path(), None, Some(ExportTarget::Host)).unwrap(),
        expected
    );
    assert!(resolve_export_profile(root.path(), Some("absent"), None).is_err());
    assert!(!root.path().join(".nara").exists());
}

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use serde_json::Value;

#[cfg(feature = "delivery")]
use nara_cook::test_fixtures::fixture_target;

fn project(root: &Path, delivery: &str) {
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(
        root.join("nara.toml"),
        format!("[project]\nname = 'CLI fixture'\nversion = '0.1.0'\n{delivery}"),
    )
    .unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = 'cli-fixture'\nversion = '0.1.0'\n[workspace]\n",
    )
    .unwrap();
}

fn cli(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nara"));
    command
        .current_dir(root)
        .env("NARA_SHARED_CACHE_MODE", "off");
    command
}

fn payload(output: &Output, success: bool) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.success(), success, "{stdout}\n{stderr}");
    let report: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("{error}\nstdout: {stdout}\nstderr: {stderr}"));
    assert_eq!(report["schema_version"], 1);
    if let Some(code) = output.status.code() {
        let kind = match code {
            0 => Value::Null,
            1 => Value::from("domain"),
            2 => Value::from("usage"),
            3 => Value::from("tool"),
            _ => panic!("unexpected exit code {code}: {report}"),
        };
        assert_eq!(report["failure_kind"], kind, "{report}");
    }
    let diagnostics = report["diagnostics"]
        .as_array()
        .expect("structured diagnostics");
    assert_eq!(
        report["ok"],
        !diagnostics.iter().any(|entry| entry["severity"] == "error")
    );
    report
}

#[test]
fn inspect_and_check_keep_stdout_machine_readable() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    project(root, "");
    fs::write(root.join("assets/new.bin"), b"new asset").unwrap();

    let output = cli(root)
        .env("CARGO", root.join("no-cargo"))
        .args(["inspect", "project", "--json"])
        .output()
        .unwrap();
    let inspected = payload(&output, false);
    assert_eq!(
        inspected["diagnostics"][0]["code"],
        "nara.assets.missing_sidecar"
    );
    assert!(!root.join("assets/new.bin.meta").exists());
    assert!(!root.join(".nara").exists());

    let before = directory_contents(root);
    let output = cli(root).args(["check", "--json"]).output().unwrap();
    let checked = payload(&output, false);
    assert_eq!(checked["diagnostics"], inspected["diagnostics"]);
    assert!(
        checked["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("--fix")
    );
    assert_eq!(directory_contents(root), before);

    let output = cli(root)
        .args(["check", "--json", "--fix"])
        .output()
        .unwrap();
    let fixed = payload(&output, true);
    let created = &fixed["diagnostics"][0];
    assert_eq!(created["code"], "nara.assets.sidecar_created");
    assert_eq!(created["path"], "assets/new.bin.meta");
    let id = created["asset_id"].as_str().unwrap();
    assert!(
        fs::read_to_string(root.join("assets/new.bin.meta"))
            .unwrap()
            .contains(id)
    );
    assert!(root.join("assets/new.bin.meta").is_file());
    let layout = nara_core::ProjectWorkspaceLayout::new(root);
    assert!(!layout.cook_archive().exists());
    let tx_dir = layout.tx_dir();
    if tx_dir.is_dir() {
        assert_eq!(
            fs::read_dir(&tx_dir)
                .unwrap()
                .filter(|entry| {
                    entry.as_ref().is_ok_and(|entry| {
                        entry.file_name() != nara_core::ProjectWorkspaceLayout::TX_LOCK_FILE
                    })
                })
                .count(),
            0
        );
    }

    fs::write(root.join("assets/unclaimed.csv"), b"col\ncontent\n").unwrap();
    let output = cli(root)
        .args(["check", "--fix", "--json"])
        .output()
        .unwrap();
    let ambiguous = payload(&output, false);
    assert_eq!(
        ambiguous["diagnostics"][0]["code"],
        "nara.assets.ambiguous_importer"
    );
    assert!(!root.join("assets/unclaimed.csv.meta").exists());
    fs::remove_file(root.join("assets/unclaimed.csv")).unwrap();

    fs::write(root.join("nara.toml"), "broken manifest").unwrap();
    let output = cli(root).args(["check", "--json"]).output().unwrap();
    let failed = payload(&output, false);
    assert_eq!(failed["ok"], false);
    assert_eq!(failed["diagnostics"][0]["stage"], "manifest");
    assert_eq!(failed["diagnostics"][0]["line"], 1);
}

fn directory_contents(
    root: &Path,
) -> std::collections::BTreeMap<std::path::PathBuf, Option<(Vec<u8>, std::time::SystemTime)>> {
    let mut tree = std::collections::BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let contents = if entry.file_type().unwrap().is_dir() {
                pending.push(path.clone());
                None
            } else {
                Some((
                    fs::read(&path).unwrap(),
                    entry.metadata().unwrap().modified().unwrap(),
                ))
            };
            tree.insert(path.strip_prefix(root).unwrap().to_path_buf(), contents);
        }
    }
    tree
}

#[test]
fn verify_exit_codes_and_badges_distinguish_failures_from_tool_errors() {
    const SCENE: &str = "0193f300-657f-7000-8000-000000000101";
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    project(root, "");
    fs::write(
        root.join("assets/test.scene.ron"),
        format!(r#"Scene(version: 1, id: "{SCENE}", entities: [])"#),
    )
    .unwrap();
    fs::write(
        root.join("assets/test.scene.ron.meta"),
        format!(r#"AssetMeta(id: "{SCENE}", importer: "nara.scene", settings: ())"#),
    )
    .unwrap();
    let verify = |options: &[&str], code| {
        let output = cli(root)
            .env("CARGO", root.join("unavailable-cargo"))
            .args(["--project", ".", "--json"])
            .args(options)
            .output()
            .unwrap();
        let report = payload(&output, code == 0);
        assert_eq!(output.status.code(), Some(code), "{report}");
        report
    };
    let before = directory_contents(root);
    let checked = verify(&["check", "--scene", SCENE], 0);
    let digest = cli(root)
        .args([
            "inspect",
            "space",
            "--scene",
            "test.scene.ron",
            "--digest",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        checked["badges"]["verified_scene_rev"],
        payload(&digest, true)["scene_rev"]
    );
    assert!(checked["badges"]["verified_scene_rev"].is_string());
    for key in ["floating_count", "penetration_count", "navmesh_reachable"] {
        assert!(checked["badges"][key].is_null(), "{checked}");
    }
    verify(&["verify", "perf", "--max-assets", "1"], 0);
    let exceeded = verify(&["verify", "perf", "--max-assets", "0"], 1);
    assert!(
        exceeded["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| {
                entry["code"] == "nara.verify.budget_exceeded" && entry["slot"] == "assets"
            })
    );
    let untrusted = verify(&["verify", "gameplay"], 3);
    assert_eq!(
        untrusted["diagnostics"][0]["code"],
        "nara.verify.gameplay_untrusted"
    );
    let untrusted_capture = verify(&["verify", "perf", "--max-draw-calls", "1"], 3);
    assert!(
        untrusted_capture["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["code"] == "nara.verify.helper_untrusted")
    );
    let no_baseline = verify(&["verify", "gameplay", "--trusted"], 1);
    assert_eq!(
        no_baseline["diagnostics"][0]["code"],
        "nara.replay.invalid_log"
    );
    verify(&["check", "--scene", "missing.scene.ron"], 1);
    let invalid = verify(&["verify", "unsupported"], 2);
    assert_eq!(
        invalid["diagnostics"][0]["code"],
        "nara.cli.invalid_arguments"
    );
    assert_eq!(directory_contents(root), before);

    fs::write(root.join("assets/no-meta.bin"), b"asset").unwrap();
    let before = directory_contents(root);
    let rejected = verify(&["check"], 1);
    assert_eq!(
        rejected["diagnostics"][0]["code"],
        "nara.assets.missing_sidecar"
    );
    assert_eq!(directory_contents(root), before);
}

const VERIFY_SCENE: &str = "0193f300-657f-7000-8000-000000000101";
const VERIFY_DEPENDENCY: &str = "0193f300-657f-7000-8000-000000000102";

fn write_verify_asset(root: &Path, path: &str, id: &str, importer: &str, contents: &str) {
    fs::write(root.join("assets").join(path), contents).unwrap();
    fs::write(
        root.join("assets").join(format!("{path}.meta")),
        format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
    )
    .unwrap();
}

fn verify_static(root: &Path, code: i32) -> Value {
    let output = cli(root)
        .env("CARGO", root.join("unavailable-cargo"))
        .args(["check", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(code),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    payload(&output, code == 0)
}

#[cfg(feature = "delivery")]
#[test]
fn verify_checks_every_associated_navigation_recipe() {
    use nara_core::vfs::VfsPath;
    use nara_project::workflow::inspect::{
        SpatialQueryResult, SpatialQuerySpec, inspect_spatial_query,
    };
    use nara_scene::authoring::{SceneAssetRecord, SceneDocument};

    const ISLANDS: &str = "0193f300-657f-7000-8000-000000000103";
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    project(
        root,
        &format!(
            "[delivery]\nscenes = ['{VERIFY_SCENE}']\nassets = ['{ISLANDS}', '{VERIFY_DEPENDENCY}']\n"
        ),
    );
    write_verify_asset(
        root,
        "main.scene.ron",
        VERIFY_SCENE,
        "nara.scene",
        &format!(r#"Scene(version: 1, id: "{VERIFY_SCENE}", entities: [])"#,),
    );
    write_verify_asset(
        root,
        "floor.nav3d.ron",
        VERIFY_DEPENDENCY,
        "nara.nav-mesh-3d",
        "(geometry: [Cuboid(center: (0.0, -0.15, 0.0), half_extents: (4.0, 0.15, 4.0))])",
    );
    write_verify_asset(
        root,
        "islands.nav3d.ron",
        ISLANDS,
        "nara.nav-mesh-3d",
        "(geometry: [Cuboid(center: (0.0, -0.15, 0.0), half_extents: (4.0, 0.15, 4.0)), Cuboid(center: (14.0, -0.15, 0.0), half_extents: (2.0, 0.15, 2.0))])",
    );

    let report = verify_static(root, 1);
    assert_eq!(report["badges"]["navmesh_reachable"], false);
    assert_eq!(
        report["static_scenes"][0]["navmesh_reachability"],
        serde_json::json!({ (VERIFY_DEPENDENCY): true, (ISLANDS): false })
    );
    assert_eq!(
        report["diagnostics"][0]["code"],
        "nara.spatial.navmesh_unreachable"
    );
    assert_eq!(report["diagnostics"][0]["asset_id"], ISLANDS);

    let mut scene = SceneDocument::new(VERIFY_SCENE.parse().unwrap());
    let floor = VERIFY_DEPENDENCY.parse().unwrap();
    scene.assets.insert(
        "floor".into(),
        SceneAssetRecord {
            id: floor,
            hint: VfsPath::new("floor.nav3d.ron").unwrap(),
        },
    );
    fs::write(root.join("assets/main.scene.ron"), scene.to_ron().unwrap()).unwrap();
    let query = inspect_spatial_query(
        root,
        None,
        &SpatialQuerySpec::NavReachability {
            start: [0.0; 3],
            goal: [1.0, 0.0, 0.0],
            max_snap_distance: 1.0,
            navmesh: None,
        },
    )
    .unwrap();
    assert!(
        matches!(query.result, SpatialQueryResult::NavReachability { navmesh, .. } if navmesh == floor)
    );
    let with_hint = verify_static(root, 1);
    assert_eq!(
        with_hint["static_scenes"][0]["navmesh_reachability"],
        report["static_scenes"][0]["navmesh_reachability"]
    );
}

#[cfg(feature = "delivery")]
#[test]
fn verify_reports_a_navigation_scene_read_failure_as_a_tool_error() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    project(root, "");
    write_verify_asset(
        root,
        "main.scene.ron",
        VERIFY_SCENE,
        "nara.scene",
        &format!(r#"Scene(version: 1, id: "{VERIFY_SCENE}", entities: [])"#,),
    );
    write_verify_asset(
        root,
        "floor.nav3d.ron",
        VERIFY_DEPENDENCY,
        "nara.nav-mesh-3d",
        r#"(scenes: ["missing.scene.ron"])"#,
    );

    let report = verify_static(root, 3);
    assert_eq!(
        report["diagnostics"][0]["code"],
        "nara.spatial.navmesh_dependency_read"
    );
}

#[cfg(not(feature = "baozi-importer"))]
#[test]
fn verify_reports_a_missing_collision_importer_as_a_tool_error() {
    use nara_asset::AssetProductRef;
    use nara_scene::{
        authoring::{SceneDocument, SceneEntity},
        components::Collider3dSource,
    };

    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    project(root, "");
    let mut scene = SceneDocument::new(VERIFY_SCENE.parse().unwrap());
    let mut collider = SceneEntity::new(VERIFY_SCENE.parse().unwrap(), "Collision mesh");
    collider
        .set(&Collider3dSource {
            shape: "mesh_trimesh".into(),
            mesh: Some(AssetProductRef::primary(VERIFY_DEPENDENCY.parse().unwrap())),
            ..Collider3dSource::default()
        })
        .unwrap();
    scene.entities.push(collider);
    write_verify_asset(
        root,
        "main.scene.ron",
        VERIFY_SCENE,
        "nara.scene",
        &scene.to_ron().unwrap(),
    );
    write_verify_asset(root, "mesh.obj", VERIFY_DEPENDENCY, "nara.baozi", "fixture");

    let report = verify_static(root, 3);
    assert_eq!(
        report["diagnostics"][0]["code"],
        "nara.import.baozi_unavailable"
    );
}

#[cfg(feature = "baozi-importer")]
#[test]
fn verify_preserves_baozi_collision_dependency_io_errors() {
    use nara_asset::AssetProductRef;
    use nara_scene::{
        authoring::{SceneDocument, SceneEntity},
        components::Collider3dSource,
    };

    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    project(root, "");
    let mut scene = SceneDocument::new(VERIFY_SCENE.parse().unwrap());
    let mut collider = SceneEntity::new(VERIFY_SCENE.parse().unwrap(), "Collision mesh");
    collider
        .set(&Collider3dSource {
            shape: "mesh_trimesh".into(),
            mesh: AssetProductRef::named(VERIFY_DEPENDENCY.parse().unwrap(), "mesh:gltf:0:0"),
            ..Collider3dSource::default()
        })
        .unwrap();
    scene.entities.push(collider);
    write_verify_asset(
        root,
        "main.scene.ron",
        VERIFY_SCENE,
        "nara.scene",
        &scene.to_ron().unwrap(),
    );
    write_verify_asset(
        root,
        "floor.gltf",
        VERIFY_DEPENDENCY,
        "nara.baozi",
        r#"{
        "asset": {"version": "2.0"},
        "buffers": [{"uri": "missing.bin", "byteLength": 36}],
        "bufferViews": [{"buffer": 0, "byteLength": 36}],
        "accessors": [{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
            "min": [0, 0, 0], "max": [1, 0, 1]}],
        "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}],
        "nodes": [{"mesh": 0}], "scenes": [{"nodes": [0]}], "scene": 0
    }"#,
    );

    let report = verify_static(root, 3);
    assert_eq!(
        report["diagnostics"][0]["code"],
        "nara.import.dependency_io"
    );
}

fn write_model_sidecar(root: &Path, settings: &str) {
    fs::write(
        root.join("assets/triangle.gltf.meta"),
        format!(r#"AssetMeta(id: "0193f300-657f-7000-8000-000000000105", importer: "nara.baozi", settings: {settings})"#),
    ).unwrap();
}

#[cfg(not(feature = "baozi-importer"))]
#[test]
fn check_requires_baozi_importer_to_validate_custom_model_settings() {
    use nara_cook::check::check_project;

    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    project(root, "");
    fs::write(root.join("assets/triangle.gltf"), b"fixture").unwrap();
    for defaults in ["()", "( /* default settings */ )"] {
        write_model_sidecar(root, defaults);
        check_project(root).unwrap();
    }

    write_model_sidecar(
        root,
        r#"(material_overrides: {"material:gltf:0": (source: "0193f300-657f-7000-8000-000000000106", product: (kind: "primary"))})"#,
    );
    assert_eq!(
        check_project(root).unwrap()[0].code,
        "nara.import.baozi_unavailable"
    );
    let output = cli(root).args(["check", "--json"]).output().unwrap();
    let report = payload(&output, false);
    assert_eq!(report["ok"], false);
    let diagnostic = &report["diagnostics"][0];
    assert_eq!(diagnostic["code"], "nara.import.baozi_unavailable");
    assert_eq!(diagnostic["severity"], "error");
    assert_eq!(diagnostic["stage"], "import");
    assert_eq!(diagnostic["path"], "assets/triangle.gltf");
    assert_eq!(
        diagnostic["asset_id"],
        "0193f300-657f-7000-8000-000000000105"
    );
    assert!(
        diagnostic["message"]
            .as_str()
            .unwrap()
            .contains("requires the baozi-importer feature")
    );
}

#[cfg(feature = "baozi-importer")]
#[test]
fn check_validates_empty_model_settings_without_decoding_the_model() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    project(root, "");
    fs::write(root.join("assets/triangle.gltf"), b"invalid glTF").unwrap();
    let check = || cli(root).args(["check", "--json"]).output().unwrap();
    write_model_sidecar(root, "()");
    let defaults = payload(&check(), true);
    assert_eq!(defaults["ok"], true);
    assert_eq!(defaults["diagnostics"], serde_json::json!([]));
    write_model_sidecar(root, "(material_overrides: {}, texture_overrides: {})");
    assert_eq!(payload(&check(), true), defaults);

    write_model_sidecar(root, "(material_overrides: {}, texture_override: {})");
    let failed = payload(&check(), false);
    let diagnostic = &failed["diagnostics"][0];
    assert_eq!(diagnostic["code"], "nara.import.failed");
    assert!(
        diagnostic["message"]
            .as_str()
            .unwrap()
            .contains("texture_override")
    );
}

#[test]
fn schema_prints_the_catalog_by_default_and_an_envelope_with_json() {
    use nara_cook::schema::SCHEMA_CACHE_PATH;
    use nara_reflect::ComponentSchemaCatalog;

    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(SCHEMA_CACHE_PATH);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let expected = ComponentSchemaCatalog::default().to_json_string().unwrap();
    fs::write(&path, &expected).unwrap();
    let output = cli(root.path())
        .args(["inspect", "schema"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim_end(),
        expected
    );
    assert!(output.stderr.is_empty());
    let output = cli(root.path())
        .args(["inspect", "schema", "--json"])
        .output()
        .unwrap();
    let report = payload(&output, true);
    assert_eq!(
        report["catalog"],
        serde_json::from_str::<Value>(&expected).unwrap()
    );
    assert!(output.stderr.is_empty());
}

#[cfg(feature = "baozi-importer")]
#[test]
fn inspect_and_check_report_unmatched_model_override_slots() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    project(root, "");
    fs::write(
        root.join("assets/triangle.obj"),
        b"v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n",
    )
    .unwrap();
    fs::write(
        root.join("assets/triangle.obj.meta"),
        r#"AssetMeta(id: "0193f300-657f-7000-8000-000000000105", importer: "nara.baozi", settings: (
            material_overrides: {"material:obj:Renamed": (source: "0193f300-657f-7000-8000-000000000106", product: (kind: "primary"))},
            texture_overrides: {"image:srgb:obj:renamed.png": (source: "0193f300-657f-7000-8000-000000000107", product: (kind: "primary"))},
        ))"#,
    )
    .unwrap();

    let denied = cli(root)
        .args(["check", "--deny-warnings", "--json"])
        .output()
        .unwrap();
    let denied_report: Value = serde_json::from_slice(&denied.stdout).unwrap();
    assert_eq!(denied.status.code(), Some(1), "{denied_report}");
    assert_eq!(denied_report["ok"], false);
    assert_eq!(denied_report["diagnostics"][0]["severity"], "warning");
    for args in [
        &["inspect", "asset", "--trusted", "triangle.obj", "--json"][..],
        &["check", "--json"][..],
    ] {
        let output = cli(root).args(args).output().unwrap();
        let report = payload(&output, true);
        if args[0] == "inspect" {
            assert!(
                !nara_core::ProjectWorkspaceLayout::new(root)
                    .import_cache_dir()
                    .exists()
            );
        }
        for (code, slot) in [
            (
                "nara.import.unused_material_override",
                "material:obj:Renamed",
            ),
            (
                "nara.import.unused_texture_override",
                "image:srgb:obj:renamed.png",
            ),
        ] {
            assert!(
                report["diagnostics"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|diagnostic| {
                        diagnostic["code"] == code
                            && diagnostic["severity"] == "warning"
                            && diagnostic["path"] == "assets/triangle.obj"
                            && diagnostic["slot"] == slot
                    }),
                "{report}"
            );
        }
    }
    let sidecar = root.join("assets/triangle.obj.meta");
    let invalid = fs::read_to_string(&sidecar)
        .unwrap()
        .replace("material_overrides", "material_override");
    fs::write(sidecar, invalid).unwrap();
    let output = cli(root).args(["check", "--json"]).output().unwrap();
    let report = payload(&output, false);
    assert_eq!(report["diagnostics"][0]["code"], "nara.import.failed");
    assert_eq!(report["diagnostics"][0]["path"], "assets/triangle.obj");
    assert!(
        report["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("material_override")
    );
    assert!(!root.join(".nara").exists());
}

#[test]
fn json_usage_errors_have_a_payload() {
    let root = tempfile::tempdir().unwrap();
    for arguments in [
        ["inspect", ".", "--scene", "level", "--asset", "model"].as_slice(),
        &["verify", "unknown"],
        &["replay", "rn"],
        &["new", "fixture"],
        &["inspect", "schema", "--bad-flag"],
        &["check", "--color", "invalid"],
        &["check", "-q", "-v"],
    ] {
        let output = cli(root.path())
            .args(arguments)
            .arg("--json")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{arguments:?}");
        let failed = payload(&output, false);
        assert_eq!(failed["ok"], false);
        assert_eq!(
            failed["diagnostics"][0]["code"],
            "nara.cli.invalid_arguments"
        );
    }

    let output = cli(root.path())
        .args(["verify", "unknown"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unrecognized subcommand 'unknown'"),
        "{stderr}"
    );
}

#[cfg(feature = "delivery")]
#[test]
fn shot_checks_the_helper_version_without_building_or_creating_sidecars() {
    const SCENE: &str = "0193f300-657f-7000-8000-000000000101";
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    project(root, &format!("[delivery]\nscenes = ['{SCENE}']\n"));
    fs::write(root.join("assets/untracked.bin"), b"no sidecar").unwrap();

    let shot = |helper: &Path| {
        cli(root)
            .env("CARGO", root.join("unavailable-cargo"))
            .args([
                "capture",
                "scene",
                "--archive",
                "game.npak",
                "--out",
                "view.png",
                "--helper",
            ])
            .arg(helper)
            .arg("--json")
            .output()
            .unwrap()
    };
    let missing = shot(&root.join("no-helper"));
    assert_eq!(missing.status.code(), Some(3));
    let report = payload(&missing, false);
    assert_eq!(report["domain"], "preview_helper");
    assert_eq!(report["diagnostics"][0]["code"], "nara.shot.helper_missing");
    assert_eq!(report["diagnostics"].as_array().unwrap().len(), 1);

    let wrong_version = shot(Path::new(env!("CARGO_BIN_EXE_nara")));
    assert_eq!(wrong_version.status.code(), Some(3));
    assert_eq!(
        payload(&wrong_version, false)["diagnostics"][0]["code"],
        "nara.shot.helper_version_mismatch"
    );
    assert!(!root.join("assets/untracked.bin.meta").exists());
    assert!(!root.join(".nara").exists());
}

#[cfg(feature = "delivery")]
#[test]
fn shot_rejects_invalid_capture_options_and_protected_outputs_before_cooking() {
    let root = tempfile::tempdir().unwrap();
    for options in [
        vec!["--width", "0"],
        vec!["--height", "4097"],
        vec!["--steps", "10001"],
        vec!["--frames", "0"],
        vec!["--fixed-dt-ms", "NaN"],
        vec!["--camera-2d", "0,0:1e-40"],
        vec!["--camera-3d", "0,0,0:0,0,0"],
        vec!["--color-conversion", "srgb-premultiplied"],
        vec!["--backend", "unknown"],
        vec!["--compare", "ref.png"],
        vec!["--timeout", "3601s"],
    ] {
        let output = cli(root.path())
            .args([
                "capture",
                "scene",
                "--out",
                "result.png",
                "--cook",
                "--trusted",
                "--json",
            ])
            .args(&options)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "accepted {options:?}");
        assert_eq!(
            payload(&output, false)["diagnostics"][0]["code"],
            "nara.cli.invalid_arguments"
        );
    }
    project(
        root.path(),
        "[delivery]\nscenes = ['0193f300-657f-7000-8000-000000000101']\n",
    );
    let baseline = root.path().join("ref.png");
    let bytes = b"\x89PNG\r\n\x1a\n";
    fs::write(&baseline, bytes).unwrap();
    let output = cli(root.path())
        .args([
            "capture",
            "scene",
            "--out",
            "./ref.png",
            "--archive",
            "game.npak",
            "--compare",
            "ref.png",
            "--max-channel-diff",
            "0",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        payload(&output, false)["diagnostics"][0]["code"],
        "nara.shot.output_failed"
    );
    assert_eq!(fs::read(baseline).unwrap(), bytes);
    assert!(!root.path().join(".nara").exists());

    let layout = nara_core::ProjectWorkspaceLayout::new(root.path());
    fs::create_dir_all(layout.cook_packs_dir().join("nested")).unwrap();
    let before = directory_contents(&layout.state_dir());
    let shot = |out: &str| {
        cli(root.path())
            .args([
                "capture",
                "scene",
                "--out",
                out,
                "--archive",
                "game.npak",
                "--helper",
                "no-helper",
                "--camera",
                "2d:0,0",
                "--camera",
                "2d:1,0",
                "--aov",
                "entity_id",
                "--json",
            ])
            .output()
            .unwrap()
    };
    let packs_rel = nara_core::ProjectWorkspaceLayout::COOK_PACKS_REL;
    for out in [
        format!("{packs_rel}/view.png"),
        format!("{packs_rel}/nested/view.png"),
    ] {
        let report = payload(&shot(&out), false);
        assert_eq!(report["diagnostics"][0]["code"], "nara.shot.output_failed");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(layout.cook_packs_dir(), root.path().join("alias")).unwrap();
        let report = payload(&shot("alias/view.png"), false);
        assert_eq!(report["diagnostics"][0]["code"], "nara.shot.output_failed");
    }
    assert_eq!(directory_contents(&layout.state_dir()), before);
}

#[cfg(feature = "delivery")]
pub(super) fn shot_probe(root: &Path) -> String {
    use std::env;
    fs::create_dir(root.join("tools")).unwrap();
    let helper_path = format!("tools/probe{}", env::consts::EXE_SUFFIX);
    let source = root.join("probe.rs");
    fs::write(&source, include_str!("../fixtures/shot_probe.rs")).unwrap();
    fs::write(
        root.join("power-cell.png"),
        include_bytes!("../fixtures/power-cell.png"),
    )
    .unwrap();
    let compiler = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let rustc = Command::new(compiler)
        .env("SHOT_TEST_VERSION", env!("CARGO_PKG_VERSION"))
        .args(["--edition=2024", "-o"])
        .arg(root.join(&helper_path))
        .arg(source)
        .output()
        .unwrap();
    assert!(
        rustc.status.success(),
        "{}",
        String::from_utf8_lossy(&rustc.stderr)
    );
    helper_path
}

#[cfg(feature = "delivery")]
#[test]
fn shot_is_supervised_in_the_helper_directory_and_json_survives_backpressure() {
    use std::{
        process::Stdio,
        thread,
        time::{Duration, Instant},
    };

    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    project(
        root,
        "[delivery]\nscenes = ['0193f300-657f-7000-8000-000000000101']\n",
    );
    fs::write(root.join("game.npak"), b"archive fixture").unwrap();
    fs::write(root.join("ref.png"), b"reference fixture").unwrap();
    let helper_path = shot_probe(root);
    let shot = |out: &str| {
        let mut command = cli(root);
        command.args([
            "capture",
            "scene",
            "--archive",
            "game.npak",
            "--out",
            out,
            "--helper",
            &helper_path,
            "--compare",
            "ref.png",
            "--max-channel-diff",
            "1",
            "--json",
        ]);
        command
    };
    let result = shot("wait.png").args(["--timeout", "1s"]).output().unwrap();
    assert_eq!(
        payload(&result, false)["diagnostics"][0]["code"],
        "nara.shot.helper_timeout"
    );
    let result = shot("incomplete.png").output().unwrap();
    assert_eq!(
        payload(&result, false)["diagnostics"][0]["code"],
        "nara.shot.invalid_helper_report"
    );

    #[cfg(unix)]
    {
        let ready = root.join("wait.ready");
        fs::remove_file(&ready).unwrap();
        let mut process = shot("wait.png")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(2));
        }
        if !ready.exists() {
            process.kill().unwrap();
            process.wait().unwrap();
            panic!("capture fixture did not start");
        }
        assert_eq!(
            unsafe { libc::kill(process.id() as libc::pid_t, libc::SIGTERM) },
            0
        );
        let result = process.wait_with_output().unwrap();
        assert_eq!(result.status.code(), Some(3));
        assert_eq!(
            payload(&result, false)["diagnostics"][0]["code"],
            "nara.shot.interrupted"
        );
    }

    let mut process = shot("logs.png")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while process.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            process.kill().unwrap();
            process.wait().unwrap();
            panic!("capture blocked on stderr");
        }
        thread::sleep(Duration::from_millis(2));
    }
    let result = process.wait_with_output().unwrap();
    assert_eq!(
        payload(&result, false)["diagnostics"][0]["code"],
        "nara.shot.fixture"
    );

    const SELECTED: &str = "0193f300-657f-7000-8000-000000000109";
    fs::write(
        root.join("assets/chosen.scene.ron"),
        format!(r#"Scene(version: 1, id: "{SELECTED}", entities: [])"#),
    )
    .unwrap();
    fs::write(
        root.join("assets/chosen.scene.ron.meta"),
        format!(r#"AssetMeta(id: "{SELECTED}", importer: "nara.scene", settings: ())"#),
    )
    .unwrap();
    let layout = nara_core::ProjectWorkspaceLayout::new(root);
    fs::create_dir_all(layout.cook_packs_dir()).unwrap();
    for name in [
        "game.npak",
        "assets.manifest",
        "packs/old.npak",
        "pso_manifest.json",
        "pso_manifest.npso",
    ] {
        fs::write(layout.cook_dir().join(name), name).unwrap();
    }
    let before = directory_contents(&layout.state_dir());
    fs::create_dir_all(root.join("src/bin")).unwrap();
    let catalog = nara_reflect::ComponentSchemaCatalog::default()
        .to_json_string()
        .unwrap();
    fs::write(root.join("src/bin/nara_schema.rs"), format!(
        "fn main() {{ eprintln!(\"shot schema producer ran\"); println!(\"{{}}\", {catalog:?}); }}"
    )).unwrap();
    for trusted in [false, true] {
        let mut command = cli(root);
        command.args(["capture", "scene"]);
        if trusted {
            command.arg("--trusted");
            command.env("CARGO_TARGET_DIR", fixture_target("cli-shot-schema"));
        } else {
            command.env("CARGO", root.join("unavailable-cargo"));
        }
        let result = command
            .args([
                "--scene",
                SELECTED,
                "--cook",
                "--out",
                "cooked.png",
                "--helper",
                &helper_path,
                "--json",
            ])
            .output()
            .unwrap();
        assert_eq!(
            payload(&result, false)["diagnostics"][0]["code"],
            "nara.shot.fixture"
        );
        assert_eq!(
            String::from_utf8_lossy(&result.stderr).contains("shot schema producer ran"),
            trusted
        );
        assert_eq!(directory_contents(&root.join(".nara")), before);
        let used =
            std::path::PathBuf::from(fs::read_to_string(root.join("cooked.used-archive")).unwrap());
        assert!(!used.starts_with(root.join(".nara")));
        assert!(
            !used.exists(),
            "the invocation-owned archive survived helper exit"
        );
    }

    let baked = cli(root)
        .args([
            "asset",
            "bake-lighting",
            "--scene",
            SELECTED,
            "--samples",
            "1",
            "--atlas-size",
            "65",
            "--pin-baked",
            "--json",
        ])
        .output()
        .unwrap();
    let baked = payload(&baked, true);
    assert_eq!(baked["atlas_size"], 128);
    assert_eq!(baked["effective_atlas_size"], 128);
    assert_eq!(baked["scenes"][0]["selected_for_delivery"], false);
    assert!(
        baked["scenes"][0]["next_step"]
            .as_str()
            .unwrap()
            .contains("[delivery].scenes")
    );
    let baked_id = baked["scenes"][0]["baked_asset_id"].as_str().unwrap();
    fs::write(root.join("nara.toml"), format!(
        "[project]\nname = 'CLI fixture'\nversion = '0.1.0'\n[delivery]\nscenes = ['{baked_id}']\n[verify.budget]\nmax_entities = 1\n"
    )).unwrap();
    fs::remove_file(root.join("assets/chosen.scene.ron")).unwrap();
    assert!(root.join("assets/chosen.scene.ron.meta").exists());
    let cook = cli(root).args(["build", "--json"]).output().unwrap();
    assert_eq!(
        payload(&cook, true)["delivery_scenes"][0]["freshness"],
        "pinned"
    );
    for cook in [false, true] {
        let mut command = cli(root);
        command.args([
            "capture",
            "scene",
            "--out",
            "cooked.png",
            "--helper",
            &helper_path,
            "--json",
        ]);
        if cook {
            command.arg("--cook");
        }
        let shot = command.output().unwrap();
        let report = payload(&shot, false);
        let diagnostics = report["diagnostics"].as_array().unwrap();
        // The fixture helper answers only after opening the archive it was given.
        assert!(
            diagnostics
                .iter()
                .any(|row| row["code"] == "nara.shot.fixture")
        );
        if cook {
            assert!(
                diagnostics
                    .iter()
                    .any(|row| row["code"] == "nara.delivery.pinned_baked_scene")
            );
        }
    }
    fs::write(
        root.join("budget.json"),
        format!(r#"{{"scene_id":"{baked_id}","snapshots":[{{"entity_count":0}}]}}"#),
    )
    .unwrap();
    let budget = cli(root)
        .args([
            "verify",
            "budget",
            "--scene",
            baked_id,
            "--budget-report",
            "budget.json",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(payload(&budget, true)["budget"]["ok"], true);
}

#[cfg(feature = "delivery")]
#[test]
fn delivery_json_preserves_missing_product_and_owner_coordinates() {
    use nara_asset::AssetProductRef;

    const SCENE: &str = "0193f300-657f-7000-8000-000000000101";
    const SOURCE: &str = "0193f300-657f-7000-8000-000000000102";
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    project(root, &format!("[delivery]\nscenes = ['{SCENE}']\n"));
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = 'cli-fixture'\nversion = '0.1.0'\n",
    )
    .unwrap();
    let reference = AssetProductRef::named(SOURCE.parse().unwrap(), "missing-mesh").unwrap();
    let asset = |path, id, importer, data: &str| {
        fs::write(root.join("assets").join(path), data).unwrap();
        fs::write(
            root.join("assets").join(format!("{path}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    };
    asset("mesh.bin", SOURCE, "nara.raw", "primary product only");
    asset(
        "entry.scene.ron",
        SCENE,
        "nara.scene",
        &format!(
            r#"Scene(version: 1, id: "{SCENE}", entities: [(
                id: "0193f300-657f-7000-8000-000000000103", name: "Mesh",
                components: {{"nara.Mesh3d": "product:{reference}"}},
            )])"#
        ),
    );

    for options in [
        &["build", "--json"][..],
        &["export", "--out", "dist", "--trusted", "--json"],
    ] {
        let output = cli(root).args(options).output().unwrap();
        let failed = payload(&output, false);
        assert_eq!(failed["ok"], false);
        let diagnostic = &failed["diagnostics"][0];
        assert_eq!(diagnostic["code"], "nara.delivery.missing_product");
        assert_eq!(diagnostic["severity"], "error");
        assert_eq!(diagnostic["asset_id"], SOURCE);
        assert_eq!(diagnostic["path"], "assets/mesh.bin");
        assert_eq!(diagnostic["owner_path"], "assets/entry.scene.ron");
        assert_eq!(
            diagnostic["product_ref"],
            serde_json::to_value(reference).unwrap()
        );
        let owner = AssetProductRef::primary(SCENE.parse().unwrap());
        assert_eq!(
            diagnostic["owner_ref"],
            serde_json::to_value(owner).unwrap()
        );
    }
}

#[cfg(feature = "delivery")]
#[test]
fn trusted_delivery_streams_logs_and_keeps_compiler_diagnostics_in_json() {
    use std::{
        io::Read,
        process::Stdio,
        thread,
        time::{Duration, Instant},
    };

    use nara_reflect::ComponentSchemaCatalog;

    const RAW: &str = "0193f300-657f-7000-8000-000000000104";
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    project(
        root,
        &format!(
            "[delivery]\nassets = ['{RAW}']\nfeatures = ['desktop']\nextra_files = ['deploy/runtime', 'guest.dll']\n[delivery.presets.release]\ntarget='host'\nfeatures=['publish']\nfeature_tags=['hd']\ntexture_profile='bc7'\naudio_profile='pcm'\n"
        ),
    );
    fs::create_dir_all(root.join("deploy/runtime/data")).unwrap();
    fs::write(
        root.join("deploy/runtime/data/settings.bin"),
        b"runtime data",
    )
    .unwrap();
    fs::write(root.join("deploy/private.bin"), b"not part of the bundle").unwrap();
    fs::write(root.join("guest.dll"), b"guest library").unwrap();
    fs::write(root.join("assets/data.bin"), b"abcd").unwrap();
    fs::write(root.join("assets/unused.bin"), b"unused and unregistered").unwrap();
    let cargo = root.join("Cargo.toml");
    let manifest = fs::read_to_string(&cargo).unwrap();
    fs::write(
        cargo,
        format!("{manifest}\n[features]\ndesktop = []\npublish = ['nested']\nnested = []\n"),
    )
    .unwrap();
    fs::write(
        root.join("assets/data.bin.meta"),
        format!(r#"AssetMeta(id: "{RAW}", importer: "nara.raw", settings: ())"#),
    )
    .unwrap();
    fs::create_dir_all(root.join("src/bin")).unwrap();
    let catalog = ComponentSchemaCatalog::default().to_json_string().unwrap();
    fs::write(
        root.join("src/bin/nara_schema.rs"),
        format!(
            r#"fn main() {{
                eprintln!("schema exporter log");
                if std::env::var_os("NARA_TEST_NOISY_SCHEMA").is_some() {{
                    let log_line = "schema exporter log ".repeat(400);
                    for _ in 0..512 {{ eprintln!("{{log_line}}"); }}
                }}
                println!("{{}}", {catalog:?});
            }}"#
        ),
    )
    .unwrap();
    let game = root.join("src/bin/game.rs");
    fs::write(&game, "fn main() { let inspection_warning = 42; }").unwrap();
    let run = |options: &[&str]| {
        cli(root)
            .env("CARGO_TARGET_DIR", fixture_target("cli-trusted-delivery"))
            .args(options)
            .output()
            .unwrap()
    };

    let cooked = run(&["build", "--trusted", "--json"]);
    let report = payload(&cooked, true);
    assert_eq!(report["ok"], true);
    assert_eq!(report["assets"], 1);
    assert!(String::from_utf8_lossy(&cooked.stderr).contains("schema exporter log"));
    let lockfile = fs::read(root.join("Cargo.lock")).unwrap();

    let exported = run(&[
        "export",
        "--preset",
        "release",
        "--trusted",
        "--out",
        "dist",
        "--json",
    ]);
    let report = payload(&exported, true);
    assert_eq!(report["ok"], true);
    let inspected = run(&["inspect", "export-profile", "--preset=release", "--json"]);
    assert!(inspected.status.success());
    let profile = payload(&inspected, true);
    for (key, value) in report["export_profile"].as_object().unwrap() {
        assert_eq!(&profile[key], value);
    }
    assert_eq!(report["build"]["lockfile_policy"], "locked");
    assert_eq!(
        report["build"]["features"],
        serde_json::json!(["nested", "publish"])
    );
    assert_eq!(
        report["build"]["lockfile_blake3"],
        blake3::hash(&lockfile).to_hex().as_str()
    );
    assert!(
        report["build"]["toolchain"]
            .as_str()
            .unwrap()
            .starts_with("rustc ")
    );
    assert_eq!(fs::read(root.join("Cargo.lock")).unwrap(), lockfile);
    assert!(!root.join("assets/unused.bin.meta").exists());
    assert!(report["executable"].is_string());
    assert!(root.join("dist/game.npak").is_file());
    assert_eq!(
        fs::read(root.join("dist/guest.dll")).unwrap(),
        b"guest library"
    );
    assert_eq!(
        fs::read(root.join("dist/deploy/runtime/data/settings.bin")).unwrap(),
        b"runtime data"
    );
    assert!(!root.join("dist/deploy/private.bin").exists());
    assert!(String::from_utf8_lossy(&exported.stderr).contains("inspection_warning"));
    assert!(
        report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| {
                diagnostic["code"] == "nara.build.compiler_warning" && diagnostic["line"] == 1
            })
    );

    for args in [
        &["asset", "schema-refresh", "--trusted", "--json"][..],
        &["build", "--trusted", "--json"],
        &["export", "--trusted", "--json", "--out", "noisy-dist"],
    ] {
        let mut child = cli(root)
            .env("CARGO_TARGET_DIR", fixture_target("cli-trusted-delivery"))
            .env("NARA_TEST_NOISY_SCHEMA", "1")
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let reader = thread::spawn(move || {
            let mut bytes = Vec::new();
            stdout.read_to_end(&mut bytes).unwrap();
            bytes
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("{} blocked while stderr was unread", args[0]);
            }
            thread::sleep(Duration::from_millis(2));
        }
        let mut output = child.wait_with_output().unwrap();
        output.stdout = reader.join().unwrap();
        assert_eq!(payload(&output, true)["ok"], true);
        assert!(String::from_utf8_lossy(&output.stderr).contains("schema exporter log"));
    }

    fs::write(
        &game,
        "compile_error!(\"delivery compiler marker\"); fn main() {}",
    )
    .unwrap();
    let failed = run(&["export", "--trusted", "--out", "failed-dist", "--json"]);
    let report = payload(&failed, false);
    assert_eq!(report["ok"], false);
    assert!(String::from_utf8_lossy(&failed.stderr).contains("delivery compiler marker"));
    assert!(
        report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| {
                diagnostic["code"] == "nara.build.compiler_error" && diagnostic["line"] == 1
            })
    );
}

#[cfg(feature = "delivery")]
#[test]
fn inspect_export_profile_matches_library_and_reports_invalid_selections() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    project(
        root,
        r#"[delivery]
default_preset = "site"
[delivery.presets.site]
target = "web"
features = ["gpu", "web"]
feature_tags = ["low", "gpu.etc2"]
texture_profile = "etc2"
audio_profile = "opus"
max_segment_mib = 4
[delivery.presets.phone]
target = "android"
"#,
    );
    let expected =
        nara_project::workflow::resolve_export_profile(root, Some("site"), None).unwrap();
    let run = |args: &[&str]| {
        cli(root)
            .env("CARGO", root.join("no-cargo"))
            .args(["inspect", "export-profile", "--json"])
            .args(args)
            .output()
            .unwrap()
    };
    for args in [&[][..], &["--preset=site", "--target", "web"]] {
        let output = run(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let actual = payload(&output, true);
        for (key, value) in serde_json::to_value(&expected)
            .unwrap()
            .as_object()
            .unwrap()
        {
            assert_eq!(&actual[key], value);
        }
    }
    for (arg, message) in [
        ("--preset=missing", "unknown export preset"),
        ("--preset=phone", "unsupported export target"),
        ("--target=host", "conflicting"),
    ] {
        let report = payload(&run(&[arg]), false);
        assert_eq!(
            report["diagnostics"][0]["code"],
            "nara.delivery.export_profile"
        );
        assert!(
            report["diagnostics"][0]["message"]
                .as_str()
                .unwrap()
                .contains(message)
        );
    }
    assert!(!root.join(".nara").exists());
}

#[test]
fn retired_commands_are_never_aliases() {
    let root = tempfile::tempdir().unwrap();
    let help = cli(root.path()).arg("--help").output().unwrap();
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(!help.contains("__probe-worker"));
    for old in [
        "dev",
        "play",
        "cook",
        "shot",
        "schema",
        "bake-lighting",
        "migrate camera",
        "migrate spatial",
        "build cook",
        "build export",
        "build ui",
        "build codegen",
        "build bake-lighting",
        "verify replay",
        "session cancel",
        "check .",
        "run --supervised",
        "capture --session 1",
    ] {
        let output = cli(root.path())
            .args(old.split_whitespace())
            .arg("--json")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{old}");
        assert_eq!(payload(&output, false)["failure_kind"], "usage");
        assert!(output.stderr.is_empty());
    }
}

#[test]
fn global_formats_limit_and_preview_preserve_exit_and_files() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root, "");
    for name in ["z.bin", "a.bin"] {
        fs::write(root.join("assets").join(name), b"data").unwrap();
    }
    let before = directory_contents(root);
    let output = cli(root)
        .args([
            "--project=.",
            "--format",
            "json",
            "check",
            "--fix",
            "--dry-run",
            "--max-diagnostics=1",
            "--color=always",
            "-v",
        ])
        .output()
        .unwrap();
    let report = payload(&output, false);
    assert!(!output.stderr.is_empty());
    assert_eq!(
        report["would_create"],
        serde_json::json!(["assets/a.bin.meta", "assets/z.bin.meta"])
    );
    assert_eq!(report["suppressed_count"], 1);
    assert_eq!(report["diagnostics"][0]["path"], "assets/a.bin");
    let output = cli(root)
        .args([
            "-q",
            "check",
            "--format=json-lines",
            "--max-diagnostics",
            "1",
        ])
        .output()
        .unwrap();
    let records = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["type"], "diagnostic");
    assert_eq!(records[1]["type"], "summary");
    assert_eq!(records[1]["suppressed_count"], 1);
    assert_eq!(records[1]["ok"], false);
    assert_eq!(records[1]["exit_code"], 1);
    let output = cli(root)
        .args(["--json", "check", "--max-diagnostics=0"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["suppressed_count"], 2);
    assert_eq!(before, directory_contents(root));
    fs::write(root.join("nara.toml"), "invalid manifest here").unwrap();
    for format in ["human", "short"] {
        for color in ["never", "auto"] {
            let out = cli(root)
                .env_remove("NO_COLOR")
                .args(["--color", color, "check", "--format", format])
                .output()
                .unwrap();
            let err = String::from_utf8(out.stderr).unwrap();
            assert!(!err.contains("\x1b["));
            assert!(err.contains("nara.toml:1:"), "{err}");
            if format == "human" {
                for s in [
                    "-->",
                    "invalid manifest here",
                    "^",
                    "nara explain",
                    "aborting due to",
                ] {
                    assert!(err.contains(s), "{err}");
                }
            } else {
                assert!(err.contains(": error["), "{err}");
            }
        }
    }
}

#[test]
fn isolated_worker_returns_partial_bomb_reports_without_writing() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    png.extend(20000u32.to_be_bytes().repeat(2));
    png.extend([8, 6, 0, 0, 0, 0, 0, 0, 0]);
    fs::write(root.join("bomb.png"), png).unwrap();
    fs::write(
        root.join("deep.gltf"),
        format!("{}{}", "[".repeat(128), "]".repeat(128)),
    )
    .unwrap();
    let before = directory_contents(root);
    for (name, kind) in [
        ("bomb.png", "image_dimension"),
        ("deep.gltf", "gltf_json_depth"),
    ] {
        let out = cli(root)
            .env("NARA_PROBE_BIN", root.join("bad-worker"))
            .args([
                "--json",
                "asset",
                "probe",
                name,
                "--project",
                ".",
                "--max-ram-mb=512",
            ])
            .output()
            .unwrap();
        let r = payload(&out, false);
        assert_eq!(out.status.code(), Some(3), "{r}");
        assert_eq!(r["status"], "resource_limit", "{r}");
        assert_eq!(r["limit_breach"]["kind"], kind, "{r}");
        assert_eq!(
            r["file_bytes"],
            fs::metadata(root.join(name)).unwrap().len()
        );
        if name == "bomb.png" {
            assert_eq!(r["image"]["texels"], 400_000_000);
            assert_eq!(r["image"]["width"], 20000);
        }
    }
    assert_eq!(before, directory_contents(root));
}

#[test]
fn project_inspection_skips_missing_external_importers() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(
        root,
        r#"[[plugins.external_importers.tools]]
tool_id = "studio.dialogue"
executable = "tools/missing"
extensions = ["dialogue"]
version = "v1"
timeout_ms = 1000
max_stdout_bytes = 8192
max_stderr_bytes = 8192
"#,
    );
    let before = directory_contents(root);
    let out = cli(root)
        .env("CARGO", root.join("missing-cargo"))
        .args(["inspect", "--project=.", "project", "--json"])
        .output()
        .unwrap();
    let r = payload(&out, true);
    assert_eq!(r["external_importers_skipped"], true);
    assert_eq!(before, directory_contents(root));
}

#[test]
fn catalog_and_session_cli_report_actual_state() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let run = |args: &[&str]| cli(root).arg("--json").args(args).output().unwrap();
    assert_eq!(
        payload(&run(&["explain", "nara.assets.missing_sidecar"]), true)["code"],
        "nara.assets.missing_sidecar"
    );
    let unknown = run(&["explain", "nara.assets.missing_sideca"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert!(
        payload(&unknown, false)["suggestions"]
            .to_string()
            .contains("missing_sidecar")
    );
    assert!(
        run(&["find", "api", "Window", "--limit=1"])
            .status
            .success()
    );
    assert_eq!(run(&["run"]).status.code(), Some(3));
    assert_eq!(
        payload(&run(&["session", "status"]), true)["attached"],
        false
    );
    assert_eq!(
        payload(&run(&["session", "events"]), true)["events"],
        serde_json::json!([])
    );
    assert!(!root.join(".nara").exists());
    use nara_project::workflow::events::*;
    let spool = EventSpool::with_file(
        nara_core::ProjectWorkspaceLayout::new(root).session_events(),
        10,
    )
    .unwrap();
    for channel in [
        EventChannel::Runtime,
        EventChannel::Asset,
        EventChannel::Runtime,
        EventChannel::Runtime,
    ] {
        spool.push(
            channel,
            EventLevel::Info,
            &EventStamp::default(),
            None,
            "entry",
            None,
        );
    }
    let page = payload(
        &run(&[
            "session",
            "events",
            "--channel=runtime",
            "--since=1",
            "--limit=1",
        ]),
        true,
    );
    assert_eq!(page["next_cursor"], 3);
    assert_eq!(page["has_more"], true);
    #[cfg(feature = "delivery")]
    {
        let r = run(&["capture", "--session", "1", "--out", "shot.png"]);
        assert_eq!(r.status.code(), Some(2));
        assert_eq!(payload(&r, false)["failure_kind"], "usage");
    }
}

#[cfg(feature = "delivery")]
#[test]
fn check_collects_multiple_ui_and_shader_errors_and_build_ui_is_structured() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root, "");
    for path in ["a.fret", "b.fret", "a.2d.wgsl", "b.3d.wgsl"] {
        fs::write(root.join("assets").join(path), "this is invalid").unwrap();
    }
    let run = |args: &[&str]| cli(root).args(args).arg("--json").output().unwrap();
    let before = directory_contents(root);
    let r = payload(&run(&["check", "--scope", "ui"]), false);
    let errors = r["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["stage"] == "ui")
        .count();
    assert_eq!(errors, 2, "{r}");
    assert_eq!(before, directory_contents(root));
    let r = payload(&run(&["check", "--fix"]), false);
    assert_eq!(
        r["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["severity"] == "error")
            .count(),
        4,
        "{r}"
    );
    let r = payload(&run(&["check", "--scope", "shaders"]), false);
    assert_eq!(r["diagnostics"].as_array().unwrap().len(), 2, "{r}");
    let build = ["ui", "compile", "assets/a.fret", "--out", "hud.fretb"];
    let r = payload(&run(&build), false);
    assert_eq!(r["diagnostics"][0]["primary_span"]["line"], 1, "{r}");
    fs::write(
        root.join("assets/a.fret"),
        "@fret(1)\nexport component Hud() { frame }\n",
    )
    .unwrap();
    assert_eq!(
        payload(&run(&build), true)["output"],
        serde_json::json!(root.join("hud.fretb"))
    );
}

#[test]
fn inspect_and_plan_probe_the_same_untrusted_media() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root, "");
    fs::write(
        root.join("assets/deep.gltf"),
        format!("{}{}", "[".repeat(128), "]".repeat(128)),
    )
    .unwrap();
    fs::write(root.join("assets/deep.gltf.meta"),r#"AssetMeta(id: "0193f300-657f-7000-8000-000000000101", importer: "nara.model", settings: ())"#).unwrap();
    let before = directory_contents(root);
    for args in [
        ["inspect", "asset", "deep.gltf"],
        ["asset", "plan", "assets/deep.gltf"],
    ] {
        let out = cli(root).args(args).arg("--json").output().unwrap();
        let r = payload(&out, false);
        assert_eq!(out.status.code(), Some(3), "{r}");
        let probe = if args[0] == "inspect" {
            assert!(r["asset_id"].is_string());
            &r["probe"]
        } else {
            assert_eq!(r["plan"]["applied"], false);
            &r
        };
        assert_eq!(probe["status"], "resource_limit");
    }
    assert_eq!(before, directory_contents(root));
}

#[cfg(feature = "delivery")]
#[test]
fn shader_scaffolds_pass_the_authoring_importers() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root, "");
    for role in ["2d", "3d", "post", "ui"] {
        let output = cli(root)
            .args(["asset", "shader-scaffold", role])
            .output()
            .unwrap();
        assert!(output.status.success());
        fs::write(
            root.join(format!("assets/sample.{role}.wgsl")),
            output.stdout,
        )
        .unwrap();
    }
    let output = cli(root)
        .args(["check", "--fix", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        payload(&output, true)["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["code"] == "nara.assets.sidecar_created")
            .count(),
        4
    );
}

#[cfg(feature = "delivery")]
#[test]
fn multi_file_fret_check_accepts_imports_and_pinpoints_child_module_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root, "");
    fs::write(
        root.join("assets/panel.fret"),
        "@fret(1)\nexport component Panel() {\n    frame(w: 10px, h: 10px)\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("assets/panel.fret.meta"),
        r#"AssetMeta(id: "0193a100-1111-7000-8000-000000000701", importer: "nara.fret", settings: ())"#,
    )
    .unwrap();
    fs::write(
        root.join("assets/hud.fret"),
        "@fret(1)\nimport \"./panel.fret\" as child\nexport component Hud() {\n    child::Panel()\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("assets/hud.fret.meta"),
        r#"AssetMeta(id: "0193a100-1111-7000-8000-000000000702", importer: "nara.fret", settings: ())"#,
    )
    .unwrap();

    let ok_out = cli(root)
        .args(["check", "--scope", "ui", "--json"])
        .output()
        .unwrap();
    assert!(
        ok_out.status.success(),
        "valid multi-file Fret project must pass check --ui: {}",
        String::from_utf8_lossy(&ok_out.stdout)
    );

    // Introduce an error in the imported child module and verify primary_span.path points to it.
    fs::write(
        root.join("assets/panel.fret"),
        "@fret(1)\nexport component Panel() {\n    unknown_widget()\n}\n",
    )
    .unwrap();
    let err_out = cli(root)
        .args(["check", "--scope", "ui", "--json"])
        .output()
        .unwrap();
    assert_eq!(err_out.status.code(), Some(1));
    let report = payload(&err_out, false);
    let diags = report["diagnostics"].as_array().unwrap();
    assert!(
        diags.iter().any(|d| {
            d["code"]
                .as_str()
                .is_some_and(|c| c.starts_with("nara.ui.fret."))
                && d["primary_span"]["path"] == "assets/panel.fret"
        }),
        "expected exact child assets/panel.fret span in diagnostics: {report}"
    );
}

#[test]
fn readonly_assets_scenes_and_unavailable_commands_enforce_honest_contracts() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(
        root,
        "[plugins.external_importers]\ntools = [{ tool_id = 'ext.foo', executable = 'missing-bin', extensions = ['foo'], version = '1' }]\n",
    );
    fs::write(
        root.join("assets/level.scene.ron"),
        r#"Scene(version: 1, id: "0193a100-1111-7000-8000-000000000801", entities: [])"#,
    )
    .unwrap();

    // Read-only `nara check --assets` must open metadata-only (exit 1 for missing sidecar, NOT exit 3 untrusted tool).
    let assets_out = cli(root)
        .args(["check", "--scope", "assets", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        assets_out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&assets_out.stdout)
    );
    let assets_report = payload(&assets_out, false);
    assert!(
        assets_report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "nara.assets.missing_sidecar"),
        "{assets_report}"
    );

    // `nara check --scenes` must retain missing-sidecar errors for .scene.ron files instead of exiting 0.
    let scenes_out = cli(root)
        .args(["check", "--scope", "scenes", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        scenes_out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&scenes_out.stdout)
    );
    let scenes_report = payload(&scenes_out, false);
    assert!(
        scenes_report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "nara.assets.missing_sidecar"),
        "{scenes_report}"
    );

    // `build codegen` runs real metadata-only codegen and `asset mv --dry-run` validates source paths.
    let codegen = cli(root)
        .args(["codegen", "--check", "--json"])
        .output()
        .unwrap();
    assert_eq!(codegen.status.code(), Some(1));
    assert_eq!(
        payload(&codegen, false)["diagnostics"][0]["code"],
        "nara.codegen.out_of_date"
    );

    let mv_dry = cli(root)
        .args(["asset", "mv", "a.png", "b.png", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert_eq!(mv_dry.status.code(), Some(2));
    assert_eq!(
        payload(&mv_dry, false)["diagnostics"][0]["code"],
        "nara.asset.invalid_path"
    );
}

#[test]
fn asset_plan_projects_nested_model_without_writing_to_project() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root, "");
    fs::write(
        root.join("assets/prop.gltf"),
        serde_json::json!({
        "asset":{"version":"2.0"},"nodes":[{"children":[1],"translation":[3,-2,5]},
        {"mesh":0,"matrix":[2,0,0,0,0,1,0,0,0,0,1,0,1,2,3,1]}],
        "meshes":[{"primitives":[{"attributes":{"POSITION":0}}]}],
        "accessors":[{"count":3,"type":"VEC3","min":[0,1,0],"max":[2,5,2]}]})
        .to_string(),
    )
    .unwrap();
    let before = directory_contents(root);
    let out = cli(root)
        .args([
            "asset",
            "plan",
            "prop.gltf",
            "--target-height",
            "2",
            "--max-ram-mb",
            "512",
            "--json",
        ])
        .output()
        .unwrap();
    let report = payload(&out, true);
    let plan = &report["plan"];
    assert_eq!(plan["status"], "plan");
    assert_eq!(plan["applied"], false);
    assert_eq!(
        report["model"]["recommended_placement"]["uniform_scale"],
        1.0
    );
    assert_eq!(
        report["model"]["rest_bounds"],
        serde_json::json!([[4., 1., 8.], [8., 5., 10.]])
    );
    assert_eq!(
        plan["placement"]["pivot_offset"],
        serde_json::json!([-3., -0.5, -4.5])
    );
    assert_eq!(
        plan["placement"]["fitted_max"],
        serde_json::json!([1., 2., 0.5])
    );
    assert_eq!(
        plan["recommended_import_settings"]["scale_policy"],
        "FitHeight"
    );
    assert!(!plan["hygiene_warnings"].as_array().unwrap().is_empty());
    for invalid in ["0", "NaN", "inf"] {
        assert_eq!(
            cli(root)
                .args(["asset", "plan", "prop.gltf", "--target-height", invalid])
                .output()
                .unwrap()
                .status
                .code(),
            Some(2)
        );
    }
    assert_eq!(before, directory_contents(root));
}

#[test]
fn sprite_slice_and_atlas_cli_run_dry_and_write_atomically() {
    use nara_asset::image::encode_rgba8_png;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root, "");
    let sprites_dir = root.join("assets/sprites");
    fs::create_dir_all(&sprites_dir).unwrap();

    // 16x8 sheet for slicing into 2x1 cells + two individual sprites for atlas packing.
    let sheet_png = encode_rgba8_png(16, 8, &[255; 16 * 8 * 4]).unwrap();
    fs::write(root.join("assets/hero.png"), &sheet_png).unwrap();
    let tile_png = encode_rgba8_png(8, 8, &[200; 8 * 8 * 4]).unwrap();
    fs::write(sprites_dir.join("a.png"), &tile_png).unwrap();
    fs::write(sprites_dir.join("b.png"), &tile_png).unwrap();

    let before = directory_contents(root);

    // Mutually exclusive slice modes are rejected as usage errors (exit code 2).
    let bad_mode = cli(root)
        .args([
            "asset",
            "sprite-slice",
            "assets/hero.png",
            "--cols",
            "2",
            "--rows",
            "1",
            "--alpha-islands",
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_mode.status.code(), Some(2));
    payload(&bad_mode, false);

    // Dry-run slice produces 2 frames without touching disk.
    let slice_dry = cli(root)
        .args([
            "asset",
            "sprite-slice",
            "assets/hero.png",
            "--cols",
            "2",
            "--rows",
            "1",
            "--dry-run",
            "--out",
            "assets/hero.flipbook.ron",
            "--json",
        ])
        .output()
        .unwrap();
    let slice_dry_report = payload(&slice_dry, true);
    assert_eq!(slice_dry_report["applied"], false);
    assert_eq!(slice_dry_report["dry_run"], true);
    assert_eq!(
        slice_dry_report["report"]["frames"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(before, directory_contents(root));

    // Dry-run atlas with padding 0 surfaces hygiene warning without touching disk.
    let atlas_dry = cli(root)
        .args([
            "asset",
            "sprite-atlas",
            "assets/sprites",
            "--padding",
            "0",
            "--extrude",
            "0",
            "--max-size",
            "256",
            "--dry-run",
            "--out",
            "assets/out/sheet.json",
            "--json",
        ])
        .output()
        .unwrap();
    let atlas_dry_report = payload(&atlas_dry, true);
    assert_eq!(atlas_dry_report["applied"], false);
    assert_eq!(atlas_dry_report["stem"], "sheet");
    assert!(
        atlas_dry_report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "nara.atlas.insufficient_padding"),
        "{atlas_dry_report}"
    );
    assert_eq!(before, directory_contents(root));

    // Real slice write creates .flipbook.ron and protects against accidental overwrite.
    let slice_write = cli(root)
        .args([
            "asset",
            "sprite-slice",
            "assets/hero.png",
            "--cols",
            "2",
            "--rows",
            "1",
            "--out",
            "assets/hero.flipbook.ron",
            "--json",
        ])
        .output()
        .unwrap();
    let slice_write_report = payload(&slice_write, true);
    assert_eq!(slice_write_report["applied"], true);
    assert!(root.join("assets/hero.flipbook.ron").is_file());

    let prior = b"existing flipbook";
    fs::write(root.join("assets/hero.flipbook.ron"), prior).unwrap();
    let slice_conflict = cli(root)
        .args([
            "asset",
            "sprite-slice",
            "assets/hero.png",
            "--cols",
            "2",
            "--rows",
            "1",
            "--out",
            "assets/hero.flipbook.ron",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(slice_conflict.status.code(), Some(1));
    assert_eq!(payload(&slice_conflict, false)["failure_kind"], "domain");
    assert_eq!(
        fs::read(root.join("assets/hero.flipbook.ron")).unwrap(),
        prior
    );

    let slice_overwrite = cli(root)
        .args([
            "asset",
            "sprite-slice",
            "assets/hero.png",
            "--cols",
            "2",
            "--rows",
            "1",
            "--out",
            "assets/hero.flipbook.ron",
            "--overwrite",
            "--json",
        ])
        .output()
        .unwrap();
    payload(&slice_overwrite, true);

    // Real atlas write emits manifest + page PNG.
    let atlas_write = cli(root)
        .args([
            "asset",
            "sprite-atlas",
            "assets/sprites",
            "--padding",
            "2",
            "--extrude",
            "1",
            "--max-size",
            "256",
            "--out",
            "assets/out/sheet.json",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(atlas_write.status.code(), Some(0));
    let atlas_write_report = payload(&atlas_write, true);
    assert_eq!(atlas_write_report["applied"], true);
    assert!(root.join("assets/out/sheet.json").is_file());
    assert!(root.join("assets/out/sheet_page0.png").is_file());
    let before = directory_contents(root);
    let conflict = cli(root)
        .args([
            "asset",
            "sprite-atlas",
            "assets/sprites",
            "--out",
            "assets/out/sheet.json",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(conflict.status.code(), Some(1));
    assert_eq!(payload(&conflict, false)["failure_kind"], "domain");
    assert_eq!(directory_contents(root), before);
    for action in ["sprite-slice", "sprite-atlas"] {
        let mut cmd = cli(root);
        cmd.args(["asset", action, "assets/missing", "--json"]);
        if action == "sprite-slice" {
            cmd.arg("--alpha-islands");
        }
        let missing = cmd.output().unwrap();
        assert_eq!(missing.status.code(), Some(3));
        assert_eq!(payload(&missing, false)["failure_kind"], "tool");
    }
}

#[test]
fn sprite_cli_confines_sources_and_uncreated_outputs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("project");
    let outside = tmp.path().join("outside");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&outside).unwrap();
    project(&root, "");
    let png = nara_asset::image::encode_rgba8_png(2, 2, &[255; 16]).unwrap();
    fs::write(root.join("assets/source.png"), &png).unwrap();
    fs::write(outside.join("source.png"), &png).unwrap();
    let before = directory_contents(&outside);
    let rejected = |slice: bool, src: &Path, output: &Path| {
        let mut cmd = cli(&root);
        cmd.args([
            "asset",
            if slice {
                "sprite-slice"
            } else {
                "sprite-atlas"
            },
        ])
        .arg(src)
        .arg("--out")
        .arg(output)
        .args(["--json", "--overwrite"]);
        if slice {
            cmd.arg("--alpha-islands");
        }
        let out = cmd.output().unwrap();
        assert_eq!(payload(&out, false)["failure_kind"], "usage");
        assert_eq!(out.status.code(), Some(2));
        assert_eq!(directory_contents(&outside), before);
        assert!(!root.join("out").exists());
    };
    let check_escape = |bad: &Path| {
        rejected(
            true,
            &bad.join("source.png"),
            Path::new("out/x.flipbook.ron"),
        );
        rejected(
            true,
            Path::new("assets/source.png"),
            &bad.join("nested/x.flipbook.ron"),
        );
        rejected(false, bad, Path::new("out"));
        rejected(false, Path::new("assets"), &bad.join("nested/sheet.json"));
    };
    check_escape(&outside);
    check_escape(Path::new("../outside"));
    let link = root.join("escape");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    #[cfg(windows)]
    assert!(
        Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .output()
            .unwrap()
            .status
            .success()
    );
    check_escape(&link);
}

#[test]
fn sprite_help_matches_parser() {
    let temp = tempfile::tempdir().unwrap();
    let output = cli(temp.path()).args(["asset", "--help"]).output().unwrap();
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    for (action, flags) in [
        (
            "sprite-atlas",
            "--padding --extrude --max-size --allow-rotation",
        ),
        (
            "sprite-slice",
            "--cols --rows --cell-width --cell-height --alpha-islands",
        ),
    ] {
        assert!(help.contains(action));
        let usage = String::from_utf8(
            cli(temp.path())
                .args(["asset", action, "--help"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        for flag in flags
            .split_whitespace()
            .chain(["--overwrite", "--dry-run", "--out"])
        {
            assert!(usage.contains(flag), "{usage}");
        }
    }

    let out = cli(temp.path())
        .args([
            "asset",
            "sprite-atlas",
            "one",
            "two",
            "--overwrite",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(payload(&out, false)["failure_kind"], "usage");
}

#[test]
fn sprite_non_utf8_paths_are_usage_errors_before_publication() {
    #[cfg(unix)]
    let invalid = {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(vec![0xff])
    };
    #[cfg(windows)]
    let invalid = {
        use std::os::windows::ffi::OsStringExt;
        std::ffi::OsString::from_wide(&[0xd800])
    };
    let tmp = tempfile::tempdir().unwrap();
    for idx in [1, 4, 6] {
        let mut args = [
            "--project",
            ".",
            "asset",
            "sprite-slice",
            "source.png",
            "--out",
            "x.flipbook.ron",
            "--alpha-islands",
            "--json",
        ]
        .map(std::ffi::OsString::from);
        args[idx] = invalid.clone();
        let output = cli(tmp.path()).args(args).output().unwrap();
        assert_eq!(payload(&output, false)["failure_kind"], "usage");
        assert_eq!(output.status.code(), Some(2));
    }
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
}

#[test]
fn wave_102a_requests_parse_before_dispatch_and_preserve_the_envelope() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root, "");
    let run = |args: &[&str], expected| {
        let out = cli(root).args(args).arg("--json").output().unwrap();
        let report = payload(&out, false);
        assert_eq!(out.status.code(), Some(expected), "{args:?} {report}");
        report
    };
    let r = run(
        &[
            "session",
            "rebuild",
            "--mode",
            "reconstruction",
            "--drive=host-frame",
            "--replay",
            "baseline.json",
            "--target-tick",
            "12",
            "--bin",
            "game",
            "--release",
        ],
        3,
    );
    assert_eq!(r["diagnostics"][0]["code"], "nara.session.disconnected");
    for op in ["mv", "cp", "apply"] {
        let mut args = if op == "apply" {
            vec![
                "asset",
                op,
                "assets/a.png",
                "--overwrite",
                "--dry-run",
                "--editor-ipc-dir",
                "ipc",
                "--settings",
                "()",
                "--target-height=1.5",
            ]
        } else {
            vec![
                "asset",
                op,
                "assets/a.png",
                "assets/b.png",
                "--overwrite",
                "--dry-run",
                "--editor-ipc-dir",
                "ipc",
            ]
        };
        let r = run(&args, 3);
        assert_eq!(r["action"], op);
        assert_eq!(r["overwrite"], true);
        assert_eq!(r["editor_ipc"], "ipc");
        assert_eq!(r["diagnostics"][0]["code"], "nara.editor.lease_failed");
        if op == "apply" {
            assert_eq!(r["settings"], "()");
            assert_eq!(r["target_height"], 1.5);
        }
        args.clear();
    }
    let r = run(&["codegen", "--check", "--editor-ipc-dir", "ipc"], 1);
    assert_eq!(r["check"], true);
    assert_eq!(r["editor_ipc"], "ipc");
    assert_eq!(r["diagnostics"][0]["code"], "nara.codegen.out_of_date");

    let r = run(&["codegen", "--editor-ipc-dir", "ipc"], 3);
    assert_eq!(r["check"], false);
    assert_eq!(r["editor_ipc"], "ipc");
    assert_eq!(r["diagnostics"][0]["code"], "nara.codegen.failed");
    for args in [
        &[
            "replay",
            "run",
            "--log",
            "x",
            "--mode",
            "regression",
            "--drive",
            "per-tick",
            "--continue-ticks",
            "1",
        ][..],
        &[
            "replay",
            "run",
            "--log=x",
            "--mode=reconstruction",
            "--drive=batch",
        ],
    ] {
        let r = run(args, 3);
        assert_eq!(r["diagnostics"][0]["code"], "nara.replay.untrusted_project");
    }
    for args in [
        &["asset", "apply", "a", "--target-height", "NaN"][..],
        &["asset", "apply", "assets/a.png", "assets/b.png"],
        &["session", "rebuild", "--mode", "unsafe"],
        &["replay", "run", "--log=x", "--drive", "unknown"],
        &["replay", "run", "--log=x", "--continue-ticks=0"],
    ] {
        run(args, 2);
    }
}

#[test]
fn wave_102a_asset_ops_codegen_and_check_fix_work_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    project(root, "");
    fs::create_dir_all(root.join("assets/a")).unwrap();
    let png = nara_asset::image::encode_rgba8_png(2, 2, &[255; 16]).unwrap();
    fs::write(root.join("assets/a/hero.png"), &png).unwrap();
    const HERO_ID: &str = "0193f100-2222-7000-8000-000000000042";
    fs::write(
        root.join("assets/a/hero.png.meta"),
        format!(
            r#"AssetMeta(id: "{HERO_ID}", importer: "nara.image", settings: (color_space: Srgb))"#
        ),
    )
    .unwrap();

    // 1. `asset mv --dry-run` leaves disk untouched and reports preserved ID.
    let before = directory_contents(root);
    let out = cli(root)
        .args([
            "asset",
            "mv",
            "assets/a/hero.png",
            "assets/b/hero.png",
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    let dry = payload(&out, true);
    assert_eq!(dry["applied"], false);
    assert_eq!(dry["preserved_asset_id"], HERO_ID);
    assert!(dry["receipt"]["transaction_id"].is_null());
    assert_eq!(directory_contents(root), before);

    // 2. Real `asset mv` preserves UUID and moves both files atomically.
    let out = cli(root)
        .args([
            "asset",
            "mv",
            "assets/a/hero.png",
            "assets/b/hero.png",
            "--json",
        ])
        .output()
        .unwrap();
    let moved = payload(&out, true);
    assert_eq!(moved["applied"], true);
    assert_eq!(moved["receipt"]["applied"], true);
    assert!(
        moved["transaction_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    assert_eq!(moved["receipt"]["transaction_id"], moved["transaction_id"]);
    assert_eq!(moved["preserved_asset_id"], HERO_ID);
    assert!(!root.join("assets/a/hero.png").exists());
    assert!(root.join("assets/b/hero.png.meta").is_file());

    // 3. `asset cp` mints a distinct UUIDv7 while preserving settings.
    let out = cli(root)
        .args([
            "asset",
            "cp",
            "assets/b/hero.png",
            "assets/c/hero.png",
            "--json",
        ])
        .output()
        .unwrap();
    let copied = payload(&out, true);
    assert_eq!(copied["applied"], true);
    let copy_id = copied["asset_id"].as_str().unwrap().to_owned();
    assert_ne!(copy_id, HERO_ID);
    assert!(
        fs::read_to_string(root.join("assets/c/hero.png.meta"))
            .unwrap()
            .contains("color_space: Srgb")
    );

    // 4. `asset apply` preserves target UUID and updates sidecar settings with diff.
    let out = cli(root)
        .args([
            "asset",
            "apply",
            "assets/c/hero.png",
            "--settings",
            "(color_space: Linear)",
            "--overwrite",
            "--json",
        ])
        .output()
        .unwrap();
    let applied = payload(&out, true);
    assert_eq!(applied["applied"], true);
    assert_eq!(applied["asset_id"], copy_id);
    assert_eq!(applied["preserved_asset_id"], copy_id);
    assert!(
        applied["meta_diff"]["after"]
            .as_str()
            .unwrap()
            .contains("Linear")
    );

    // 5. `asset apply --target-height` writes a valid sidecar and returns computed placement.
    fs::write(
        root.join("assets/prop.gltf"),
        serde_json::json!({
            "asset":{"version":"2.0"},
            "nodes":[{"mesh":0}],
            "meshes":[{"primitives":[{"attributes":{"POSITION":0}}]}],
            "accessors":[{"count":3,"type":"VEC3","min":[0,0,0],"max":[1,4,1]}]
        })
        .to_string(),
    )
    .unwrap();
    let out = cli(root)
        .args([
            "asset",
            "apply",
            "assets/prop.gltf",
            "--target-height",
            "2.0",
            "--json",
        ])
        .output()
        .unwrap();
    let model_apply = payload(&out, true);
    assert_eq!(model_apply["applied"], true);
    assert!(root.join("assets/prop.gltf.meta").is_file());
    assert_eq!(model_apply["placement"]["uniform_scale"], 0.5);

    let original = fs::read(root.join("assets/prop.gltf.meta")).unwrap();
    let out = cli(root)
        .args([
            "asset",
            "apply",
            "assets/prop.gltf",
            "--target-height",
            "4",
            "--overwrite",
            "--json",
        ])
        .output()
        .unwrap();
    let advisory = payload(&out, true);
    assert_eq!(advisory["applied"], false);
    assert_eq!(advisory["sidecar_changed"], false);
    assert_eq!(advisory["placement_advisory"]["uniform_scale"], 1.0);
    assert_eq!(
        original,
        fs::read(root.join("assets/prop.gltf.meta")).unwrap()
    );
    let out = cli(root)
        .args([
            "asset",
            "apply",
            "assets/c/hero.png",
            "--target-height",
            "4",
            "--json",
        ])
        .output()
        .unwrap();
    let invalid = payload(&out, false);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        invalid["diagnostics"][0]["code"],
        "nara.asset.invalid_target_height"
    );

    // 6. `nara codegen`: 1st run writes 3 files, 2nd run = 0 writes, `--check` passes then catches drift.
    let out = cli(root).args(["codegen", "--json"]).output().unwrap();
    let gen1 = payload(&out, true);
    assert_eq!(gen1["written_files"], 3);
    assert_eq!(gen1["in_sync"], true);
    let out = cli(root).args(["codegen", "--json"]).output().unwrap();
    let gen2 = payload(&out, true);
    assert_eq!(gen2["written_files"], 0);
    assert_eq!(gen2["unchanged_files"], 3);
    let out = cli(root)
        .args(["codegen", "--check", "--json"])
        .output()
        .unwrap();
    assert_eq!(payload(&out, true)["in_sync"], true);
    fs::write(root.join("src/generated/mod.rs"), b"// drifted\n").unwrap();
    let out = cli(root)
        .args(["codegen", "--check", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        payload(&out, false)["diagnostics"][0]["code"],
        "nara.codegen.out_of_date"
    );

    // 7. `nara check --fix --dry-run` plans sidecar creation without touching disk.
    fs::write(root.join("assets/extra.bin"), b"raw").unwrap();
    let out = cli(root)
        .args(["check", "--scope", "assets", "--fix", "--dry-run", "--json"])
        .output()
        .unwrap();
    let plan = payload(&out, false);
    assert_eq!(plan["dry_run"], true);
    assert_eq!(plan["applied"], false);
    assert_eq!(
        plan["would_create"],
        serde_json::json!(["assets/extra.bin.meta"])
    );
    assert!(!root.join("assets/extra.bin.meta").exists());

    // 8. `nara asset recover` cleans orphan WAL staging files cleanly.
    let tx_dir = nara_core::ProjectWorkspaceLayout::new(root).tx_dir();
    fs::create_dir_all(&tx_dir).unwrap();
    fs::write(
        tx_dir.join(".nara-tx-0123456789abcdef0123456789abcdef"),
        b"orphan",
    )
    .unwrap();
    let out = cli(root)
        .args(["asset", "recover", "--json"])
        .output()
        .unwrap();
    let recovered = payload(&out, true);
    assert_eq!(recovered["action"], "recover");
    assert_eq!(recovered["cleaned_orphans"], 1);
    assert_eq!(recovered["applied"], true);
}

#[test]
fn asset_fix_does_not_require_cargo_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    project(root, "");
    fs::remove_file(root.join("Cargo.toml")).unwrap();
    fs::write(root.join("assets/new.bin"), b"new asset").unwrap();
    let out = cli(root)
        .args(["check", "--scope", "assets", "--fix", "--json"])
        .output()
        .unwrap();
    payload(&out, true);
    assert!(root.join("assets/new.bin.meta").is_file());
}
#[test]
fn resumable_log_is_relative_to_cwd_and_io_is_a_tool_error() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("game")).unwrap();
    project(&root.join("game"), "");
    let run = || {
        cli(root)
            .args([
                "replay",
                "run",
                "-p",
                "game",
                "--trusted",
                "--log",
                "log.json",
                "--drive",
                "batch",
                "--json",
            ])
            .output()
            .unwrap()
    };
    let missing = run();
    assert_eq!(
        payload(&missing, false)["diagnostics"][0]["code"],
        "nara.replay.log_read"
    );
    assert_eq!(missing.status.code(), Some(3));
    fs::write(root.join("log.json"), "invalid").unwrap();
    let malformed = run();
    assert_eq!(
        payload(&malformed, false)["diagnostics"][0]["code"],
        "nara.replay.invalid_log"
    );
    assert_eq!(malformed.status.code(), Some(1));
}

#[cfg(feature = "delivery")]
#[test]
fn graph_check_and_inspection_preserve_child_ports() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    project(root, "");
    write_verify_asset(
        root,
        "wind.shadergraph.ron",
        VERIFY_SCENE,
        "nara.shader-graph",
        r#"(schema:1,domain:Surface3d,tier:LeanPbr,subgraphs:["wind.inc"],nodes:{2:VertexDisplaceOutput(world_offset:(node:1))})"#,
    );
    write_verify_asset(
        root,
        "wind.inc",
        VERIFY_DEPENDENCY,
        "nara.raw",
        r#"(schema:1,domain:Surface3d,tier:LeanPbr,nodes:{1:Normalize((node:99))})"#,
    );
    for args in [
        &["check", "--scope", "shaders"][..],
        &["inspect", "asset", "assets/wind.shadergraph.ron"],
    ] {
        let r = payload(&cli(root).args(args).arg("--json").output().unwrap(), false);
        let d = &r["diagnostics"][0];
        assert_eq!(d["path"], "assets/wind.inc", "{r}");
        assert_eq!(d["node_id"], "1");
        assert_eq!(d["port"], "input[0]");
    }
}

#[test]
fn rejected_globals_and_ambiguous_find_never_write() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for dir in ["A", "B"] {
        let path = root.join(dir);
        fs::create_dir(&path).unwrap();
        project(&path, "");
        fs::create_dir_all(path.join(".nara/derived/import-cache")).unwrap();
        fs::write(path.join(".nara/derived/import-cache/marker"), "keep").unwrap();
    }
    project(root, "");
    fs::write(
        root.join("assets/new.png"),
        include_bytes!("../fixtures/power-cell.png"),
    )
    .unwrap();
    let before = directory_contents(root);
    for command in [
        "-p A clean -p B --all --json",
        "--project=A clean --project B --all --json",
        "-pA asset mv assets/new.png assets/moved.png -pB --json",
        "-q check --quiet --json",
        "--verbose check -v --json",
        "--deny-warnings check --deny-warnings --json",
        "--color=auto check --color=never --json",
        "-qpA clean --project=B --all --json",
        "--format=json check --format=human --scope scenes --fix",
        "--trusted check --trusted --json",
        "--json find --json",
        "find typo keyword --json",
        "capture scene -o x.png --camera-2d --json",
        "capture scene -o x.png --camera-3d --format=json-lines",
    ] {
        let out = cli(root).args(command.split_whitespace()).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{command}");
        let last = std::str::from_utf8(&out.stdout)
            .unwrap()
            .lines()
            .last()
            .unwrap();
        assert_eq!(serde_json::from_str::<Value>(last).unwrap()["exit_code"], 2);
    }
    assert_eq!(directory_contents(root), before);
}

#[test]
fn pending_journal_prevents_safe_retry_even_when_recovery_fails() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    project(root, "");
    fs::write(
        root.join("assets/sample.png"),
        include_bytes!("../fixtures/power-cell.png"),
    )
    .unwrap();
    fs::create_dir_all(root.join(".nara/local/tx")).unwrap();
    fs::write(root.join(".nara/local/tx/broken.journal"), "truncated").unwrap();
    for cmd in [
        "asset apply assets/sample.png --settings (color_space:Linear)",
        "asset recover",
    ] {
        let out = cli(root)
            .arg("--json")
            .args(cmd.split_whitespace())
            .output()
            .unwrap();
        let data = payload(&out, false);
        let receipt = &data["receipt"];
        assert_eq!(receipt["needs_recovery"], true, "{data}");
        assert_eq!(receipt["retry_safe"], false);
        assert_eq!(receipt["next_command"], "nara asset recover");
        assert_eq!(receipt["outcome_unknown"], cmd == "asset recover");
    }
    assert!(!root.join("assets/sample.png.meta").exists());
}

#[cfg(feature = "delivery")]
#[test]
fn budget_and_scene_use_project_archive_and_resolve_the_entry_scene() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let game = root.join("game");
    fs::create_dir(&game).unwrap();
    let helper = shot_probe(root);
    project(
        &game,
        "[delivery]\nscenes=['entry.scene.ron','another.scene.ron']\n",
    );
    let entry = "0193f300-657f-7000-8000-000000000101";
    let second = "0193f300-657f-7000-8000-000000000102";
    for (name, id) in [("entry", entry), ("another", second)] {
        fs::write(
            game.join(format!("assets/{name}.scene.ron")),
            format!(r#"Scene(version:1,id:"{id}",entities:[])"#),
        )
        .unwrap();
        fs::write(
            game.join(format!("assets/{name}.scene.ron.meta")),
            format!(r#"AssetMeta(id:"{id}",importer:"nara.scene",settings:())"#),
        )
        .unwrap();
    }
    fs::write(game.join("custom.npak"), b"project").unwrap();
    fs::write(root.join("custom.npak"), b"cwd").unwrap();
    for (flags, id) in [
        (vec![], entry),
        (vec!["--scene", "another.scene.ron"], second),
        (vec!["--archive", "custom.npak", "--scene", entry], entry),
    ] {
        let out = cli(root)
            .args([
                "-p", "game", "capture", "budget", "--helper", &helper, "--json",
            ])
            .args(flags)
            .output()
            .unwrap();
        let report = payload(&out, true);
        assert_eq!(report["scene_id"], id);
        assert_eq!(report["diagnostics"][0]["sample_count"], 1);
        fs::write(root.join("series.json"), out.stdout).unwrap();
        let verified = cli(root)
            .args([
                "verify",
                "budget",
                "--budget-report",
                "series.json",
                "--max-entities",
                "2",
                "--json",
            ])
            .output()
            .unwrap();
        assert_eq!(payload(&verified, true)["budget"]["ok"], true);
    }
    fs::write(game.join("custom.npak"), b"archive fixture").unwrap();
    fs::write(root.join("ref.png"), b"reference fixture").unwrap();
    let out = cli(root)
        .args([
            "-p",
            "game",
            "capture",
            "scene",
            "--archive",
            "custom.npak",
            "--scene",
            entry,
            "--helper",
            &helper,
            "--compare",
            "ref.png",
            "--max-channel-diff",
            "1",
            "-o",
            "check.png",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        payload(&out, false)["diagnostics"][0]["code"],
        "nara.shot.fixture"
    );
}

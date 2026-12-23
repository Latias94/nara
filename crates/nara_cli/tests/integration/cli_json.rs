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
    command.current_dir(root);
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
        .args(["inspect", ".", "--json"])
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
    let output = cli(root).args(["check", ".", "--json"]).output().unwrap();
    let checked = payload(&output, false);
    assert_eq!(checked["diagnostics"], inspected["diagnostics"]);
    assert!(
        checked["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("--fix-sidecars")
    );
    assert_eq!(directory_contents(root), before);

    let output = cli(root)
        .args(["check", ".", "--json", "--fix-sidecars"])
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
    assert!(!root.join(".nara").exists());

    fs::write(root.join("assets/unclaimed.csv"), b"col\ncontent\n").unwrap();
    let output = cli(root)
        .args(["check", "--fix-sidecars", "--json"])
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
    let output = cli(root).args(["check", ".", "--json"]).output().unwrap();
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
            .args(["verify", ".", "--json"])
            .args(options)
            .output()
            .unwrap();
        let report = payload(&output, code == 0);
        assert_eq!(output.status.code(), Some(code), "{report}");
        report
    };
    let before = directory_contents(root);
    let checked = verify(&["--scene", SCENE], 0);
    let digest = cli(root)
        .args([
            "inspect",
            ".",
            "--scene",
            "test.scene.ron",
            "--spatial-digest",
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
    verify(&["--suite", "perf", "--max-assets", "1"], 0);
    let exceeded = verify(&["--suite", "perf", "--max-assets", "0"], 1);
    assert!(
        exceeded["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| {
                entry["code"] == "nara.verify.budget_exceeded" && entry["slot"] == "assets"
            })
    );
    let untrusted = verify(&["--suite", "gameplay"], 2);
    assert_eq!(
        untrusted["diagnostics"][0]["code"],
        "nara.verify.gameplay_untrusted"
    );
    let untrusted_capture = verify(&["--suite", "perf", "--max-draw-calls", "1"], 2);
    assert!(
        untrusted_capture["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["code"] == "nara.verify.helper_untrusted")
    );
    let no_baseline = verify(&["--suite", "gameplay", "--trusted"], 1);
    assert_eq!(
        no_baseline["diagnostics"][0]["code"],
        "nara.replay.invalid_log"
    );
    verify(&["--scene", "missing.scene.ron"], 1);
    let invalid = verify(&["--suite", "unsupported"], 2);
    assert_eq!(
        invalid["diagnostics"][0]["code"],
        "nara.cli.invalid_arguments"
    );
    assert_eq!(directory_contents(root), before);

    fs::write(root.join("assets/no-meta.bin"), b"asset").unwrap();
    let before = directory_contents(root);
    let rejected = verify(&[], 1);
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
        .args(["verify", ".", "--suite", "static", "--json"])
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
    let output = cli(root).args(["check", ".", "--json"]).output().unwrap();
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
    let check = || cli(root).args(["check", ".", "--json"]).output().unwrap();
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
    fs::create_dir(path.parent().unwrap()).unwrap();
    let expected = ComponentSchemaCatalog::default().to_json_string().unwrap();
    fs::write(&path, &expected).unwrap();
    let output = cli(root.path()).args(["schema", "."]).output().unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim_end(),
        expected
    );
    assert!(output.stderr.is_empty());
    let output = cli(root.path())
        .args(["schema", ".", "--json"])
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

    for args in [
        &["inspect", ".", "--asset", "triangle.obj", "--json"][..],
        &["check", ".", "--json"][..],
    ] {
        let output = cli(root).args(args).output().unwrap();
        let report = payload(&output, true);
        if args[0] == "inspect" {
            assert!(!root.join(".nara/cache").exists());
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
    let output = cli(root).args(["check", ".", "--json"]).output().unwrap();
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
        &["verify", ".", "--suite", "unknown"],
        &["replay", "rn"],
        &["new", "fixture"],
        &["schema", "--bad-flag"],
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
        .args(["verify", "--suite", "unknown"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--suite requires static, gameplay, perf, all, or budget"),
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
                "shot",
                ".",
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
        vec!["--timeout-secs", "3601"],
    ] {
        let output = cli(root.path())
            .args([
                "shot",
                ".",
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
            "shot",
            ".",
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

    fs::create_dir_all(root.path().join(".nara/packs/nested")).unwrap();
    let before = directory_contents(&root.path().join(".nara"));
    let shot = |out| {
        cli(root.path())
            .args([
                "shot",
                ".",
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
    for out in [".nara/packs/view.png", ".nara/packs/nested/view.png"] {
        let report = payload(&shot(out), false);
        assert_eq!(report["diagnostics"][0]["code"], "nara.shot.output_failed");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.path().join(".nara/packs"), root.path().join("alias"))
            .unwrap();
        let report = payload(&shot("alias/view.png"), false);
        assert_eq!(report["diagnostics"][0]["code"], "nara.shot.output_failed");
    }
    assert_eq!(directory_contents(&root.path().join(".nara")), before);
}

#[cfg(feature = "delivery")]
#[test]
fn shot_is_supervised_in_the_helper_directory_and_json_survives_backpressure() {
    use std::{
        env,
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
    fs::create_dir(root.join("tools")).unwrap();
    let helper_path = format!("tools/probe{}", env::consts::EXE_SUFFIX);
    let source = root.join("probe.rs");
    fs::write(&source, include_str!("../fixtures/shot_probe.rs")).unwrap();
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
    let shot = |out| {
        let mut command = cli(root);
        command.args([
            "shot",
            ".",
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
    let result = shot("wait.png")
        .args(["--timeout-secs", "1"])
        .output()
        .unwrap();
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
            thread::sleep(Duration::from_millis(10));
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
        thread::sleep(Duration::from_millis(10));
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
    fs::create_dir_all(root.join(".nara/packs")).unwrap();
    for name in [
        "game.npak",
        "assets.manifest",
        "packs/old.npak",
        "pso_manifest.json",
        "pso_manifest.npso",
    ] {
        fs::write(root.join(".nara").join(name), name).unwrap();
    }
    let before = directory_contents(&root.join(".nara"));
    fs::create_dir_all(root.join("src/bin")).unwrap();
    let catalog = nara_reflect::ComponentSchemaCatalog::default()
        .to_json_string()
        .unwrap();
    fs::write(root.join("src/bin/nara_schema.rs"), format!(
        "fn main() {{ eprintln!(\"shot schema producer ran\"); println!(\"{{}}\", {catalog:?}); }}"
    )).unwrap();
    for trusted in [false, true] {
        let mut command = cli(root);
        command.args(["shot", "."]);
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
    let cook = cli(root).args(["cook", "--json"]).output().unwrap();
    assert_eq!(
        payload(&cook, true)["delivery_scenes"][0]["freshness"],
        "pinned"
    );
    for cook in [false, true] {
        let mut command = cli(root);
        command.args([
            "shot",
            ".",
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
            "--suite",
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
        &["cook", ".", "--json"][..],
        &["export", ".", "--out", "dist", "--trusted", "--json"],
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

    let cooked = run(&["cook", ".", "--trusted", "--json"]);
    let report = payload(&cooked, true);
    assert_eq!(report["ok"], true);
    assert_eq!(report["assets"], 1);
    assert!(String::from_utf8_lossy(&cooked.stderr).contains("schema exporter log"));
    let lockfile = fs::read(root.join("Cargo.lock")).unwrap();

    let exported = run(&[
        "export",
        ".",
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
    assert_eq!(
        report["export_profile"],
        serde_json::from_slice::<Value>(&inspected.stdout).unwrap()
    );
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
        &["schema", ".", "--trusted", "--json"][..],
        &["cook", ".", "--trusted", "--json"],
        &["export", ".", "--trusted", "--json", "--out", "noisy-dist"],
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
            thread::sleep(Duration::from_millis(10));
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
    let failed = run(&["export", ".", "--trusted", "--out", "failed-dist", "--json"]);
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
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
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

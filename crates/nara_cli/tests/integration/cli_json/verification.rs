use super::*;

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
            .bounded_output();
        let report = payload(&output, code == 0);
        assert_eq!(output.status.code(), Some(code), "{report}");
        report
    };
    let before = directory_contents(root);
    verify(&["verify", "--suite", "static", "perf"], 2);
    let invalid_suite = verify(&["verify", "--suite", "bogus"], 2);
    assert!(
        invalid_suite["diagnostics"][0]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("possible values"),
        "{invalid_suite}"
    );
    let positional = verify(&["verify", "static"], 0);
    let named = verify(&["verify", "--suite", "static"], 0);
    assert_eq!(named["badges"], positional["badges"]);
    assert_eq!(named["suite"], positional["suite"]);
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
        .bounded_output();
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
        .bounded_output();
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
        let r = payload(&cli(root).args(args).arg("--json").bounded_output(), false);
        let d = &r["diagnostics"][0];
        assert_eq!(d["path"], "assets/wind.inc", "{r}");
        assert_eq!(d["node_id"], "1");
        assert_eq!(d["port"], "input[0]");
    }
}

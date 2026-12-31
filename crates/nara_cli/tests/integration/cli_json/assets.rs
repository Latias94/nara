use super::*;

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
            .bounded_output();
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
        let out = cli(root).args(args).arg("--json").bounded_output();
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
        .bounded_output();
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
        .bounded_output();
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
        .bounded_output();
    assert_eq!(codegen.status.code(), Some(1));
    assert_eq!(
        payload(&codegen, false)["diagnostics"][0]["code"],
        "nara.codegen.out_of_date"
    );

    let mv_dry = cli(root)
        .args(["asset", "mv", "a.png", "b.png", "--dry-run", "--json"])
        .bounded_output();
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
        .bounded_output();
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
                .bounded_output()
                .status
                .code(),
            Some(2)
        );
    }
    assert_eq!(before, directory_contents(root));
}

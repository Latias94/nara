use super::*;

#[test]
fn inspect_and_check_keep_stdout_machine_readable() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    project(root, "");
    fs::write(root.join("assets/new.bin"), b"new asset").unwrap();

    let output = cli(root)
        .env("CARGO", root.join("no-cargo"))
        .args(["inspect", "project", "--json"])
        .bounded_output();
    let inspected = payload(&output, false);
    assert_eq!(
        inspected["diagnostics"][0]["code"],
        "nara.assets.missing_sidecar"
    );
    assert!(!root.join("assets/new.bin.meta").exists());
    assert!(!root.join(".nara").exists());

    let before = directory_contents(root);
    let output = cli(root).args(["check", "--json"]).bounded_output();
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
        .bounded_output();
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
        .bounded_output();
    let ambiguous = payload(&output, false);
    assert_eq!(
        ambiguous["diagnostics"][0]["code"],
        "nara.assets.ambiguous_importer"
    );
    assert!(!root.join("assets/unclaimed.csv.meta").exists());
    fs::remove_file(root.join("assets/unclaimed.csv")).unwrap();

    fs::write(root.join("nara.toml"), "broken manifest").unwrap();
    let output = cli(root).args(["check", "--json"]).bounded_output();
    let failed = payload(&output, false);
    assert_eq!(failed["ok"], false);
    assert_eq!(failed["diagnostics"][0]["stage"], "manifest");
    assert_eq!(failed["diagnostics"][0]["line"], 1);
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
    let output = cli(root).args(["check", "--json"]).bounded_output();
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
    let check = || cli(root).args(["check", "--json"]).bounded_output();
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
        .bounded_output();
    let denied_report: Value = serde_json::from_slice(&denied.stdout).unwrap();
    assert_eq!(denied.status.code(), Some(1), "{denied_report}");
    assert_eq!(denied_report["ok"], false);
    assert_eq!(denied_report["diagnostics"][0]["severity"], "warning");
    for args in [
        &["inspect", "asset", "--trusted", "triangle.obj", "--json"][..],
        &["check", "--json"][..],
    ] {
        let output = cli(root).args(args).bounded_output();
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
    let output = cli(root).args(["check", "--json"]).bounded_output();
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
        .bounded_output();
    let r = payload(&out, true);
    assert_eq!(r["external_importers_skipped"], true);
    assert_eq!(before, directory_contents(root));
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
    let run = |args: &[&str]| cli(root).args(args).arg("--json").bounded_output();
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
        serde_json::json!(crate::canonical_cwd(root).join("hud.fretb"))
    );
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
            .bounded_output();
        assert!(output.status.success());
        fs::write(
            root.join(format!("assets/sample.{role}.wgsl")),
            output.stdout,
        )
        .unwrap();
    }
    let output = cli(root)
        .args(["check", "--fix", "--json"])
        .bounded_output();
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
        .bounded_output();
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
        .bounded_output();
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

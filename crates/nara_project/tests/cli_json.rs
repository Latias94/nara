#![cfg(all(
    feature = "replay",
    any(target_os = "linux", target_os = "macos", windows)
))]

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use serde_json::Value;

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
    assert!(report["diagnostics"].is_array());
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
    let inspected = payload(&output, true);
    assert_eq!(
        inspected["diagnostics"][0]["code"],
        "nara.assets.missing_sidecar"
    );
    assert!(!root.join("assets/new.bin.meta").exists());
    assert!(!root.join(".nara").exists());

    let output = cli(root).args(["check", ".", "--json"]).output().unwrap();
    assert_eq!(payload(&output, true)["ok"], true);
    assert!(root.join("assets/new.bin.meta").is_file());

    fs::write(root.join("nara.toml"), "broken manifest").unwrap();
    let output = cli(root).args(["check", ".", "--json"]).output().unwrap();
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
    use nara_project::workflow::{ProjectCheckError, check_project};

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
    assert!(matches!(
        check_project(root),
        Err(ProjectCheckError::BaoziSettingsUnavailable { .. })
    ));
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
fn schema_prints_the_catalog_without_a_status_envelope() {
    use nara_project::workflow::SCHEMA_CACHE_PATH;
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
    let output = cli(root.path())
        .args([
            "inspect", ".", "--scene", "level", "--asset", "model", "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let failed = payload(&output, false);
    assert_eq!(failed["ok"], false);
    assert_eq!(
        failed["diagnostics"][0]["code"],
        "nara.cli.invalid_arguments"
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
    let report = payload(&missing, false);
    assert_eq!(report["diagnostics"][0]["code"], "nara.shot.helper_missing");
    assert_eq!(
        report["diagnostics"][1]["code"],
        "nara.assets.missing_sidecar"
    );

    let wrong_version = shot(Path::new(env!("CARGO_BIN_EXE_nara")));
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
    fs::write(&source, include_str!("fixtures/shot_probe.rs")).unwrap();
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
        assert_eq!(result.status.code(), Some(130));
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
                components: {{"nara.Mesh3dSource": (mesh: "product:{reference}")}},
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
    use nara_reflect::ComponentSchemaCatalog;

    const RAW: &str = "0193f300-657f-7000-8000-000000000104";
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    project(
        root,
        &format!("[delivery]\nassets = ['{RAW}']\nextra_files = ['deploy/runtime', 'guest.dll']\n"),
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
            r#"fn main() {{ eprintln!("schema exporter log"); println!("{{}}", {catalog:?}); }}"#
        ),
    )
    .unwrap();
    let game = root.join("src/bin/game.rs");
    fs::write(&game, "fn main() { let inspection_warning = 42; }").unwrap();
    let run = |options: &[&str]| {
        cli(root)
            .env("CARGO_TARGET_DIR", root.join("cargo-target"))
            .args(options)
            .output()
            .unwrap()
    };

    let cooked = run(&["cook", ".", "--trusted", "--json"]);
    let report = payload(&cooked, true);
    assert_eq!(report["ok"], true);
    assert_eq!(report["assets"], 1);
    assert!(String::from_utf8_lossy(&cooked.stderr).contains("schema exporter log"));

    let exported = run(&["export", ".", "--trusted", "--out", "dist", "--json"]);
    let report = payload(&exported, true);
    assert_eq!(report["ok"], true);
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

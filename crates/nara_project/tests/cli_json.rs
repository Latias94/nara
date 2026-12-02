#![cfg(all(
    feature = "workflow",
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
    project(root, &format!("[delivery]\nassets = ['{RAW}']\n"));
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

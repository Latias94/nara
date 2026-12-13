use serde_json::Value;
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

#[test]
fn bake_cli_errors_use_the_workflow_json_envelope() {
    let project = tempfile::tempdir().unwrap();
    for args in [["--samples", "0"], ["--output-dir", "--dry-run"]] {
        let invalid = run(project.path(), &args);
        assert_eq!(invalid.status.code(), Some(2));
        let report: Value = serde_json::from_slice(&invalid.stdout).unwrap();
        assert_eq!(report["schema_version"], 1);
        assert_eq!(report["ok"], false);
        assert_eq!(
            report["diagnostics"][0]["code"],
            "nara.cli.invalid_arguments"
        );
    }
    let missing = run(project.path(), &[]);
    assert!(!missing.status.success());
    let report: Value = serde_json::from_slice(&missing.stdout).unwrap();
    assert_eq!(report["ok"], false);
    assert!(
        report["diagnostics"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty())
    );
}

#[test]
fn bake_filesystem_failure_preserves_the_diagnostic_and_exit_code() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fs::write(
        root.join("nara.toml"),
        "[project]\nname = 'Fixture'\nversion = '0.1.0'\n",
    )
    .unwrap();
    fs::write(root.join(".nara"), "occupied").unwrap();
    let output = run(root, &[]);
    assert_eq!(output.status.code(), Some(2));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["ok"], false);
    assert_eq!(report["failure_kind"], "tool");
    assert_eq!(report["diagnostics"][0]["code"], "nara.bake_lighting.io");
    assert!(
        report["diagnostics"][0]["path"]
            .as_str()
            .unwrap()
            .ends_with(".nara")
    );

    let text = Command::new(env!("CARGO_BIN_EXE_nara"))
        .current_dir(root)
        .arg("bake-lighting")
        .output()
        .unwrap();
    assert_eq!(text.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&text.stderr).contains("open the project state directory"));
}

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nara"))
        .current_dir(root)
        .args(["bake-lighting", "--json"])
        .args(args)
        .output()
        .unwrap()
}

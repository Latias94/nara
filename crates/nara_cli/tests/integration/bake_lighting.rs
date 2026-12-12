use serde_json::Value;
use std::{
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

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nara"))
        .current_dir(root)
        .args(["bake-lighting", "--json"])
        .args(args)
        .output()
        .unwrap()
}

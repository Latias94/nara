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
    compile_fixture(root, &source, &root.join(&helper_path));
    helper_path
}

fn compile_fixture(root: &Path, source: &Path, executable: &Path) {
    use std::env;
    let compiler = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let rustc = Process::spawn(
        Command::new(compiler)
            .current_dir(root)
            .env("SHOT_TEST_VERSION", env!("CARGO_PKG_VERSION"))
            .args(["--edition=2024", "-o"])
            .arg(executable)
            .arg(source),
    )
    .finish(Duration::from_secs(60));
    assert!(
        rustc.status.success(),
        "{}",
        String::from_utf8_lossy(&rustc.stderr)
    );
}

mod assets;
#[cfg(feature = "delivery")]
mod capture;
#[cfg(feature = "delivery")]
mod delivery;
mod inspection;
mod paths;
mod protocol;
mod run;
mod sprite;
#[cfg(feature = "delivery")]
mod supervision;
mod transactions;
mod verification;

use super::process::{BoundedCommand, Process};
use std::time::Duration;

// Keep the two build-heavy tests under their existing nextest resource filters.
#[cfg(feature = "delivery")]
#[test]
fn shot_is_supervised_in_the_helper_directory_and_json_survives_backpressure() {
    supervision::exercise_backpressure();
    capture::exercise_cooked_archive();
}

#[cfg(feature = "delivery")]
#[test]
fn trusted_delivery_streams_logs_and_keeps_compiler_diagnostics_in_json() {
    delivery::exercise_trusted_delivery();
}

fn invalid_path() -> std::ffi::OsString {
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
    invalid
}

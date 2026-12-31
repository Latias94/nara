use super::*;

fn prepare_noisy_run(root: &Path) -> std::path::PathBuf {
    project(root, "");
    let cargo = root.join(format!("cargo-probe{}", std::env::consts::EXE_SUFFIX));
    let source = root.join("run_probe.rs");
    fs::write(&source, include_str!("../../fixtures/run_probe.rs")).unwrap();
    compile_fixture(root, &source, &cargo);
    cargo
}

fn noisy_run(root: &Path, cargo: &Path, format: &[&str]) -> Output {
    let output = Process::backpressure(
        cli(root)
            .env("CARGO", cargo)
            .args(["run", "--trusted"])
            .args(format),
    )
    .finish(Duration::from_secs(10));
    assert!(String::from_utf8_lossy(&output.stderr).contains("build-log"));
    output
}

#[test]
fn spawn_failure_reports_io_despite_unread_stderr() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("missing-game"), []).unwrap();
    let cargo = prepare_noisy_run(tmp.path());
    let output = noisy_run(tmp.path(), &cargo, &["--json"]);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert_eq!(
        payload(&output, false)["diagnostics"][0]["code"],
        "nara.cli.io"
    );
    assert!(!tmp.path().join("game.ready").exists());
}

#[test]
fn failed_game_exit_is_reaped_despite_unread_stderr() {
    let tmp = tempfile::tempdir().unwrap();
    let cargo = prepare_noisy_run(tmp.path());
    let output = noisy_run(tmp.path(), &cargo, &["--json"]);
    assert!(tmp.path().join("game.ready").exists());
    assert_eq!(output.status.code(), Some(1));
    let report = payload(&output, false);
    assert_eq!(report["status"], 17);
    assert_eq!(report["diagnostics"][0]["code"], "nara.run.exit");
}

#[test]
fn human_and_short_failures_exit_with_unread_stderr() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let cargo = prepare_noisy_run(root);
    for missing in [false, true] {
        if missing {
            fs::write(root.join("missing-game"), []).unwrap();
        }
        for format in [&[][..], &["--format", "short"]] {
            let output = noisy_run(root, &cargo, format);
            assert_eq!(output.status.code(), Some(if missing { 3 } else { 1 }));
            let ready = root.join("game.ready");
            assert_eq!(ready.exists(), !missing);
            if !missing {
                fs::remove_file(ready).unwrap();
            }
        }
    }
}

use super::*;

fn noisy_run(root: &Path) -> Output {
    project(root, "");
    let cargo = root.join(format!("cargo-probe{}", std::env::consts::EXE_SUFFIX));
    let source = root.join("run_probe.rs");
    fs::write(&source, include_str!("../../fixtures/run_probe.rs")).unwrap();
    compile_fixture(root, &source, &cargo);
    let output =
        Process::backpressure(
            cli(root)
                .env("CARGO", cargo)
                .args(["run", "--trusted", "--json"]),
        )
        .finish(Duration::from_secs(10));
    assert!(String::from_utf8_lossy(&output.stderr).contains("build-log"));
    output
}

#[test]
fn spawn_failure_reports_io_despite_unread_stderr() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("missing-game"), []).unwrap();
    let output = noisy_run(tmp.path());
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
    let output = noisy_run(tmp.path());
    assert!(tmp.path().join("game.ready").exists());
    assert_eq!(output.status.code(), Some(1));
    let report = payload(&output, false);
    assert_eq!(report["status"], 17);
    assert_eq!(report["diagnostics"][0]["code"], "nara.run.exit");
}

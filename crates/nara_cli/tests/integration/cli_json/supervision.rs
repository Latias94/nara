use super::*;

fn shot(root: &Path, out: &str) -> Command {
    project(
        root,
        "[delivery]\nscenes = ['0193f300-657f-7000-8000-000000000101']\n",
    );
    fs::write(root.join("game.npak"), b"archive fixture").unwrap();
    fs::write(root.join("ref.png"), b"reference fixture").unwrap();
    let helper_path = shot_probe(root);
    let mut command = cli(root);
    command.args([
        "capture",
        "scene",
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
}

#[test]
fn shot_timeout_is_reported() {
    let fixture = tempfile::tempdir().unwrap();
    let result = Process::spawn(shot(fixture.path(), "wait.png").args(["--timeout", "1s"]))
        .finish(Duration::from_secs(10));
    assert_eq!(
        payload(&result, false)["diagnostics"][0]["code"],
        "nara.shot.helper_timeout"
    );
}

#[test]
fn shot_rejects_incomplete_helper_reports() {
    let fixture = tempfile::tempdir().unwrap();
    let result =
        Process::spawn(&mut shot(fixture.path(), "incomplete.png")).finish(Duration::from_secs(10));
    assert_eq!(
        payload(&result, false)["diagnostics"][0]["code"],
        "nara.shot.invalid_helper_report"
    );
}

#[cfg(unix)]
#[test]
fn shot_sigterm_after_ready_interrupts_the_helper() {
    let fixture = tempfile::tempdir().unwrap();
    let mut process = Process::spawn(&mut shot(fixture.path(), "wait.png"));
    process.terminate_when_ready(&fixture.path().join("wait.ready"), Duration::from_secs(10));
    let result = process.finish(Duration::from_secs(10));
    assert_eq!(result.status.code(), Some(3));
    assert_eq!(
        payload(&result, false)["diagnostics"][0]["code"],
        "nara.shot.interrupted"
    );
}

pub(super) fn exercise_backpressure() {
    let fixture = tempfile::tempdir().unwrap();
    let result = Process::backpressure(&mut shot(fixture.path(), "logs.png"))
        .finish(Duration::from_secs(10));
    assert_eq!(
        payload(&result, false)["diagnostics"][0]["code"],
        "nara.shot.fixture"
    );
}

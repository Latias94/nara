use std::sync::atomic::AtomicBool;

use super::*;

fn cook_with_timeout(project: &Path, timeout: Duration) -> ToolOutput {
    let cancelled = AtomicBool::new(false);
    let control = ToolControl::new(&cancelled, timeout);
    control.finish(Tool::Cook, cook(project, &control))
}

#[test]
fn expired_cook_reports_a_structured_timeout() {
    let project = tempfile::tempdir().unwrap();
    std::fs::write(
        project.path().join("nara.toml"),
        "[project]\nname = 'Timeout'\nversion = '0.1.0'\n[delivery]\n",
    )
    .unwrap();
    let report = cook_with_timeout(project.path(), Duration::ZERO);
    assert!(!report.ok);
    assert_eq!(
        report.value["diagnostics"][0]["code"],
        "nara.mcp.cook_timeout"
    );
    assert!(!project.path().join(".nara/game.npak").exists());
}

#[test]
fn bake_deadline_interrupts_the_publication_lock_wait() {
    use std::{fs, sync::mpsc, thread};

    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fs::write(
        root.join("nara.toml"),
        "[project]\nname = 'Fixture'\nversion = '0.1.0'\n",
    )
    .unwrap();
    let state = nara_asset::source::SourceDirectory::open_root(root)
        .unwrap()
        .ensure_dir(".nara")
        .unwrap();
    let lock = state.lock_file("bake-lighting.lock").unwrap();
    lock.lock().unwrap();
    let (send, receive) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(move || {
            let cancelled = AtomicBool::new(false);
            let control = ToolControl::new(&cancelled, Duration::from_millis(300));
            let output = bake_lighting(root, BakeLightingOptions::default(), false, &control);
            let _ = send.send(control.finish(Tool::BakeLighting, output));
        });
        let result = receive.recv_timeout(Duration::from_secs(5));
        drop(lock);
        let result = result.expect("Bake must return before releasing the publication lock");
        assert!(!result.ok);
        assert_eq!(result.value["diagnostics"][0]["code"], "nara.mcp.timeout");
        assert_eq!(result.value["interrupted"], true);
    });
}

#[test]
fn cook_times_out_while_the_import_cache_lock_is_held() {
    use std::{fs, sync::mpsc, thread};

    const SCENE: &str = "0193a100-1111-7000-8000-000000000001";
    let project = tempfile::tempdir().unwrap();
    let path = project.path();
    fs::write(
        path.join("nara.toml"),
        format!(
            "[project]\nname = 'Timeout'\nversion = '0.1.0'\n[delivery]\nscenes = ['{SCENE}']\n"
        ),
    )
    .unwrap();
    fs::write(
        path.join("Cargo.toml"),
        "[package]\nname = 'timeout-fixture'\nversion = '0.1.0'\n",
    )
    .unwrap();
    fs::create_dir(path.join("src")).unwrap();
    fs::write(path.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::create_dir(path.join("assets")).unwrap();
    fs::write(
        path.join("assets/fixture.scene.ron"),
        format!(r#"Scene(version: 1, id: "{SCENE}", entities: [])"#),
    )
    .unwrap();
    fs::write(
        path.join("assets/fixture.scene.ron.meta"),
        format!("AssetMeta(id: \"{SCENE}\", importer: \"nara.scene\", settings: ())"),
    )
    .unwrap();
    let warm = cook_with_timeout(path, Duration::from_secs(10));
    assert!(warm.ok, "{}", warm.value);
    let directory = nara_asset::source::SourceDirectory::open_root(path)
        .unwrap()
        .open_dir(".nara")
        .unwrap()
        .open_dir("cache")
        .unwrap();
    let lock = directory.lock_file(".gc.lock").unwrap();
    lock.lock().unwrap();
    let (send, receive) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(move || {
            let report = cook_with_timeout(path, Duration::from_millis(300));
            let _ = send.send(report);
        });
        let result = receive.recv_timeout(Duration::from_secs(3));
        drop(lock);
        let report = result.expect("Cook must return before releasing the cache lock");
        assert!(!report.ok);
        assert_eq!(
            report.value["diagnostics"][0]["code"], "nara.mcp.cook_timeout",
            "{}",
            report.value
        );
    });
}

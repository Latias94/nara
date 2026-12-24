use std::sync::atomic::AtomicBool;

use super::*;

fn cook_with_timeout(project: &Path, timeout: Duration) -> ToolOutput {
    let cancelled = AtomicBool::new(false);
    let control = ToolControl::new(&cancelled, timeout);
    control.finish(Tool::Asset, cook(project, &control))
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
    assert_eq!(report.value["diagnostics"][0]["code"], "nara.mcp.timeout");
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
            let _ = send.send(control.finish(Tool::Asset, output));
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
fn async_bake_can_be_cancelled_while_the_publication_lock_is_held() {
    use std::{fs, thread, time::Instant};

    use crate::workflow::mcp::{McpOptions, Session};

    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    fs::write(
        root.join("nara.toml"),
        "[project]\nname='Fixture'\nversion='0.1.0'\n",
    )
    .unwrap();
    let state = nara_asset::source::SourceDirectory::open_root(root)
        .unwrap()
        .ensure_dir(".nara")
        .unwrap();
    let lock = state.lock_file("bake-lighting.lock").unwrap();
    lock.lock().unwrap();
    let options = McpOptions {
        trusted: true,
        editor_ipc: false,
    };
    let mut session = Session::new(root, &options, None);
    let flag = AtomicBool::new(false);
    let control = ToolControl::new(&flag, Duration::from_secs(5));
    let before = Instant::now();
    let dispatch = session.call_tool(
        Tool::Asset,
        json!({"op":"bake_lighting", "async":true}),
        &control,
    );
    assert!(before.elapsed() < Duration::from_millis(50));
    let id = dispatch.value["op_id"].as_str().unwrap();
    assert_eq!(dispatch.value["state"], "running");
    let status = session.call_tool(Tool::Session, json!({"op":"status", "op_id":id}), &control);
    assert_eq!(status.value["ops"][0]["state"], "running");
    let cancelled = session.call_tool(Tool::Session, json!({"op":"cancel", "op_id":id}), &control);
    assert_eq!(cancelled.value["ops"][0]["state"], "cancelled");

    let mut delay = Duration::from_millis(1);
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let status = session.call_tool(Tool::Session, json!({"op":"status", "op_id":id}), &control);
        let status = &status.value["ops"][0];
        if status["report_id"].is_string() {
            let report = session.call_tool(
                Tool::Read,
                json!({"report_id":status["report_id"], "expected_revision":status["revision"]}),
                &control,
            );
            let payload: serde_json::Value =
                serde_json::from_str(report.value["chunk"].as_str().unwrap()).unwrap();
            assert_eq!(payload["diagnostics"][0]["code"], "nara.mcp.cancelled");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "bake must stop while the lock is held"
        );
        thread::park_timeout(delay.min(deadline.saturating_duration_since(Instant::now())));
        delay = Duration::from_millis(2);
    }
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
            report.value["diagnostics"][0]["code"], "nara.mcp.timeout",
            "{}",
            report.value
        );
    });
}

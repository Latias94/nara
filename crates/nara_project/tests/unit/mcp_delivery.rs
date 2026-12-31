use std::sync::atomic::AtomicBool;

use nara_core::ProjectWorkspaceLayout;

use super::*;
use crate::workflow::mcp::Tool;

#[test]
fn sprite_atlas_checks_the_entire_rgba_budget_before_decoding_pixels() {
    use crate::workflow::mcp::{McpOptions, Session};
    use nara_asset::image::{encode_rgba8_png, inspect_png_dimensions};
    use std::fs;

    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let options = McpOptions {
        trusted: true,
        editor_ipc: false,
    };
    let mut session = Session::new(root, &options, None);
    let flag = AtomicBool::new(false);
    let control = ToolControl::new(&flag, Duration::from_secs(5));
    let mut pack = |inputs: &[String]| {
        session.call_tool(
            Tool::Asset,
            json!({"op":"sprite_atlas","options":{"inputs":inputs,"out":"atlas.png"}}),
            &control,
        )
    };
    // Valid 4096x4096 RGBA8 IHDR and IDAT prefix, deliberately missing pixel data.
    // Decoding even the first PNG would return a stream error instead of the budget error.
    let header = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x10\0\0\0\x10\0\x08\x06\0\0\0\xf2\xa3\x24\x17\0\0\0\x01IDAT";
    assert_eq!(
        inspect_png_dimensions(header).unwrap().pixel_count(),
        4096 * 4096
    );
    let paths: Vec<_> = (1..=32).map(|i| format!("sprite-{i}.png")).collect();
    for path in &paths {
        fs::write(root.join(path), header).unwrap();
    }
    let rejected = pack(&paths);
    assert!(!rejected.ok);
    let diagnostic = &rejected.value["diagnostics"][0];
    assert_eq!(diagnostic["code"], "nara.mcp.asset");
    let message = diagnostic["message"].as_str().unwrap();
    assert!(
        message.contains("RGBA8") && message.contains("sprite-9.png"),
        "{message}"
    );
    assert!(!root.join("atlas.png").exists());

    for path in &paths[..2] {
        fs::write(root.join(path), encode_rgba8_png(1, 1, &[255; 4]).unwrap()).unwrap();
    }
    let packed = pack(&paths[..2]);
    assert!(packed.ok, "{}", packed.value);
    assert_eq!(packed.value["sprites"].as_array().unwrap().len(), 2);
    inspect_png_dimensions(&fs::read(root.join("atlas.png")).unwrap()).unwrap();
}

fn cook_with_timeout(project: &Path, timeout: Duration) -> ToolOutput {
    let cancelled = AtomicBool::new(false);
    let control = ToolControl::new(&cancelled, timeout);
    control.finish(
        Tool::Asset,
        cook_with_options(project, CookOptions::default(), &control),
    )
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
    assert!(
        !ProjectWorkspaceLayout::new(project.path())
            .cook_archive()
            .exists()
    );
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
    let locks = nara_asset::source::SourceDirectory::open_root(root)
        .unwrap()
        .ensure_nested_dir(ProjectWorkspaceLayout::LOCKS_COMPONENTS)
        .unwrap();
    let lock = locks
        .lock_file(ProjectWorkspaceLayout::BAKE_LIGHTING_LOCK_FILE)
        .unwrap();
    lock.lock().unwrap();
    let (send, receive) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(move || {
            let cancelled = AtomicBool::new(false);
            let control = ToolControl::new(&cancelled, Duration::from_millis(300));
            let output = bake_lighting(root, BakeLightingArgs::default(), &control);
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
    let locks = nara_asset::source::SourceDirectory::open_root(root)
        .unwrap()
        .ensure_nested_dir(ProjectWorkspaceLayout::LOCKS_COMPONENTS)
        .unwrap();
    let lock = locks
        .lock_file(ProjectWorkspaceLayout::BAKE_LIGHTING_LOCK_FILE)
        .unwrap();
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
    assert_eq!(cancelled.value["ops"][0]["state"], "cancel_requested");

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
        .open_nested_dir(ProjectWorkspaceLayout::IMPORT_CACHE_COMPONENTS)
        .unwrap();
    let lock = directory
        .lock_file(ProjectWorkspaceLayout::IMPORT_CACHE_GC_LOCK_FILE)
        .unwrap();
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

#[test]
fn mcp_cook_reuses_isolated_shared_ddc_across_projects() {
    use nara_cook::delivery::SharedDdcConfig;
    use std::fs;

    const SCENE: &str = "0193a100-1111-7000-8000-000000000042";
    let shared = tempfile::tempdir().unwrap();
    let ddc = SharedDdcConfig::read_write(shared.path().to_path_buf());
    let setup = |root: &Path| {
        fs::write(
            root.join("nara.toml"),
            format!(
                "[project]\nname = 'SharedDdc'\nversion = '0.1.0'\n[delivery]\nscenes = ['{SCENE}']\n"
            ),
        )
        .unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = 'shared-ddc-fixture'\nversion = '0.1.0'\n",
        )
        .unwrap();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::create_dir(root.join("assets")).unwrap();
        fs::write(
            root.join("assets/main.scene.ron"),
            format!(r#"Scene(version: 1, id: "{SCENE}", entities: [])"#),
        )
        .unwrap();
        fs::write(
            root.join("assets/main.scene.ron.meta"),
            format!("AssetMeta(id: \"{SCENE}\", importer: \"nara.scene\", settings: ())"),
        )
        .unwrap();
    };
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    setup(first.path());
    setup(second.path());

    let cancelled = AtomicBool::new(false);
    let control = ToolControl::new(&cancelled, Duration::from_secs(10));
    let cold = cook_with_options(
        first.path(),
        CookOptions::default().with_shared_ddc(ddc.clone()),
        &control,
    );
    assert!(cold.ok, "{}", cold.value);
    assert_eq!(cold.value["cache_misses"], 1);
    assert_eq!(cold.value["cache_hits"], 0);

    let warm = cook_with_options(
        second.path(),
        CookOptions::default().with_shared_ddc(ddc),
        &control,
    );
    assert!(warm.ok, "{}", warm.value);
    assert_eq!(warm.value["cache_hits"], 1);
    assert_eq!(warm.value["cache_misses"], 0);
}

#[test]
fn capture_uses_one_validated_deadline_for_the_entire_call() {
    let flag = AtomicBool::new(false);
    let mut outer = ToolControl::new(&flag, TOOL_TIMEOUT);
    outer.deadline -= Duration::from_secs(310);
    let options = |args| {
        serde_json::from_value::<ShotArgs>(args)
            .unwrap()
            .options(Path::new("."))
    };
    assert_eq!(
        options(json!({"out":"frame.png"})).unwrap().timeout,
        TOOL_TIMEOUT
    );
    assert!(options(json!({"out":"frame.png","timeout_secs":3601})).is_err());
    for args in [
        json!({"out":"frame.png","timeout_secs":600}),
        json!({"out":"frame.png","timeout_ms":600000}),
    ] {
        let timeout = options(args).unwrap().timeout;
        let result = outer.capture(timeout, |effective| {
            assert_eq!(
                effective.deadline,
                outer.deadline + Duration::from_secs(300)
            );
            ToolOutput::report(&json!({}), &[])
        });
        assert!(result.ok);
    }
}

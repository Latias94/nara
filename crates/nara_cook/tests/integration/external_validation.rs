use nara_cook::{
    process::ProjectTrust,
    project::AuthoringSession,
    source::{Cancelled, InspectionMode, inspection_catalog},
};
use std::{fs, path::Path, process::Command, thread, time::Duration};

fn session(root: &Path) -> AuthoringSession {
    let tool = format!("validation_tool{}", std::env::consts::EXE_SUFFIX);
    let build = Command::new("rustc")
        .args(["--edition=2024", "tests/fixtures/validation_tool.rs", "-o"])
        .arg(root.join(&tool))
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(root.join("assets/story.story"), b"story").unwrap();
    fs::write(root.join("assets/story.story.meta"),
        r#"AssetMeta(id:"0193a100-1111-7000-8000-000000000001",importer:"studio.story",settings:())"#).unwrap();
    fs::write(
        root.join("nara.toml"),
        format!(
            r#"[project]
name = 'Validation'
version = '0.1.0'
[delivery]
assets = ['0193a100-1111-7000-8000-000000000001']
[[plugins.external_importers.tools]]
tool_id = 'studio.story'
executable = '{tool}'
args = [{}]
extensions = ['story']
version = 'v1'
timeout_ms = 10000
max_stdout_bytes = 8192
max_stderr_bytes = 8192
"#,
            toml::Value::String(root.to_str().unwrap().into())
        ),
    )
    .unwrap();
    AuthoringSession::open_with_trust(root, ProjectTrust::Trusted).unwrap()
}

#[test]
fn cancelled_validation_can_retry_on_the_same_inspection() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let session = session(root);
    let index = session.inspect().unwrap();
    let catalog = inspection_catalog(root, &mut Vec::new()).unwrap();
    let validate = |stop: &mut dyn FnMut() -> bool| {
        index.inspect_dependencies(
            session.manifest().delivery.as_ref(),
            &[],
            Some(&catalog),
            InspectionMode::Validate,
            stop,
        )
    };
    assert!(matches!(
        validate(&mut || root.join("first").exists()),
        Err(Cancelled)
    ));
    fs::write(root.join("release"), []).unwrap();
    let report = validate(&mut || false).unwrap();
    assert!(report.diagnostics.is_empty(), "{:?}", report.diagnostics);
    assert!(root.join("second").exists());
}

#[test]
fn cancelling_one_validation_does_not_stop_a_concurrent_session_peer() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let session = session(root);
    let catalog = inspection_catalog(root, &mut Vec::new()).unwrap();
    let validate = |stop: &mut dyn FnMut() -> bool| {
        session.inspect().unwrap().inspect_dependencies(
            session.manifest().delivery.as_ref(),
            &[],
            Some(&catalog),
            InspectionMode::Validate,
            stop,
        )
    };
    thread::scope(|scope| {
        // Both tools must be alive when the first operation observes cancellation.
        let release = fs::File::create(root.join("release")).unwrap();
        release.lock().unwrap();
        let (started, ready) = std::sync::mpsc::channel();
        let first = scope.spawn(move || {
            let mut started = Some(started);
            validate(&mut || {
                if root.join("first").exists()
                    && let Some(signal) = started.take()
                {
                    signal.send(()).unwrap();
                }
                root.join("second").exists()
            })
        });
        ready
            .recv_timeout(Duration::from_secs(5))
            .expect("first tool did not start");
        assert!(!first.is_finished());
        let second = scope.spawn(|| validate(&mut || false));
        let cancelled = first.join().unwrap();
        drop(release);
        assert!(matches!(cancelled, Err(Cancelled)));
        let report = second.join().unwrap().unwrap();
        assert!(report.diagnostics.is_empty(), "{:?}", report.diagnostics);
    });
}

//! Reusable authoring/delivery fixture helpers for cross-crate integration tests.

#[path = "../examples/support/baozi.rs"]
pub mod baozi;

#[cfg(feature = "2d")]
#[path = "../tests/fixtures/live_maps.rs"]
pub mod live_maps;

use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{Mutex, Once},
};

// The test-fixtures feature can be built without the optional tempfile dependency.
/// Exclusive nested Cargo directory. Hold the guard until all child builds finish.
/// Share it with other owners using an [`Arc`](std::sync::Arc).
#[derive(Debug)]
pub struct FixtureTarget(PathBuf);

impl AsRef<Path> for FixtureTarget {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for FixtureTarget {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            let _ = writeln!(
                std::io::stderr(),
                "failed to clean fixture target {:?}: {error}",
                self.0
            );
        }
    }
}

impl FixtureTarget {
    pub fn new(name: &str) -> Self {
        assert!(std::path::Path::new(name).file_name() == Some(name.as_ref()));
        let root = std::env::var_os("CARGO_TARGET_DIR")
            .filter(|path| !path.is_empty())
            .and_then(|path| std::path::absolute(path).ok())
            .or_else(|| target_from_executable(&std::env::current_exe().ok()?))
            .unwrap_or_else(std::env::temp_dir);
        fs::create_dir_all(&root).expect("create nested Cargo target parent");
        let id = nara_core::identity::try_uuid_v7().expect("allocate fixture ID");
        let path = root.join(format!("{name}-{id}"));
        #[cfg(unix)]
        let created = {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(0o700).create(&path)
        };
        #[cfg(windows)]
        let created = fs::create_dir(&path);
        created.expect("create exclusive fixture target");
        Self(path)
    }
}

static TARGETS: Mutex<Vec<FixtureTarget>> = Mutex::new(Vec::new());

extern "C" fn cleanup_targets() {
    // Never wait for a lock held by another thread during process exit.
    if let Ok(mut targets) = TARGETS.try_lock() {
        targets.clear();
    }
}

/// Create a fresh nested Cargo target retained until normal process exit. Commands
/// copy environment paths, so the caller and its thread may both go away first.
/// Use [`FixtureTarget::new`] for cleanup after the last known user instead.
pub fn fixture_target(name: &str) -> PathBuf {
    static REGISTER: Once = Once::new();
    REGISTER.call_once(|| {
        #[cfg(unix)]
        use libc::atexit;
        #[cfg(windows)]
        unsafe extern "C" {
            fn atexit(callback: extern "C" fn()) -> std::ffi::c_int;
        }
        // SAFETY: the callback and its static registry live for the process lifetime.
        assert_eq!(
            unsafe { atexit(cleanup_targets) },
            0,
            "register fixture cleanup"
        );
    });
    let guard = FixtureTarget::new(name);
    let path = guard.0.clone();
    TARGETS.lock().unwrap().push(guard);
    path
}

#[test]
fn fixture_path_survives_creator_exit_until_process_exit() {
    const MARKER: &str = "NARA_FIXTURE_PATH_RECORD";
    if let Some(record) = std::env::var_os(MARKER) {
        let path = std::thread::spawn(|| fixture_target("handoff"))
            .join()
            .unwrap();
        fs::write(path.join("marker"), b"alive").unwrap();
        assert_eq!(fs::read(path.join("marker")).unwrap(), b"alive");
        fs::write(record, path.to_str().unwrap()).unwrap();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let record = dir.path().join("path");
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "test_fixtures::fixture_path_survives_creator_exit_until_process_exit",
        ])
        .env(MARKER, &record)
        .env("CARGO_TARGET_DIR", dir.path())
        .status()
        .unwrap();
    assert!(status.success());
    assert!(!Path::new(&fs::read_to_string(record).unwrap()).exists());
}

#[test]
fn exclusive_fixture_targets_live_until_the_last_owner_drops() {
    let create = || std::sync::Arc::new(FixtureTarget::new("repeat"));
    let first = std::thread::spawn(create);
    let second = std::thread::spawn(create);
    let targets = [first.join().unwrap(), second.join().unwrap()];
    let paths = targets
        .each_ref()
        .map(|guard| guard.as_ref().as_ref().to_owned());
    assert_ne!(paths[0], paths[1]);
    let owner = targets[0].clone();
    drop(targets);
    assert!(!paths[1].exists());
    fs::write(paths[0].join("marker"), b"alive").unwrap();
    assert_eq!(fs::read(paths[0].join("marker")).unwrap(), b"alive");
    drop(owner);
    assert!(!paths[0].exists());
}

fn target_from_executable(exe: &std::path::Path) -> Option<std::path::PathBuf> {
    exe.parent()?
        .ancestors()
        .find(|path| path.join("CACHEDIR.TAG").is_file())
        .map(std::path::Path::to_owned)
}

#[test]
fn finds_configured_target_above_profile_and_deps() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("CACHEDIR.TAG"), []).unwrap();
    assert_eq!(
        target_from_executable(&root.path().join("triple/debug/deps/suite.exe")).as_deref(),
        Some(root.path())
    );
}

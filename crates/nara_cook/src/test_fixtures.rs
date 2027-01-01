//! Reusable authoring/delivery fixture helpers for cross-crate integration tests.

#[allow(dead_code)]
#[path = "../examples/support/baozi.rs"]
pub mod baozi;

#[cfg(feature = "2d")]
#[path = "../tests/fixtures/live_maps.rs"]
pub mod live_maps;

use std::{cell::RefCell, fs, path::PathBuf};

// The test-fixtures feature can be built without the optional tempfile dependency.
struct FixtureTarget(PathBuf);

impl Drop for FixtureTarget {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("failed to clean fixture target {:?}: {error}", self.0);
        }
    }
}

/// Create a fresh nested Cargo target owned by the calling test thread. Finish all
/// child builds before returning from that thread, including during unwinding.
pub fn fixture_target(name: &str) -> PathBuf {
    thread_local! {
        static TARGETS: RefCell<Vec<FixtureTarget>> = const { RefCell::new(Vec::new()) };
    }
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
    let guard = FixtureTarget(path.clone());
    TARGETS.with_borrow_mut(|targets| targets.push(guard));
    path
}

#[test]
fn fixture_targets_are_exclusive_and_removed_on_thread_exit() {
    let run = || {
        let paths = [fixture_target("repeat"), fixture_target("repeat")];
        for path in &paths {
            fs::File::create_new(path.join("marker")).unwrap();
        }
        paths
    };
    let first = std::thread::spawn(run);
    let second = std::thread::spawn(run);
    let paths = [first.join().unwrap(), second.join().unwrap()].concat();
    assert_eq!(
        paths.iter().collect::<std::collections::HashSet<_>>().len(),
        4
    );
    assert!(paths.iter().all(|path| !path.exists()));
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

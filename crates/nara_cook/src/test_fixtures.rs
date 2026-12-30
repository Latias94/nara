//! Reusable authoring/delivery fixture helpers for cross-crate integration tests.

#[allow(dead_code)]
#[path = "../examples/support/baozi.rs"]
pub mod baozi;

#[cfg(feature = "2d")]
#[path = "../tests/fixtures/live_maps.rs"]
pub mod live_maps;

/// Keep nested Cargo builds isolated from the invoking workspace and each other.
pub fn fixture_target(name: &str) -> std::path::PathBuf {
    let root = std::env::var_os("CARGO_TARGET_DIR")
        .filter(|path| !path.is_empty())
        .and_then(|path| std::path::absolute(path).ok())
        .or_else(|| target_from_executable(&std::env::current_exe().ok()?))
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!("nara-fixtures-{}", std::process::id()))
        });
    root.join("test-fixtures").join(name)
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

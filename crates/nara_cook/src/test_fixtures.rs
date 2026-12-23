//! Reusable authoring/delivery fixture helpers for cross-crate integration tests.

#[allow(dead_code)]
#[path = "../examples/support/baozi.rs"]
pub mod baozi;

/// Keep nested Cargo builds isolated from the invoking workspace and each other.
pub fn fixture_target(name: &str) -> std::path::PathBuf {
    let root = std::env::var_os("CARGO_TARGET_DIR")
        .filter(|path| !path.is_empty())
        .and_then(|path| std::path::absolute(path).ok())
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!("nara-fixtures-{}", std::process::id()))
        });
    root.join("test-fixtures").join(name)
}

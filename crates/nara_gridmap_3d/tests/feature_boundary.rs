//! The featureless grid must stay usable without activating any engine graph.
#[test]
fn featureless_grid_has_no_normal_or_build_dependencies() {
    let mut cargo = std::process::Command::new(env!("CARGO"));
    // Keep this read-only metadata query separate from the parent test build.
    if let Some(target) = std::env::var_os("CARGO_TARGET_DIR") {
        cargo.env(
            "CARGO_TARGET_DIR",
            std::path::PathBuf::from(target).join("feature-query"),
        );
    }
    let output = cargo
        .args([
            "tree",
            "--frozen",
            "--package",
            env!("CARGO_PKG_NAME"),
            "--no-default-features",
            "--edges",
            "normal,build",
            "--prefix",
            "none",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let tree = String::from_utf8(output.stdout).unwrap();
    assert_eq!(tree.lines().count(), 1, "{tree}");
    assert_eq!(tree.split_whitespace().next(), Some(env!("CARGO_PKG_NAME")));
}

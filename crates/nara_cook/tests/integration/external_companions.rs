use nara_cook::{
    delivery::{
        DeliveryError, cook_project, verify_bake_archive, verify_delivery_archive_interruptible,
    },
    process::ProjectTrust,
};
use std::fs;

#[test]
fn large_companion_verifies_on_cold_and_warm_cook_but_not_after_mid_import_edit() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='dialogue'\nversion='0.1.0'\n",
    )
    .unwrap();
    fs::write(assets.join("story.dialogue"), b"stable").unwrap();
    fs::write(assets.join("story.dialogue.meta"),
        r#"AssetMeta(id:"0193a100-1111-7000-8000-000000000001",importer:"studio.dialogue",settings:())"#).unwrap();
    let companion = assets.join("words.bin");
    fs::write(&companion, vec![1; (2 << 20) + 1]).unwrap();
    fs::write(
        assets.join("words.bin.meta"),
        r#"AssetMeta(id:"0193a100-1111-7000-8000-000000000002",importer:"nara.raw",settings:())"#,
    )
    .unwrap();
    fs::write(
        root.join("nara.toml"),
        format!(
            r#"[project]
name = 'Dialogue'
version = '0.1.0'
[delivery]
assets = ['0193a100-1111-7000-8000-000000000001']
[[plugins.external_importers.tools]]
tool_id = 'studio.dialogue'
executable = 'import.sh'
args = [{}]
extensions = ['dialogue']
version = 'v1'
timeout_ms = 10000
max_stdout_bytes = 8192
max_stderr_bytes = 8192
"#,
            toml::Value::String(companion.to_str().unwrap().into())
        ),
    )
    .unwrap();
    fs::write(root.join("import.sh"), r#"#!/bin/sh
set -eu
read -r request
if [ "$(cat in/story.dialogue)" = edit ]; then printf x >> "$1"; fi
wc -c < "$1" > out/result.bin
printf '%s\n' '{"protocol_version":1,"status":"ok","products":[{"kind":"studio.dialogue.v1","path":"result.bin"}],"dependencies":["words.bin"],"diagnostics":[],"tool_fingerprint":"v1"}'
"#).unwrap();
    let cook = || cook_project(root, ProjectTrust::Trusted, || false, |_| {}).unwrap();
    for expected in [(0, 1), (1, 0)] {
        let report = cook();
        assert_eq!((report.cache_hits, report.cache_misses), expected);
        verify_bake_archive(root, &assets).unwrap();
        assert!(
            verify_delivery_archive_interruptible(root, &assets, || false)
                .unwrap()
                .is_some()
        );
    }
    // The warm receipt still covers the entire companion, including same-size edits.
    fs::write(&companion, vec![2; (2 << 20) + 1]).unwrap();
    assert!(matches!(
        verify_bake_archive(root, &assets),
        Err(DeliveryError::RecookRequired(_))
    ));
    fs::write(assets.join("story.dialogue"), b"edit").unwrap();
    assert_eq!(cook().cache_misses, 1);
    assert!(
        matches!(verify_bake_archive(root, &assets), Err(DeliveryError::RecookRequired(error))
        if error.to_string().contains("Cook could not fingerprint all inputs"))
    );
}

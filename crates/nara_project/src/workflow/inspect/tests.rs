use std::fs;

use super::*;

const SCENE: &str = "f2ccaa32-1010-7000-8000-000000000001";

fn manifest() -> ProjectManifest {
    ProjectManifest::parse_toml(&format!(
        "[project]\nname = 'Fixture'\nversion = '1.0.0'\n[delivery]\nscenes = ['{SCENE}']\n"
    ))
    .unwrap()
}

#[test]
fn shot_uuid_and_configured_scene_skip_source_scan() {
    let fixture = tempfile::tempdir().unwrap();
    let absent_project = fixture.path().join("no-source-tree");
    let mut diagnostics = Vec::new();
    for selector in [None, Some(SCENE)] {
        let scene =
            resolve_shot_scene(&absent_project, &manifest(), selector, &mut diagnostics).unwrap();
        assert_eq!(scene.to_string(), SCENE);
    }
    assert!(diagnostics.is_empty());
}

#[test]
fn shot_path_selection_keeps_only_its_asset_diagnostics() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(assets.join("unrelated.bin"), []).unwrap();
    fs::write(assets.join("scene.scene.ron"), []).unwrap();
    let manifest = manifest();

    let mut diagnostics = Vec::new();
    let error =
        resolve_shot_scene(root, &manifest, Some("scene.scene.ron"), &mut diagnostics).unwrap_err();
    let [unresolved, missing] = error.diagnostics() else {
        panic!("unexpected diagnostics: {:?}", error.diagnostics());
    };
    assert_eq!(unresolved.code, "nara.inspect.asset_not_found");
    assert_eq!(missing.code, "nara.assets.missing_sidecar");
    assert_eq!(missing.path.as_deref(), Some("assets/scene.scene.ron"));
    assert!(diagnostics.is_empty());

    fs::write(
        assets.join("scene.scene.ron.meta"),
        format!(r#"AssetMeta(id: "{SCENE}", importer: "nara.scene", settings: ())"#),
    )
    .unwrap();
    let scene = resolve_shot_scene(
        root,
        &manifest,
        Some("assets/scene.scene.ron"),
        &mut diagnostics,
    )
    .unwrap();
    assert_eq!(scene.to_string(), SCENE);
    assert!(diagnostics.is_empty());
    assert!(!assets.join("unrelated.bin.meta").exists());
    assert!(!root.join(".nara").exists());
}

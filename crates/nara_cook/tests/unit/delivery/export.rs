use super::*;

#[cfg(feature = "web-export")]
#[test]
fn web_export_stages_nested_static_files_and_boot_metadata() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path();
    let staging = project.join("staging");
    fs::create_dir(&staging).unwrap();
    for (path, bytes) in [
        ("_framework/dotnet.js", b"export {};".as_slice()),
        ("_framework/runtime/guest.wasm", b"\0asm\x01\0\0\0"),
        (
            "scripts/boot&guest.js",
            b"export async function beforeInit(boot) {}",
        ),
    ] {
        let file = project.join("web/static").join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, bytes).unwrap();
    }
    let manifest = nara_manifest::ProjectManifest::parse_toml(
        "[project]\nname = 'Fixture'\nversion = '0.1.0'\n[delivery]\nweb_static_dir = 'web/static'\nweb_boot_module = 'scripts/boot&guest.js'\nextra_files = ['missing-desktop-library.dll']\n",
    ).unwrap();
    let profile = manifest.delivery.unwrap();
    assert_eq!(
        profile.web_boot_module.as_deref(),
        Some("./scripts/boot&guest.js")
    );
    web::stage_page(
        project,
        &staging,
        &profile,
        &manifest.project.name,
        &mut || false,
    )
    .unwrap();

    let html = fs::read_to_string(staging.join("index.html")).unwrap();
    assert!(
        html.contains(r#"<meta name="nara-boot-module" content="./scripts/boot&amp;guest.js" />"#)
    );
    assert!(html.contains(r#"<meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover" />"#));
    for path in [
        "_framework/dotnet.js",
        "_framework/runtime/guest.wasm",
        "scripts/boot&guest.js",
    ] {
        assert_eq!(
            fs::read(staging.join(path)).unwrap(),
            fs::read(project.join("web/static").join(path)).unwrap()
        );
    }
}

#[cfg(feature = "web-export")]
#[test]
fn web_feature_overrides_preserve_binary_requirements_and_can_be_empty() {
    let root = tempfile::tempdir().unwrap();
    fs::write(
        root.path().join("Cargo.toml"),
        "[package]\nname = 'fixture'\n[[bin]]\nname = 'game'\nrequired-features = ['runtime']\n",
    )
    .unwrap();
    let package = CargoPackage::read(root.path()).unwrap();
    let manifest =
        "[project]\nname = 'Fixture'\nversion = '0.1.0'\n[delivery]\nfeatures = ['native']\n";
    for (override_field, expected) in [
        ("", &["native", "runtime"][..]),
        ("web_features = []", &["runtime"][..]),
        (
            "web_features = ['browser', 'runtime']",
            &["browser", "runtime"][..],
        ),
    ] {
        let profile =
            nara_manifest::ProjectManifest::parse_toml(&format!("{manifest}{override_field}"))
                .unwrap()
                .delivery
                .unwrap();
        let features = |target: ExportTarget| {
            let plan = ExportPlan::resolve(&profile, None, Some(target)).unwrap();
            build_features(&package, "game", &plan.profile.features)
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        assert_eq!(features(ExportTarget::Host), ["native", "runtime"]);
        assert_eq!(features(ExportTarget::Web), expected);
    }
}

#[test]
fn publication_moves_the_complete_directory_and_excludes_a_concurrent_destination() {
    let root = tempfile::tempdir().unwrap();
    let staging = root.path().join("staging");
    let destination = root.path().join("output");
    fs::create_dir(&staging).unwrap();
    fs::create_dir(&destination).unwrap();
    fs::write(staging.join("game"), "exe").unwrap();
    fs::write(staging.join(GAME_ARCHIVE), "assets").unwrap();
    assert!(nara_core::fs::publish_dir_noreplace(&staging, &destination).is_err());
    assert!(fs::read_dir(&destination).unwrap().next().is_none());
    fs::remove_dir(&destination).unwrap();
    nara_core::fs::publish_dir_noreplace(&staging, &destination).unwrap();
    assert!(!staging.exists());
    assert_eq!(fs::read_to_string(destination.join("game")).unwrap(), "exe");
    assert_eq!(
        fs::read_to_string(destination.join(GAME_ARCHIVE)).unwrap(),
        "assets"
    );
}

#[test]
fn schema_selection_respects_cargo_auto_targets_and_caches_the_release_profile() {
    let root = tempfile::tempdir().unwrap();
    let cargo = root.path().join("Cargo.toml");
    let source = root.path().join("src/bin/nara_schema");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("main.rs"), "fn main() {}\n").unwrap();
    let manifest = "[package]\nname = 'fixture'\nversion = '0.1.0'\n";
    fs::write(&cargo, manifest).unwrap();
    let first = CargoPackage::read(root.path()).unwrap();
    assert!(first.has_binary(root.path(), SCHEMA_BINARY));
    fs::write(&cargo, format!("{manifest}autobins = false\n")).unwrap();
    let second = CargoPackage::read(root.path()).unwrap();
    assert!(!second.has_binary(root.path(), SCHEMA_BINARY));
    assert_ne!(
        schema_cache_path(ExportTarget::Host, "fixture", "game", &["desktop"]),
        schema_cache_path(ExportTarget::Host, "fixture", "game", &["arena", "desktop"])
    );
}

use std::fs;

use nara_asset::AssetScanMode;

use super::*;

#[test]
fn check_validates_manifests_before_discovering_assets() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let source = "[project]\nname = 'My Game'\nversion = '0.1.0'\n";
    let nara_manifest = project.join("nara.toml");
    let cargo_manifest = project.join("Cargo.toml");
    fs::write(&nara_manifest, source).unwrap();
    fs::write(
        &cargo_manifest,
        "[package]\nname = 'my-game'\ndefault-run = 'demo'\n\
         [[bin]]\nname = 'demo'\nrequired-features = ['desktop']\n",
    )
    .unwrap();
    check_project(project).unwrap();
    let package = CargoPackage::read(project).unwrap();
    assert_eq!(package.name(), "my-game");
    assert_eq!(package.default_binary(), "demo");
    assert_eq!(package.required_features("demo"), ["desktop"]);

    for invalid_section in [
        "\n[paths]\nassets = '../outside'",
        "\n[paths]\nassets = 'art\\sprites'",
        "\n[window]\nwidth = 0",
        "\n[window]\nheight = 4294967296",
        "\n[window]\ntitle = ' '",
        "\n[profiles.desktop]",
    ] {
        fs::write(&nara_manifest, format!("{source}{invalid_section}\n")).unwrap();
        assert!(matches!(
            check_project(project),
            Err(ProjectCheckError::Parse { path, .. }) if path == nara_manifest
        ));
    }
    fs::write(&nara_manifest, source).unwrap();
    fs::write(&cargo_manifest, "[workspace]\n").unwrap();
    assert!(matches!(
        check_project(project),
        Err(ProjectCheckError::Parse { path, .. }) if path == cargo_manifest
    ));
}

#[test]
fn check_discovers_and_reuses_asset_sidecars() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    fs::write(
        project.join("nara.toml"),
        "[project]\nname = 'My Game'\nversion = '0.1.0'\n[paths]\nassets = 'content'\n",
    )
    .unwrap();
    fs::write(project.join("Cargo.toml"), "[package]\nname = 'my-game'\n").unwrap();
    fs::create_dir(project.join("content")).unwrap();
    let sources = [
        ("content/player.png", "nara.image"),
        ("content/ship.glb", "nara.baozi"),
        ("content/ship.GLTF", "nara.baozi"),
        ("content/ship.obj", "nara.baozi"),
        ("content/ship.PLY", "nara.baozi"),
        ("content/ship.stl", "nara.baozi"),
    ];
    for (path, _) in sources {
        fs::write(project.join(path), []).unwrap();
    }

    let scan = || {
        ProjectAssetDatabase::scan(
            project,
            &[AssetSourcePath::new("content").unwrap()],
            AssetScanMode::ReadOnly,
        )
        .unwrap()
    };
    assert_eq!(check_project(project).unwrap().len(), sources.len());
    check_project_with_options(project, CheckOptions { fix_sidecars: true }).unwrap();
    let admitted = scan();
    for (path, importer) in sources {
        let record = admitted
            .record_for_path(&AssetSourcePath::new(path).unwrap())
            .unwrap();
        assert_eq!(record.meta().unwrap().importer(), importer, "{path}");
    }
    check_project(project).unwrap();
    assert_eq!(scan(), admitted);
}

#[cfg(feature = "delivery")]
#[test]
fn delivery_deduplicates_by_root_code_even_when_messages_change() {
    use crate::delivery::DeliveryError;
    let id: nara_core::AssetId = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let owner: nara_core::AssetId = "0193a100-1111-7000-8000-000000000002".parse().unwrap();
    let error = DeliveryError::Dependency {
        chain: vec![
            nara_asset::AssetProductRef::primary(owner),
            nara_asset::AssetProductRef::primary(id),
        ],
        source: Box::new(DeliveryError::Asset {
            id,
            path: "assets/test.png".into(),
            message: "invalid image".into(),
        }),
    };
    let mut inventory = Diagnostic::from(error.root_error());
    inventory.message = "inventory rejected the header".into();
    let mut other = inventory.clone();
    other.code = "nara.import.other".into();
    let mut entries = vec![inventory];
    append_delivery_diagnostics(&mut entries, vec![Diagnostic::from(&error), other.clone()]);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].dependency_chain.len(), 2);
    assert_eq!(entries[1], other);
}

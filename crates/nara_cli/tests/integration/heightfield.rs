use nara_asset::{AssetScanMode, AssetSourcePath, ProjectAssetDatabase};
use nara_cook::{delivery::cook_project, process::ProjectTrust};
use nara_core::AssetId;
use std::{fs, path::Path};

const SOURCE: &str = "assets/terrain/hill.heightfield.ron";
const INLINE: &str = r#"(
    version: 1,
    size: (4.0, 2.0),
    height_scale: 2.0,
    data: Grid(rows: 2, columns: 2, heights: [0.0, 2.0, 1.0, 9.0]),
)"#;

fn project(root: &Path, source: &str) -> AssetId {
    fs::create_dir_all(root.join("assets/terrain")).unwrap();
    fs::write(root.join(SOURCE), source).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = 'terrain-fixture'\nversion = '0.1.0'\n",
    )
    .unwrap();
    let asset_root = AssetSourcePath::new("assets").unwrap();
    let database =
        ProjectAssetDatabase::scan(root, &[asset_root], AssetScanMode::Discover).unwrap();
    let record = database
        .record_for_path(&AssetSourcePath::new(SOURCE).unwrap())
        .unwrap();
    assert_eq!(record.meta().unwrap().importer(), "nara.heightfield");
    let id = record.stable_id();
    fs::write(
        root.join("nara.toml"),
        format!("[project]\nname = 'Terrain fixture'\nversion = '0.1.0'\n[delivery]\nassets = ['{id}']\n"),
    )
    .unwrap();
    id
}

#[test]
fn inspect_and_check_report_heightfield_products_and_reject_invalid_sources() {
    use std::process::Command;

    let root = tempfile::tempdir().unwrap();
    let id = project(root.path(), INLINE);
    let cli = |args: &[&str], success| {
        let output = Command::new(env!("CARGO_BIN_EXE_nara"))
            .current_dir(root.path())
            .args(args)
            .output()
            .unwrap();
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(output.status.success(), success, "{report}");
        assert_eq!(report["ok"], success);
        report
    };
    let inspect = [
        "inspect",
        ".",
        "--asset",
        "terrain/hill.heightfield.ron",
        "--json",
    ];
    let report = cli(&inspect, true);
    assert_eq!(report["asset_id"], id.to_string());
    assert_eq!(report["products"][0]["kind"], "heightfield");
    assert_eq!(report["heightfield"]["rows"], 2);
    assert_eq!(report["heightfield"]["columns"], 2);
    assert_eq!(
        report["heightfield"]["height_range"],
        serde_json::json!([0.0, 18.0])
    );
    assert!(!root.path().join(".nara").exists());

    for (source, message) in [
        ("broken RON".to_owned(), "heightfield"),
        (INLINE.replace("version: 1", "version: 2"), "version 2"),
        (INLINE.replace("rows: 2", "rows: 1"), "two rows"),
    ] {
        fs::write(root.path().join(SOURCE), source).unwrap();
        let report = cli(&inspect, false);
        assert!(
            report["diagnostics"].to_string().contains(message),
            "{report}"
        );
        let report = cli(&["check", ".", "--json"], false);
        assert!(
            report["diagnostics"].to_string().contains(message),
            "{report}"
        );
        assert!(cook_project(root.path(), ProjectTrust::Untrusted, || false, |_| {}).is_err());
    }
}

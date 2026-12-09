#![cfg(all(
    feature = "delivery",
    any(target_os = "linux", target_os = "macos", windows)
))]

use std::{fs, path::Path};

use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetPlugin, AssetProductRef, AssetScanMode, AssetSourcePath, Assets,
    Heightfield3dAsset, Heightfield3dLoader, IMAGE_IMPORTER, ImportedBundle, NpakEntryKind,
    ProjectAssetDatabase, RuntimeAssetSource, cooked::NpakArchive, load_asset_sync,
};
use nara_core::{AssetId, Vec2};
use nara_project::workflow::{
    ProjectTrust, check_project,
    delivery::{
        DeliveryError, DeliveryReport, cook_project, cook_project_with_importers, default_importers,
    },
    inspect::inspect_asset,
};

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
    let id = AssetId::try_from_uuid(record.stable_id().as_uuid()).unwrap();
    fs::write(
        root.join("nara.toml"),
        format!("[project]\nname = 'Terrain fixture'\nversion = '0.1.0'\n[delivery]\nassets = ['{id}']\n"),
    )
    .unwrap();
    id
}

fn cook(root: &Path, hits: usize, misses: usize) -> DeliveryReport {
    let report = cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    assert_eq!((report.cache_hits, report.cache_misses), (hits, misses));
    report
}

fn load(report: &DeliveryReport, id: AssetId) -> Heightfield3dAsset {
    let archive = NpakArchive::open(&report.archive).unwrap();
    let bytes = archive.read_kind(id, NpakEntryKind::Heightfield).unwrap();
    assert_eq!(&bytes[..6], b"NTER\x01\x00");
    assert_eq!(archive.entry(id).unwrap().kind.to_wire(), 28);

    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.register_asset_loader(Heightfield3dLoader).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(archive.into()))
        .unwrap();
    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<Heightfield3dAsset>(world, id).unwrap();
    let field = world
        .resource::<Assets<Heightfield3dAsset>>()
        .get(handle)
        .unwrap();
    assert_eq!(field.encode_cooked().unwrap(), bytes);
    field.clone()
}

#[test]
fn discovered_inline_heightfield_cooks_and_loads_through_npak() {
    let root = tempfile::tempdir().unwrap();
    let id = project(root.path(), INLINE);
    assert!(check_project(root.path()).unwrap().is_empty());
    let report = cook(root.path(), 0, 1);
    assert_eq!(report.assets, 1);
    let field = load(&report, id);
    assert_eq!((field.rows(), field.columns()), (2, 2));
    assert_eq!(field.size(), Vec2::new(4.0, 2.0));
    assert_eq!(field.height_scale(), 2.0);
    assert_eq!(field.heights().as_ref(), &[0.0, 2.0, 1.0, 9.0]);
    assert_eq!(field.sample_height(-1.0, -0.5), Some(1.5));
    assert_eq!(field.sample_height(1.0, 0.5), Some(10.5));
    assert_eq!(field.sample_height(0.0, 0.0), Some(3.0));
    assert_eq!(
        load(&cook(root.path(), 1, 0), id).encode_cooked().unwrap(),
        field.encode_cooked().unwrap()
    );
}

#[test]
fn png_heightfield_keeps_sixteen_bit_samples_and_invalidates_on_companion_edits() {
    let root = tempfile::tempdir().unwrap();
    let maps = root.path().join("assets/maps");
    fs::create_dir_all(&maps).unwrap();
    let png = maps.join("height.png");
    fs::write(&png, include_bytes!("fixtures/heightfield_luma16.png")).unwrap();
    let id = project(
        root.path(),
        r#"(
            version: 1,
            size: (4.0, 2.0),
            height_scale: 0.25,
            data: Image(path: "../maps/height.png", min_height: -10.0, max_height: 65525.0),
        )"#,
    );
    assert!(check_project(root.path()).unwrap().is_empty());
    let report = cook(root.path(), 0, 1);
    assert_eq!(report.assets, 1, "heightmap is an import input only");
    let field = load(&report, id);
    assert_eq!((field.rows(), field.columns()), (2, 3));
    assert_eq!(
        field.heights().as_ref(),
        &[-10.0, -9.0, 65525.0, 32758.0, 246.0, 12335.0]
    );
    assert_eq!(field.sample_height(-2.0, -1.0), Some(-2.5));
    assert_eq!(field.sample_height(0.0, -1.0), Some(-2.25));
    assert_eq!(field.sample_height(0.0, 1.0), Some(61.5));
    assert_eq!(field.sample_height(2.0, 1.0), Some(3083.75));
    let baseline = field.encode_cooked().unwrap();
    assert_eq!(
        load(&cook(root.path(), 1, 0), id).encode_cooked().unwrap(),
        baseline
    );

    let changed = include_bytes!("fixtures/heightfield_luma16_edited.png");
    assert_eq!(fs::metadata(&png).unwrap().len(), changed.len() as u64);
    fs::write(&png, changed).unwrap();
    let field = load(&cook(root.path(), 0, 1), id);
    assert_eq!(field.sample_height(0.0, 1.0), Some(61.75));
    assert_ne!(field.encode_cooked().unwrap(), baseline);
    let inspected = inspect_asset(root.path(), &id.to_string()).unwrap();
    assert!(inspected.ok);
    assert_eq!(inspected.products[0].kind, NpakEntryKind::Heightfield);
}

#[test]
fn delivery_rejects_invalid_nter_from_a_registered_importer() {
    let root = tempfile::tempdir().unwrap();
    project(root.path(), INLINE);
    let sidecar = root.path().join(format!("{SOURCE}.meta"));
    let meta = fs::read_to_string(&sidecar).unwrap();
    fs::write(
        &sidecar,
        meta.replace("nara.heightfield", "fixture.heightfield"),
    )
    .unwrap();
    let mut bytes = Heightfield3dAsset::flat(2, 2, Vec2::ONE, 0.0)
        .unwrap()
        .encode_cooked()
        .unwrap();
    bytes[4] = 2;
    let mut importers = default_importers().unwrap();
    importers
        .register_path_independent_adapter("fixture.heightfield", "1", move |_, context| {
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                NpakEntryKind::Heightfield,
                bytes.clone(),
                Vec::new(),
            ))
        })
        .unwrap();

    let error = cook_project_with_importers(
        root.path(),
        ProjectTrust::Untrusted,
        importers,
        || false,
        |_| {},
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("unsupported NTER version 2"),
        "{error}"
    );
}

#[test]
fn scene_and_prefab_heightfield_links_reject_images() {
    const DOCUMENT: &str = "0193f990-1111-7000-8000-000000000001";
    const ENTITY: &str = "0193f990-1111-7000-8000-000000000002";
    const IMAGE: &str = "0193f990-1111-7000-8000-000000000003";
    for (kind, role, setting) in [("Scene", "scene", "scenes"), ("Prefab", "prefab", "assets")] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let heightfield = project(root, INLINE);
        fs::write(root.join("nara.toml"), format!("[project]\nname = 'Terrain fixture'\nversion = '0.1.0'\n[delivery]\n{setting} = ['{DOCUMENT}']\n")).unwrap();
        let assets = root.join("assets");
        fs::write(
            assets.join("image.png"),
            include_bytes!("fixtures/baozi_extended/pixel.png"),
        )
        .unwrap();
        fs::write(
            assets.join("image.png.meta"),
            format!(r#"AssetMeta(id: "{IMAGE}", importer: "{IMAGE_IMPORTER}", settings: ())"#),
        )
        .unwrap();
        let path = assets.join(format!("world.{role}.ron"));
        fs::write(
            path.with_extension("ron.meta"),
            format!(r#"AssetMeta(id: "{DOCUMENT}", importer: "nara.{role}", settings: ())"#),
        )
        .unwrap();
        for source in ["nara.Terrain3dSource", "nara.FoliageField3dSource"] {
            let document = format!(
                r#"{kind}(version: 1, id: "{DOCUMENT}", entities: [(
                id: "{ENTITY}", name: "World", components: {{"{source}": (heightfield: "{IMAGE}")}},
            )])"#
            );
            fs::write(&path, &document).unwrap();
            let error = cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap_err();
            assert!(
                matches!(
                    error,
                    DeliveryError::WrongProductKind { owner, reference, expected: NpakEntryKind::Heightfield, actual: NpakEntryKind::Image }
                        if owner == AssetProductRef::primary(DOCUMENT.parse().unwrap())
                            && reference == AssetProductRef::primary(IMAGE.parse().unwrap())
                ),
                "{kind} {source}: {error}"
            );

            fs::write(&path, document.replace(IMAGE, &heightfield.to_string())).unwrap();
            let result = cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
            let archive = NpakArchive::open(&result.archive).unwrap();
            assert!(
                archive
                    .read_kind(heightfield, NpakEntryKind::Heightfield)
                    .is_ok()
            );
        }
    }
}

#[test]
fn check_rejects_missing_heightmap_companions_and_keeps_the_source_location() {
    let root = tempfile::tempdir().unwrap();
    let id = project(
        root.path(),
        r#"(
        version: 1, size: (4.0, 2.0),
        data: Image(path: "missing.png", min_height: 0.0, max_height: 1.0),
    )"#,
    );
    let diagnostics = check_project(root.path()).unwrap();
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].path.as_deref(), Some(SOURCE));
    assert_eq!(diagnostics[0].asset_id, Some(id));
    assert!(diagnostics[0].message.contains("missing.png"));
    assert!(inspect_asset(root.path(), &id.to_string()).is_err());
    assert!(cook_project(root.path(), ProjectTrust::Untrusted, || false, |_| {}).is_err());
}

#[cfg(feature = "replay")]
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

use std::{fs, sync::Arc};

use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetPlugin, AssetScanMode, AssetSourcePath, ProjectAssetDatabase,
    RuntimeAssetSource, load_asset_sync,
};
use nara_core::{AssetId, Vec3};
use nara_nav::{Nav3dPlugin, NavMeshAsset, NavMeshQuery};

use super::{NpakArchive, NpakEntryKind, ProjectTrust, cook_project, fixture};

#[test]
fn discovered_nav_recipe_cooks_and_loads_through_the_shipping_asset_api() {
    let directory = tempfile::tempdir().unwrap();
    let project = directory.path();
    fixture(project);
    fs::write(
        project.join("assets/service.nav.ron"),
        "(geometry: [Cuboid(center: (0.0, -0.15, 0.0), half_extents: (4.0, 0.15, 4.0))])",
    )
    .unwrap();
    let roots = [AssetSourcePath::new("assets").unwrap()];
    let database = ProjectAssetDatabase::scan(project, &roots, AssetScanMode::Discover).unwrap();
    let record = database
        .record_for_path(&AssetSourcePath::new("assets/service.nav.ron").unwrap())
        .unwrap();
    assert_eq!(record.meta().unwrap().importer(), "nara.nav-mesh");
    let id = AssetId::try_from_uuid(record.stable_id().as_uuid()).unwrap();
    fs::write(
        project.join("nara.toml"),
        format!("[project]\nname = 'Navigation fixture'\nversion = '0.1.0'\n[delivery]\nassets = ['{id}']\n"),
    )
    .unwrap();

    let report = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let archive = NpakArchive::from_bytes(fs::read(&report.archive).unwrap()).unwrap();
    let bytes = archive.read_kind(id, NpakEntryKind::NavMesh).unwrap();
    assert_eq!(&bytes[..4], b"NNAV");

    let mut app = App::new();
    app.add_plugins((AssetPlugin, Nav3dPlugin)).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak(&report.archive).unwrap())
        .unwrap();
    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<NavMeshAsset>(world, id).unwrap();
    let mesh = world
        .resource::<nara_asset::Assets<NavMeshAsset>>()
        .get(handle)
        .unwrap();
    assert_eq!(mesh.encode_cooked(), bytes);
    let query = NavMeshQuery::new(Arc::new(mesh.clone())).unwrap();
    let path = query.find_path(Vec3::NEG_X, Vec3::X, 0.3).unwrap();
    assert!(path.points()[0].abs_diff_eq(query.project(Vec3::NEG_X, 0.3).unwrap(), 0.001));
    assert!(
        path.points()
            .last()
            .unwrap()
            .abs_diff_eq(query.project(Vec3::X, 0.3).unwrap(), 0.001)
    );
}

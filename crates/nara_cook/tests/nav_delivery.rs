#![cfg(all(
    any(feature = "2d", feature = "3d"),
    any(target_os = "linux", target_os = "macos", windows)
))]

use std::{fs, sync::Arc};

use nara_app::App;
use nara_asset::{
    Asset, AssetAppExt, AssetPlugin, AssetProductRef, AssetScanMode, AssetSourcePath, Assets,
    NpakEntryKind, ProjectAssetDatabase, RuntimeAssetSource, cooked::NpakArchive,
    evict_runtime_asset, load_asset_sync, load_dependency_sync,
};
use nara_cook::{delivery::cook_project, process::ProjectTrust};
use nara_core::AssetId;

#[test]
fn cooks_and_loads_the_navigation_dimensions_enabled_by_the_profile() {
    let directory = tempfile::tempdir().unwrap();
    let project = directory.path();
    fs::create_dir(project.join("assets")).unwrap();
    let recipes = [
        #[cfg(feature = "2d")]
        (
            "assets/station.nav2d.ron",
            nara_asset::NAV_MESH_2D_IMPORTER,
            "(version: 1, walkable: [[(-4.0, -4.0), (4.0, -4.0), (4.0, 4.0), (-4.0, 4.0)]])",
        ),
        #[cfg(feature = "3d")]
        (
            "assets/station.nav3d.ron",
            nara_asset::NAV_MESH_3D_IMPORTER,
            "(version: 1, geometry: [Cuboid(center: (0.0, -0.15, 0.0), half_extents: (4.0, 0.15, 4.0))])",
        ),
    ];
    for (path, _, source) in recipes {
        fs::write(project.join(path), source).unwrap();
    }

    let roots = [AssetSourcePath::new("assets").unwrap()];
    let database = ProjectAssetDatabase::scan(project, &roots, AssetScanMode::Discover).unwrap();
    let ids = recipes.map(|(path, importer, _)| {
        let record = database
            .record_for_path(&AssetSourcePath::new(path).unwrap())
            .unwrap();
        assert_eq!(record.meta().unwrap().importer(), importer);
        record.stable_id()
    });
    let assets = ids.map(|id| format!("'{id}'")).join(", ");
    fs::write(
        project.join("nara.toml"),
        format!("[project]\nname = 'Navigation fixture'\nversion = '0.1.0'\n[delivery]\nassets = [{assets}]\n"),
    )
    .unwrap();

    let report = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let archive = NpakArchive::open(&report.archive).unwrap();
    assert_eq!(archive.entries().len(), ids.len());
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    #[cfg(feature = "2d")]
    app.add_plugin(nara_nav::Nav2dPlugin).unwrap();
    #[cfg(feature = "3d")]
    app.add_plugin(nara_nav::Nav3dPlugin).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak(&report.archive).unwrap())
        .unwrap();

    #[cfg(feature = "2d")]
    {
        use nara_core::Vec2;
        use nara_nav::{NavMesh2dAsset, NavMesh2dQuery, NavQueryFilter};

        let id = ids[0];
        let bytes = archive.read_kind(id, NpakEntryKind::NavMesh2d).unwrap();
        assert_eq!(&bytes[..12], b"NNAV\x01\0\0\0\x02\0\0\0");
        assert!(archive.read_kind(id, NpakEntryKind::NavMesh3d).is_err());
        let asset = load_both::<NavMesh2dAsset>(&mut app, id);
        assert_eq!(asset.encode_cooked(), bytes);
        let path = NavMesh2dQuery::new(Arc::new(asset))
            .unwrap()
            .find_path(Vec2::NEG_X, Vec2::X, &NavQueryFilter::default())
            .unwrap();
        assert_eq!(path.points(), &[Vec2::NEG_X, Vec2::X]);
    }
    #[cfg(feature = "3d")]
    {
        use nara_core::Vec3;
        use nara_nav::{NavMesh3dAsset, NavMesh3dQuery};

        let id = *ids.last().unwrap();
        let bytes = archive.read_kind(id, NpakEntryKind::NavMesh3d).unwrap();
        assert_eq!(&bytes[..12], b"NNAV\x01\0\0\0\x03\0\0\0");
        assert!(archive.read_kind(id, NpakEntryKind::NavMesh2d).is_err());
        let asset = load_both::<NavMesh3dAsset>(&mut app, id);
        assert_eq!(asset.encode_cooked(), bytes);
        let query = NavMesh3dQuery::new(Arc::new(asset)).unwrap();
        let path = query.find_path(Vec3::NEG_X, Vec3::X, 0.3).unwrap();
        assert!(path.points()[0].abs_diff_eq(query.project(Vec3::NEG_X, 0.3).unwrap(), 0.001));
        assert!(
            path.points()
                .last()
                .unwrap()
                .abs_diff_eq(query.project(Vec3::X, 0.3).unwrap(), 0.001)
        );
    }
}

fn load_both<T: Asset + Clone>(app: &mut App, id: AssetId) -> T {
    let world = app.world_mut().unwrap();
    let dependency = load_dependency_sync(world, id).unwrap();
    evict_runtime_asset::<T>(world, AssetProductRef::primary(id))
        .unwrap()
        .expect("kind-based loading publishes the expected asset type");
    let typed = load_asset_sync::<T>(world, id).unwrap();
    assert_eq!(typed.id(), dependency);
    world.resource::<Assets<T>>().get(typed).unwrap().clone()
}

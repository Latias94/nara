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

#[test]
fn nav_recipe_cache_tracks_scene_and_prefab_source_changes() {
    let directory = tempfile::tempdir().unwrap();
    let project = directory.path();
    let assets = project.join("assets");
    fs::create_dir(&assets).unwrap();
    let nav: AssetId = "0193a100-1111-7000-8000-000000000041".parse().unwrap();
    let scene = "0193a100-1111-7000-8000-000000000042";
    let prefab = "0193a100-1111-7000-8000-000000000043";
    fs::write(
        project.join("nara.toml"),
        format!("[project]\nname = 'Navigation fixture'\nversion = '0.1.0'\n[delivery]\nassets = ['{nav}']\n"),
    )
    .unwrap();
    let recipe = assets.join("service.nav.ron");
    fs::write(&recipe, r#"(scenes: ["room.scene.ron"])"#).unwrap();
    fs::write(
        recipe.with_file_name("service.nav.ron.meta"),
        format!(r#"AssetMeta(id: "{nav}", importer: "nara.nav-mesh", settings: ())"#),
    )
    .unwrap();
    let room = |offset| {
        format!(
            r#"Scene(version: 1, id: "{scene}", assets: {{
                "station": (id: "{prefab}", hint: "station.prefab.ron"),
            }}, entities: [
                (id: "0193a100-1111-7000-8000-000000000044", name: "Deck", components: {{
                    "nara.Transform3d": (translation: (0.0, -0.15, 0.0)),
                    "nara.Collider3dSource": (half_extents: (4.0, 0.15, 4.0)),
                }}),
                (id: "0193a100-1111-7000-8000-000000000045", name: "Station", prefab: "@station",
                 overrides: {{
                    "nara.Transform3d.translation": (0.0, 0.70, {offset}),
                    "game.StationTuning.cooldown": 2.0,
                 }}),
            ])"#
        )
    };
    let station = |depth, transform_version| {
        format!(
            r#"Prefab(version: 1, id: "{prefab}", entities: [
                (id: "0193a100-1111-7000-8000-000000000046", name: "Station", components: {{
                    "nara.Transform3d": (),
                    "nara.Collider3dSource": (half_extents: (0.65, 0.70, {depth})),
                    "game.StationTuning": (cooldown: 1.0),
                }}, component_versions: {{"nara.Transform3d": {transform_version}}}),
            ])"#
        )
    };
    let room_path = assets.join("room.scene.ron");
    let station_path = assets.join("station.prefab.ron");
    fs::write(&room_path, room("2.60")).unwrap();
    fs::write(&station_path, station("0.65", 1)).unwrap();
    fs::write(
        station_path.with_file_name("station.prefab.ron.meta"),
        format!(r#"AssetMeta(id: "{prefab}", importer: "nara.prefab", settings: ())"#),
    )
    .unwrap();
    let roots = [AssetSourcePath::new("assets").unwrap()];
    ProjectAssetDatabase::scan(project, &roots, AssetScanMode::Discover).unwrap();

    let cook = |hits, misses| {
        let report = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
        assert_eq!((report.cache_hits, report.cache_misses), (hits, misses));
        NpakArchive::open(&report.archive)
            .unwrap()
            .read_kind(nav, NpakEntryKind::NavMesh)
            .unwrap()
    };
    let route = |bytes: &[u8]| {
        NavMeshQuery::new(Arc::new(NavMeshAsset::from_cooked(bytes).unwrap()))
            .unwrap()
            .find_path(Vec3::NEG_X * 2.5, Vec3::X * 2.5, 0.3)
            .unwrap()
    };
    let baseline = cook(0, 1);
    assert_eq!(cook(1, 0), baseline);
    assert_eq!(route(&baseline).points().len(), 2);

    fs::write(&room_path, room("0.0")).unwrap();
    let moved = cook(0, 1);
    assert_ne!(moved, baseline);
    assert!(route(&moved).points().len() > 2);

    fs::write(&station_path, station("1.40", 1)).unwrap();
    let resized = cook(0, 1);
    assert_ne!(resized, moved);
    assert!(
        route(&resized)
            .points()
            .iter()
            .any(|point| point.z.abs() >= 1.40)
    );
    assert_eq!(cook(1, 0), resized);

    fs::write(&station_path, station("1.40", 2)).unwrap();
    let error = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("cannot apply override 'nara.Transform3d.translation'"),
        "{error}"
    );
}

use std::{fs, sync::Arc};

use nara_asset::{AssetScanMode, AssetSourcePath, ProjectAssetDatabase};
use nara_core::{AssetId, Vec3};
use nara_nav::{NavMesh3dAsset, NavMesh3dQuery};

use super::{NpakArchive, NpakEntryKind, ProjectTrust, cook_project};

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
    let recipe = assets.join("service.nav3d.ron");
    fs::write(&recipe, r#"(scenes: ["room.scene.ron"])"#).unwrap();
    fs::write(
        recipe.with_file_name("service.nav3d.ron.meta"),
        format!(r#"AssetMeta(id: "{nav}", importer: "nara.nav-mesh-3d", settings: ())"#),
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
            .read_kind(nav, NpakEntryKind::NavMesh3d)
            .unwrap()
    };
    let route = |bytes: &[u8]| {
        NavMesh3dQuery::new(Arc::new(NavMesh3dAsset::from_cooked(bytes).unwrap()))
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

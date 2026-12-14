//! Exercises the review's Cornell box delivery workflow with real light bakes.
use nara_cook::baked_scene::{SceneFreshness, freshness_filename};
use nara_scene::authoring::PrefabInstance;

use super::*;

const SOURCE: &str = "assets/box.scene.ron";

fn options() -> BakeLightingOptions {
    BakeLightingOptions {
        scene: Some(SOURCE.into()),
        samples: 1,
        bounces: 1,
        atlas_size: 64,
        ..Default::default()
    }
}

fn select(root: &Path, entry: &str, settings: &str) {
    fs::write(
        root.join("nara.toml"),
        format!("[project]\nname = 'Box'\nversion = '0.1.0'\n[delivery]\nscenes = ['{entry}']\n{settings}"),
    )
    .unwrap();
}

fn add_respawn(root: &Path) -> EntityUuid {
    let spawn = entity(223);
    edit_scene(&root.join(SOURCE), |scene| {
        let mut object = SceneEntity::new(spawn, "RespawnPoint");
        object.set(&Transform3d::from_xyz(3., 1., 0.)).unwrap();
        scene.entities.push(object);
    });
    spawn
}

fn assert_stale(root: &Path, baked: &str, dependency: &str) {
    let error = try_cook(root).unwrap_err();
    let DeliveryError::StaleBakedScene {
        id,
        authored_scene_path,
        first_changed_dependency,
        delivery_scenes,
        ..
    } = &error
    else {
        panic!("expected stale baked scene, got {error:?}");
    };
    assert_eq!(id.to_string(), baked);
    assert_eq!(authored_scene_path, SOURCE);
    assert_eq!(first_changed_dependency, dependency);
    assert!(matches!(
        &delivery_scenes[0].freshness,
        SceneFreshness::Stale { first_changed_dependency, .. } if first_changed_dependency == dependency
    ));
    assert!(
        error
            .to_string()
            .contains("Re-cook the authored scene and re-bake")
    );
}

fn deliver(baked_entry: bool, rebake: bool) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fixture(root);
    let report = json(run(root, options()));
    let baked = report["scenes"][0]["baked_asset_id"].as_str().unwrap();
    let original = read_output(root, &report);
    let entry = if baked_entry { baked } else { SCENE };
    select(root, entry, "");
    let spawn = add_respawn(root);
    if baked_entry && !rebake {
        let archive = fs::read(root.join(".nara/game.npak")).unwrap();
        assert_stale(root, baked, SOURCE);
        assert_eq!(fs::read(root.join(".nara/game.npak")).unwrap(), archive);
        return;
    }
    if rebake {
        select(root, SCENE, "");
        cook(root);
        let updated = json(run(root, options()));
        assert_eq!(updated["scenes"][0]["baked_asset_id"].as_str(), Some(baked));
        select(root, entry, "");
    }
    let delivered = try_cook(root).unwrap();
    assert_eq!(
        delivered.delivery_scenes[0].freshness,
        SceneFreshness::Fresh
    );
    let archive = NpakArchive::open(root.join(".nara/game.npak")).unwrap();
    let payload = archive
        .read_product_kind(
            AssetProductRef::primary(entry.parse().unwrap()),
            NpakEntryKind::Scene,
        )
        .unwrap();
    let doc = CookedScene::parse(&payload).unwrap();
    let reg = registry();
    let prepared = doc.prepare(&reg).unwrap();
    assert!(
        prepared.row(spawn).is_some(),
        "delivery omitted RespawnPoint"
    );
    assert_ne!(payload, original);
    if rebake {
        assert_eq!(doc.entity_count(), 13);
    }
}

#[test]
fn control_authored_delivery_contains_new_entity() {
    deliver(false, false);
}

#[test]
fn review_changed_scene_needs_fresh_bake() {
    deliver(true, false);
}

#[test]
fn control_recook_then_rebake_includes_new_entity() {
    deliver(true, true);
}

#[test]
fn recursive_prefab_edits_and_deletions_invalidate_the_bake() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fixture(root);
    let outer = asset(30);
    let inner = asset(31);
    let inner_path = "assets/inner.prefab.ron";
    for (path, id, nested) in [
        (
            "assets/outer.prefab.ron",
            outer,
            format!(r#", prefab: "{inner}""#),
        ),
        (inner_path, inner, String::new()),
    ] {
        let row = entity(30);
        fs::write(
            root.join(path),
            format!(
                r#"Prefab(version: 1, id: "{id}", entities: [(id: "{row}", name: "Part"{nested})])"#
            ),
        )
        .unwrap();
        fs::write(
            root.join(format!("{path}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "nara.prefab", settings: ())"#),
        )
        .unwrap();
    }
    edit_scene(&root.join(SOURCE), |scene| {
        let mut mount = SceneEntity::new(entity(32), "Mount");
        mount.prefab = Some(PrefabInstance::new(outer));
        scene.entities.push(mount);
    });
    cook(root);
    let report = json(run(root, options()));
    let baked = report["scenes"][0]["entry_uuid"].as_str().unwrap();
    select(root, baked, "");
    edit_scene(&root.join(inner_path), |scene| {
        scene.entities[0]
            .set(&Transform3d::from_xyz(1., 2., 3.))
            .unwrap();
    });
    assert_stale(root, baked, inner_path);
    fs::remove_file(root.join(inner_path)).unwrap();
    assert_stale(root, baked, inner_path);
}

#[test]
fn unrelated_cooked_asset_edits_leave_the_bake_fresh() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fixture(root);
    let unrelated = asset(32);
    let settings = &format!("assets = ['{unrelated}']\n");
    fs::write(root.join("assets/notes.txt"), b"original").unwrap();
    fs::write(
        root.join("assets/notes.txt.meta"),
        format!(r#"AssetMeta(id: "{unrelated}", importer: "nara.raw", settings: ())"#),
    )
    .unwrap();
    select(root, SCENE, settings);
    cook(root);
    let report = json(run(root, options()));
    let row = &report["scenes"][0];
    let baked = row["entry_uuid"].as_str().unwrap();
    select(root, baked, settings);
    fs::write(root.join("assets/notes.txt"), b"revised").unwrap();
    let cooked = try_cook(root).unwrap();
    assert_eq!(cooked.delivery_scenes[0].freshness, SceneFreshness::Fresh);
    let fingerprint = fingerprint(root, row);
    let paths: Vec<_> = fingerprint["dependencies"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["path"].as_str().unwrap())
        .collect();
    assert!(!paths.contains(&"assets/notes.txt"));
    assert!(paths.windows(2).all(|pair| pair[0] < pair[1]));
    assert_eq!(fingerprint["version"], 1);
    assert_eq!(fingerprint["domain"], "nara.baked-scene-freshness.v1");
    assert_eq!(
        fingerprint["authored_scene_digest"],
        row["authored_scene_digest"]
    );
    assert_eq!(
        fingerprint["authored_scene_digest"],
        blake3::hash(&fs::read(root.join(SOURCE)).unwrap())
            .to_hex()
            .as_str()
    );
    assert_eq!(
        fingerprint["baked_output_digest"],
        row["baked_output_digest"]
    );
    assert_eq!(fingerprint["pinned"], false);
}

#[test]
fn participating_material_texture_and_sidecar_changes_are_stale() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fixture(root);
    edit_scene(&root.join(SOURCE), |scene| {
        let mut camera = SceneEntity::new(entity(32), "Environment camera");
        camera
            .set(&Camera3dSource {
                enabled: true,
                ..Default::default()
            })
            .unwrap();
        camera
            .set(&EnvironmentMapSource { image: primary(21) })
            .unwrap();
        scene.entities.push(camera);
    });
    write_product(root, "image", 21, &image([32, 64, 128, 255]));
    cook(root);
    let report = json(run(root, options()));
    let baked = report["scenes"][0]["entry_uuid"].as_str().unwrap();
    select(root, baked, "");
    let path = "assets/image-21.fixture";
    let original = fs::read(root.join(path)).unwrap();
    write_product(root, "image", 21, &image([64, 32, 128, 255]));
    assert_stale(root, baked, path);
    fs::write(root.join(path), original).unwrap();

    let path = "assets/material-11.fixture";
    let original = fs::read(root.join(path)).unwrap();
    fs::write(root.join(path), b"material edited").unwrap();
    assert_stale(root, baked, path);
    fs::write(root.join(path), original).unwrap();

    let meta = "assets/mesh-1.fixture.meta";
    let settings = fs::read_to_string(root.join(meta))
        .unwrap()
        .replace("settings: ()", "settings: (changed: true)");
    fs::write(root.join(meta), settings).unwrap();
    assert_stale(root, baked, meta);
}

#[test]
fn bake_options_digest_tracks_the_recipe_and_is_checked_during_cook() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fixture(root);
    let baseline = json(run(root, options()));
    let baseline = fingerprint(root, &baseline["scenes"][0]);
    let changed = json(run(
        root,
        BakeLightingOptions {
            mode: BakeLightingMode::MixedShadowmask,
            directional_lightmaps: true,
            samples: 2,
            ..options()
        },
    ));
    let row = &changed["scenes"][0];
    let mut changed = fingerprint(root, row);
    assert_ne!(
        baseline["bake_options_digest"],
        changed["bake_options_digest"]
    );
    assert_eq!(
        baseline["authored_scene_digest"],
        changed["authored_scene_digest"]
    );

    let baked = row["entry_uuid"].as_str().unwrap();
    let output = row["output"].as_str().unwrap().replace('\\', "/");
    let path = Path::new(&output).with_file_name(freshness_filename(baked.parse().unwrap()));
    changed["bake_options"]["bounces"] = 3.into();
    fs::write(root.join(&path), serde_json::to_vec(&changed).unwrap()).unwrap();
    select(root, baked, "");
    assert_stale(root, baked, &path.to_str().unwrap().replace('\\', "/"));
}

#[test]
fn explicit_pins_allow_source_edits_and_still_verify_the_baked_bytes() {
    for pin_at_bake in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fixture(root);
        let report = json(run(
            root,
            BakeLightingOptions {
                pin_baked: pin_at_bake,
                ..options()
            },
        ));
        let row = &report["scenes"][0];
        let baked = row["entry_uuid"].as_str().unwrap();
        let settings = if pin_at_bake {
            String::new()
        } else {
            format!("pinned_baked_scenes = ['{baked}']\n")
        };
        select(root, baked, &settings);
        add_respawn(root);
        let cooked = try_cook(root).unwrap();
        assert_eq!(cooked.delivery_scenes[0].freshness, SceneFreshness::Pinned);
        assert_eq!(
            cooked.diagnostics[0].code,
            "nara.delivery.pinned_baked_scene"
        );
        let path = row["output"].as_str().unwrap();
        fs::write(root.join(path), b"different NSCN").unwrap();
        assert_stale(root, baked, &path.replace('\\', "/"));
    }
}

#[test]
fn legacy_baked_sidecar_reports_unverified() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fixture(root);
    let report = json(run(root, options()));
    let row = &report["scenes"][0];
    let baked = row["entry_uuid"].as_str().unwrap();
    select(root, baked, "");
    let output = row["output"].as_str().unwrap().replace('\\', "/");
    let manifest_path =
        Path::new(&output).with_file_name(freshness_filename(baked.parse().unwrap()));
    fs::remove_file(root.join(&manifest_path)).unwrap();
    assert_stale(
        root,
        baked,
        &manifest_path.to_str().unwrap().replace('\\', "/"),
    );
    fs::write(root.join(row["meta"].as_str().unwrap()), format!(r#"AssetMeta(id: "{baked}", importer: "{BAKED_SCENE_IMPORTER}", settings: (authored_scene: "{SCENE}"))"#)).unwrap();
    add_respawn(root);
    let cooked = try_cook(root).unwrap();
    assert_eq!(
        cooked.delivery_scenes[0].freshness,
        SceneFreshness::Unverified
    );
    assert_eq!(
        cooked.diagnostics[0].code,
        "nara.delivery.unverified_baked_scene"
    );
}

fn fingerprint(root: &Path, row: &Value) -> Value {
    let baked = row["baked_asset_id"].as_str().unwrap().parse().unwrap();
    let path = root
        .join(row["output"].as_str().unwrap())
        .with_file_name(freshness_filename(baked));
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

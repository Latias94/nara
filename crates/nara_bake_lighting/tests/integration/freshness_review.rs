//! Exercises the review's Cornell box delivery workflow with real light bakes.
use nara_cook::baked_scene::{
    BakeDependencies, BakeRecipe, BakedSceneFreshness, SceneFreshness, freshness_filename,
};
use nara_cook::schema::SCHEMA_CACHE_PATH;
use nara_reflect::{
    ComponentFieldId, ComponentFieldPath, ComponentFieldSchema, ComponentSchema,
    ComponentSchemaCatalog, ComponentSchemaVersion, ComponentTypeId, ComponentValue,
    ComponentValueKind,
};
use nara_scene::authoring::{PrefabInstance, SceneComponent};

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
        object.set(&Transform::from_xyz(3., 1., 0.)).unwrap();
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
        let archive_path = nara_core::ProjectWorkspaceLayout::new(root).cook_archive();
        let archive = fs::read(&archive_path).unwrap();
        assert_stale(root, baked, SOURCE);
        assert_eq!(fs::read(&archive_path).unwrap(), archive);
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
    let archive =
        NpakArchive::open(nara_core::ProjectWorkspaceLayout::new(root).cook_archive()).unwrap();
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
fn delivery_selection_tracks_the_published_path() {
    let temp = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let root = temp.path();
    fixture(root);
    let baked = nara_cook::source::baked_scene_id(SCENE.parse().unwrap()).unwrap();
    select(root, &baked.to_string(), "");

    let published = run(root, options());
    assert!(published.ok, "{:?}", published.diagnostics);
    let [project_scene] = &published.scenes[..] else {
        panic!("expected one published scene");
    };
    assert!(project_scene.selected_for_delivery);
    assert!(project_scene.next_step.contains("Run nara build"));

    select(
        root,
        &project_scene.output.to_str().unwrap().replace('\\', "/"),
        "",
    );
    let report = run(root, options());
    assert!(report.ok, "{:?}", report.diagnostics);
    assert!(report.scenes[0].selected_for_delivery);

    select(root, &baked.to_string(), "");
    let report = run(
        root,
        BakeLightingOptions {
            output_dir: Some(external.path().to_owned()),
            ..options()
        },
    );
    assert!(report.ok, "{:?}", report.diagnostics);
    let [external_scene] = &report.scenes[..] else {
        panic!("expected one external scene");
    };
    assert_eq!(external_scene.baked_asset_id, baked);
    assert!(external_scene.output.is_file());
    assert!(!external_scene.selected_for_delivery);
    assert!(
        external_scene
            .next_step
            .contains("into the project asset root before cooking")
    );
}

#[test]
fn cook_discovers_pinned_partition_cell_after_its_authored_scene_is_removed() {
    use nara_scene::{WorldPartitionCellSource, WorldPartitionGridSource};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fixture(root);
    let report = run(root, options());
    assert!(report.ok, "{:?}", report.diagnostics);
    let baked = report.scenes[0].baked_asset_id;
    let baked_path = &report.scenes[0].output;
    let bytes = fs::read(root.join(baked_path)).unwrap();
    let entry = asset(98);
    let path = root.join("assets/entry.scene.ron");
    let mut document = SceneDocument::new(entry.to_string().parse().unwrap());
    let mut grid = SceneEntity::new(entity(98), "Partition");
    grid.set(&WorldPartitionGridSource {
        cells: vec![WorldPartitionCellSource {
            coord: nara_core::IVec3::ZERO,
            scene: baked,
            hlod_scene: None,
            bounds: None,
            priority: 0,
        }],
        ..Default::default()
    })
    .unwrap();
    document.entities.push(grid);
    document.write(&path).unwrap();
    fs::write(
        path.with_extension("ron.meta"),
        format!(r#"AssetMeta(id: "{entry}", importer: "nara.scene", settings: ())"#),
    )
    .unwrap();
    select(
        root,
        &entry.to_string(),
        &format!("pinned_baked_scenes = ['{baked}']\n"),
    );
    fs::remove_file(root.join(SOURCE)).unwrap();
    assert!(root.join(format!("{SOURCE}.meta")).is_file());

    let cooked = try_cook(root).unwrap();
    assert_eq!(cooked.delivery_scenes[1].entry_uuid, baked);
    assert_eq!(cooked.delivery_scenes[1].freshness, SceneFreshness::Pinned);
    assert!(cooked.delivery_scenes[1].source_digest.is_none());
    let archive = NpakArchive::open(&cooked.archive).unwrap();
    assert_eq!(
        archive
            .read_product_kind(AssetProductRef::primary(baked), NpakEntryKind::Scene)
            .unwrap(),
        bytes
    );
    drop(archive);

    let unrelated = root.join("assets/unrelated.scene.ron.meta");
    fs::copy(root.join(format!("{SOURCE}.meta")), &unrelated).unwrap();
    assert!(
        matches!(try_cook(root), Err(DeliveryError::AssetScan(nara_asset::AssetScanError::OrphanSidecar { path })) if path.as_str() == "assets/unrelated.scene.ron.meta")
    );
    fs::remove_file(unrelated).unwrap();
    fs::write(root.join(baked_path), b"tampered snapshot").unwrap();
    assert!(
        matches!(try_cook(root), Err(DeliveryError::StaleBakedScene { id, .. }) if id == baked)
    );
}

#[test]
fn stale_or_tampered_bakes_fail_every_delivery_route() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fixture(root);
    let report = json(run(root, options()));
    let row = &report["scenes"][0];
    let baked: AssetId = row["entry_uuid"].as_str().unwrap().parse().unwrap();
    let output = row["output"].as_str().unwrap().replace('\\', "/");
    let original_output = fs::read(root.join(&output)).unwrap();
    let original_source = fs::read(root.join(SOURCE)).unwrap();
    let link = asset(99);
    fs::write(root.join("assets/scene-link.fixture"), b"link").unwrap();
    fs::write(
        root.join("assets/scene-link.fixture.meta"),
        format!(r#"AssetMeta(id: "{link}", importer: "fixture.scene-link", settings: ())"#),
    )
    .unwrap();
    let mut importers = fixture_importers();
    importers
        .register_adapter("fixture.scene-link", "1", move |bytes, ctx| {
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                bytes.to_vec(),
                vec![AssetProductRef::primary(baked)],
            ))
        })
        .unwrap();
    let cook = || {
        cook_project_with_importers(
            root,
            ProjectTrust::Untrusted,
            importers.clone(),
            || false,
            |_| {},
        )
    };
    let assert_stale = |dependency: &str| match cook().unwrap_err() {
        DeliveryError::StaleBakedScene {
            id,
            first_changed_dependency,
            delivery_scenes,
            ..
        } => {
            assert_eq!(id, baked);
            assert_eq!(first_changed_dependency, dependency);
            assert_eq!(
                delivery_scenes
                    .iter()
                    .filter(|scene| scene.entry_uuid == baked)
                    .count(),
                1
            );
            assert_eq!(delivery_scenes[0].entry_uuid.to_string(), SCENE);
        }
        error => panic!("expected stale bake for '{dependency}', got {error:?}"),
    };
    for (field, entry) in [("assets", baked), ("boot_assets", baked), ("assets", link)] {
        let settings = format!("{field} = ['{entry}']\n");
        select(root, SCENE, &settings);
        let fresh = cook().unwrap();
        let [_, baked_report] = &fresh.delivery_scenes[..] else {
            panic!("expected the authored and baked entry reports");
        };
        assert_eq!(baked_report.entry_uuid, baked);
        assert_eq!(baked_report.freshness, SceneFreshness::Fresh);

        add_respawn(root);
        assert_stale(SOURCE);
        select(
            root,
            SCENE,
            &format!("{settings}pinned_baked_scenes = ['{baked}']\n"),
        );
        assert_eq!(
            cook().unwrap().delivery_scenes[1].freshness,
            SceneFreshness::Pinned
        );
        fs::write(root.join(&output), b"tampered scene").unwrap();
        assert_stale(&output);
        fs::write(root.join(&output), &original_output).unwrap();
        fs::write(root.join(SOURCE), &original_source).unwrap();
    }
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
            .set(&Transform::from_xyz(1., 2., 3.))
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
    let rebaked = json(run(root, options()));
    assert_eq!(
        rebaked["scenes"][0]["baked_output_digest"],
        row["baked_output_digest"]
    );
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
fn cook_rejects_a_baked_scene_after_a_used_custom_postcard_schema_changes() {
    check_baked_schema_upgrade(None);
}

#[test]
fn cook_rejects_both_kinds_of_pin_after_a_used_postcard_schema_changes() {
    check_baked_schema_upgrade(Some(false));
    check_baked_schema_upgrade(Some(true));
}

fn check_baked_schema_upgrade(pin_at_bake: Option<bool>) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fixture(root);
    let used = ComponentTypeId::new("game.SpawnMarker");
    let unused = ComponentTypeId::new("game.UnusedMarker");
    let schema = |id: &ComponentTypeId, alias: &str, version| {
        let mut fields = vec![ComponentFieldSchema::required(
            ComponentFieldId::new("label"),
            "Label",
            ComponentFieldPath::from_fields(["label"]),
            ComponentValueKind::String,
        )];
        if version == 2 {
            fields.push(ComponentFieldSchema::required(
                ComponentFieldId::new("category"),
                "Category",
                ComponentFieldPath::from_fields(["category"]),
                ComponentValueKind::String,
            ));
        }
        ComponentSchema::new(
            id.clone(),
            alias,
            ComponentSchemaVersion::new(version).unwrap(),
        )
        .with_postcard_codec()
        .with_fields(fields)
    };
    let used_v1 = schema(&used, "SpawnMarker", 1);
    let write_catalog = |used: ComponentSchema, unused: ComponentSchema| {
        let catalog = ComponentSchemaCatalog::from_components(vec![used, unused]).unwrap();
        let cache_path = root.join(SCHEMA_CACHE_PATH);
        fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
        fs::write(cache_path, catalog.to_json_string().unwrap()).unwrap();
    };
    write_catalog(used_v1.clone(), schema(&unused, "UnusedMarker", 1));
    let mut schemas = builtin_component_schemas().unwrap();
    schemas.extend(builtin_subsystem_schemas().unwrap());
    schemas.push(used_v1.clone());
    let path = root.join(SOURCE);
    let mut scene =
        SceneDocument::parse_with(&fs::read_to_string(&path).unwrap(), &schemas).unwrap();
    scene.entities[0].components.insert(
        used.clone(),
        SceneComponent::known(
            used_v1.version(),
            ComponentValue::map([("label", ComponentValue::String("Start".into()))]),
        ),
    );
    scene.write_with(&path, &schemas).unwrap();
    cook(root);

    let report = json(run(
        root,
        BakeLightingOptions {
            pin_baked: pin_at_bake == Some(true),
            ..options()
        },
    ));
    let row = &report["scenes"][0];
    let baked = row["entry_uuid"].as_str().unwrap();
    let manifest = fingerprint(root, row);
    let hashes = manifest["component_schemas"].as_array().unwrap();
    assert!(hashes.iter().any(|row| row[0] == used.as_str() && row[1] == used_v1.postcard_schema_hash().to_hex()));
    assert!(hashes.iter().any(|row| row[0] == "nara.Name"));
    assert!(!hashes.iter().any(|row| row[0] == unused.as_str()));
    assert!(
        hashes
            .windows(2)
            .all(|rows| rows[0][0].as_str() < rows[1][0].as_str())
    );
    let explicit_pin = if pin_at_bake == Some(false) {
        format!("pinned_baked_scenes = ['{baked}']\n")
    } else {
        String::new()
    };
    select(root, baked, &explicit_pin);
    write_catalog(used_v1, schema(&unused, "UnusedMarker", 2));
    assert_eq!(
        try_cook(root).unwrap().delivery_scenes[0].freshness,
        if pin_at_bake.is_some() {
            SceneFreshness::Pinned
        } else {
            SceneFreshness::Fresh
        }
    );

    let upgraded = schema(&used, "SpawnMarker", 2);
    write_catalog(upgraded.clone(), schema(&unused, "UnusedMarker", 2));
    assert_stale(root, baked, used.as_str());

    if pin_at_bake.is_some() {
        // A valid receipt for the upgraded catalog still cannot make an old NSCN column loadable.
        schemas.retain(|schema| schema.id() != &used);
        schemas.push(upgraded);
        let catalog = ComponentSchemaCatalog::from_components(schemas).unwrap();
        let index = nara_cook::source::Inspection::open(root).unwrap();
        let authored = index.resolve(SOURCE).unwrap();
        let baked_id = baked.parse().unwrap();
        let receipt = BakedSceneFreshness::new(
            (authored, blake3::hash(&fs::read(path).unwrap())),
            &scene,
            &catalog,
            BakeDependencies::default(),
            BakeRecipe {
                mode: BakeLightingMode::Indirect,
                directional: false,
                samples: 1,
                bounces: 1,
                atlas_size: 64,
            },
            &read_output(root, &report),
            true,
        )
        .unwrap();
        let receipt_path = root
            .join(row["output"].as_str().unwrap())
            .with_file_name(freshness_filename(baked_id));
        fs::write(receipt_path, receipt.encode(baked_id).unwrap()).unwrap();
        assert_stale(root, baked, used.as_str());
    }
}

#[test]
fn participating_material_texture_and_sidecar_changes_are_stale() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fixture(root);
    edit_scene(&root.join(SOURCE), |scene| {
        let mut camera = SceneEntity::new(entity(32), "Environment camera");
        camera
            .set(&CameraSource {
                enabled: true,
                ..CameraSource::pbr_3d()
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
fn baked_sidecar_without_a_freshness_manifest_cannot_be_pinned() {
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
    select(root, baked, &format!("pinned_baked_scenes = ['{baked}']\n"));
    assert_stale(root, baked, &output);
}

fn fingerprint(root: &Path, row: &Value) -> Value {
    let baked = row["baked_asset_id"].as_str().unwrap().parse().unwrap();
    let path = root
        .join(row["output"].as_str().unwrap())
        .with_file_name(freshness_filename(baked));
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

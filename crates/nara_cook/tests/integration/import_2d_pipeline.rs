#[path = "commercial_2d.rs"]
mod commercial;
use std::{fs, path::Path, time::Duration};

use nara_asset::{
    ASEPRITE_IMPORTER, AssetId, AssetMeta, AssetProductRef, AssetSourcePath, IMAGE_IMPORTER,
    LDTK_IMPORTER, NpakEntryKind, TILED_IMPORTER,
    cooked::{AssetBuildManifest, NpakArchive},
    fret::FretAtlasAsset,
    image::{ImageAsset, encode_rgba8_png},
    tilemap::TileSetAsset,
};
use nara_cook::{
    delivery::{DeliveryReport, cook_project, default_importers, verify_bake_archive},
    import_2d::{
        HiddenLayerPolicy, Import2dError, MapImportSemanticConfig, MapSemanticRule,
        SemanticImportMode, SemanticRole, UnmappedSemanticKind, UnmappedSemanticReason,
        import_ldtk_json, import_tiled_json, lower_ldtk_scene, lower_tiled_scene,
    },
    process::ProjectTrust,
};
use nara_core::Vec2;
use nara_scene::{
    Name, Tags, Visibility,
    components::{ColliderSource, TilemapSource, Transform},
    cooked::{CookedRegistry, CookedScene},
};
use nara_sprite_anim::SpriteAnimationSet;
use serde_json::{Value, json};

fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("assets/maps")).unwrap();
    fs::write(
        dir.path().join("nara.toml"),
        "[project]\nname='Grid'\nversion='0.1.0'\n[delivery]\n",
    )
    .unwrap();
    dir
}

fn write_json(root: &Path, path: &str, value: &Value) {
    fs::write(
        root.join("assets").join(path),
        serde_json::to_vec(value).unwrap(),
    )
    .unwrap();
}

fn png(root: &Path, path: &str, shade: u8) {
    let bytes = encode_rgba8_png(4, 2, &[shade; 32]).unwrap();
    fs::write(root.join("assets").join(path), bytes).unwrap();
}

fn meta(root: &Path, path: &str, importer: &str) -> AssetId {
    let text = fs::read_to_string(root.join("assets").join(format!("{path}.meta"))).unwrap();
    let meta = AssetMeta::from_ron(text).unwrap();
    assert_eq!(meta.importer(), importer);
    meta.id()
}

fn sheet(duration: u32) -> Value {
    json!({"frames":[
        {"filename":"walk0","frame":{"x":0,"y":0,"w":2,"h":2},"duration":duration},
        {"filename":"walk1","frame":{"x":2,"y":0,"w":2,"h":2},"duration":80}],
        "meta":{"image":"./hero.png","size":{"w":4,"h":2},"frameTags":[{"name":"walk","from":0,"to":1}]}})
}

fn tiled(image: &str) -> Value {
    json!({"orientation":"orthogonal","width":2,"height":2,"tilewidth":2,"tileheight":2,
        "tilesets":[{"firstgid":7,"name":"ground","tilewidth":2,"tileheight":2,
            "columns":2,"tilecount":2,"image":image,"imagewidth":4,"imageheight":2}],
        "layers":[{"id":1,"name":"floor","type":"tilelayer","data":[7,8,0,7]}]})
}

fn ldtk() -> Value {
    json!({"defs":{"tilesets":[{"identifier":"World","uid":3,"tileGridSize":2,"pxWid":4,"pxHei":2,"relPath":"../world.png"}]},
        "levels":[{"identifier":"Level","iid":"level-0","pxWid":4,"pxHei":2,"worldX":16,"layerInstances":[
            {"__identifier":"Walls","iid":"layer-walls","__type":"Tiles","__tilesetDefUid":3,"__gridSize":2,"gridTiles":[{"px":[2,0],"t":1}]}]}]})
}

fn cook(root: &Path) -> DeliveryReport {
    cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap()
}

fn check_animation(pack: &NpakArchive, id: AssetId, image: AssetId, millis: u64) {
    let bytes = pack.read_kind(id, NpakEntryKind::SpriteAnimation).unwrap();
    let set = SpriteAnimationSet::from_cooked(&bytes).unwrap();
    let frames = set.get("walk").unwrap().frames();
    assert_eq!(frames[0].duration(), Duration::from_millis(millis));
    assert_eq!(frames[1].duration(), Duration::from_millis(80));
    let key = AssetProductRef::named(id, "atlas").unwrap();
    let bytes = pack
        .read_product_kind(key, NpakEntryKind::FretAtlas)
        .unwrap();
    let atlas = FretAtlasAsset::from_cooked(&bytes).unwrap();
    assert_eq!(atlas.pages()[0].image, AssetProductRef::primary(image));
    assert_eq!(atlas.sprite("walk1").unwrap().uv, [0.5, 0.0, 1.0, 1.0]);
}

fn check_map(pack: &NpakArchive, id: AssetId, image: AssetId, cells: &[u16]) {
    let bytes = pack.read_kind(id, NpakEntryKind::TileSet).unwrap();
    let set = TileSetAsset::from_cooked(&bytes).unwrap();
    assert_eq!(set.image, image);
    assert_eq!(set.tiles.len(), 2);
    let key = AssetProductRef::named(id, "tilemap").unwrap();
    let bytes = pack.read_product_kind(key, NpakEntryKind::Scene).unwrap();
    let scene = CookedScene::parse(&bytes).unwrap();
    assert_eq!(scene.asset_dependencies(), &[AssetProductRef::primary(id)]);
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    let prepared = scene.prepare(&registry).unwrap();
    let grid = prepared
        .rows()
        .next()
        .unwrap()
        .get::<TilemapSource>()
        .unwrap();
    assert_eq!(grid.tileset, AssetProductRef::primary(id));
    assert_eq!(grid.cells.0, cells);
}

#[test]
fn water_animation_uses_local_ids_and_survives_cook() {
    let dir = project();
    let root = dir.path();
    png(root, "water.png", 100);
    let mut map = tiled("../water.png");
    map["tilesets"][0]["tiles"] = json!([{"id":0,"animation":[
        {"tileid":0,"duration":60},{"tileid":1,"duration":120}
    ]}]);
    write_json(root, "maps/water.tmj", &map);
    let pack = NpakArchive::from_bytes(fs::read(cook(root).archive).unwrap()).unwrap();
    let id = meta(root, "maps/water.tmj", TILED_IMPORTER);
    let bytes = pack.read_kind(id, NpakEntryKind::TileSet).unwrap();
    let set = TileSetAsset::from_cooked(&bytes).unwrap();
    assert_eq!(set.animations.len(), 1);
    let playback = nara_render_data::tile_animation_table(&set).unwrap();
    assert_eq!(
        [0, 59, 60, 179, 180].map(|ms| playback[&0].resolve_tile_id(ms)),
        [0, 0, 1, 1, 0]
    );
    let water = &set.animations[0];
    assert_eq!(water.tile_id, 0);
    assert_eq!(
        water
            .frames
            .iter()
            .map(|f| (f.tile_id, f.duration_ms))
            .collect::<Vec<_>>(),
        [(0, 60), (1, 120)]
    );
    assert_eq!(set.encode_cooked().unwrap(), bytes);
    for bad in [
        json!([]),
        json!([{"tileid":2,"duration":5}]),
        json!([{"tileid":1,"duration":0}]),
    ] {
        map["tilesets"][0]["tiles"][0]["animation"] = bad;
        assert!(import_tiled_json(&serde_json::to_vec(&map).unwrap()).is_err());
    }
}

#[test]
fn drop_exports_cook_and_reuse_only_unchanged_bundles() {
    let dir = project();
    let root = dir.path();
    for name in ["hero.png", "ground.png", "world.png"] {
        png(root, name, 240);
    }
    write_json(root, "hero.aseprite.json", &sheet(40));
    write_json(root, "maps/room.tmj", &tiled("../ground.png"));
    write_json(root, "maps/world.ldtk", &ldtk());
    write_json(root, "unclaimed.json", &json!({}));
    let first = cook(root);
    assert_eq!((first.assets, first.cache_misses), (9, 6));
    assert!(!root.join("assets/unclaimed.json.meta").exists());
    let hero = meta(root, "hero.aseprite.json", ASEPRITE_IMPORTER);
    let room = meta(root, "maps/room.tmj", TILED_IMPORTER);
    let world = meta(root, "maps/world.ldtk", LDTK_IMPORTER);
    let sheet_image = meta(root, "hero.png", IMAGE_IMPORTER);
    let ground = meta(root, "ground.png", IMAGE_IMPORTER);
    let world_image = meta(root, "world.png", IMAGE_IMPORTER);
    let pack = NpakArchive::from_bytes(fs::read(&first.archive).unwrap()).unwrap();
    let manifest = AssetBuildManifest::decode(
        &fs::read(nara_core::ProjectWorkspaceLayout::new(root).cook_asset_manifest()).unwrap(),
    )
    .unwrap();
    for entry in pack.entries() {
        assert!(manifest.index().contains_key(&entry.reference()));
    }
    for image in [sheet_image, ground, world_image] {
        ImageAsset::from_cooked(&pack.read_kind(image, NpakEntryKind::Image).unwrap()).unwrap();
    }
    check_animation(&pack, hero, sheet_image, 40);
    check_map(&pack, room, ground, &[0, 1, 1, 2]);
    check_map(&pack, world, world_image, &[0, 2]);
    assert_eq!(cook(root).cache_hits, 6);

    write_json(root, "hero.aseprite.json", &sheet(125));
    let edited = cook(root);
    assert_eq!((edited.cache_hits, edited.cache_misses), (5, 1));
    assert_eq!(meta(root, "hero.aseprite.json", ASEPRITE_IMPORTER), hero);
    let updated = NpakArchive::from_bytes(fs::read(&edited.archive).unwrap()).unwrap();
    check_animation(&updated, hero, sheet_image, 125);
    for entry in pack.entries() {
        let key = entry.reference();
        if key != AssetProductRef::primary(hero) {
            assert_eq!(
                pack.read_product(key).unwrap(),
                updated.read_product(key).unwrap()
            );
        }
    }

    let mut map = tiled("../ground.png");
    map["layers"][0]["data"][0] = json!(8);
    write_json(root, "maps/room.tmj", &map);
    let edited = cook(root);
    assert_eq!((edited.cache_hits, edited.cache_misses), (5, 1));
    assert_eq!(meta(root, "maps/room.tmj", TILED_IMPORTER), room);
    check_map(
        &NpakArchive::open(edited.archive).unwrap(),
        room,
        ground,
        &[0, 1, 2, 2],
    );
    png(root, "ground.png", 122);
    assert!(verify_bake_archive(root, &root.join("assets")).is_err());
    let edited = cook(root);
    assert_eq!((edited.cache_hits, edited.cache_misses), (4, 2));
    assert_ne!(
        pack.read(ground).unwrap(),
        verify_bake_archive(root, &root.join("assets"))
            .unwrap()
            .read(ground)
            .unwrap()
    );
}

#[test]
fn bad_edits_keep_the_published_archive_and_manifest() {
    let dir = project();
    let root = dir.path();
    png(root, "ground.png", 200);
    png(root, "unused.png", 200);
    let path = "maps/room.tiled.json";
    write_json(root, path, &tiled("../ground.png"));
    let good = cook(root);
    assert!(!root.join("assets/unused.png.meta").exists());
    fs::remove_file(root.join("assets/unused.png")).unwrap();
    let id = meta(root, path, TILED_IMPORTER);
    let archive = fs::read(&good.archive).unwrap();
    let manifest = nara_core::ProjectWorkspaceLayout::new(root).cook_asset_manifest();
    let published = fs::read(&manifest).unwrap();
    let rejected = |reason: &str| {
        let error = cook_project(root, ProjectTrust::Untrusted, || false, |_| {})
            .unwrap_err()
            .to_string();
        assert!(error.contains(path) && error.contains(reason), "{error}");
        assert_eq!(fs::read(&good.archive).unwrap(), archive);
        assert_eq!(fs::read(&manifest).unwrap(), published);
        assert_eq!(meta(root, path, TILED_IMPORTER), id);
    };
    fs::write(root.join("assets").join(path), "{").unwrap();
    rejected("invalid authoring JSON");
    write_json(root, path, &tiled("../absent.png"));
    rejected("absent.png");
    write_json(root, path, &tiled("../../outside.png"));
    rejected("out-of-root");
    write_json(root, path, &tiled("../ground.png"));
    fs::write(
        root.join("assets/ground.png"),
        encode_rgba8_png(1, 1, &[255; 4]).unwrap(),
    )
    .unwrap();
    rejected("cooked extent is 1x1");
    fs::remove_file(root.join("assets/ground.png")).unwrap();
    rejected("ground.png");
}

#[test]
fn explicit_ldtk_root_preserves_existing_id_and_flipped_cells() {
    let dir = project();
    let root = dir.path();
    fs::write(
        root.join("nara.toml"),
        "[project]\nname='Grid'\nversion='0.1.0'\n[delivery]\nassets=['maps/world.ldtk.json']\n",
    )
    .unwrap();
    let id = "0193a100-1111-7000-8000-000000000042";
    let original = format!(r#"AssetMeta(id: "{id}", importer: "nara.ldtk", settings: ())"#);
    let sidecar = root.join("assets/maps/world.ldtk.json.meta");
    fs::write(&sidecar, &original).unwrap();
    let mut doc = ldtk();
    doc["levels"][0]["layerInstances"][0]["gridTiles"][0]["f"] = json!(1);
    write_json(root, "maps/world.ldtk.json", &doc);
    png(root, "world.png", 160);
    let report = cook(root);
    assert_eq!((report.assets, report.cache_misses), (3, 2));
    assert_eq!(fs::read_to_string(sidecar).unwrap(), original);
    let id = id.parse().unwrap();
    let pack = NpakArchive::open(report.archive).unwrap();
    let image = meta(root, "world.png", IMAGE_IMPORTER);
    check_map(&pack, id, image, &[0, 2]);
    let bytes = pack
        .read_product(AssetProductRef::named(id, "tilemap").unwrap())
        .unwrap();
    let scene = CookedScene::parse(&bytes).unwrap();
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    let prepared = scene.prepare(&registry).unwrap();
    let transform = prepared.rows().next().unwrap().get::<Transform>().unwrap();
    assert_eq!(transform.scale.x, 1.0);
    assert_eq!(transform.translation.x, 16.0);
    assert_eq!(transform.translation.z, 0.0);
    let row = prepared.rows().next().unwrap();
    assert!(row.get::<nara_scene::spatial::RenderOrder2d>().is_none());
    let plane = row
        .get::<nara_scene::components::TileOrientations>()
        .unwrap();
    assert_eq!(plane.get(1), (true, false, 0));
}

#[test]
fn registry_admits_compound_suffixes_without_claiming_json() {
    let registry = default_importers().unwrap();
    for (file, id) in [
        ("actor.ASEPRITE.JSON", ASEPRITE_IMPORTER),
        ("stage.tmj", TILED_IMPORTER),
        ("stage.tiled.json", TILED_IMPORTER),
        ("world.ldtk", LDTK_IMPORTER),
        ("world.LDtK.json", LDTK_IMPORTER),
    ] {
        let path = AssetSourcePath::new(file).unwrap();
        let kind = if id == ASEPRITE_IMPORTER {
            NpakEntryKind::SpriteAnimation
        } else {
            NpakEntryKind::TileSet
        };
        assert!(matches!(nara_asset::classify_authoring_suffix(&path),
            Some(nara_asset::SuffixClassification::Importer { importer, primary_kind: Some(primary), .. }) if importer == id && primary == kind));
        assert_eq!(nara_asset::builtin_importer_primary_kind(id), None);
        assert_eq!(registry.importer_for_path(&path), Some(id));
        assert!(registry.get(id).unwrap().uses_source_path());
        assert!(nara_asset::requires_cooked_importer(&path));
    }
    let path = AssetSourcePath::new("actor.json").unwrap();
    assert!(registry.importer_for_path(&path).is_none());
    assert!(!nara_asset::requires_cooked_importer(&path));
}

#[test]
fn tiled_and_ldtk_auto_discovery_writes_typed_linear_companion_sidecars() {
    use nara_asset::image::{ImageColorSpace, ImageFlags, ImageImportSettings};

    // 1. Tiled (.tmj) with companion normal/specular_roughness/mask PNGs and NO pre-existing .meta.
    {
        let dir = project();
        let root = dir.path();
        for name in [
            "ground.png",
            "ground_n.png",
            "ground_sr.png",
            "ground_m.png",
        ] {
            png(root, name, 128);
        }
        let mut map = tiled("../ground.png");
        map["tilesets"][0]["properties"] = json!([
            {"name": "normal_map", "type": "file", "value": "../ground_n.png"},
            {"name": "specular_roughness_map", "type": "file", "value": "../ground_sr.png"},
            {"name": "mask_map", "type": "file", "value": "../ground_m.png"},
        ]);
        write_json(root, "maps/room.tmj", &map);

        let report = cook(root);
        let map_id = meta(root, "maps/room.tmj", TILED_IMPORTER);
        let albedo_id = meta(root, "ground.png", IMAGE_IMPORTER);
        let normal_id = meta(root, "ground_n.png", IMAGE_IMPORTER);
        let spec_id = meta(root, "ground_sr.png", IMAGE_IMPORTER);
        let mask_id = meta(root, "ground_m.png", IMAGE_IMPORTER);

        let read_settings = |name: &str| {
            let text =
                fs::read_to_string(root.join("assets").join(format!("{name}.meta"))).unwrap();
            ImageImportSettings::from_meta(&AssetMeta::from_ron(text).unwrap()).unwrap()
        };
        assert!(read_settings("ground.png").srgb);
        assert!(!read_settings("ground.png").normal_map);
        assert!(!read_settings("ground_n.png").srgb);
        assert!(read_settings("ground_n.png").normal_map);
        assert!(!read_settings("ground_sr.png").srgb);
        assert!(!read_settings("ground_sr.png").normal_map);
        assert!(!read_settings("ground_m.png").srgb);
        assert!(!read_settings("ground_m.png").normal_map);

        let archive = NpakArchive::open(&report.archive).unwrap();
        let ts =
            TileSetAsset::from_cooked(&archive.read_kind(map_id, NpakEntryKind::TileSet).unwrap())
                .unwrap();
        assert_eq!(ts.image, albedo_id);
        assert_eq!(ts.maps.normal_map, Some(normal_id));
        assert_eq!(ts.maps.specular_roughness_map, Some(spec_id));
        assert_eq!(ts.maps.mask_map, Some(mask_id));

        let cooked_normal =
            ImageAsset::from_cooked(&archive.read_kind(normal_id, NpakEntryKind::Image).unwrap())
                .unwrap();
        assert_eq!(cooked_normal.color_space(), ImageColorSpace::Linear);
        assert!(cooked_normal.flags().contains(ImageFlags::NORMAL_MAP));
        for id in [spec_id, mask_id] {
            let cooked =
                ImageAsset::from_cooked(&archive.read_kind(id, NpakEntryKind::Image).unwrap())
                    .unwrap();
            assert_eq!(cooked.color_space(), ImageColorSpace::Linear);
            assert!(!cooked.flags().contains(ImageFlags::NORMAL_MAP));
        }
    }

    // 2. LDtk (.ldtk) with companion normal/specular_roughness/mask PNGs and NO pre-existing .meta.
    {
        let dir = project();
        let root = dir.path();
        for name in ["world.png", "world_n.png", "world_sr.png", "world_m.png"] {
            png(root, name, 128);
        }
        let mut doc = ldtk();
        doc["defs"]["tilesets"][0]["tags"] = json!([
            "terrain",
            "normal_map=../world_n.png",
            "specular_roughness_map=../world_sr.png",
            "mask_map=../world_m.png",
        ]);
        write_json(root, "maps/world.ldtk", &doc);

        let report = cook(root);
        let map_id = meta(root, "maps/world.ldtk", LDTK_IMPORTER);
        let normal_id = meta(root, "world_n.png", IMAGE_IMPORTER);
        let spec_id = meta(root, "world_sr.png", IMAGE_IMPORTER);
        let mask_id = meta(root, "world_m.png", IMAGE_IMPORTER);

        let archive = NpakArchive::open(&report.archive).unwrap();
        let ts =
            TileSetAsset::from_cooked(&archive.read_kind(map_id, NpakEntryKind::TileSet).unwrap())
                .unwrap();
        assert_eq!(ts.maps.normal_map, Some(normal_id));
        assert_eq!(ts.maps.specular_roughness_map, Some(spec_id));
        assert_eq!(ts.maps.mask_map, Some(mask_id));

        let cooked_normal =
            ImageAsset::from_cooked(&archive.read_kind(normal_id, NpakEntryKind::Image).unwrap())
                .unwrap();
        assert_eq!(cooked_normal.color_space(), ImageColorSpace::Linear);
        assert!(cooked_normal.flags().contains(ImageFlags::NORMAL_MAP));
    }

    // 3. Same PNG referenced as BOTH Albedo and NormalMap keeps default settings: () so links.rs
    //    reports the Linear color-space conflict cleanly instead of silently dropping sRGB.
    {
        let dir = project();
        let root = dir.path();
        png(root, "shared.png", 128);
        let mut map = tiled("../shared.png");
        map["tilesets"][0]["properties"] = json!([
            {"name": "normal_map", "type": "file", "value": "../shared.png"},
        ]);
        write_json(root, "maps/conflict.tmj", &map);

        let err = cook_project(root, ProjectTrust::Untrusted, || false, |_| {})
            .expect_err("albedo + normal_map pointing at same PNG must fail with Linear conflict");
        assert!(
            err.to_string().contains("Linear"),
            "expected Linear color space conflict diagnostic, got: {err}"
        );
        let shared_meta =
            AssetMeta::from_ron(fs::read_to_string(root.join("assets/shared.png.meta")).unwrap())
                .unwrap();
        assert_eq!(shared_meta.settings_ron().trim(), "()");
    }
}

// This uses the module's existing project(), png(), tiled(), cook() and meta() helpers.
fn audit2d_layer(root: &Path, map: &Value, layer: i32) -> (nara_core::EntityUuid, [f32; 2]) {
    let path = "maps/room.tmj";
    write_json(root, path, map);
    let report = cook(root);
    let id = meta(root, path, TILED_IMPORTER);
    let pack = NpakArchive::open(report.archive).unwrap();
    let key = AssetProductRef::named(id, "tilemap").unwrap();
    let bytes = pack.read_product_kind(key, NpakEntryKind::Scene).unwrap();
    let scene = CookedScene::parse(&bytes).unwrap();
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    let prepared = scene.prepare(&registry).unwrap();
    let rows: Vec<_> = prepared
        .rows()
        .filter(|row| {
            row.get::<TilemapSource>()
                .is_some_and(|grid| grid.layer == layer)
        })
        .map(|row| (row.id(), row.get::<Transform>().unwrap().xy().to_array()))
        .collect();
    assert_eq!(
        rows.len(),
        1,
        "the observed layer must remain a single logical row"
    );
    rows[0]
}

#[test]
fn audit2d_tiled_flip_in_another_layer_keeps_upper_uuid() {
    let dir = project();
    let root = dir.path();
    png(root, "ground.png", 240);
    let mut map = tiled("../ground.png");
    map["layers"][0]["id"] = json!(10);
    map["layers"].as_array_mut().unwrap().push(json!({
        "id": 20, "name": "canopy", "type": "tilelayer", "data": [0, 0, 8, 0]
    }));
    let before = audit2d_layer(root, &map, 1);
    map["layers"][0]["data"][0] = json!(0x8000_0007u32);
    let after = audit2d_layer(root, &map, 1);
    assert_eq!(
        before.0, after.0,
        "unrelated orientation changed the canopy UUID"
    );
}

#[test]
fn audit2d_tiled_offset_moves_layer_in_y_up_space() {
    let dir = project();
    let root = dir.path();
    png(root, "ground.png", 240);
    let mut map = tiled("../ground.png");
    map["layers"][0]["id"] = json!(10);
    let (_, before) = audit2d_layer(root, &map, 0);
    map["layers"][0]["offsetx"] = json!(6);
    map["layers"][0]["offsety"] = json!(4);
    let (_, after) = audit2d_layer(root, &map, 0);
    assert_eq!([after[0] - before[0], after[1] - before[1]], [6.0, -4.0]);
}

#[test]
fn tiled_reorder_rename_insert_and_group_offsets_preserve_layer_uuids() {
    let dir = project();
    let root = dir.path();
    png(root, "ground.png", 240);
    let mut map = tiled("../ground.png");
    map["layers"][0]["id"] = json!(10);
    map["layers"].as_array_mut().unwrap().push(json!({
        "id": 20,
        "name": "canopy",
        "type": "tilelayer",
        "data": [0, 0, 8, 0]
    }));
    let (floor_uuid, _) = audit2d_layer(root, &map, 0);
    let (canopy_uuid, _) = audit2d_layer(root, &map, 1);
    assert_ne!(floor_uuid, canopy_uuid);

    // Reorder layers and rename canopy: both UUIDs must remain identical.
    map["layers"] = json!([
        {"id": 20, "name": "treetops", "type": "tilelayer", "data": [0, 0, 8, 0]},
        {"id": 10, "name": "floor", "type": "tilelayer", "data": [7, 8, 0, 7]}
    ]);
    let (canopy_reordered, _) = audit2d_layer(root, &map, 0);
    let (floor_reordered, _) = audit2d_layer(root, &map, 1);
    assert_eq!(canopy_reordered, canopy_uuid);
    assert_eq!(floor_reordered, floor_uuid);

    // Insert a new layer at the front and wrap floor in a group with inherited offsets.
    map["layers"] = json!([
        {"id": 5, "name": "backdrop", "type": "tilelayer", "data": [7, 0, 0, 0]},
        {"id": 20, "name": "treetops", "type": "tilelayer", "data": [0, 0, 8, 0]},
        {
            "id": 99,
            "name": "world_group",
            "type": "group",
            "offsetx": 3,
            "offsety": 5,
            "layers": [
                {
                    "id": 10,
                    "name": "floor",
                    "type": "tilelayer",
                    "offsetx": 2,
                    "offsety": 1,
                    "data": [7, 8, 0, 7]
                }
            ]
        }
    ]);
    let (backdrop_uuid, _) = audit2d_layer(root, &map, 0);
    let (canopy_shifted, _) = audit2d_layer(root, &map, 1);
    let (floor_grouped, floor_pos) = audit2d_layer(root, &map, 2);
    assert_ne!(backdrop_uuid, floor_uuid);
    assert_ne!(backdrop_uuid, canopy_uuid);
    assert_eq!(canopy_shifted, canopy_uuid);
    assert_eq!(floor_grouped, floor_uuid);
    assert_eq!(floor_pos, [5.0, -6.0]);
}

#[test]
fn tiled_missing_and_duplicate_layer_ids_produce_explicit_diagnostics() {
    let dir = project();
    let root = dir.path();
    png(root, "ground.png", 240);
    let path = "maps/room.tmj";
    write_json(root, path, &tiled("../ground.png"));
    let published = cook(root);
    let baseline = fs::read(&published.archive).unwrap();

    // Missing layer id fails Cook with explicit diagnostic and preserves published archive.
    let mut missing_id = tiled("../ground.png");
    missing_id["layers"][0]
        .as_object_mut()
        .unwrap()
        .remove("id");
    write_json(root, path, &missing_id);
    let err = cook_project(root, ProjectTrust::Untrusted, || false, |_| {})
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("missing stable Tiled layer id"),
        "expected missing layer id diagnostic, got: {err}"
    );
    assert_eq!(fs::read(&published.archive).unwrap(), baseline);

    // Duplicate layer id is rejected at parse time and during Cook.
    let mut dup_id = tiled("../ground.png");
    dup_id["layers"].as_array_mut().unwrap().push(json!({
        "id": 1,
        "name": "duplicate_floor",
        "type": "tilelayer",
        "data": [0, 0, 0, 7]
    }));
    let parse_err = import_tiled_json(&serde_json::to_vec(&dup_id).unwrap()).unwrap_err();
    assert!(
        matches!(
            parse_err,
            Import2dError::DuplicateLayerId {
                format: "Tiled",
                ref id,
                ..
            } if id == "1"
        ),
        "unexpected error: {parse_err}"
    );
    write_json(root, path, &dup_id);
    let cook_err = cook_project(root, ProjectTrust::Untrusted, || false, |_| {})
        .unwrap_err()
        .to_string();
    assert!(
        cook_err.contains("duplicate Tiled layer id"),
        "expected duplicate layer id diagnostic, got: {cook_err}"
    );
    assert_eq!(fs::read(&published.archive).unwrap(), baseline);

    // Zero layer id is rejected as invalid.
    let mut zero_id = tiled("../ground.png");
    zero_id["layers"][0]["id"] = json!(0);
    let zero_err = import_tiled_json(&serde_json::to_vec(&zero_id).unwrap()).unwrap_err();
    assert!(
        matches!(
            zero_err,
            Import2dError::InvalidLayerId {
                format: "Tiled",
                ..
            }
        ),
        "unexpected error: {zero_err}"
    );
}

#[test]
fn ldtk_layer_iid_stability_and_missing_or_duplicate_diagnostics() {
    let source_id: AssetId = "0193a100-1111-7000-8000-000000000081".parse().unwrap();
    let mut doc = ldtk();
    doc["levels"][0]["layerInstances"] = json!([
        {
            "__identifier": "Canopy",
            "iid": "iid-canopy",
            "__type": "Tiles",
            "__tilesetDefUid": 3,
            "__gridSize": 2,
            "gridTiles": [{"px": [0, 0], "t": 0}]
        },
        {
            "__identifier": "Ground",
            "iid": "iid-ground",
            "__type": "Tiles",
            "__tilesetDefUid": 3,
            "__gridSize": 2,
            "gridTiles": [{"px": [0, 0], "t": 1}, {"px": [2, 0], "t": 0}]
        }
    ]);

    let lower_layer_uuid = |value: &Value, target_layer: i32| -> nara_core::EntityUuid {
        let parsed = import_ldtk_json(&serde_json::to_vec(value).unwrap()).unwrap();
        let lowered =
            lower_ldtk_scene(source_id, &parsed, &MapImportSemanticConfig::default()).unwrap();
        let scene = CookedScene::parse(&lowered.scene.bytes).unwrap();
        let mut registry = CookedRegistry::new();
        registry.register_builtins().unwrap();
        let prepared = scene.prepare(&registry).unwrap();
        let rows: Vec<_> = prepared
            .rows()
            .filter(|row| {
                row.get::<TilemapSource>()
                    .is_some_and(|grid| grid.layer == target_layer)
            })
            .map(|row| row.id())
            .collect();
        assert_eq!(rows.len(), 1);
        rows[0]
    };

    // LDtk reverses layer order: Ground -> layer 0, Canopy -> layer 1.
    let ground_before = lower_layer_uuid(&doc, 0);
    let canopy_before = lower_layer_uuid(&doc, 1);
    assert_ne!(ground_before, canopy_before);

    // Flip a tile in Ground, rename Canopy, and insert an extra foreground layer.
    doc["levels"][0]["layerInstances"] = json!([
        {
            "__identifier": "Overlay",
            "iid": "iid-overlay",
            "__type": "Tiles",
            "__tilesetDefUid": 3,
            "__gridSize": 2,
            "gridTiles": [{"px": [2, 0], "t": 1}]
        },
        {
            "__identifier": "Foliage",
            "iid": "iid-canopy",
            "__type": "Tiles",
            "__tilesetDefUid": 3,
            "__gridSize": 2,
            "gridTiles": [{"px": [0, 0], "t": 0}]
        },
        {
            "__identifier": "Ground",
            "iid": "iid-ground",
            "__type": "Tiles",
            "__tilesetDefUid": 3,
            "__gridSize": 2,
            "gridTiles": [{"px": [0, 0], "t": 1, "f": 1}, {"px": [2, 0], "t": 0}]
        }
    ]);
    let canopy_after = lower_layer_uuid(&doc, 1);
    assert_eq!(canopy_after, canopy_before);

    // Duplicate layer iid produces typed DuplicateLayerId.
    let mut dup = doc.clone();
    dup["levels"][0]["layerInstances"][0]["iid"] = json!("iid-canopy");
    let dup_err = import_ldtk_json(&serde_json::to_vec(&dup).unwrap()).unwrap_err();
    assert!(
        matches!(
            dup_err,
            Import2dError::DuplicateLayerId {
                format: "LDtk",
                ref id,
                ..
            } if id == "iid-canopy"
        ),
        "unexpected error: {dup_err}"
    );

    // Missing layer iid is rejected during scene lowering.
    let mut missing = ldtk();
    missing["levels"][0]["layerInstances"][0]
        .as_object_mut()
        .unwrap()
        .remove("iid");
    let parsed_missing = import_ldtk_json(&serde_json::to_vec(&missing).unwrap()).unwrap();
    let missing_err = lower_ldtk_scene(
        source_id,
        &parsed_missing,
        &MapImportSemanticConfig::default(),
    )
    .unwrap_err()
    .to_string();
    assert!(
        missing_err.contains("missing stable LDtk layer id"),
        "expected missing LDtk layer id diagnostic, got: {missing_err}"
    );
}

#[test]
fn tiled_semantic_mapping_visibility_and_strict_unmapped_report() {
    let source_id: AssetId = "0193a100-1111-7000-8000-000000000082".parse().unwrap();
    let map_json = json!({
        "orientation": "orthogonal",
        "width": 2,
        "height": 2,
        "tilewidth": 8,
        "tileheight": 8,
        "tilesets": [{
            "firstgid": 1,
            "name": "ground",
            "tilewidth": 8,
            "tileheight": 8,
            "columns": 2,
            "tilecount": 2,
            "image": "../ground.png",
            "imagewidth": 16,
            "imageheight": 8
        }],
        "layers": [
            {
                "id": 10,
                "name": "floor",
                "type": "tilelayer",
                "visible": true,
                "data": [1, 2, 0, 1]
            },
            {
                "id": 20,
                "name": "secrets",
                "type": "tilelayer",
                "visible": false,
                "offsetx": 4,
                "offsety": 2,
                "data": [0, 0, 2, 0]
            },
            {
                "id": 30,
                "name": "gameplay",
                "type": "objectgroup",
                "offsetx": 2,
                "offsety": 4,
                "objects": [
                    {
                        "id": 101,
                        "name": "hero_spawn",
                        "class": "spawn",
                        "point": true,
                        "x": 6,
                        "y": 8
                    },
                    {
                        "id": 102,
                        "name": "exit_sensor",
                        "type": "trigger",
                        "x": 10,
                        "y": 12,
                        "width": 8,
                        "height": 6
                    },
                    {
                        "id": 103,
                        "name": "pillar_blocker",
                        "class": "blocker",
                        "ellipse": true,
                        "x": 20,
                        "y": 10,
                        "width": 6,
                        "height": 6
                    },
                    {
                        "id": 104,
                        "name": "mystery_prop",
                        "class": "decor",
                        "x": 0,
                        "y": 0,
                        "width": 4,
                        "height": 4
                    }
                ]
            }
        ]
    });
    let parsed = import_tiled_json(&serde_json::to_vec(&map_json).unwrap()).unwrap();

    // 1. Default VisualOnly mode: emits visual layers (hidden preserved as Visibility::Hidden)
    //    and reports all 4 unmapped gameplay objects explicitly.
    let visual =
        lower_tiled_scene(source_id, &parsed, &MapImportSemanticConfig::default()).unwrap();
    assert_eq!(visual.report.visual_layers, 2);
    assert_eq!(visual.report.hidden_visual_layers, 1);
    assert_eq!(visual.report.skipped_hidden_layers, 0);
    assert_eq!(
        (
            visual.report.spawns,
            visual.report.triggers,
            visual.report.blockers
        ),
        (0, 0, 0)
    );
    assert_eq!(visual.report.unmapped.len(), 4);
    assert!(visual.report.unmapped.iter().all(|item| {
        item.kind == UnmappedSemanticKind::TiledObject
            && item.layer_name == "gameplay"
            && item.layer_id == "30"
            && item.reason == UnmappedSemanticReason::VisualOnlyMode
    }));
    let visual_scene = CookedScene::parse(&visual.scene.bytes).unwrap();
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    let prepared_visual = visual_scene.prepare(&registry).unwrap();
    let hidden_row = prepared_visual
        .rows()
        .find(|row| {
            row.get::<Name>()
                .is_some_and(|name| name.as_str() == "secrets")
        })
        .unwrap();
    assert_eq!(hidden_row.get::<Visibility>(), Some(&Visibility::Hidden));
    assert_eq!(
        hidden_row.get::<Transform>().unwrap().xy(),
        Vec2::new(4.0, -2.0)
    );

    // 2. HiddenLayerPolicy::Skip omits hidden tile layers.
    let skip_cfg = MapImportSemanticConfig::default().with_hidden_layers(HiddenLayerPolicy::Skip);
    let skipped = lower_tiled_scene(source_id, &parsed, &skip_cfg).unwrap();
    assert_eq!(skipped.report.visual_layers, 1);
    assert_eq!(skipped.report.skipped_hidden_layers, 1);

    // 3. Permissive mode maps spawn/trigger/blocker and reports mystery_prop as NoMatchingRule.
    let semantic_cfg = MapImportSemanticConfig::permissive()
        .with_rule(MapSemanticRule::new("spawn", SemanticRole::Spawn).with_tag("player"))
        .with_rule(MapSemanticRule::new("trigger", SemanticRole::Trigger).with_tag("exit"))
        .with_rule(MapSemanticRule::new("blocker", SemanticRole::Blocker));
    let lowered = lower_tiled_scene(source_id, &parsed, &semantic_cfg).unwrap();
    assert_eq!(
        (
            lowered.report.spawns,
            lowered.report.triggers,
            lowered.report.blockers
        ),
        (1, 1, 1)
    );
    assert_eq!(lowered.report.unmapped.len(), 1);
    assert_eq!(lowered.report.unmapped[0].item_name, "mystery_prop");
    assert_eq!(lowered.report.unmapped[0].item_type, "decor");
    assert_eq!(
        lowered.report.unmapped[0].reason,
        UnmappedSemanticReason::NoMatchingRule
    );

    let scene = CookedScene::parse(&lowered.scene.bytes).unwrap();
    let prepared = scene.prepare(&registry).unwrap();
    let spawn_row = prepared
        .rows()
        .find(|row| {
            row.get::<Name>()
                .is_some_and(|name| name.as_str() == "hero_spawn")
        })
        .unwrap();
    assert_eq!(
        spawn_row.get::<Transform>().unwrap().xy(),
        Vec2::new(8.0, -12.0)
    );
    assert!(spawn_row.get::<ColliderSource>().is_none());
    let spawn_tags = spawn_row.get::<Tags>().unwrap();
    assert!(spawn_tags.contains("spawn") && spawn_tags.contains("player"));

    let trigger_row = prepared
        .rows()
        .find(|row| {
            row.get::<Name>()
                .is_some_and(|name| name.as_str() == "exit_sensor")
        })
        .unwrap();
    assert_eq!(
        trigger_row.get::<Transform>().unwrap().xy(),
        Vec2::new(16.0, -19.0)
    );
    assert_eq!(
        trigger_row.get::<ColliderSource>(),
        Some(&ColliderSource {
            half_extents: Vec2::new(4.0, 3.0),
            radius: None,
        })
    );
    let trigger_tags = trigger_row.get::<Tags>().unwrap();
    assert!(
        trigger_tags.contains("trigger")
            && trigger_tags.contains("sensor")
            && trigger_tags.contains("exit")
    );

    let blocker_row = prepared
        .rows()
        .find(|row| {
            row.get::<Name>()
                .is_some_and(|name| name.as_str() == "pillar_blocker")
        })
        .unwrap();
    assert_eq!(
        blocker_row.get::<Transform>().unwrap().xy(),
        Vec2::new(25.0, -17.0)
    );
    assert_eq!(
        blocker_row.get::<ColliderSource>(),
        Some(&ColliderSource {
            half_extents: Vec2::new(3.0, 3.0),
            radius: Some(3.0),
        })
    );
    let blocker_tags = blocker_row.get::<Tags>().unwrap();
    assert!(blocker_tags.contains("blocker") && blocker_tags.contains("solid"));

    // Reordering objects in the objectgroup preserves every semantic entity UUID.
    let mut reordered_json = map_json.clone();
    reordered_json["layers"][2]["objects"]
        .as_array_mut()
        .unwrap()
        .reverse();
    let reordered_parsed =
        import_tiled_json(&serde_json::to_vec(&reordered_json).unwrap()).unwrap();
    let reordered = lower_tiled_scene(source_id, &reordered_parsed, &semantic_cfg).unwrap();
    let reordered_scene = CookedScene::parse(&reordered.scene.bytes).unwrap();
    let prepared_reordered = reordered_scene.prepare(&registry).unwrap();
    assert!(prepared_reordered.row(spawn_row.id()).is_some());
    assert!(prepared_reordered.row(trigger_row.id()).is_some());
    assert!(prepared_reordered.row(blocker_row.id()).is_some());

    // 4. Strict mode rejects unmapped mystery_prop both directly and via Cook .meta settings.
    let strict_cfg = semantic_cfg.clone().with_mode(SemanticImportMode::Strict);
    let strict_err = lower_tiled_scene(source_id, &parsed, &strict_cfg)
        .unwrap_err()
        .to_string();
    assert!(
        strict_err.contains("mystery_prop") && strict_err.contains("decor"),
        "expected unmapped item in strict error, got: {strict_err}"
    );

    // End-to-end Cook with strict .meta sidecar: first fails, then succeeds once decor is ignored.
    let dir = project();
    let root = dir.path();
    let image_bytes = encode_rgba8_png(16, 8, &[220; 16 * 8 * 4]).unwrap();
    fs::write(root.join("assets/ground.png"), image_bytes).unwrap();
    write_json(root, "maps/room.tmj", &map_json);
    let meta_path = root.join("assets/maps/room.tmj.meta");
    fs::write(
        &meta_path,
        format!(
            r#"AssetMeta(
    id: "{source_id}",
    importer: "nara.tiled",
    settings: (
        mode: Strict,
        hidden_layers: PreserveHidden,
        rules: [
            (match_type: "spawn", role: Spawn, tags: ["player"]),
            (match_type: "trigger", role: Trigger, tags: ["exit"]),
            (match_type: "blocker", role: Blocker),
        ],
    ),
)"#
        ),
    )
    .unwrap();
    let cook_strict_err = cook_project(root, ProjectTrust::Untrusted, || false, |_| {})
        .unwrap_err()
        .to_string();
    assert!(
        cook_strict_err.contains("mystery_prop") && cook_strict_err.contains("strict map import"),
        "unexpected cook error: {cook_strict_err}"
    );

    fs::write(
        &meta_path,
        format!(
            r#"AssetMeta(
    id: "{source_id}",
    importer: "nara.tiled",
    settings: (
        mode: Strict,
        hidden_layers: PreserveHidden,
        rules: [
            (match_type: "spawn", role: Spawn, tags: ["player"]),
            (match_type: "trigger", role: Trigger, tags: ["exit"]),
            (match_type: "blocker", role: Blocker),
            (match_type: "decor", role: Ignore),
        ],
    ),
)"#
        ),
    )
    .unwrap();
    let report = cook(root);
    let pack = NpakArchive::open(report.archive).unwrap();
    let key = AssetProductRef::named(source_id, "tilemap").unwrap();
    let cooked_bytes = pack.read_product_kind(key, NpakEntryKind::Scene).unwrap();
    let cooked_scene = CookedScene::parse(&cooked_bytes).unwrap();
    let prepared_cooked = cooked_scene.prepare(&registry).unwrap();
    assert!(prepared_cooked.row(spawn_row.id()).is_some());
    assert!(prepared_cooked.row(trigger_row.id()).is_some());
    assert!(prepared_cooked.row(blocker_row.id()).is_some());
}

#[test]
fn ldtk_px_offset_intgrid_solid_cells_and_entity_semantics() {
    let source_id: AssetId = "0193a100-1111-7000-8000-000000000083".parse().unwrap();
    let ldtk_json = json!({
        "defs": {
            "tilesets": [{
                "identifier": "World",
                "uid": 3,
                "tileGridSize": 8,
                "pxWid": 16,
                "pxHei": 8,
                "relPath": "../world.png"
            }]
        },
        "levels": [{
            "identifier": "Room",
            "iid": "lvl-room",
            "pxWid": 32,
            "pxHei": 16,
            "worldX": 16,
            "worldY": 8,
            "layerInstances": [
                {
                    "__identifier": "Actors",
                    "iid": "ldtk-actors",
                    "__type": "Entities",
                    "__gridSize": 8,
                    "entityInstances": [
                        {
                            "__identifier": "HeroSpawn",
                            "iid": "ent-hero",
                            "px": [12, 6],
                            "__tags": ["player"]
                        },
                        {
                            "__identifier": "Portal",
                            "iid": "ent-portal",
                            "px": [8, 8],
                            "width": 16,
                            "height": 8,
                            "__pivot": [0.0, 0.0]
                        }
                    ]
                },
                {
                    "__identifier": "Walls",
                    "iid": "ldtk-walls",
                    "__type": "IntGrid",
                    "__gridSize": 8,
                    "__cWid": 4,
                    "__cHei": 2,
                    "visible": false,
                    "pxOffsetX": 2,
                    "pxOffsetY": 4,
                    "intGridCsv": [1, 1, 0, 1, 0, 2, 0, 0]
                },
                {
                    "__identifier": "Floor",
                    "iid": "ldtk-floor",
                    "__type": "Tiles",
                    "__tilesetDefUid": 3,
                    "__gridSize": 8,
                    "__cWid": 4,
                    "__cHei": 2,
                    "__pxTotalOffsetX": 4,
                    "__pxTotalOffsetY": 6,
                    "gridTiles": [{"px": [0, 0], "t": 1}]
                }
            ]
        }]
    });
    let parsed = import_ldtk_json(&serde_json::to_vec(&ldtk_json).unwrap()).unwrap();

    // Visual-only mode reports both IntGrid values (1, 2) and both entities as unmapped.
    let visual = lower_ldtk_scene(source_id, &parsed, &MapImportSemanticConfig::default()).unwrap();
    assert_eq!(visual.report.visual_layers, 1);
    assert_eq!(visual.report.unmapped.len(), 4);
    assert!(
        visual
            .report
            .unmapped
            .iter()
            .all(|item| { item.reason == UnmappedSemanticReason::VisualOnlyMode })
    );

    // Strict mode without handling IntGrid value 2 rejects the unmapped IntGrid value.
    let partial_strict = MapImportSemanticConfig::strict()
        .with_rule(MapSemanticRule::new("HeroSpawn", SemanticRole::Spawn))
        .with_rule(MapSemanticRule::new("Portal", SemanticRole::Trigger))
        .with_intgrid_solid_values([1]);
    let partial_err = lower_ldtk_scene(source_id, &parsed, &partial_strict)
        .unwrap_err()
        .to_string();
    assert!(
        partial_err.contains("intgrid:2") && partial_err.contains("ldtk-walls"),
        "expected unmapped intgrid:2 diagnostic, got: {partial_err}"
    );

    // Strict mode with value 2 ignored lowers Floor (with __pxTotalOffset), 2 merged IntGrid
    // blocker spans, HeroSpawn, and Portal cleanly.
    let full_strict = partial_strict.with_intgrid_ignored_values([2]);
    let lowered = lower_ldtk_scene(source_id, &parsed, &full_strict).unwrap();
    assert_eq!(lowered.report.visual_layers, 1);
    assert_eq!(lowered.report.spawns, 1);
    assert_eq!(lowered.report.triggers, 1);
    assert_eq!(lowered.report.blockers, 2);
    assert_eq!(lowered.report.intgrid_blockers, 2);
    assert_eq!(lowered.report.ignored_items, 1);
    assert!(lowered.report.unmapped.is_empty());

    let scene = CookedScene::parse(&lowered.scene.bytes).unwrap();
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    let prepared = scene.prepare(&registry).unwrap();

    let floor = prepared
        .rows()
        .find(|row| row.get::<TilemapSource>().is_some())
        .unwrap();
    assert_eq!(
        floor.get::<Transform>().unwrap().xy(),
        Vec2::new(20.0, -14.0)
    );

    let spawn = prepared
        .rows()
        .find(|row| {
            row.get::<Name>()
                .is_some_and(|name| name.as_str() == "Room/HeroSpawn")
        })
        .unwrap();
    assert_eq!(
        spawn.get::<Transform>().unwrap().xy(),
        Vec2::new(28.0, -14.0)
    );
    let spawn_tags = spawn.get::<Tags>().unwrap();
    assert!(spawn_tags.contains("spawn") && spawn_tags.contains("player"));

    let portal = prepared
        .rows()
        .find(|row| {
            row.get::<Name>()
                .is_some_and(|name| name.as_str() == "Room/Portal")
        })
        .unwrap();
    assert_eq!(
        portal.get::<Transform>().unwrap().xy(),
        Vec2::new(32.0, -20.0)
    );
    assert_eq!(
        portal.get::<ColliderSource>(),
        Some(&ColliderSource {
            half_extents: Vec2::new(8.0, 4.0),
            radius: None,
        })
    );

    let merged_wall = prepared
        .rows()
        .find(|row| {
            row.get::<Name>()
                .is_some_and(|name| name.as_str() == "Room/Walls/intgrid_r0_c0_1")
        })
        .unwrap();
    assert_eq!(
        merged_wall.get::<Transform>().unwrap().xy(),
        Vec2::new(26.0, -16.0)
    );
    assert_eq!(
        merged_wall.get::<ColliderSource>(),
        Some(&ColliderSource {
            half_extents: Vec2::new(8.0, 4.0),
            radius: None,
        })
    );
    assert_eq!(merged_wall.get::<Visibility>(), Some(&Visibility::Hidden));
    let wall_tags = merged_wall.get::<Tags>().unwrap();
    assert!(
        wall_tags.contains("blocker")
            && wall_tags.contains("solid")
            && wall_tags.contains("intgrid")
    );

    // End-to-end Cook with LDtk .meta semantic settings.
    let dir = project();
    let root = dir.path();
    let image_bytes = encode_rgba8_png(16, 8, &[180; 16 * 8 * 4]).unwrap();
    fs::write(root.join("assets/world.png"), image_bytes).unwrap();
    write_json(root, "maps/world.ldtk", &ldtk_json);
    fs::write(
        root.join("assets/maps/world.ldtk.meta"),
        format!(
            r#"AssetMeta(
    id: "{source_id}",
    importer: "nara.ldtk",
    settings: (
        mode: Strict,
        hidden_layers: PreserveHidden,
        rules: [
            (match_type: "HeroSpawn", role: Spawn),
            (match_type: "Portal", role: Trigger),
        ],
        intgrid_solid_values: [1],
        intgrid_ignored_values: [2],
    ),
)"#
        ),
    )
    .unwrap();
    let report = cook(root);
    let pack = NpakArchive::open(report.archive).unwrap();
    let key = AssetProductRef::named(source_id, "tilemap").unwrap();
    let cooked_bytes = pack.read_product_kind(key, NpakEntryKind::Scene).unwrap();
    let cooked_scene = CookedScene::parse(&cooked_bytes).unwrap();
    let prepared_cooked = cooked_scene.prepare(&registry).unwrap();
    assert!(prepared_cooked.row(floor.id()).is_some());
    assert!(prepared_cooked.row(spawn.id()).is_some());
    assert!(prepared_cooked.row(portal.id()).is_some());
    assert!(prepared_cooked.row(merged_wall.id()).is_some());
}

#[test]
fn tiled_eight_orientations_share_one_non_square_grid() {
    let id: AssetId = "0193a100-1111-7000-8000-000000000081".parse().unwrap();
    let mut map = tiled("ground.png");
    map["width"] = json!(4);
    map["tileheight"] = json!(3);
    map["tilesets"][0]["tileheight"] = json!(3);
    map["tilesets"][0]["imageheight"] = json!(3);
    map["layers"][0]["data"] = json!([
        7,
        0x8000_0007u32,
        0x4000_0007u32,
        0xc000_0007u32,
        0x2000_0007u32,
        0xa000_0007u32,
        0x6000_0007u32,
        0xe000_0007u32
    ]);
    let map = import_tiled_json(&serde_json::to_vec(&map).unwrap()).unwrap();
    let output = lower_tiled_scene(id, &map, &MapImportSemanticConfig::default()).unwrap();
    let scene = CookedScene::parse(&output.scene.bytes).unwrap();
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    let prepared = scene.prepare(&registry).unwrap();
    assert_eq!(prepared.rows().count(), 1);
    let row = prepared.rows().next().unwrap();
    let grid = row.get::<TilemapSource>().unwrap();
    assert_eq!(grid.tile_size, Vec2::new(2.0, 3.0));
    assert_eq!(grid.cells.0, [1; 8]);
    assert_eq!(grid.cell_coordinates(0), Some((0, -2)));
    assert_eq!(grid.cell_coordinates(7), Some((3, -1)));
    let plane = row
        .get::<nara_scene::components::TileOrientations>()
        .unwrap();
    assert_eq!(plane.words.0.len(), 2);
    assert_eq!(
        (0..8).map(|i| plane.get(i)).collect::<Vec<_>>(),
        [
            (true, false, 1),
            (true, true, 1),
            (false, false, 1),
            (false, true, 1),
            (false, false, 0),
            (true, false, 0),
            (false, true, 0),
            (true, true, 0),
        ]
    );
}

#[test]
fn aseprite_canvas_sockets_and_unicode_survive_cook_and_reverse_tags() {
    let dir = project();
    let root = dir.path();
    png(root, "hero.png", 240);
    let mut doc = sheet(40);
    doc["frames"][0]["frame"]["w"] = json!(1);
    for i in 0..2usize {
        let frame = &mut doc["frames"][i];
        frame["trimmed"] = json!(true);
        frame["sourceSize"] = json!({"w":8,"h":10});
        frame["spriteSourceSize"] = json!({"x":3-i,"y":6+i,"w":1+i,"h":2});
    }
    doc["meta"]["frameTags"] = json!([
        {"name":"待机","from":0,"to":1},
        {"name":"攻撃","from":0,"to":1,"direction":"reverse"}
    ]);
    doc["meta"]["slices"] = json!([
        {"name":"pivot","keys":[{"frame":0,"bounds":{"x":2,"y":6,"w":4,"h":3},"pivot":{"x":2,"y":2}}]},
        {"name":"手","keys":[
            {"frame":0,"bounds":{"x":4,"y":3,"w":2,"h":2}},
            {"frame":1,"bounds":{"x":5,"y":4,"w":2,"h":2}}
        ]}
    ]);
    write_json(root, "hero.aseprite.json", &doc);
    let pack = NpakArchive::open(cook(root).archive).unwrap();
    let id = meta(root, "hero.aseprite.json", ASEPRITE_IMPORTER);
    let bytes = pack.read_kind(id, NpakEntryKind::SpriteAnimation).unwrap();
    let set = SpriteAnimationSet::from_cooked(&bytes).unwrap();
    assert_eq!(set.encode_cooked().unwrap(), bytes);
    assert_eq!(
        SpriteAnimationSet::from_ron(&set.to_ron().unwrap()).unwrap(),
        set
    );
    let frames = set.get("待机").unwrap().frames();
    for (i, frame) in frames.iter().enumerate() {
        assert_eq!(frame, &set.get("攻撃").unwrap().frames()[1 - i]);
        let layout = frame.layout().unwrap();
        assert_eq!(layout.source_size, [8, 10]);
        assert_eq!(layout.sprite_source_offset, [3 - i as u32, 6 + i as u32]);
        assert_eq!(layout.pivot, Some([4.0, 8.0]));
        assert_eq!(layout.sockets["手"], [5.0 + i as f32, 4.0 + i as f32]);
    }
}

#[test]
fn mixed_ldtk_flips_keep_the_plain_layer_identity_and_cell_ids() {
    let id: AssetId = "0193a100-1111-7000-8000-000000000082".parse().unwrap();
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    let mut original = None;
    for flag in 0..=3 {
        let mut doc = ldtk();
        doc["levels"][0]["layerInstances"][0]["gridTiles"] = json!([
            {"px":[0,0],"t":0,"f":0}, {"px":[2,0],"t":1,"f":flag}
        ]);
        let project = import_ldtk_json(&serde_json::to_vec(&doc).unwrap()).unwrap();
        let lowered = lower_ldtk_scene(id, &project, &MapImportSemanticConfig::default()).unwrap();
        let scene = CookedScene::parse(&lowered.scene.bytes).unwrap();
        let prepared = scene.prepare(&registry).unwrap();
        assert_eq!(prepared.rows().count(), 1);
        let row = prepared.rows().next().unwrap();
        assert_eq!(*original.get_or_insert(row.id()), row.id());
        let plane = row.get::<nara_scene::components::TileOrientations>();
        assert_eq!(plane.is_none(), flag == 0);
        let grid = row.get::<TilemapSource>().unwrap().grid(plane);
        assert_eq!(grid.ids(), &[1, 2]);
        assert_eq!(grid.orientation(0), (false, false, 0));
        assert_eq!(grid.orientation(1), (flag & 1 != 0, flag & 2 != 0, 0));
    }
}

#[test]
fn tileset_ron_animation_is_optional_and_ntls_checks_every_frame() {
    let source = r#"TileSet(
        image: "0193a100-1111-7000-8000-000000000001",
        layout: (tile_size: (1.0, 1.0), columns: 2, rows: 1),
        tiles: [(), ()],
    )"#;
    let static_set = TileSetAsset::from_ron(source).unwrap();
    let static_bytes = static_set.encode_cooked().unwrap();
    assert_eq!(static_bytes.len(), 68 + 2 * 5 + 2);
    assert!(
        TileSetAsset::from_cooked(&static_bytes)
            .unwrap()
            .animations
            .is_empty()
    );
    let animated = source.replace(
        "tiles:",
        "animations: [(tile_id: 0, frames: [(tile_id: 1, duration_ms: 90)])], tiles:",
    );
    let set = TileSetAsset::from_ron(&animated).unwrap();
    let bytes = set.encode_cooked().unwrap();
    assert_eq!(TileSetAsset::from_cooked(&bytes).unwrap(), set);
    for end in 0..bytes.len() {
        assert!(TileSetAsset::from_cooked(&bytes[..end]).is_err());
    }
    let mut zero = bytes.clone();
    // The final u16 is the layer count, immediately after the frame duration.
    zero[bytes.len() - 6..bytes.len() - 2].fill(0);
    assert!(TileSetAsset::from_cooked(&zero).is_err());
    assert!(
        TileSetAsset::from_ron(&animated.replace("duration_ms: 90", "duration_ms: 0")).is_err()
    );
}

#[test]
fn tiled_tile_object_alignment_precedes_rotation_and_layer_translation() {
    let id = "0193a100-1111-7000-8000-000000000082".parse().unwrap();
    let config = MapImportSemanticConfig::permissive()
        .with_rule(MapSemanticRule::new("spawn", SemanticRole::Spawn));
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    for (alignment, rotation, expected) in [
        ("center", 0, Vec2::new(12., -24.)),
        ("center", 90, Vec2::new(12., -24.)),
        ("topleft", 90, Vec2::new(9., -28.)),
        ("bottom", 90, Vec2::new(15., -24.)),
        ("unspecified", 0, Vec2::new(16., -21.)),
    ] {
        let doc = json!({
            "orientation":"orthogonal", "width":1, "height":1, "tilewidth":8, "tileheight":6,
            "tilesets":[{"firstgid":1, "name":"tiles", "tilewidth":8, "tileheight":6,
                "columns":1, "tilecount":1, "objectalignment":alignment}],
            "layers":[{"id":1, "type":"objectgroup", "name":"objects", "offsetx":2, "offsety":4,
                "objects":[{"id":1, "gid":1, "class":"spawn", "name":"hero", "x":10, "y":20,
                    "width":8, "height":6, "rotation":rotation}]}]
        });
        let map = import_tiled_json(&serde_json::to_vec(&doc).unwrap()).unwrap();
        let lowered = lower_tiled_scene(id, &map, &config).unwrap();
        let scene = CookedScene::parse(&lowered.scene.bytes).unwrap();
        let prepared = scene.prepare(&registry).unwrap();
        let row = prepared.rows().next().unwrap();
        let transform = row.get::<Transform>().unwrap();
        assert!(transform.xy().distance(expected) < 1e-5, "{alignment}");
        assert!((transform.z_angle() + (rotation as f32).to_radians()).abs() < 1e-5);
    }
}

#[test]
fn previous_map_importer_caches_are_rebuilt_once() {
    use nara_asset::{ImporterRegistry, cook::register_png_importer};
    use nara_cook::delivery::cook_project_with_importers;

    let dir = project();
    let root = dir.path();
    png(root, "world.png", 255);
    write_json(root, "maps/map.tmj", &tiled("../world.png"));
    let mut world = ldtk();
    let layer = &mut world["levels"][0]["layerInstances"][0];
    layer["pxOffsetX"] = json!(1);
    layer["pxTotalOffsetX"] = json!(4);
    write_json(root, "maps/world.ldtk", &world);
    let mut old = ImporterRegistry::new();
    register_png_importer(&mut old).unwrap();
    let current = default_importers().unwrap();
    for (id, revision) in [(TILED_IMPORTER, 3), (LDTK_IMPORTER, 4)] {
        let registry = current.clone();
        let version = current.get(id).unwrap().version();
        let fingerprint = version
            .strip_prefix(&format!("{id}.ntls-nscn.v{revision}."))
            .unwrap();
        old.register_adapter(
            id,
            format!("{id}.ntls-nscn.v{}.{fingerprint}", revision - 1),
            move |bytes, ctx| {
                let adapter = registry.get(id).unwrap();
                if id == TILED_IMPORTER {
                    return adapter.import(bytes, ctx);
                }
                // Seed NIC1 under the original bytes with the scene produced by v3.
                let mut doc: Value = serde_json::from_slice(bytes).unwrap();
                let layer = doc["levels"][0]["layerInstances"][0]
                    .as_object_mut()
                    .unwrap();
                for key in ["pxTotalOffsetX", "identifier"] {
                    if let Some(value) = layer.remove(key) {
                        layer.insert(format!("__{key}"), value);
                    }
                }
                adapter.import(&serde_json::to_vec(&doc).unwrap(), ctx)
            },
        )
        .unwrap();
    }
    let previous = || {
        cook_project_with_importers(root, ProjectTrust::Untrusted, old.clone(), || false, |_| {})
            .unwrap()
    };
    assert_eq!(previous().cache_misses, 3);
    let layer_x = |report: &DeliveryReport| {
        let pack = NpakArchive::from_bytes(fs::read(&report.archive).unwrap()).unwrap();
        let id = meta(root, "maps/world.ldtk", LDTK_IMPORTER);
        let key = AssetProductRef::named(id, "tilemap").unwrap();
        let bytes = pack.read_product_kind(key, NpakEntryKind::Scene).unwrap();
        let scene = CookedScene::parse(&bytes).unwrap();
        let mut registry = CookedRegistry::new();
        registry.register_builtins().unwrap();
        let prepared = scene.prepare(&registry).unwrap();
        prepared
            .rows()
            .next()
            .unwrap()
            .get::<Transform>()
            .unwrap()
            .xy()
            .x
    };
    let cached = previous();
    assert_eq!(cached.cache_hits, 3);
    assert_eq!(layer_x(&cached), 20.0); // worldX + v3 total offset
    let rebuilt = cook(root);
    assert_eq!((rebuilt.cache_hits, rebuilt.cache_misses), (1, 2));
    assert_eq!(layer_x(&rebuilt), 17.0); // worldX + local offset
    let warm = cook(root);
    assert_eq!((warm.cache_hits, warm.cache_misses), (3, 0));
    assert_eq!(layer_x(&warm), 17.0);

    let layer = world["levels"][0]["layerInstances"][0]
        .as_object_mut()
        .unwrap();
    let name = layer.remove("__identifier").unwrap();
    layer.insert("identifier".into(), name);
    write_json(root, "maps/world.ldtk", &world);
    let reject = || {
        cook_project(root, ProjectTrust::Untrusted, || false, |_| {})
            .unwrap_err()
            .to_string()
    };
    let cold = reject();
    assert!(cold.contains("__identifier"), "{cold}");
    assert_eq!(previous().cache_misses, 1);
    assert_eq!(previous().cache_hits, 3);
    assert_eq!(reject(), cold);
}

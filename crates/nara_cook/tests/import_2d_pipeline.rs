#![cfg(all(feature = "2d", any(target_os = "linux", target_os = "macos", windows)))]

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
    process::ProjectTrust,
};
use nara_render_data::animation::SpriteAnimationSet;
use nara_scene::{
    components::{TilemapSource, Transform2d},
    cooked::{CookedRegistry, CookedScene},
};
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
        "layers":[{"name":"floor","type":"tilelayer","data":[7,8,0,7]}]})
}

fn ldtk() -> Value {
    json!({"defs":{"tilesets":[{"identifier":"World","uid":3,"tileGridSize":2,"pxWid":4,"pxHei":2,"relPath":"../world.png"}]},
        "levels":[{"identifier":"Level","pxWid":4,"pxHei":2,"worldX":16,"layerInstances":[
            {"__identifier":"Walls","__type":"Tiles","__tilesetDefUid":3,"__gridSize":2,"gridTiles":[{"px":[2,0],"t":1}]}]}]})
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
    assert_eq!(grid.tileset, id);
    assert_eq!(grid.cells.0, cells);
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
    let manifest =
        AssetBuildManifest::decode(&fs::read(root.join(".nara/assets.manifest")).unwrap()).unwrap();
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
    let manifest = root.join(".nara/assets.manifest");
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
    check_map(&pack, id, image, &[2, 0]);
    let bytes = pack
        .read_product(AssetProductRef::named(id, "tilemap").unwrap())
        .unwrap();
    let scene = CookedScene::parse(&bytes).unwrap();
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    let prepared = scene.prepare(&registry).unwrap();
    let transform = prepared
        .rows()
        .next()
        .unwrap()
        .get::<Transform2d>()
        .unwrap();
    assert_eq!(transform.scale.x, -1.0);
    assert_eq!(transform.translation.x, 20.0);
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

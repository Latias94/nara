use super::*;
use nara_asset::{ResolveProduct, ResolveProductError};
use nara_scene::components::{Spline2d, TilemapTerrainIntent};
#[path = "../fixtures/aseprite.rs"]
mod fixture;

use nara_asset::{
    AssetAppExt, AssetPlugin, Assets, RuntimeAssetSource, image::ImageAssetLoader,
    load_asset_product_sync, reload_asset_product_sync, tilemap::TileSetLoader,
};

fn preview(root: &Path) -> nara_app::App {
    let source = RuntimeAssetSource::from_project_dir_with_importers(
        root,
        "assets",
        nara_cook::preview::project_preview_importers(&Default::default()).unwrap(),
        "test",
    )
    .unwrap();
    let mut app = nara_app::App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.set_asset_source(source).unwrap();
    app.register_asset_loader(ImageAssetLoader).unwrap();
    app.register_asset_loader(TileSetLoader).unwrap();
    app
}

fn archive(root: &Path) -> NpakArchive {
    let report = cook(root);
    let pack = NpakArchive::from_bytes(fs::read(report.archive).unwrap()).unwrap();
    let manifest = AssetBuildManifest::decode(
        &fs::read(nara_core::ProjectWorkspaceLayout::new(root).cook_asset_manifest()).unwrap(),
    )
    .unwrap();
    for entry in pack.entries() {
        assert_ne!(entry.kind, NpakEntryKind::Raw);
        assert!(manifest.index().contains_key(&entry.reference()));
        pack.resolve_product(entry.reference(), entry.kind).unwrap();
    }
    pack
}

fn reject_then_restore(root: &Path, path: &str) {
    let layout = nara_core::ProjectWorkspaceLayout::new(root);
    let files = [layout.cook_archive(), layout.cook_asset_manifest()];
    let before = files.each_ref().map(|path| fs::read(path).unwrap());
    let file = root.join("assets").join(path);
    let valid = fs::read(&file).unwrap();
    fs::write(&file, b"broken").unwrap();
    assert!(verify_bake_archive(root, &root.join("assets")).is_err());
    assert!(cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).is_err());
    assert_eq!(files.each_ref().map(|path| fs::read(path).unwrap()), before);
    fs::write(file, valid).unwrap();
    assert_eq!(cook(root).cache_misses, 0);
    verify_bake_archive(root, &root.join("assets")).unwrap();
}

#[test]
fn binary_aseprite_publishes_exact_synchronized_channels_and_recovers() {
    use nara_asset::image::ImageColorSpace;
    let dir = project();
    let root = dir.path();
    let file = root.join("assets/hero.aseprite");
    fs::write(
        &file,
        fixture::file(
            32,
            vec![vec![
                fixture::layer("base", 0, 0, 0),
                fixture::cel(0, 0, 255, 0, &[1, 2, 3, 255]),
            ]],
        ),
    )
    .unwrap();
    let first = archive(root);
    let id = meta(root, "hero.aseprite", ASEPRITE_IMPORTER);
    let key = |name| AssetProductRef::named(id, name).unwrap();
    let sheet = key("sheet");
    assert_eq!(first.entries().len(), 3);
    assert!(matches!(
        first.resolve_product(key("sheet_normal"), NpakEntryKind::Image),
        Err(ResolveProductError::Missing(_))
    ));
    assert!(matches!(
        first.resolve_product(sheet, NpakEntryKind::TileSet),
        Err(ResolveProductError::WrongKind { .. })
    ));
    let mut app = preview(root);
    let world = app.world_mut().unwrap();
    let handle = load_asset_product_sync::<ImageAsset>(world, sheet).unwrap();
    let hash = world
        .resource::<Assets<ImageAsset>>()
        .get(handle)
        .unwrap()
        .content_hash();
    fs::write(&file, b"partial").unwrap();
    assert!(reload_asset_product_sync::<ImageAsset>(world, sheet).is_err());
    assert_eq!(
        hash,
        world
            .resource::<Assets<ImageAsset>>()
            .get(handle)
            .unwrap()
            .content_hash()
    );
    fs::write(&file, fixture::animation()).unwrap();
    assert_eq!(
        reload_asset_product_sync::<ImageAsset>(world, sheet).unwrap(),
        handle
    );
    assert_ne!(
        hash,
        world
            .resource::<Assets<ImageAsset>>()
            .get(handle)
            .unwrap()
            .content_hash()
    );
    let pack = archive(root);
    assert_eq!(pack.entries().len(), 6);
    let animation = SpriteAnimationSet::from_cooked(
        &pack.read_kind(id, NpakEntryKind::SpriteAnimation).unwrap(),
    )
    .unwrap();
    let frames = animation.get("run").unwrap().frames();
    assert_eq!(frames.len(), 2);
    assert!(frames[0].layout().is_some());
    let atlas = FretAtlasAsset::from_cooked(
        &pack
            .read_product_kind(key("atlas"), NpakEntryKind::FretAtlas)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(atlas.pages()[0].image, sheet);
    let uv = atlas.sprite("0").unwrap().uv;
    for (name, pixel, space) in [
        ("sheet", [8, 9, 10, 255], ImageColorSpace::Srgb),
        (
            "sheet_normal",
            [128, 128, 255, 255],
            ImageColorSpace::Linear,
        ),
        ("sheet_emissive", [9, 0, 0, 255], ImageColorSpace::Srgb),
        ("sheet_mask", [6, 5, 4, 255], ImageColorSpace::Linear),
    ] {
        let image = ImageAsset::from_cooked(
            &pack
                .read_product_kind(key(name), NpakEntryKind::Image)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(image.extent(), atlas.pages()[0].size);
        assert_eq!(image.color_space(), space);
        let w = image.extent().width;
        let index = ((uv[1] * image.extent().height as f32).round() as u32 * w
            + (uv[0] * w as f32).round() as u32) as usize
            * 4;
        assert_eq!(&image.pixels()[index..index + 4], pixel);
    }
    reject_then_restore(root, "hero.aseprite");
}

#[test]
fn tmx_sparse_chunks_shapes_and_external_tsx_are_tracked() {
    let dir = project();
    let root = dir.path();
    fs::create_dir_all(root.join("assets/maps/sets")).unwrap();
    png(root, "ground.png", 23);
    let tsx = root.join("assets/maps/sets/a.tsx");
    let external = r#"<tileset name="a" tilewidth="2" tileheight="2" columns="2" tilecount="2"><image source="../../ground.png" width="4" height="2"/></tileset>"#;
    fs::write(&tsx, external).unwrap();
    fs::write(root.join("assets/maps/stage.tmx"),r#"<map orientation="orthogonal" width="0" height="0" infinite="1" tilewidth="2" tileheight="2">
    <tileset firstgid="1" source="sets/a.tsx"/><tileset firstgid="3" name="b" tilewidth="2" tileheight="2" columns="2" tilecount="2"><image source="../ground.png"/></tileset>
    <layer id="5" name="floor" width="193" height="193"><data encoding="csv"><chunk x="-64" y="-64" width="1" height="1">1</chunk><chunk x="128" y="128" width="1" height="1">4</chunk></data></layer>
    <objectgroup id="8" name="edges"><object id="1" x="2" y="3"><polygon points="0,0 1,2 -3,4"/></object><object id="2" x="0" y="0"><polyline points="4,1 0,0"/></object></objectgroup></map>"#).unwrap();
    let pack = archive(root);
    let id = meta(root, "maps/stage.tmx", TILED_IMPORTER);
    let extra = AssetProductRef::named(id, "tileset_1").unwrap();
    pack.resolve_product(extra, NpakEntryKind::TileSet).unwrap();
    assert!(
        pack.entry(meta(
            root,
            "maps/sets/a.tsx",
            nara_asset::TILED_TILESET_IMPORTER
        ))
        .is_none()
    );
    let bytes = pack
        .read_product(AssetProductRef::named(id, "tilemap").unwrap())
        .unwrap();
    let scene = CookedScene::parse(&bytes).unwrap();
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    let prepared = scene.prepare(&registry).unwrap();
    let mut planes = prepared
        .rows()
        .filter_map(|r| {
            r.get::<TilemapSource>()
                .map(|m| (m.origin_x, m.origin_y, m.tileset, m.cells.0.clone(), r.id()))
        })
        .collect::<Vec<_>>();
    planes.sort();
    assert_eq!(planes.len(), 2);
    assert_ne!(planes[0].4, planes[1].4);
    assert_eq!(
        planes[0],
        (-64, 63, AssetProductRef::primary(id), vec![1], planes[0].4)
    );
    assert_eq!(planes[1], (128, -129, extra, vec![2], planes[1].4));
    assert_eq!(
        prepared
            .rows()
            .filter(|r| r.get::<Spline2d>().is_some())
            .count(),
        2
    );
    assert_eq!(cook(root).cache_hits, 2);
    let mut app = preview(root);
    let world = app.world_mut().unwrap();
    let primary = AssetProductRef::primary(id);
    let handle = load_asset_product_sync::<TileSetAsset>(world, primary).unwrap();
    let other = load_asset_product_sync::<TileSetAsset>(world, extra).unwrap();
    fs::write(&tsx, b"<tileset").unwrap();
    assert!(reload_asset_product_sync::<TileSetAsset>(world, primary).is_err());
    assert!(reload_asset_product_sync::<TileSetAsset>(world, extra).is_err());
    for key in [handle, other] {
        assert!(
            world
                .resource::<Assets<TileSetAsset>>()
                .get(key)
                .unwrap()
                .animations
                .is_empty()
        );
    }
    fs::write(tsx,external.replace("</tileset>",r#"<tile id="0"><animation><frame tileid="1" duration="150"/></animation></tile></tileset>"#)).unwrap();
    assert_eq!(
        reload_asset_product_sync::<TileSetAsset>(world, primary).unwrap(),
        handle
    );
    assert_eq!(
        reload_asset_product_sync::<TileSetAsset>(world, extra).unwrap(),
        other
    );
    let resident = world.resource::<Assets<TileSetAsset>>();
    assert_eq!(
        resident.get(handle).unwrap().animations[0].frames[0].duration_ms,
        150
    );
    assert!(resident.get(other).unwrap().animations.is_empty());
    assert!(verify_bake_archive(root, &root.join("assets")).is_err());
    let report = cook(root);
    assert_eq!(report.cache_misses, 1);
    let after = NpakArchive::open(report.archive).unwrap();
    assert_ne!(pack.read(id).unwrap(), after.read(id).unwrap());
    reject_then_restore(root, "maps/sets/a.tsx");
    reject_then_restore(root, "maps/stage.tmx");
}

#[test]
fn external_ldtk_preserves_world_stack_terrain_and_uid_selection() {
    let dir = project();
    let root = dir.path();
    png(root, "world.png", 15);
    png(root, "other.png", 30);
    let mut map = ldtk();
    map["defs"]["tilesets"].as_array_mut().unwrap().push(json!({"identifier":"Other","uid":72,"tileGridSize":2,"pxWid":4,"pxHei":2,"relPath":"../other.png"}));
    map["defs"]["layers"] = json!([{"uid":8,"identifier":"Rules","tilesetDefUid":72,"autoRuleGroups":[{"active":true,"rules":[{"uid":5,"size":3,"pattern":[0,0,0,0,1,0,0,0,0],"tileIds":[1],"breakOnMatch":true}]}]}]);
    let mut level = map["levels"][0].clone();
    level["layerInstances"].as_array_mut().unwrap().extend([
        json!({"__identifier":"Overlay","__type":"AutoLayer","iid":"stack","__gridSize":2,"__tilesetDefUid":72,"autoLayerTiles":[{"px":[0,0],"t":0},{"px":[0,0],"t":1}]}),
        json!({"__identifier":"Rules","__type":"IntGrid","layerDefUid":8,"iid":"rules","__gridSize":2,"__tilesetDefUid":72,"intGridCsv":[1,0]})]);
    map["levels"][0]["worldY"] = json!(-40);
    map["levels"][0]["layerInstances"] = Value::Null;
    map["levels"][0]["externalRelPath"] = json!("level.ldtkl");
    write_json(root, "maps/world.ldtk", &map);
    write_json(root, "maps/level.ldtkl", &level);
    let pack = archive(root);
    let id = meta(root, "maps/world.ldtk", LDTK_IMPORTER);
    assert!(
        pack.entry(meta(
            root,
            "maps/level.ldtkl",
            nara_asset::LDTK_LEVEL_IMPORTER
        ))
        .is_none()
    );
    let extra = AssetProductRef::named(id, "tileset_72").unwrap();
    let key = AssetProductRef::named(id, "tilemap").unwrap();
    let set = TileSetAsset::from_cooked(
        &pack
            .read_product_kind(extra, NpakEntryKind::TileSet)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(set.image, meta(root, "other.png", IMAGE_IMPORTER));
    assert_eq!(set.rules.len(), 1);
    let bytes = pack.read_product(key).unwrap();
    let scene = CookedScene::parse(&bytes).unwrap();
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    let prepared = scene.prepare(&registry).unwrap();
    let mut layers = prepared
        .rows()
        .map(|row| {
            assert_eq!(row.get::<Transform>().unwrap().xy(), Vec2::new(16., 40.));
            let grid = row.get::<TilemapSource>().unwrap();
            if grid.layer == 0 {
                let intent = row.get::<TilemapTerrainIntent>().unwrap();
                assert_eq!(intent.cells.0, [1, 0]);
                assert_eq!(intent.resolve_tilemap(grid, &set).unwrap(), grid.cells.0);
            }
            (grid.layer, grid.tileset, grid.cells.0.clone())
        })
        .collect::<Vec<_>>();
    layers.sort();
    assert_eq!(
        layers,
        [
            (0, extra, vec![2, 0]),
            (1, extra, vec![1, 0]),
            (2, extra, vec![2, 0]),
            (3, AssetProductRef::primary(id), vec![0, 2])
        ]
    );
    level["layerInstances"][0]["gridTiles"][0]["t"] = json!(0);
    write_json(root, "maps/level.ldtkl", &level);
    assert!(verify_bake_archive(root, &root.join("assets")).is_err());
    let report = cook(root);
    assert_eq!((report.cache_hits, report.cache_misses), (2, 1));
    assert_ne!(
        NpakArchive::open(report.archive)
            .unwrap()
            .read_product(key)
            .unwrap(),
        bytes
    );
    reject_then_restore(root, "maps/level.ldtkl");
    reject_then_restore(root, "maps/world.ldtk");
}

#[test]
fn adjacent_mixed_chunks_keep_world_cells_and_ids_across_reordering() {
    let dir = project();
    let root = dir.path();
    png(root, "ground.png", 15);
    let mut map = tiled("../ground.png");
    let mut other = map["tilesets"][0].clone();
    other["firstgid"] = json!(10);
    other["name"] = json!("second");
    map["tilesets"].as_array_mut().unwrap().push(other);
    map["infinite"] = json!(true);
    map["layers"][0] = json!({"id":5,"name":"ground","type":"tilelayer","chunks":[
        {"x":-2,"y":-1,"width":2,"height":1,"data":[7,11]},
        {"x":0,"y":-1,"width":2,"height":1,"data":[10,8]}
    ]});
    let observe = |map: &Value| {
        write_json(root, "maps/world.tmj", map);
        let pack = archive(root);
        let id = meta(root, "maps/world.tmj", TILED_IMPORTER);
        let bytes = pack
            .read_product(AssetProductRef::named(id, "tilemap").unwrap())
            .unwrap();
        let scene = CookedScene::parse(&bytes).unwrap();
        let mut registry = CookedRegistry::new();
        registry.register_builtins().unwrap();
        let prepared = scene.prepare(&registry).unwrap();
        let mut cells = std::collections::BTreeMap::new();
        for row in prepared.rows() {
            let grid = row.get::<TilemapSource>().unwrap();
            assert_eq!(
                (grid.layer, grid.origin_y, grid.width, grid.height),
                (0, 0, 2, 1)
            );
            for (i, &tile) in grid
                .cells
                .0
                .iter()
                .enumerate()
                .filter(|(_, tile)| **tile != 0)
            {
                let x = grid.origin_x + i as i32;
                let product = if matches!(x, -1 | 0) {
                    AssetProductRef::named(id, "tileset_1").unwrap()
                } else {
                    AssetProductRef::primary(id)
                };
                assert_eq!(grid.tileset, product);
                assert!(cells.insert(x, (tile, row.id())).is_none());
            }
        }
        assert_eq!(cells.keys().copied().collect::<Vec<_>>(), [-2, -1, 0, 1]);
        assert_eq!(
            cells.values().map(|(tile, _)| *tile).collect::<Vec<_>>(),
            [1, 2, 1, 2]
        );
        cells
    };
    let before = observe(&map);
    map["layers"][0]["chunks"].as_array_mut().unwrap().reverse();
    assert_eq!(before, observe(&map));
}

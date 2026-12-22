use super::*;
use nara_sprite_anim::PlaybackMode;
use serde_json::json;
use std::time::Duration;

fn image_id() -> AssetId {
    "0193a100-1111-7000-8000-000000000001".parse().unwrap()
}

#[test]
fn hash_frames_preserve_export_order_and_slice_keys() {
    let sheet = import_aseprite_json(
        br#"{
        "frames":{
            "z":{"frame":{"x":0,"y":0,"w":2,"h":2},"duration":25},
            "a":{"frame":{"x":2,"y":0,"w":2,"h":2},"duration":50}},
        "meta":{"size":{"w":4,"h":2},"slices":[{"name":"hand","keys":[
            {"frame":1,"bounds":{"x":1,"y":0,"w":1,"h":2},"pivot":{"x":-1,"y":2}}]}]}}
    "#,
    )
    .unwrap();
    assert_eq!(sheet.sheet_size, [4, 2]);
    assert_eq!(sheet.frames[0].name, "z");
    let clip = sheet.animation.get("default").unwrap();
    assert_eq!(clip.mode(), PlaybackMode::Loop);
    assert_eq!(clip.frames()[0].duration(), Duration::from_millis(25));
    assert_eq!(clip.frames()[1].region().min, Vec2::new(0.5, 0.));
    assert_eq!(sheet.slices[0].bounds, [1, 0, 1, 2]);
    assert_eq!(sheet.slices[0].pivot, Some([-1, 2]));
}

fn aseprite() -> serde_json::Value {
    json!({"frames":[
        {"filename":"left","frame":{"x":0,"y":0,"w":2,"h":2},"duration":25},
        {"filename":"right","frame":{"x":2,"y":0,"w":2,"h":2},"duration":50}],
        "meta":{"size":{"w":4,"h":2},"frameTags":[
            {"name":"back","from":0,"to":1,"direction":"reverse"},
            {"name":"bounce","from":0,"to":1,"direction":"pingpong"},
            {"name":"idle","from":1,"to":1,"direction":"forward"}]}})
}
#[test]
fn array_tags_use_inclusive_ranges_and_reverse_timing() {
    let mut doc = aseprite();
    let sheet = import_aseprite_json(doc.to_string().as_bytes()).unwrap();
    let back = sheet.animation.get("back").unwrap();
    assert_eq!(back.mode(), PlaybackMode::Loop);
    assert_eq!(back.frames()[0].duration(), Duration::from_millis(50));
    assert_eq!(back.frames()[1].region(), sheet.frames[0].uv_region);
    assert_eq!(
        sheet.animation.get("bounce").unwrap().mode(),
        PlaybackMode::PingPong
    );
    assert_eq!(sheet.animation.get("idle").unwrap().frames().len(), 1);
    doc["meta"]["frameTags"] = json!([]);
    assert!(
        import_aseprite_json(doc.to_string().as_bytes())
            .unwrap()
            .animation
            .get("default")
            .is_some()
    );
}

fn tiled() -> serde_json::Value {
    json!({"orientation":"orthogonal","width":2,"height":1,"tilewidth":8,"tileheight":8,
        "tilesets":[{"firstgid":1,"name":"ground","tilewidth":8,"tileheight":8,"columns":2,"tilecount":2,"margin":1,"spacing":1,"image":"ground.png","imagewidth":19,"imageheight":10}],
        "layers":[{"name":"land","type":"tilelayer","data":[0xf0000002_u32,0],"properties":[{"name":"solid","type":"bool","value":true}]},
        {"name":"spawns","type":"objectgroup","objects":[{"id":5,"name":"enemy","x":8,"y":4,"gid":0x40000001_u32,
            "properties":[{"name":"hp","type":"int","value":20},{"name":"title","type":"string","value":"boss"}]}]}]})
}
#[test]
fn tiled_masks_all_four_flags_and_retains_typed_properties() {
    let map = import_tiled_json(tiled().to_string().as_bytes()).unwrap();
    let TiledLayer::TileLayer {
        tiles, properties, ..
    } = &map.layers[0]
    else {
        panic!()
    };
    assert_eq!(
        tiles[0],
        TiledTile {
            gid: 2,
            flip_h: true,
            flip_v: true,
            flip_d: true
        }
    );
    assert_eq!(tiles[1].gid, 0);
    assert_eq!(properties["solid"], TiledPropertyValue::Bool(true));
    let TiledLayer::ObjectGroup { objects, .. } = &map.layers[1] else {
        panic!()
    };
    let enemy = &objects[0];
    assert_eq!(
        enemy.tile.unwrap(),
        TiledTile {
            gid: 1,
            flip_h: false,
            flip_v: true,
            flip_d: false
        }
    );
    assert_eq!(enemy.properties["hp"], TiledPropertyValue::Int(20));
    assert_eq!(
        enemy.properties["title"],
        TiledPropertyValue::String("boss".into())
    );
    let asset = map.tilesets[0].to_tileset_asset(image_id()).unwrap();
    assert_eq!(asset.layout.atlas_size(), Vec2::new(19., 10.));
    assert_eq!(asset.tiles.len(), 2);
    assert_eq!(
        TileSetAsset::from_cooked(&asset.encode_cooked().unwrap()).unwrap(),
        asset
    );
}

fn ldtk() -> serde_json::Value {
    json!({"defs":{"tilesets":[{"identifier":"Field","uid":4,"tileGridSize":8,"pxWid":16,"pxHei":8,"relPath":"field.png"}]},
    "levels":[{"identifier":"Start","pxWid":16,"pxHei":8,"worldX":-16,"worldY":8,"layerInstances":[
        {"__identifier":"Base","__type":"Tiles","__tilesetDefUid":4,"__gridSize":8,"gridTiles":[{"px":[0,0],"src":[8,0],"t":1,"f":3}]},
        {"__identifier":"Edge","__type":"AutoLayer","__tilesetDefUid":4,"__gridSize":8,"autoLayerTiles":[{"px":[8,0],"t":0,"f":1}]},
        {"__identifier":"Solid","__type":"IntGrid","__tilesetDefUid":4,"__gridSize":8,"intGridCsv":[0,1],"autoLayerTiles":[{"px":[8,0],"t":0,"f":2}]},
        {"__identifier":"Actors","__type":"Entities","__gridSize":8,"entityInstances":[{"__identifier":"Player","px":[3,4],"fieldInstances":[{"__identifier":"speed","__type":"Int","__value":9}]}]}]}]})
}
#[test]
fn ldtk_imports_tiles_auto_layers_int_grid_and_entity_fields() {
    let project = import_ldtk_json(ldtk().to_string().as_bytes()).unwrap();
    let level = &project.levels[0];
    assert_eq!((level.world_x, level.world_y), (-16, 8));
    let tile = &level.layers[0].grid_tiles[0];
    assert!(tile.flip_h && tile.flip_v);
    assert_eq!(tile.tile_id, 1);
    assert!(level.layers[1].auto_layer_tiles[0].flip_h);
    assert!(level.layers[2].auto_layer_tiles[0].flip_v);
    assert_eq!(level.layers[2].int_grid, [0, 1]);
    let entity = &level.layers[3].entities[0];
    assert_eq!(entity.identifier, "Player");
    assert_eq!(entity.px, [3, 4]);
    assert_eq!(entity.fields[0].value, 9);
    let asset = project.tilesets[0].to_tileset_asset(image_id()).unwrap();
    assert_eq!(asset.layout.columns, 2);
    assert_eq!(asset.tiles.len(), 2);
}

#[test]
fn rejects_invalid_geometry_timing_and_references() {
    for (path, value) in [
        ("/frames/0/duration", 0),
        ("/frames/1/frame/x", u32::MAX),
        ("/meta/frameTags/1/to", 2),
        ("/meta/size/w", 0),
    ] {
        let mut doc = aseprite();
        *doc.pointer_mut(path).unwrap() = json!(value);
        assert!(
            import_aseprite_json(doc.to_string().as_bytes()).is_err(),
            "{path}"
        );
    }
    for (path, value) in [
        ("/width", json!(u32::MAX)),
        ("/orientation", json!("hexagonal")),
        ("/tilesets/0/columns", json!(0)),
        ("/tilesets/0/tilecount", json!(u32::MAX)),
        ("/layers/0/data", json!([1])),
        ("/layers/0/data/0", json!(3)),
    ] {
        let mut doc = tiled();
        *doc.pointer_mut(path).unwrap() = value;
        assert!(
            import_tiled_json(doc.to_string().as_bytes()).is_err(),
            "{path}"
        );
    }
    for (path, value) in [
        ("/defs/tilesets/0/tileGridSize", 0),
        ("/levels/0/pxHei", u32::MAX),
        ("/levels/0/layerInstances/0/gridTiles/0/f", 4),
        ("/levels/0/layerInstances/0/gridTiles/0/t", 2),
    ] {
        let mut doc = ldtk();
        *doc.pointer_mut(path).unwrap() = json!(value);
        assert!(
            import_ldtk_json(doc.to_string().as_bytes()).is_err(),
            "{path}"
        );
    }
}

#[test]
fn limits_bytes_collection_lengths_and_nested_element_totals() {
    let nested = format!("{}0{}", "[".repeat(50), "]".repeat(50));
    assert!(parse::<serde_json::Value>(nested.as_bytes()).is_err());
    let huge = vec![b' '; MAX_SOURCE_BYTES + 1];
    assert!(matches!(
        import_aseprite_json(&vec![
            b' ';
            nara_sprite_anim::MAX_SPRITE_ANIMATION_SOURCE_BYTES + 1
        ]),
        Err(Import2dError::SourceTooLarge)
    ));
    assert!(matches!(
        import_tiled_json(&huge),
        Err(Import2dError::SourceTooLarge)
    ));
    assert!(matches!(
        import_ldtk_json(&huge),
        Err(Import2dError::SourceTooLarge)
    ));
    for (key, count) in [
        ("frames", MAX_TOTAL_FRAMES),
        ("frameTags", MAX_CLIPS),
        ("layers", 1024),
        ("levels", 1024),
        ("data", MAX_CELLS),
    ] {
        let doc = json!({(key):vec![0;count+1]}).to_string();
        assert!(
            parse::<serde_json::Value>(doc.as_bytes())
                .unwrap_err()
                .to_string()
                .contains("array length")
        );
    }
    let doc = serde_json::to_vec(&vec![vec![0; MAX_CELLS]; 2]).unwrap();
    assert!(
        parse::<serde_json::Value>(&doc)
            .unwrap_err()
            .to_string()
            .contains("element budget")
    );
}

#[test]
fn aseprite_accepts_256_clips_and_rejects_aggregate_expansion() {
    let mut doc = aseprite();
    let tags: Vec<_> = (0..256)
        .map(|i| json!({"name":format!("state{i}"),"from":0,"to":0}))
        .collect();
    doc["meta"]["frameTags"] = json!(tags);
    let parse_doc =
        |doc: &serde_json::Value| import_aseprite_json(&serde_json::to_vec(doc).unwrap());
    assert_eq!(parse_doc(&doc).unwrap().animation.clips().len(), 256);
    let frames:Vec<_>=(0..65).map(|i|json!({"filename":format!("frame{i}"),"frame":{"x":0,"y":0,"w":1,"h":1},"duration":10})).collect();
    doc["frames"] = json!(frames);
    for tag in doc["meta"]["frameTags"].as_array_mut().unwrap() {
        tag["to"] = json!(64);
    }
    assert!(parse_doc(&doc).is_err());
}

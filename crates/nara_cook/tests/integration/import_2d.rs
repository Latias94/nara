use nara_asset::tilemap::TileSetAsset;
use nara_cook::import_2d::*;
use nara_core::{AssetId, Vec2};
include!("../fixtures/map_documents.rs");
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

#[test]
fn tiled_and_ldtk_extract_companion_surface_map_paths_and_apply_meta_overrides() {
    let mut tiled_doc = tiled();
    tiled_doc["tilesets"][0]["properties"] = json!([
        {"name": "normal_map", "type": "file", "value": "ground_n.png"},
        {"name": "specular_roughness_map", "type": "string", "value": "ground_sr.png"},
        {"name": "mask_map", "type": "file", "value": "ground_m.png"}
    ]);
    let map = import_tiled_json(tiled_doc.to_string().as_bytes()).unwrap();
    let paths = map.tilesets[0].companion_map_paths().unwrap();
    assert_eq!(paths.normal_map.as_deref(), Some("ground_n.png"));
    assert_eq!(
        paths.specular_roughness_map.as_deref(),
        Some("ground_sr.png")
    );
    assert_eq!(paths.mask_map.as_deref(), Some("ground_m.png"));

    let meta_override = TilesetCompanionMapPaths {
        normal_map: Some("override_n.png".into()),
        specular_roughness_map: None,
        mask_map: None,
    };
    let merged = paths.with_overrides(&meta_override);
    assert_eq!(merged.normal_map.as_deref(), Some("override_n.png"));
    assert_eq!(
        merged.specular_roughness_map.as_deref(),
        Some("ground_sr.png")
    );
    assert_eq!(merged.mask_map.as_deref(), Some("ground_m.png"));

    // Invalid property type or empty path rejected.
    let mut bad_tiled = tiled();
    bad_tiled["tilesets"][0]["properties"] = json!([
        {"name": "normal_map", "type": "int", "value": 42}
    ]);
    let bad_map = import_tiled_json(bad_tiled.to_string().as_bytes()).unwrap();
    assert!(bad_map.tilesets[0].companion_map_paths().is_err());

    // LDtk tileset companion tags ignore ordinary tags and reject duplicates/empty values.
    let mut ldtk_doc = ldtk();
    ldtk_doc["defs"]["tilesets"][0]["tags"] =
        json!(["terrain", "normal_map=field_n.png", "mask_map=field_m.png"]);
    let project = import_ldtk_json(ldtk_doc.to_string().as_bytes()).unwrap();
    let ldtk_paths = project.tilesets[0].companion_map_paths().unwrap();
    assert_eq!(ldtk_paths.normal_map.as_deref(), Some("field_n.png"));
    assert_eq!(ldtk_paths.specular_roughness_map, None);
    assert_eq!(ldtk_paths.mask_map.as_deref(), Some("field_m.png"));

    let mut dup_ldtk = ldtk();
    dup_ldtk["defs"]["tilesets"][0]["tags"] = json!(["normal_map=a.png", "normal_map=b.png"]);
    let dup_project = import_ldtk_json(dup_ldtk.to_string().as_bytes()).unwrap();
    assert!(dup_project.tilesets[0].companion_map_paths().is_err());
}

#[cfg(feature = "2d")]
#[path = "aseprite_binary.rs"]
mod binary_tests;
#[path = "ldtk_external.rs"]
mod ldtk_tests;
#[cfg(feature = "2d")]
#[path = "tmx.rs"]
mod tmx_tests;

#[cfg(feature = "2d")]
#[test]
fn tiled_spline_origins_count_as_spawns_but_tagged_paths_are_not_colliders() {
    use nara_scene::{
        Tags,
        components::{ColliderSource, Spline2d},
        cooked::{CookedRegistry, CookedScene},
    };
    let mut doc = tiled();
    doc["layers"][0]["id"] = json!(1);
    doc["layers"][1]["id"] = json!(2);
    doc["layers"][1]["objects"] = json!([
        {"id":1,"class":"start","x":0,"y":0,"polyline":[{"x":0,"y":0},{"x":1,"y":1}]},
        {"id":2,"class":"area","x":0,"y":0,"polygon":[{"x":0,"y":0},{"x":1,"y":1},{"x":1,"y":0}]},
        {"id":3,"class":"wall","x":0,"y":0,"polyline":[{"x":0,"y":0},{"x":1,"y":1}]}
    ]);
    let map = import_tiled_json(doc.to_string().as_bytes()).unwrap();
    let config = MapImportSemanticConfig::strict()
        .with_rule(MapSemanticRule::new("start", SemanticRole::Spawn))
        .with_rule(MapSemanticRule::new("area", SemanticRole::Trigger))
        .with_rule(MapSemanticRule::new("wall", SemanticRole::Blocker));
    let lowered = lower_tiled_scene(image_id(), &map, &config).unwrap();
    let report = lowered.report;
    assert_eq!((report.spawns, report.triggers, report.blockers), (1, 0, 0));
    let scene = CookedScene::parse(&lowered.scene.bytes).unwrap();
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    let prepared = scene.prepare(&registry).unwrap();
    for tag in ["spawn", "trigger", "blocker"] {
        let row = prepared
            .rows()
            .find(|row| row.get::<Tags>().is_some_and(|tags| tags.contains(tag)))
            .unwrap();
        assert!(row.get::<Spline2d>().is_some());
        assert!(row.get::<ColliderSource>().is_none());
    }
}

#[test]
fn ldtk_instance_fields_use_resolved_values_and_require_instance_identifiers() {
    let mut data = ldtk();
    let layer = &mut data["levels"][0]["layerInstances"][3];
    layer["__opacity"] = json!(0.5);
    layer["pxOffsetX"] = json!(1);
    layer["__pxTotalOffsetX"] = json!(2);
    layer["__pxTotalOffsetY"] = json!(-3);
    layer["entityInstances"][0]["__pivot"] = json!([0.5, 1.0]);
    layer["entityInstances"][0]["__tags"] = json!(["Hero"]);
    let project = import_ldtk_json(data.to_string().as_bytes()).unwrap();
    let layer = &project.levels[0].layers[3];
    assert_eq!(layer.total_px_offset(), [2, -3]);
    assert_eq!(layer.opacity, 0.5);
    assert_eq!(layer.entities[0].pivot, Some([0.5, 1.0]));
    assert_eq!(layer.entities[0].tags, ["Hero"]);
    for path in [
        "",
        "/entityInstances/0",
        "/entityInstances/0/fieldInstances/0",
    ] {
        let mut invalid = data.clone();
        let object = invalid["levels"][0]["layerInstances"][3]
            .pointer_mut(path)
            .unwrap()
            .as_object_mut()
            .unwrap();
        let name = object.remove("__identifier").unwrap();
        object.insert("identifier".into(), name);
        assert!(import_ldtk_json(invalid.to_string().as_bytes()).is_err());
    }
}

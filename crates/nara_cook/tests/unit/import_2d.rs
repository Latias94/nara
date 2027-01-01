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

#[cfg(all(feature = "delivery", feature = "2d"))]
#[test]
fn tiled_and_ldtk_cook_fingerprint_companion_maps_into_nic1_and_cooked_tileset() {
    use nara_asset::{
        AssetPathScope, AssetScanMode, AssetSourcePath, ImportContext, ImporterRegistry,
        LDTK_IMPORTER, ProjectAssetDatabase, TILED_IMPORTER, source::ProjectAssetSource,
    };
    use nara_core::vfs::DirAssetSource;

    let temp = tempfile::tempdir().unwrap();
    let assets_dir = temp.path().join("assets");
    std::fs::create_dir_all(&assets_dir).unwrap();
    for file in [
        "ground.png",
        "ground_n.png",
        "ground_sr.png",
        "ground_m.png",
        "field.png",
        "field_n.png",
    ] {
        std::fs::write(assets_dir.join(file), format!("stub:{file}")).unwrap();
    }

    let mut tiled_doc = tiled();
    tiled_doc["layers"][0]["id"] = json!(1);
    tiled_doc["layers"][1]["id"] = json!(2);
    tiled_doc["tilesets"][0]["properties"] = json!([
        {"name": "normal_map", "type": "file", "value": "ground_n.png"},
        {"name": "specular_roughness_map", "type": "file", "value": "ground_sr.png"}
    ]);
    let tiled_bytes = serde_json::to_vec(&tiled_doc).unwrap();
    std::fs::write(assets_dir.join("level.tmj"), &tiled_bytes).unwrap();
    std::fs::write(
        assets_dir.join("level.tmj.meta"),
        r#"(
            id: "0193a100-5555-7000-8000-000000000001",
            importer: "nara.tiled",
            settings: (
                maps: (mask_map: Some("ground_m.png")),
            ),
        )"#,
    )
    .unwrap();

    let mut ldtk_doc = ldtk();
    ldtk_doc["levels"][0]["iid"] = json!("lvl-001");
    for (idx, layer) in ldtk_doc["levels"][0]["layerInstances"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .enumerate()
    {
        layer["iid"] = json!(format!("layer-{idx}"));
    }
    let ldtk_bytes = serde_json::to_vec(&ldtk_doc).unwrap();
    std::fs::write(assets_dir.join("world.ldtk"), &ldtk_bytes).unwrap();
    std::fs::write(
        assets_dir.join("world.ldtk.meta"),
        r#"(
            id: "0193a100-5555-7000-8000-000000000002",
            importer: "nara.ldtk",
            settings: (
                maps: (normal_map: Some("field_n.png")),
            ),
        )"#,
    )
    .unwrap();

    let scope_path = AssetSourcePath::new("assets").unwrap();
    let db = ProjectAssetDatabase::scan(
        temp.path(),
        std::slice::from_ref(&scope_path),
        AssetScanMode::Discover,
    )
    .unwrap();
    let dir_source = DirAssetSource::new(temp.path()).unwrap();
    let project = ProjectAssetSource::new(&dir_source, &db);
    let mut registry = ImporterRegistry::default();
    cook::register(&mut registry).unwrap();

    let id_for = |rel: &str| {
        db.record_for_path(&AssetSourcePath::new(rel).unwrap())
            .unwrap()
            .stable_id()
    };

    // 1. Tiled: combines embedded normal + specular_roughness with .meta mask_map.
    let tiled_record = db
        .record_for_path(&AssetSourcePath::new("assets/level.tmj").unwrap())
        .unwrap();
    let tiled_ctx = ImportContext::new(tiled_record.meta().unwrap(), "development")
        .with_project_source(&project, AssetPathScope::under(scope_path.clone()));
    assert_eq!(tiled_record.meta().unwrap().importer(), TILED_IMPORTER);
    let (bundle, manifest) = registry
        .import_with_dependencies(&tiled_bytes, &tiled_ctx)
        .unwrap();
    let cooked_ts = TileSetAsset::from_cooked(&bundle.primary().bytes).unwrap();
    assert_eq!(cooked_ts.image, id_for("assets/ground.png"));
    assert_eq!(
        cooked_ts.maps.normal_map,
        Some(id_for("assets/ground_n.png"))
    );
    assert_eq!(
        cooked_ts.maps.specular_roughness_map,
        Some(id_for("assets/ground_sr.png"))
    );
    assert_eq!(cooked_ts.maps.mask_map, Some(id_for("assets/ground_m.png")));
    assert_eq!(bundle.primary().dependencies.len(), 4);
    let manifest = manifest.expect("dependency manifest recorded");
    assert!(tiled_ctx.dependencies_match(&manifest));

    // Mutating a companion map invalidates the NIC1 dependency manifest!
    std::fs::write(assets_dir.join("ground_n.png"), b"modified-normal").unwrap();
    assert!(!tiled_ctx.dependencies_match(&manifest));

    // 2. LDtk: .meta companion normal_map is wired and fingerprinted.
    let ldtk_record = db
        .record_for_path(&AssetSourcePath::new("assets/world.ldtk").unwrap())
        .unwrap();
    let ldtk_ctx = ImportContext::new(ldtk_record.meta().unwrap(), "development")
        .with_project_source(&project, AssetPathScope::under(scope_path));
    assert_eq!(ldtk_record.meta().unwrap().importer(), LDTK_IMPORTER);
    let (ldtk_bundle, ldtk_manifest) = registry
        .import_with_dependencies(&ldtk_bytes, &ldtk_ctx)
        .unwrap();
    let ldtk_ts = TileSetAsset::from_cooked(&ldtk_bundle.primary().bytes).unwrap();
    assert_eq!(ldtk_ts.image, id_for("assets/field.png"));
    assert_eq!(ldtk_ts.maps.normal_map, Some(id_for("assets/field_n.png")));
    assert_eq!(ldtk_bundle.primary().dependencies.len(), 2);
    let ldtk_manifest = ldtk_manifest.expect("ldtk dependency manifest");
    assert!(ldtk_ctx.dependencies_match(&ldtk_manifest));
    std::fs::write(assets_dir.join("field_n.png"), b"modified-field-normal").unwrap();
    assert!(!ldtk_ctx.dependencies_match(&ldtk_manifest));
}

#[cfg(feature = "2d")]
#[path = "aseprite_binary.rs"]
mod binary_tests;
#[path = "ldtk_external.rs"]
mod ldtk_tests;
#[cfg(feature = "2d")]
#[path = "tmx.rs"]
mod tmx_tests;

#[test]
fn ldtk_layer_rules_precede_global_rules_in_specificity_order() {
    let config = MapImportSemanticConfig::strict()
        .with_rule(MapSemanticRule::new("Hero", SemanticRole::Ignore))
        .with_rule(MapSemanticRule::new("Hero", SemanticRole::Trigger).in_layer("Actors"))
        .with_rule(MapSemanticRule::new("Hero", SemanticRole::Spawn).in_layer("Start/Actors"));
    for (layers, expected) in [
        (["Start/Actors", "Actors"], SemanticRole::Spawn),
        (["End/Actors", "Actors"], SemanticRole::Trigger),
        (["End/Other", "Other"], SemanticRole::Ignore),
    ] {
        assert_eq!(
            config.match_rule_in_layers(&layers, "Hero").unwrap().role,
            expected
        );
    }
}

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

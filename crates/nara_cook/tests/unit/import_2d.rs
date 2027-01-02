use super::*;
use serde_json::json;

#[cfg(feature = "2d")]
include!("../fixtures/map_documents.rs");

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

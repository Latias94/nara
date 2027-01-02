use super::*;
use nara_asset::tilemap::{TileIndex, TileNeighborMatch as Match, TileRuleSymmetry, TileTerrainId};

#[test]
fn external_levels_keep_world_metadata_local_ids_and_ordered_stacks() {
    let mut project = ldtk();
    project["defs"]["tilesets"].as_array_mut().unwrap().push(json!({"uid":7,"identifier":"Other","tileGridSize":8,"pxWid":8,"pxHei":8,"relPath":"other.png"}));
    let mut level = project["levels"][0].take();
    level["iid"] = json!("a");
    level["layerInstances"][0]["gridTiles"][0]["t"] = json!(0);
    level["layerInstances"][1]["__tilesetDefUid"] = json!(7);
    level["layerInstances"][1]["autoLayerTiles"] = json!([{"px":[8,0],"t":0},{"px":[0,0],"t":0},{"px":[8,0],"t":0,"f":1},{"px":[8,0],"t":0,"f":2}]);
    project["levels"][0] = json!({"identifier":"Start","iid":"a","pxWid":16,"pxHei":8,"worldX":-24,"worldY":40,"worldDepth":3,"__neighbours":[{"levelIid":"b","dir":"e"}],"layerInstances":null,"externalRelPath":"levels/./a.ldtkl"});
    let bytes = serde_json::to_vec(&project).unwrap();
    assert!(import_ldtk_json(&bytes).is_err());
    let result = import_ldtk_project_with_externals(&bytes, &mut |path| {
        assert_eq!(path, "levels/a.ldtkl");
        Ok(serde_json::to_vec(&level)?)
    })
    .unwrap();
    assert_eq!(result.tilesets().len(), 2);
    assert!(result.atlas().is_err());
    let l = &result.levels[0];
    assert_eq!((l.world_x, l.world_y, l.world_depth), (-24, 40, 3));
    assert_eq!(l.neighbours[0].level_iid, "b");
    assert_eq!(
        result
            .tileset_by_uid(l.layers[1].tileset_uid.unwrap())
            .unwrap()
            .identifier,
        "Other"
    );
    assert_eq!(
        l.layers[0].grid_tiles[0].tile_id,
        l.layers[1].auto_layer_tiles[0].tile_id
    );
    let stacks = split_stacked_tiles(&l.layers[1].auto_layer_tiles, 8).unwrap();
    assert_eq!(stacks.iter().map(Vec::len).collect::<Vec<_>>(), [2, 1, 1]);
    assert!(stacks[1][0].flip_h && stacks[2][0].flip_v);
    for bad in [
        json!({"iid":"b","layerInstances":[]}),
        json!({"iid":"a","externalRelPath":"levels/a.ldtkl","layerInstances":null}),
    ] {
        assert!(
            import_ldtk_project_with_externals(&bytes, &mut |_| Ok(serde_json::to_vec(&bad)?))
                .is_err()
        );
    }
    let mut other = project["levels"][0].clone();
    other["iid"] = json!("b");
    other["externalRelPath"] = json!("levels/a.ldtkl");
    project["levels"].as_array_mut().unwrap().push(other);
    let mut calls = 0;
    assert!(
        import_ldtk_project_with_externals(&serde_json::to_vec(&project).unwrap(), &mut |_| {
            calls += 1;
            Ok(serde_json::to_vec(&level)?)
        })
        .is_err()
    );
    assert_eq!(calls, 1);
}

#[test]
fn auto_rules_preserve_axes_order_and_reject_lossy_features() {
    let mut project = ldtk();
    let mut rules = vec![];
    for size in [3, 5, 7] {
        let mut pattern = vec![0; size * size];
        let center = size * size / 2;
        pattern[center] = 1;
        pattern[center - size] = 2;
        pattern[center + 1] = -1;
        pattern[center + size] = 1_000_000;
        pattern[center - size - 1] = -1_000_000;
        if size > 3 {
            pattern[0] = 1;
        }
        rules.push(json!({"uid":size,"size":size,"pattern":pattern,"chance":0.75,"flipX":true,"breakOnMatch":true,"checker":"None","tileRectsIds":[[1],[0]]}));
    }
    rules[0]["tileRectsIds"] = json!(null);
    rules[0]["tileIds"] = json!([1, 0]);
    project["defs"]["layers"] =
        json!([{"uid":3,"identifier":"Solid","autoRuleGroups":[{"active":true,"rules":rules}]}]);
    let doc = import_ldtk_json(&serde_json::to_vec(&project).unwrap()).unwrap();
    let mut groups = doc.layer_defs.into_iter().next().unwrap().auto_rule_groups;
    let rules = lower_ldtk_rules_to_nara(&groups).unwrap();
    assert_eq!(rules.len(), 3);
    for (i, r) in rules.iter().enumerate() {
        assert_eq!(r.priority, -(i as i16));
        assert_eq!(r.chance, 7500);
        assert_eq!(r.terrain, TileTerrainId(0));
        assert_eq!(r.symmetry, TileRuleSymmetry::MirrorX);
        assert_eq!(r.neighbors.n, Match::Terrain(TileTerrainId(1)));
        assert_eq!(r.neighbors.e, Match::DifferentTerrain);
        assert_eq!(r.neighbors.s, Match::NotEmpty);
        assert_eq!(r.neighbors.nw, Match::Empty);
        assert_eq!(r.candidates[0].tile, TileIndex(1));
        if i > 0 {
            let k = i as i8 + 1;
            assert_eq!(r.extra_neighbors, [([-k, k], Match::SameTerrain)]);
        }
    }
    groups[0].rules[1].checker = Some("Horizontal".into());
    assert!(
        lower_ldtk_rules_to_nara(&groups)
            .unwrap_err()
            .to_string()
            .contains("checker")
    );
    groups[0].rules[1].checker = None;
    groups[0].rules[1].tile_x_offset = 4;
    assert!(
        lower_ldtk_rules_to_nara(&groups)
            .unwrap_err()
            .to_string()
            .contains("offset")
    );
    groups[0].active = false;
    assert!(lower_ldtk_rules_to_nara(&groups).unwrap().is_empty());
}

#[test]
fn external_json_uses_remaining_project_budget_and_stays_scoped() {
    let mut doc = ldtk();
    let stub = &mut doc["levels"][0];
    stub["iid"] = json!("a");
    stub["layerInstances"] = json!(null);
    stub["externalRelPath"] = json!("../outside.ldtkl");
    assert!(
        import_ldtk_project_with_externals(&serde_json::to_vec(&doc).unwrap(), &mut |_| panic!(
            "unsafe path passed to resolver"
        ))
        .is_err()
    );
    doc["levels"][0]["externalRelPath"] = json!("a.ldtkl");
    let mut bytes = serde_json::to_vec(&doc).unwrap();
    bytes.resize(MAX_SOURCE_BYTES, b' ');
    assert!(matches!(
        import_ldtk_project_with_externals(&bytes, &mut |_| Ok(
            br#"{"iid":"a","layerInstances":[]}"#.to_vec()
        )),
        Err(Import2dError::SourceTooLarge)
    ));
}

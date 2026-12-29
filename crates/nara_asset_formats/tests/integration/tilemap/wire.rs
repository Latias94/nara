use super::*;

fn extended() -> TileSetAsset {
    let mut first = rule(7, 3);
    first.terrain = B;
    first.priority = i16::MIN;
    first.chance = 4567;
    first.symmetry = All8;
    first.dual_corners = Some([
        Empty,
        SameTerrain,
        Group(TerrainGroupMask(u32::MAX)),
        NotGroup(TerrainGroupMask(1)),
    ]);
    first.extra_neighbors = vec![([-3, 3], Terrain(A))];
    first.candidates[0].transform = TileTransform::from_turns(true, true, 3);
    first.candidates[0].weight = u16::MAX;
    let mut tileset = asset(
        vec![layer(7, DualGrid), layer(0, Standard)],
        vec![first, rule(0, 1)],
    );
    tileset.auto_layers[0].z_order_offset = i32::MIN;
    tileset.terrains[0].group_mask = TerrainGroupMask(u32::MAX);
    tileset.terrains[0].collision = TileDefinition {
        solid: true,
        one_way: true,
        collision_group: u32::MAX,
    };
    tileset
}

#[cfg(feature = "authoring")]
#[test]
fn ron_roundtrip_keeps_all_fields_and_original_declarations() {
    let tileset = extended();
    let source = ron::to_string(&tileset).unwrap();
    assert_eq!(TileSetAsset::from_ron(&source).unwrap(), tileset);
    for (from, to) in [
        ("chance:4567", "chance:10001"),
        ("(-3,3)", "(3,-128)"),
        ("id:7", "id:0"),
        ("layer:7", "layer:1"),
    ] {
        assert!(source.contains(from));
        assert!(TileSetAsset::from_ron(&source.replace(from, to)).is_err());
    }
    let mut too_many = tileset;
    too_many.rules[0]
        .extra_neighbors
        .resize(MAX_TILE_EXTRA_NEIGHBORS + 1, ([0, 0], Any));
    assert!(TileSetAsset::from_ron(&ron::to_string(&too_many).unwrap()).is_err());
}

#[test]
fn dual_ties_and_priority_survive_unsorted_declarations_across_terrains() {
    let mut first = rule(7, 1);
    first.terrain = B;
    first.dual_corners = Some([Empty, Any, Any, NotEmpty]);
    let mut tileset = asset(vec![layer(7, DualGrid)], vec![first, rule(7, 2)]);
    for expected in [1, 2] {
        let decoded = TileSetAsset::from_cooked(&tileset.encode_cooked().unwrap()).unwrap();
        assert_eq!(decoded, tileset);
        let resolved = decoded.rule_lookup().unwrap().resolve_layer_cell(
            7,
            (-1, -1),
            |p| (p == (0, 0)).then_some(B),
            0,
        );
        assert_eq!(resolved, Some(TileIndex(expected).into()));
        tileset.rules[1].priority = 1;
    }
}

#[test]
fn ntls_v2_bounds_each_section_and_rejects_invalid_records() {
    let tileset = extended();
    let bytes = tileset.encode_cooked().unwrap();
    let decoded = TileSetAsset::from_cooked(&bytes).unwrap();
    assert_eq!(decoded, tileset);
    assert_eq!(decoded.encode_cooked().unwrap(), bytes);
    for end in 0..bytes.len() {
        assert!(
            TileSetAsset::from_cooked(&bytes[..end]).is_err(),
            "end {end}"
        );
    }
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert!(TileSetAsset::from_cooked(&trailing).is_err());
    const COUNT: usize = 68 + 16 * 5;
    const LAYER: usize = COUNT + 2;
    const TERRAIN: usize = LAYER + 2 * (8 + 6);
    const RULE: usize = TERRAIN + 2 * (12 + 1);
    const EXTRA: usize = RULE + 52;
    const CORNERS: usize = EXTRA + 7;
    const CANDIDATE: usize = CORNERS + 4 * 5;
    for (offset, value) in [
        (COUNT + 1, 2),
        (LAYER + 2, 2),
        (LAYER + 7, 0),
        (LAYER + 8, 255),
        (LAYER + 14, 7),
        (TERRAIN + 8, 4),
        (RULE + 5, 1),
        (RULE + 44, 1),
        (RULE + 47, 40),
        (RULE + 48, 6),
        (RULE + 49, 17),
        (RULE + 50, 2),
        (RULE + 51, 65),
        (EXTRA, 128),
        (EXTRA + 1, 4),
        (EXTRA + 2, 8),
        (EXTRA + 3, 2),
        (EXTRA + 6, 1),
        (CORNERS, 8),
        (CORNERS + 1, 1),
        (CANDIDATE, 16),
        (CANDIDATE + 4, 16),
    ] {
        let mut bad = bytes.clone();
        bad[offset] = value;
        assert!(TileSetAsset::from_cooked(&bad).is_err(), "offset {offset}");
    }
    // A valid mutation must still produce a valid, stable codec and compiler input.
    for i in 0..bytes.len() {
        let mut mutated = bytes.clone();
        mutated[i] ^= 0x80;
        if let Ok(asset) = TileSetAsset::from_cooked(&mutated) {
            asset.rule_lookup().unwrap();
            assert_eq!(asset.encode_cooked().unwrap(), mutated);
        }
    }
}

#[test]
fn expansion_limit_counts_distinct_masks_and_applies_before_solving() {
    let mut base = rule(0, 1);
    base.symmetry = All8;
    base.extra_neighbors = vec![([3, 1], NotEmpty)];
    let mut tileset = asset(vec![], vec![base; MAX_EXPANDED_TILESET_RULES / 8 + 1]);
    assert!(tileset.rule_lookup().is_err());
    assert!(tileset.encode_cooked().is_err());
    // All eight orientations of a wildcard match are identical.
    for r in &mut tileset.rules {
        r.extra_neighbors.clear();
    }
    assert!(tileset.rule_lookup().is_ok());
    tileset.rules[0].extra_neighbors = vec![([i8::MIN, 0], Any)];
    assert!(tileset.rule_lookup().is_err());
}

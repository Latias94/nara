use super::*;
use std::collections::BTreeSet;

#[test]
fn all_encodings_compose_as_d4_with_local_flips_first() {
    let all = std::array::from_fn::<_, 16, _>(|i| TileTransform::from_nibble(i as u8).unwrap());
    let canonical = all.map(|t| t.canonical().nibble());
    assert_eq!(BTreeSet::from(canonical).len(), 8);
    let r = TileTransform::from_turns(false, false, 1);
    assert_eq!(
        r.transform_neighbors_8([0, 1, 2, 3, 4, 5, 6, 7]),
        [2, 3, 4, 5, 6, 7, 0, 1]
    );
    assert_eq!(r.transform_dual_corners_4([0, 1, 2, 3]), [2, 0, 3, 1]);
    assert_eq!(
        TileTransform::from_turns(true, false, 1).transform_offset(2, 3),
        (-3, -2)
    );
    for a in all {
        assert_eq!(a.compose(a.inverse()), TileTransform::IDENTITY);
        assert_eq!(a.inverse().compose(a), TileTransform::IDENTITY);
        assert_eq!(a.compose(TileTransform::IDENTITY), a.canonical());
        for b in all {
            let ab = a.compose(b);
            let (x, y) = b.transform_offset(2, -3);
            assert_eq!(ab.transform_offset(2, -3), a.transform_offset(x, y));
            for c in all {
                assert_eq!(ab.compose(c), a.compose(b.compose(c)));
            }
        }
    }
}

#[test]
fn all_symmetries_move_sparse_and_ring_constraints_and_orient_each_candidate() {
    use TileRuleSymmetry::*;
    for (sym, expected) in [
        (None, 1),
        (MirrorX, 2),
        (MirrorY, 2),
        (MirrorXY, 4),
        (Rotate4, 4),
        (All8, 8),
    ] {
        let mut base = rule(0, 1);
        base.symmetry = sym;
        base.neighbors.n = Terrain(B);
        base.extra_neighbors = vec![([3, -2], Group(TerrainGroupMask(1)))];
        base.candidates.push(rule(0, 2).candidates[0]);
        base.candidates[1].transform = TileTransform::from_turns(true, false, 1);
        let tileset = asset(vec![], vec![base.clone()]);
        let lookup = tileset.rule_lookup().unwrap();
        let mut matched = 0;
        for reflect in [false, true] {
            for turns in 0..4 {
                let t = TileTransform::from_turns(reflect, false, turns);
                let move_offset = |x, y| {
                    let (x, y) = t.transform_offset(x, y);
                    (i32::from(x), i32::from(y))
                };
                let sample = |p| {
                    if p == move_offset(0, 1) {
                        Some(B)
                    } else if p == (0, 0) || p == move_offset(3, -2) {
                        Some(A)
                    } else {
                        Option::None
                    }
                };
                let mut seen = BTreeSet::new();
                for seed in 0..32 {
                    let resolved = lookup.resolve_layer_cell(0, (0, 0), sample, seed).unwrap();
                    let id = resolved.tile.raw();
                    if id == 0 {
                        continue;
                    }
                    seen.insert(id);
                    assert_eq!(
                        resolved.transform,
                        t.compose(base.candidates[id as usize - 1].transform)
                    );
                }
                if !seen.is_empty() {
                    matched += 1;
                    assert_eq!(seen, BTreeSet::from([1, 2]));
                    match sym {
                        MirrorX => assert_eq!(turns, 0),
                        MirrorY => assert_eq!(turns, if reflect { 2 } else { 0 }),
                        MirrorXY => assert_eq!(turns % 2, 0),
                        Rotate4 => assert!(!reflect),
                        _ => {}
                    }
                }
            }
        }
        assert_eq!(matched, expected);
    }
}

#[test]
fn six_dual_tiles_reconstruct_every_corner_mask_including_empty() {
    let mut tileset = asset(vec![layer(7, DualGrid)], dual_rules());
    tileset.tiles.truncate(6);
    let lookup = tileset.rule_lookup().unwrap();
    let mut counts = [0; 6];
    for mask in 0u8..16 {
        let cells = std::array::from_fn::<_, 4, _>(|i| (mask & (1 << i) != 0).then_some(A));
        let result = lookup
            .resolve_dual_grid_layer(7, &cells, 2, 2, (-1, -1), 3)
            .unwrap();
        let tile = result.cells[4].unwrap();
        let id = tile.tile.raw() as usize;
        counts[id] += 1;
        let mut expected = DUAL_MASKS[id];
        for _ in 0..tile.transform.rotation as u8 {
            expected = ((expected & 1) << 1)
                | ((expected & 2) << 2)
                | ((expected & 8) >> 1)
                | ((expected & 4) >> 2);
        }
        assert_eq!(expected, mask);
        if mask == DUAL_MASKS[id] {
            assert_eq!(tile.transform, TileTransform::IDENTITY);
        }
    }
    assert_eq!(counts, [1, 4, 4, 2, 4, 1]);
}

#[test]
fn thirteen_blob_rules_and_the_isolated_default_cover_all_47_shapes() {
    let bases = [0u8, 1, 5, 7, 17, 21, 23, 31, 85, 87, 95, 119, 127, 255];
    let rules = bases
        .iter()
        .enumerate()
        .skip(1)
        .map(|(id, &mask)| {
            let mut r = rule(0, id as u32);
            r.neighbors = TileRuleNeighbors::blob(mask);
            r.symmetry = All8;
            r
        })
        .collect();
    let tileset = asset(vec![], rules);
    assert_eq!(tileset.rules.len(), 13);
    let lookup = tileset.rule_lookup().unwrap();
    let mut shapes = BTreeSet::new();
    for mask in 0u8..=255 {
        let neighbors = std::array::from_fn(|i| (mask & (1 << i) != 0).then_some(A));
        let tile = lookup.resolve_rule_tile(A, neighbors, 0).unwrap();
        let base = bases[tile.tile.raw() as usize];
        let mut actual = 0u8;
        for (i, (x, y)) in TILE_NEIGHBOR_OFFSETS.into_iter().enumerate() {
            if base & (1 << i) == 0 {
                continue;
            }
            let (x, y) = tile.transform.transform_offset(x as i8, y as i8);
            let j = TILE_NEIGHBOR_OFFSETS
                .iter()
                .position(|&p| p == (x.into(), y.into()))
                .unwrap();
            actual |= 1 << j;
        }
        let expected = mask & (0x55 | (mask.rotate_left(1) & mask.rotate_right(1)));
        assert_eq!(actual, expected, "mask {mask:#x}");
        shapes.insert(actual);
    }
    assert_eq!(shapes.len(), 47);
}

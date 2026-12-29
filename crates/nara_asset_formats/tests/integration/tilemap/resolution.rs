use super::*;
use nara_core::DeterministicRng;

#[test]
fn dual_grid_extends_all_four_edges_and_never_wraps_world_coordinates() {
    let mut rules = dual_rules();
    rules.remove(0);
    let tileset = asset(vec![layer(7, DualGrid)], rules);
    let lookup = tileset.rule_lookup().unwrap();
    for origin in [(0, 0), (-1, -1), (-34, -18), (i32::MAX - 3, i32::MAX - 2)] {
        for (x, y) in [(0, 0), (3, 0), (0, 2), (3, 2)] {
            let mut logical = [None; 12];
            logical[y * 4 + x] = Some(A);
            let grid = lookup
                .resolve_dual_grid_layer(7, &logical, 4, 3, origin, 0)
                .unwrap();
            assert_eq!(
                (grid.origin, grid.width, grid.height),
                ((origin.0 - 1, origin.1 - 1), 5, 4)
            );
            assert_eq!(grid.cells.iter().flatten().count(), 4);
            for (dx, dy, turns) in [(0, 0, 2), (1, 0, 3), (0, 1, 1), (1, 1, 0)] {
                let tile = grid.cells[(y + dy) * 5 + x + dx].unwrap();
                assert_eq!(tile.tile, TileIndex(1));
                assert_eq!(
                    tile.transform,
                    TileTransform::from_turns(false, false, turns)
                );
            }
        }
    }
    assert!(
        lookup
            .resolve_dual_grid_layer(7, &[Some(A)], 1, 1, (i32::MIN, 0), 0)
            .is_err()
    );
    assert!(
        lookup
            .resolve_dual_grid_layer(7, &[], u32::MAX, 0, (0, 0), 0)
            .is_err()
    );
    assert_eq!(
        lookup
            .affected_visual_cells(7, (i32::MIN, i32::MIN))
            .count(),
        1
    );
    assert_eq!(lookup.affected_visual_cells(9, (0, 0)).count(), 0);
    assert_eq!(lookup.resolve_layer_cell(9, (0, 0), |_| Some(A), 0), None);
}

#[test]
fn matchers_observe_terrain_and_zero_mask_on_empty_cells() {
    for (matcher, expected) in [
        (Any, [true, true, true]),
        (SameTerrain, [false, true, false]),
        (DifferentTerrain, [true, false, true]),
        (NotEmpty, [false, true, true]),
        (Empty, [true, false, false]),
        (Terrain(B), [false, false, true]),
        (Group(TerrainGroupMask(3)), [false, true, true]),
        (NotGroup(TerrainGroupMask(2)), [true, true, false]),
        (NotGroup(TerrainGroupMask(0)), [true, true, true]),
    ] {
        let mut base = rule(0, 1);
        base.extra_neighbors = vec![([-3, 2], matcher)];
        let tileset = asset(vec![], vec![base]);
        for (neighbor, yes) in [None, Some(A), Some(B)].into_iter().zip(expected) {
            let result = tileset
                .resolve_terrain_grid_with_halo(&[Some(A)], 1, 1, (-1, -1), 8, |x, y| {
                    assert_eq!((x, y), (-4, 1));
                    neighbor
                })
                .unwrap();
            assert_eq!(result, [Some(TileIndex(u32::from(yes)).into())]);
        }
    }
}

#[test]
fn independent_scatter_uses_one_roll_per_declaration_and_falls_through() {
    let mut scatter = rule(9, 1);
    scatter.chance = 5000;
    scatter.priority = 8;
    scatter.symmetry = All8;
    let mut second = scatter.clone();
    second.layer = 4;
    let mut disabled = rule(9, 3);
    disabled.priority = 10;
    disabled.chance = 0;
    let mut tileset = asset(
        vec![layer(9, Standard), layer(0, Standard), layer(4, Standard)],
        vec![rule(9, 2), scatter, disabled, second],
    );
    let lookup = tileset.rule_lookup().unwrap().into_owned();
    let cells = vec![Some(A); 4096];
    let solve = |l: &TileRuleLookup<'_>, seed| {
        l.resolve_auto_layers_grid(&cells, 64, 64, (-32, -32), seed)
            .unwrap()
    };
    let result = solve(&lookup, 123);
    assert_eq!(
        result
            .iter()
            .map(|l| (l.layer_id, l.z_order_offset))
            .collect::<Vec<_>>(),
        [(9, -9), (0, 0), (4, -4)]
    );
    let [first, base, other] = &result[..] else {
        unreachable!()
    };
    assert!(base.cells.iter().all(|v| *v == Some(TileIndex(0).into())));
    let outcomes = |grid: &ResolvedAutoLayer| {
        grid.cells
            .iter()
            .map(|v| *v == Some(TileIndex(1).into()))
            .collect::<Vec<_>>()
    };
    let hits = outcomes(first);
    assert!((1850..2250).contains(&hits.iter().filter(|&&v| v).count()));
    for (i, &hit) in hits.iter().enumerate() {
        assert_eq!(
            first.cells[i],
            Some(TileIndex(if hit { 1 } else { 2 }).into())
        );
    }
    assert!(other.cells.contains(&None));
    assert_ne!(hits, outcomes(other));
    assert_ne!(hits, outcomes(&solve(&lookup, 124)[0]));
    // Move the other layer to the front and add a higher priority, independently
    // rolled rule after the existing declarations. Surviving cells must not change.
    tileset.rules.rotate_right(1);
    assert_eq!(result, solve(&tileset.rule_lookup().unwrap(), 123));
    tileset.rules[3].chance = 5000;
    let noisy = solve(&tileset.rule_lookup().unwrap(), 123);
    assert_eq!(noisy[2], *other);
    let mut counts = [0; 4];
    for (i, &tile) in noisy[0].cells.iter().enumerate() {
        let id = tile.unwrap().tile.raw() as usize;
        counts[id] += 1;
        if id != 3 {
            assert_eq!(tile, first.cells[i]);
        }
    }
    assert!((850..1200).contains(&counts[1]) && (850..1200).contains(&counts[2]));
    let cooked = TileSetAsset::from_cooked(&tileset.encode_cooked().unwrap()).unwrap();
    assert_eq!(noisy, solve(&cooked.rule_lookup().unwrap(), 123));
}

#[test]
fn exact_reverse_offsets_drive_incremental_edits_across_negative_seams() {
    let mut sparse = rule(0, 2);
    sparse.neighbors.e = Group(TerrainGroupMask(1));
    sparse.extra_neighbors = vec![([-3, 2], NotEmpty), ([1, 0], NotEmpty), ([1, 3], Any)];
    sparse.symmetry = TileRuleSymmetry::MirrorX;
    let mut overlay = rule(7, 6);
    overlay.extra_neighbors = vec![([2, -3], Terrain(B))];
    overlay.dual_corners = Some([Any, Empty, NotEmpty, Any]);
    overlay.chance = 7500;
    overlay.priority = 2;
    let mut rules = dual_rules();
    rules.extend([overlay, sparse]);
    let tileset = asset(vec![layer(0, Standard), layer(7, DualGrid)], rules);
    let l = tileset.rule_lookup().unwrap();
    let affected = |id| l.affected_visual_cells(id, (0, 0)).collect::<Vec<_>>();
    assert_eq!(affected(0), [(-3, -2), (-1, 0), (0, 0), (1, 0), (3, -2)]);
    assert_eq!(affected(7), [(-2, 3), (-1, -1), (-1, 0), (0, -1), (0, 0)]);
    let mut rng = DeterministicRng::from_seed(52);
    let mut logical = [None; 13 * 11];
    let origin = (-39, -6);
    let full = |cells: &[_]| {
        l.resolve_auto_layers_grid(cells, 13, 11, origin, 44)
            .unwrap()
    };
    let mut incremental = full(&logical);
    for _ in 0..256 {
        let edit = rng.next_u32_bounded(logical.len() as u32) as usize;
        logical[edit] = [None, Some(A), Some(B)][rng.next_u32_bounded(3) as usize];
        let pos = (origin.0 + (edit % 13) as i32, origin.1 + (edit / 13) as i32);
        let sample = |(x, y)| {
            let (x, y) = (x - origin.0, y - origin.1);
            if (0..13).contains(&x) && (0..11).contains(&y) {
                logical[(13 * y + x) as usize]
            } else {
                None
            }
        };
        for grid in &mut incremental {
            for p in l.affected_visual_cells(grid.layer_id, pos) {
                let (x, y) = ((p.0 - grid.origin.0) as u32, (p.1 - grid.origin.1) as u32);
                if x < grid.width && y < grid.height {
                    grid.cells[(y * grid.width + x) as usize] =
                        l.resolve_layer_cell(grid.layer_id, p, sample, 44);
                }
            }
        }
        assert_eq!(incremental, full(&logical), "edit at {pos:?}");
    }
}

#[test]
fn implicit_grid_and_legacy_queries_share_exact_chance_boundaries() {
    let origin = (-9, 4);
    let seed = 572;
    let packed = (u64::from(origin.0 as u32) << 32) | origin.1 as u64;
    let roll = DeterministicRng::from_seed(seed)
        .fork_u64(0)
        .fork_u64(packed)
        .next_u32_bounded(10_000) as u16;
    let mut scatter = rule(0, 1);
    scatter.priority = 1;
    let mut tileset = asset(vec![], vec![scatter, rule(0, 2)]);
    for (chance, id) in [(0, 2), (roll, 2), (roll + 1, 1), (10_000, 1)] {
        tileset.rules[0].chance = chance;
        let lookup = tileset.rule_lookup().unwrap();
        let expected = Some(TileIndex(id).into());
        let layers = lookup
            .resolve_auto_layers_grid(&[Some(A)], 1, 1, origin, seed)
            .unwrap();
        assert_eq!(layers.len(), 1);
        assert_eq!((layers[0].layer_id, layers[0].topology), (0, Standard));
        assert_eq!(layers[0].cells, [expected]);
        assert_eq!(
            tileset
                .resolve_terrain_grid(&[Some(A)], 1, 1, origin, seed)
                .unwrap(),
            [expected]
        );
        assert_eq!(
            tileset.resolve_rule_tile_at(A, [None; 8], origin, seed),
            expected
        );
        assert_eq!(
            lookup.resolve_layer_cell(0, origin, |_| Some(A), seed),
            expected
        );
    }
}

#[test]
fn halo_sampling_is_lazy_and_shared_by_competing_masks() {
    let mut first = rule(0, 1);
    first.symmetry = All8;
    first.extra_neighbors = vec![([3, 3], NotEmpty)];
    let mut fallback = rule(0, 2);
    fallback.extra_neighbors = vec![([3, 3], Empty)];
    let tileset = asset(vec![], vec![first, fallback]);
    let mut sampled = std::collections::BTreeSet::new();
    let result = tileset
        .resolve_terrain_grid_with_halo(&[Some(A)], 1, 1, (0, 0), 0, |x, y| {
            assert!(sampled.insert((x, y)));
            None
        })
        .unwrap();
    assert_eq!(sampled.len(), 4);
    assert_eq!(result, [Some(TileIndex(2).into())]);
}

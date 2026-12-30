use super::*;
use DualCornerState::{Cliff, Empty, Terrace};
use std::collections::BTreeSet;

fn d4() -> impl Iterator<Item = GridOrientation> {
    [false, true].into_iter().flat_map(|mirror| {
        Yaw4::ALL.map(|yaw| GridOrientation::from_yaw4(yaw).with_mirror_x(mirror))
    })
}

// Use the engine's signed basis around the dual center, independent of LUT construction.
fn transform(corners: [DualCornerState; 4], r: GridOrientation) -> [DualCornerState; 4] {
    let positions = [[-1, 0, -1], [1, 0, -1], [1, 0, 1], [-1, 0, 1]];
    let mut out = [Empty; 4];
    for (p, v) in positions.into_iter().zip(corners) {
        let q = r.transform_offset(GridTopology::Cube, p).unwrap();
        out[positions.iter().position(|&x| x == q).unwrap()] = v;
    }
    out
}

#[test]
fn all_ternary_cells_round_trip_including_both_hands() {
    let mut orbits = BTreeSet::new();
    let mut active = BTreeSet::new();
    let mut reflected = [0; 19];
    let mut used = BTreeSet::new();
    let subset = CubeDualGrid15Subset {
        tiles: std::array::from_fn(|i| pid(i as u16 + 1)),
    };
    let mut m = GridMap3d::new(Vec3::new(2., 3., 4.), GridTopology::Cube, palette()).unwrap();
    let p = P::new(-1, 15, 15);
    let resolver = DualGrid25dResolver {
        tiles: [pid(1); 19],
    };
    for (key, lookup) in CUBE_DUAL_GRID_25D_LUT.into_iter().enumerate() {
        let corners = [27, 9, 3, 1].map(|d| [Empty, Terrace, Cliff][key / d % 3]);
        assert_eq!(cube_dual_index(corners), key);
        let canonical = d4().map(|r| transform(corners, r)).min().unwrap();
        orbits.insert(canonical);
        let mut edit = GridMap3dPatch::new();
        for (offset, corner) in [[0, 0, 0], [1, 0, 0], [1, 0, 1], [0, 0, 1]]
            .into_iter()
            .zip(corners)
        {
            let q = p.checked_add(offset).unwrap();
            if corner != Empty {
                edit.set_cell(&m, q, value(1)).unwrap();
            }
            if corner == Cliff {
                edit.set_cell(&m, q.neighbor(PosY).unwrap(), value(1))
                    .unwrap();
            }
        }
        let undo = edit.apply(&mut m).unwrap().inverse;
        let result = resolver.resolve(&m, p, |v| v.palette_id == pid(1)).unwrap();
        assert_eq!(result.map(|(cell, _)| cell.tile), lookup);
        undo.apply(&mut m).unwrap();
        assert_eq!(m.cells().count(), 0);
        let Some(tile) = lookup else {
            assert!(matches!(key, 0 | 80));
            assert_eq!(subset.lookup(corners), None);
            continue;
        };
        let (cell, visual) = result.unwrap();
        assert_eq!(visual.orientation, tile.orientation);
        assert_eq!(cell.offset, Vec3::new(0.5, 0., 0.5));
        assert_eq!(cell.chunk_local, Vec3::new(31., 45., 62.));
        assert_eq!(cell.map_local, [-1., 45., 62.]);
        let i = tile.canonical_id as usize;
        active.insert(i);
        assert_eq!(CUBE_DUAL_GRID_25D_CANONICAL[i], canonical);
        assert_eq!(transform(canonical, tile.orientation), corners);
        let needs_mirror = !d4().take(4).any(|r| transform(canonical, r) == corners);
        assert_eq!(tile.orientation.is_reflected(), needs_mirror);
        reflected[i] += usize::from(needs_mirror);
        let reduced = subset.lookup(corners).unwrap();
        used.insert(reduced.palette_id);
        let index = [0, 1, 2, 4, 5, 6, 7, 9, 11, 13, 14, 15, 16, 17, 18]
            [reduced.palette_id.get() as usize - 1];
        let expected = if matches!(i, 3 | 8 | 10 | 12) {
            corners.map(|c| if c == Terrace { Cliff } else { c })
        } else {
            corners
        };
        assert_eq!(
            transform(CUBE_DUAL_GRID_25D_CANONICAL[index], reduced.orientation),
            expected
        );
    }
    assert_eq!((orbits.len(), active.len(), used.len()), (21, 19, 15));
    let chiral: Vec<_> = reflected
        .into_iter()
        .enumerate()
        .filter(|&(_, n)| n > 0)
        .map(|(i, n)| (CUBE_DUAL_GRID_25D_CANONICAL[i].map(|v| v as u8), n))
        .collect();
    assert_eq!(
        chiral,
        [([0, 0, 1, 2], 4), ([0, 1, 1, 2], 4), ([0, 1, 2, 2], 4)]
    );
}

fn logical_grid() -> GridMap3d {
    let mut m = grid();
    for id in [10, 11] {
        let mut entry = GridPaletteEntry::new(pid(id), "logical", Solid);
        entry.solid_collider = false;
        entry.visual = VisualRepr::AutoTileLogical {
            ruleset_id: 42,
            fallback_shape: Slab { height: 0.4 },
            faces: FaceMaterialSlots::all(GridMaterialSlotId(10)),
            uv_scale: 1.,
        };
        m.insert_palette_entry(entry).unwrap();
    }
    m
}

#[test]
fn stairs_battlement_and_bridge_rules_use_only_authored_inputs() {
    use RulePredicate as R;
    let mut m = logical_grid();
    let p = P::new(15, 15, 15);
    for target in [4, 6, 5] {
        let mut rule = RuleTile3d::new(42, pid(target), RuleSymmetry::D4);
        rule.priority = 1;
        rule.predicates[2][2][2] = R::HasPalette(pid(1));
        rule.predicates[2][0][1] = R::SameLogicalGroup;
        rule.predicates[0][2][0] = R::HasLayer(9);
        rule.predicates[0][0][0] = R::Occupied;
        rule.predicates[1][2][0] = R::Empty;
        rule.predicates[1][1][1] = R::NotPalette(pid(11));
        let fallback = RuleTile3d::new(42, pid(2), RuleSymmetry::Fixed);
        let resolver = RuleTileResolver::compile(m.palette(), vec![fallback, rule]).unwrap();
        for orientation in d4() {
            let q = |d| {
                p.checked_add(orientation.transform_offset(GridTopology::Cube, d).unwrap())
                    .unwrap()
            };
            let original = V {
                layer: 7,
                flags: CellFlags::from_bits(3).unwrap(),
                ..value(10)
            };
            let mut patch = GridMap3dPatch::new();
            for (d, v) in [
                ([0; 3], original),
                ([1, 1, 1], value(1)),
                ([1, -1, 0], value(11)),
                (
                    [-1, 1, -1],
                    V {
                        layer: 9,
                        ..value(2)
                    },
                ),
                ([-1, -1, -1], value(3)),
            ] {
                patch.set_cell(&m, q(d), v).unwrap();
            }
            let inverse = patch.apply(&mut m).unwrap().inverse;
            let authored: Vec<_> = m.cells().collect();
            let ctx = m.resolver_context();
            assert_eq!(
                resolver
                    .resolve_cell(&ctx, q([1, -1, 0]))
                    .anchor()
                    .unwrap()
                    .value,
                value(2)
            );
            assert_eq!(
                resolver.resolve_cell(&ctx, p).anchor().unwrap().value,
                V {
                    orientation,
                    palette_id: pid(target),
                    ..original
                }
            );
            assert_eq!(m.cells().collect::<Vec<_>>(), authored);
            let obstacle = GridMap3dPatch::new()
                .set_cell(&m, q([0, 1, -1]), value(1))
                .unwrap()
                .apply(&mut m)
                .unwrap();
            assert_eq!(
                resolver
                    .resolve_cell(&m.resolver_context(), p)
                    .anchor()
                    .unwrap()
                    .value
                    .palette_id,
                pid(2)
            );
            obstacle.inverse.apply(&mut m).unwrap();
            inverse.apply(&mut m).unwrap();
            assert_eq!(m.cells().count(), 0);
        }
    }
    for id in [8, 10, 99] {
        assert!(
            RuleTileResolver::compile(
                m.palette(),
                vec![RuleTile3d::new(42, pid(id), RuleSymmetry::Fixed)]
            )
            .is_err()
        );
    }
}

#[test]
fn symmetry_and_priority_ties_are_stable() {
    let mut m = logical_grid();
    let p = P::default();
    put(&mut m, &[p], 10);
    put(&mut m, &[p.neighbor(PosX).unwrap()], 1);
    for (symmetry, expected) in [
        (RuleSymmetry::Fixed, 10),
        (RuleSymmetry::Yaw4, 3),
        (RuleSymmetry::D4, 3),
    ] {
        let mut rule = RuleTile3d::new(42, pid(3), symmetry);
        rule.predicates[1][1][2] = RulePredicate::Occupied;
        let second = RuleTile3d {
            target: pid(4),
            ..rule.clone()
        };
        let resolver = RuleTileResolver::compile(m.palette(), vec![rule, second]).unwrap();
        let v = resolver
            .resolve_cell(&m.resolver_context(), p)
            .anchor()
            .unwrap()
            .value;
        assert_eq!(v.palette_id, pid(expected));
        if expected == 3 {
            assert_eq!(v.orientation, GridOrientation::from_yaw4(Yaw4::Rot90));
        }
    }
}

// Compare actual triangles including winding, hidden faces and per-corner alpha.
fn baked(s: &ResolvedChunkSnapshot, x: i32) -> Vec<[[u32; 4]; 3]> {
    let mesh = bake_render_chunk(s, TerrainMeshingMode::CulledOnly, true)
        .unwrap()
        .mesh
        .unwrap()
        .mesh;
    let shift = (s.token.chunk.origin().unwrap().x - x) as f32;
    mesh.draw_triangles()
        .map(|tri| {
            tri.map(|i| {
                let p = mesh.positions()[i as usize];
                [
                    p.x + shift,
                    p.y,
                    p.z,
                    mesh.attributes().colors.as_ref().unwrap()[i as usize].w,
                ]
                .map(f32::to_bits)
            })
        })
        .collect()
}

#[test]
fn radius_two_halo_matches_contiguous_culling_and_corner_ao() {
    let mut reference = Vec::new();
    for x in [7, 15] {
        let mut m = logical_grid();
        let mut rule = RuleTile3d::new(42, pid(1), RuleSymmetry::Fixed);
        rule.predicates[2][1][1] = RulePredicate::HasPalette(pid(1));
        let resolver = RuleTileResolver::compile(m.palette(), vec![rule]).unwrap();
        put(&mut m, &[P::new(x, 3, 4)], 1);
        for (dx, id) in [(1, 10), (2, 1)] {
            put(&mut m, &[P::new(x + dx, 3, 4), P::new(x + dx, 4, 4)], id);
        }
        let mut actual = Vec::new();
        for c in m.occupied_chunks() {
            let s = ResolvedChunkSnapshot::capture_with_resolver(&m, c, &resolver).unwrap();
            assert!(m.is_token_current(&s.token));
            assert!(s.palette().get(pid(10)).is_none());
            for y in [3, 4] {
                assert_eq!(
                    s.cell([x + 1 - c.origin().unwrap().x, y, 4])
                        .unwrap()
                        .anchor()
                        .unwrap()
                        .value,
                    value(1)
                );
            }
            actual.extend(baked(&s, x));
        }
        actual.sort();
        assert!(actual.iter().flatten().any(|v| f32::from_bits(v[3]) < 1.));
        assert!(!actual.iter().any(|t| {
            t.iter()
                .all(|v| v[0] == 1f32.to_bits() && f32::from_bits(v[1]) <= 4.)
        }));
        if x == 7 {
            reference = actual;
        } else {
            assert_eq!(actual, reference);
            let capture = |m: &GridMap3d| {
                ResolvedChunkSnapshot::capture_with_resolver(m, C::default(), &resolver).unwrap()
            };
            let old = capture(&m);
            put(&mut m, &[P::new(17, 3, 4), P::new(17, 4, 4)], 2);
            assert!(!m.is_token_current(&old.token));
            let new = capture(&m);
            assert_eq!(
                new.cell([16, 3, 4]).unwrap().anchor().unwrap().value,
                value(10)
            );
            assert_ne!(baked(&old, x), baked(&new, x));
        }
    }
}

fn piece(id: u16, sockets: [u16; 6], paths: &[[CubeFace; 2]]) -> WfcPiece {
    WfcPiece {
        value: value(id),
        sockets,
        internal_paths: paths.to_vec(),
    }
}

#[test]
fn wfc_seeded_patch_all_faces_conflicts_and_inverse() {
    let mut m = grid();
    let min = P::new(14, -1, -1);
    let max = P::new(17, 1, 1);
    put(&mut m, &[min], 5);
    let paths = [
        [PosX, NegX],
        [NegX, PosY],
        [PosY, NegY],
        [NegY, PosZ],
        [PosZ, NegZ],
    ];
    let a = piece(1, [1, 2, 3, 4, 5, 6], &paths);
    let b = piece(2, [2, 1, 4, 3, 6, 5], &paths);
    let solver = DeterministicWfcSolver::new(vec![a, b], piece(3, [0; 6], &[])).unwrap();
    let solve = |m: &GridMap3d| solver.produce(m, min, max, 739).unwrap();
    let first = solve(&m);
    let second = solve(&m);
    assert_eq!(format!("{first:?}"), format!("{second:?}"));
    assert_eq!(first.read_set().len(), 36);
    assert_eq!(m.cells().count(), 1);
    let mut words = Vec::new();
    for edit in [first, second] {
        let receipt = edit.apply(&mut m).unwrap();
        let mut current = Vec::new();
        for (p, cell) in m.cells() {
            current.push((p, cell.raw()));
            let id = m.cell(p).unwrap().palette_id.get();
            assert!([1, 2].contains(&id));
            for face in CubeFace::ALL {
                if let Some(other) = m.cell(p.neighbor(face).unwrap()) {
                    assert_eq!(other.palette_id.get(), 3 - id);
                }
            }
        }
        if !words.is_empty() {
            assert_eq!(words, current)
        }
        words = current;
        receipt.inverse.apply(&mut m).unwrap();
        assert_eq!(m.cell(min), Some(value(5)));
        assert_eq!(m.cells().count(), 1);
    }
    let pending = solve(&m);
    put(&mut m, &[max], 3);
    assert!(matches!(pending.apply(&mut m),Err(E::Conflict(p)) if p==max));
    assert_eq!(m.cells().count(), 2);
}

#[test]
fn wfc_rotated_local_repair_and_unsatisfiable_kit() {
    let mut m = grid();
    let min = P::default();
    let max = P::new(2, 0, 0);
    let mut a = piece(1, [0, 0, 0, 0, 7, 0], &[]);
    a.value.orientation = GridOrientation::from_yaw4(Yaw4::Rot90);
    let solver =
        DeterministicWfcSolver::new(vec![a.clone()], piece(2, [0, 7, 0, 0, 0, 0], &[])).unwrap();
    for seed in [1, 9] {
        let patch = solver.produce(&m, min, max, seed).unwrap();
        let inverse = patch.apply(&mut m).unwrap().inverse;
        assert_eq!(m.cell(min), Some(a.value));
        assert_eq!(m.cell(P::new(1, 0, 0)), Some(value(2)));
        assert_eq!(m.cell(max), Some(a.value));
        inverse.apply(&mut m).unwrap();
        assert_eq!(m.cells().count(), 0);
    }
    // A sealed repair can only replace the source of this directed mismatch.
    let reverse = DeterministicWfcSolver::new(vec![a.clone()], piece(2, [0; 6], &[])).unwrap();
    let receipt = reverse
        .produce(&m, min, P::new(1, 0, 0), 1)
        .unwrap()
        .apply(&mut m)
        .unwrap();
    assert_eq!(m.cell(min), Some(value(2)));
    assert_eq!(m.cell(P::new(1, 0, 0)), Some(a.value));
    receipt.inverse.apply(&mut m).unwrap();
    let invalid =
        DeterministicWfcSolver::new(vec![a], piece(2, [9, 8, 0, 0, 0, 0], &[[PosX, NegX]]))
            .unwrap();
    assert!(matches!(
        invalid.produce(&m, min, max, 1),
        Err(WfcError::Contradiction(_))
    ));
    assert_eq!(m.cells().count(), 0);
}

#[test]
fn wfc_rejects_islands_in_ordinary_and_fallback_pieces() {
    let bad = piece(
        1,
        [1, 1, 0, 0, 1, 1],
        &[[PosX, NegX], [PosZ, NegZ], [PosX, PosY], [PosY, PosZ]],
    );
    let ok = piece(2, [0; 6], &[]);
    for (a, b) in [(bad.clone(), ok.clone()), (ok, bad)] {
        assert!(
            matches!(DeterministicWfcSolver::new(vec![a],b),Err(WfcError::Disconnected(id)) if id==pid(1))
        );
    }
}

#[test]
fn snapshot_preserves_external_followers_and_unavailable_halo() {
    let mut m = logical_grid();
    let p = P::new(15, 0, 0);
    let external = P::new(-2, 0, 0);
    put(&mut m, &[p], 10);
    GridMap3dPatch::new()
        .place_piece(&m, external, value(8), Reject)
        .unwrap()
        .apply(&mut m)
        .unwrap();
    let mut rule = RuleTile3d::new(42, pid(1), RuleSymmetry::Fixed);
    rule.predicates[2][1][1] = RulePredicate::Empty;
    let resolver = RuleTileResolver::compile(m.palette(), vec![rule]).unwrap();
    let capture = |m: &GridMap3d| {
        ResolvedChunkSnapshot::capture_with_resolver(m, C::default(), &resolver).unwrap()
    };
    assert_eq!(
        capture(&m).cell(p.local()).unwrap().anchor().unwrap().value,
        value(1)
    );
    let right = C::new(1, 0, 0);
    m.unload_chunk(right).unwrap();
    let s = capture(&m);
    let original = m.snapshot(C::default()).unwrap();
    assert_eq!(original.cells(), s.cells());
    assert_eq!(original.external_anchors, s.external_anchors);
    assert!(s.external_anchors.contains_key(&external));
    assert_eq!(s.cell([16, 0, 0]), Some(ResolvedCell::Unavailable));
    assert!(matches!(resolve_cube_dual_cell(&m,p,|_|true),Err(E::ChunkUnloaded(c)) if c==right));
    m.load_chunk(right).unwrap();
    assert!(!m.is_token_current(&s.token));
    assert!(matches!(
        resolve_cube_dual_cell(&m, P::new(i32::MAX, 0, 0), |_| true),
        Err(E::CoordinateOverflow)
    ));
    assert!(
        matches!(resolve_cube_dual_cell(&m,P::new(15,-1,0),|_|true),Err(E::InvalidPiece(q)) if q==p)
    );
    let wfc =
        DeterministicWfcSolver::new(vec![piece(1, [0; 6], &[])], piece(2, [0; 6], &[])).unwrap();
    assert!(matches!(
        wfc.produce(&m, P::default(), P::default(), 0),
        Err(WfcError::Grid(E::MultiCellRequiresPlacePiece))
    ));
}

#[test]
fn every_neighborhood_position_filters_the_last_candidate() {
    let mut m = logical_grid();
    let center = P::new(2, 2, 2);
    put(&mut m, &[center], 10);
    let mut wrong = RuleTile3d::new(42, pid(2), RuleSymmetry::Fixed);
    wrong.predicates[1][1][1] = RulePredicate::NotPalette(pid(10));
    let mut rules = vec![wrong; 127];
    let mut last = RuleTile3d::new(42, pid(3), RuleSymmetry::Fixed);
    last.predicates = [[[RulePredicate::Empty; 3]; 3]; 3];
    last.predicates[1][1][1] = RulePredicate::HasPalette(pid(10));
    rules.push(last.clone());
    let resolver = RuleTileResolver::compile(m.palette(), rules.clone()).unwrap();
    rules.push(last);
    assert!(matches!(
        RuleTileResolver::compile(m.palette(), rules),
        Err(E::EditBudgetExceeded)
    ));
    let resolved = |m: &GridMap3d| {
        resolver
            .resolve_cell(&m.resolver_context(), center)
            .anchor()
            .unwrap()
            .value
    };
    assert_eq!(resolved(&m), value(3));
    for x in 1..=3 {
        for y in 1..=3 {
            for z in 1..=3 {
                let p = P::new(x, y, z);
                if p == center {
                    continue;
                }
                let receipt = GridMap3dPatch::new()
                    .set_cell(&m, p, value(1))
                    .unwrap()
                    .apply(&mut m)
                    .unwrap();
                assert_eq!(resolved(&m), value(10));
                receipt.inverse.apply(&mut m).unwrap();
            }
        }
    }
}

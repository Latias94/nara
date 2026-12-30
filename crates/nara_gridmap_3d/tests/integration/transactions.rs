use super::*;
use std::collections::BTreeMap;
#[test]
fn overlay_read_set_conflicts_and_undo() {
    let mut m = grid();
    let a = P::new(-1, 0, 0);
    let p = P::default();
    let mut edit = GridMap3dPatch::new();
    edit.place_piece(&m, a, value(8), Reject)
        .unwrap()
        .clear_cell(&m, p)
        .unwrap();
    assert_eq!(edit.read_set().len(), 6);
    assert_eq!(edit.apply(&mut m).unwrap().changed_cells, 0);
    edit.place_piece(&m, a, value(8), Reject).unwrap();
    assert!(matches!(
        edit.place_piece(&m, p, value(8), Reject),
        Err(E::Overlap(_))
    ));
    edit.place_piece(&m, p, value(8), ReplaceWholePieces)
        .unwrap();
    edit.apply(&mut m).unwrap();
    assert_eq!(m.cell(a), None);
    let f = P::new(2, 1, 0);
    let mut swap = GridMap3dPatch::new();
    swap.place_piece(&m, p, value(9), ReplaceWholePieces)
        .unwrap();
    assert_eq!(swap.read_set().len(), 6);
    let hash = m.chunk_authored_digest(C::default());
    let receipt = swap.apply(&mut m).unwrap();
    assert_eq!(receipt.changed_cells, 1);
    receipt.inverse.apply(&mut m).unwrap();
    assert_eq!(m.chunk_authored_digest(C::default()), hash);
    put(&mut m, &[f], 1);
    assert!(matches!(swap.apply(&mut m), Err(E::Conflict(_))));
    assert_eq!(m.cells().count(), 1);
    let mut pending = GridMap3dPatch::new();
    pending.clear_cell(&m, f).unwrap();
    m.insert_palette_entry(GridPaletteEntry::new(pid(10), "new", Solid))
        .unwrap();
    assert!(matches!(pending.apply(&mut m), Err(E::StalePatch)));
}
#[test]
fn residency_epoch_external_owner_and_partial_boxes() {
    let mut m = grid();
    let a = P::new(-2, 0, 0);
    let f = P::default();
    let c = C::default();
    let left = a.chunk_coord();
    let mut edit = GridMap3dPatch::new();
    edit.place_piece(&m, a, value(8), Reject)
        .unwrap()
        .apply(&mut m)
        .unwrap();
    let raw = m.packed(f);
    let snap = m.snapshot(c).unwrap();
    assert!(snap.external_anchors.contains_key(&a));
    assert_eq!(snap.cells().len(), 18usize.pow(3));
    assert!(matches!(m.unload_chunk(c), Err(E::ChunkPinned(_))));
    assert_eq!(m.piece_spans().pins(c), 1);
    let before = m.chunk_collision_digest(c);
    let receipt = GridMap3dPatch::new()
        .paint_layer(&m, f, f, 7)
        .unwrap()
        .apply(&mut m)
        .unwrap();
    assert_eq!(m.packed(f), raw);
    assert_eq!(m.cell(a).unwrap().layer, 7);
    assert_ne!(m.chunk_collision_digest(c), before);
    assert!(receipt.dirty_chunks.contains_key(&c));
    receipt.inverse.apply(&mut m).unwrap();
    assert_eq!(m.chunk_collision_digest(c), before);
    assert!(!m.is_token_current(&snap.token));
    let receipt = GridMap3dPatch::new()
        .clear_box(&m, f, f)
        .unwrap()
        .apply(&mut m)
        .unwrap();
    assert_eq!(receipt.emptied_chunks.len(), 2);
    receipt.inverse.apply(&mut m).unwrap();
    let mut fill = GridMap3dPatch::new();
    assert!(matches!(
        fill.fill_box(&m, f, f, value(8)),
        Err(E::MultiCellRequiresPlacePiece)
    ));
    assert!(matches!(
        fill.set_cell(&m, a, value(9)),
        Err(E::MultiCellRequiresPlacePiece)
    ));
    let inverse = fill
        .fill_box(&m, f, f, value(1))
        .unwrap()
        .apply(&mut m)
        .unwrap()
        .inverse;
    assert_eq!(m.cells().count(), 1);
    inverse.apply(&mut m).unwrap();
    let token = m.publication_token(c).unwrap();
    m.unload_chunks(&[left, c]).unwrap();
    assert_eq!(m.state(f), GridCellState::Unavailable);
    assert!(!m.is_token_current(&token));
    assert!(matches!(
        GridMap3dPatch::new().clear_cell(&m, f),
        Err(E::ChunkUnloaded(_))
    ));
    m.load_chunks(&[c, left]).unwrap();
    assert_eq!(m.state(f), GridCellState::Air);
    assert!(matches!(edit.apply(&mut m), Err(E::StalePatch)));
    GridMap3dPatch::new()
        .place_piece(&m, a, value(8), Reject)
        .unwrap()
        .apply(&mut m)
        .unwrap();
    assert!(!m.is_token_current(&token));
    let token = m.publication_token(c).unwrap();
    m.advance_rollback_epoch().unwrap();
    assert!(!m.is_token_current(&token));
    assert!(!m.clone().is_token_current(&m.publication_token(c).unwrap()));
}
#[test]
fn checked_extremes_and_sparse_edits() {
    let mut m = grid();
    let lo = P::new(i32::MIN, i32::MIN, i32::MIN);
    let hi = P::new(i32::MAX, i32::MAX, i32::MAX);
    let mut edit = GridMap3dPatch::new();
    let mut mirrored = value(8);
    mirrored.orientation = GridOrientation::IDENTITY.with_mirror_x(true);
    for (p, v) in [(hi, value(8)), (lo, mirrored)] {
        assert!(matches!(
            edit.place_piece(&m, p, v, Reject),
            Err(E::CoordinateOverflow)
        ));
        assert_eq!(p.chunk_coord().cell(p.index()), Some(p));
    }
    edit.set_cell(&m, lo, value(1))
        .unwrap()
        .set_cell(&m, hi, value(1))
        .unwrap()
        .paint_layer(&m, lo, hi, 5)
        .unwrap()
        .apply(&mut m)
        .unwrap();
    assert_eq!(m.cell(hi).unwrap().layer, 5);
    assert_eq!(bake_all_chunks(&m).unwrap().len(), 2);
    GridMap3dPatch::new()
        .clear_box(&m, lo, hi)
        .unwrap()
        .apply(&mut m)
        .unwrap();
    assert_eq!(m.cells().count(), 0);
}
#[test]
fn semantic_domains_and_stateless_resolution() {
    let mut m = grid();
    let mut e = GridPaletteEntry::new(pid(10), "logical", Solid);
    e.visual = VisualRepr::AutoTileLogical {
        ruleset_id: 4,
        fallback_shape: Solid,
        faces: FaceMaterialSlots::all(GridMaterialSlotId(1)),
        uv_scale: 1.,
    };
    let mut same = e.clone();
    same.name.clear();
    assert_eq!(e.hash_collision(), same.hash_collision());
    assert_eq!(e.hash_render(), same.hash_render());
    m.insert_palette_entry(e).unwrap();
    let p = P::new(15, 0, 0);
    put(&mut m, &[p], 10);
    let c = C::default();
    let t = m.publication_token(c).unwrap();
    m.set_rules(RuleTileResolver {
        rules: vec![RuleTile {
            ruleset_id: 4,
            required: 1,
            forbidden: 0,
            target: pid(3),
            yaw: Yaw4::Rot90,
        }],
    })
    .unwrap();
    assert!(!m.is_token_current(&t));
    assert_eq!(m.resolve_cell(p).anchor().unwrap().value, value(10));
    let t = m.publication_token(c).unwrap();
    put(&mut m, &[p.neighbor(PosX).unwrap()], 1);
    assert!(!m.is_token_current(&t));
    assert_eq!(m.resolve_cell(p).anchor().unwrap().value.palette_id, pid(3));
    assert_eq!(m.cell(p), Some(value(10)));
    let digests = |m: &GridMap3d| {
        [
            m.chunk_render_digest(c),
            m.chunk_collision_digest(c),
            m.chunk_nav_digest(c),
            m.chunk_tactical_digest(c),
        ]
    };
    use nara_reflect::Schema;
    let decoded = GridMap3d::decode_postcard(&m.encode_postcard().unwrap()).unwrap();
    assert_eq!(decoded.resolve_cell(p), m.resolve_cell(p));
    let old = digests(&m);
    m.bind_material(GridMaterialBinding {
        slot: GridMaterialSlotId(3),
        material: None,
        vertex_alpha_as_ao: true,
        cast_shadow: false,
    })
    .unwrap();
    let new = digests(&m);
    assert_ne!(old[0], new[0]);
    assert_eq!(old[1..], new[1..]);
}

type PieceId = u32;
#[derive(Clone)]
struct ExplicitPiece {
    anchor: P,
    value: V,
    points: Vec<P>,
}
#[test]
fn fifty_thousand_operations_against_explicit_pieces() {
    let mut seed = 873478102433u64;
    let mut draw = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed as u32
    };
    let mut m = grid();
    let mut pieces = BTreeMap::<PieceId, ExplicitPiece>::new();
    for id in 0..50_000 {
        let a = P::new((draw() % 9) as i32 - 4, 0, (draw() % 5) as i32 - 2);
        let op = draw() % 8;
        let mut patch = GridMap3dPatch::new();
        let mut v = value(if op <= 2 { 8 + (draw() % 2) as u16 } else { 1 });
        let mut points = vec![a];
        if op <= 2 {
            let yaw = (draw() % 4) as usize;
            let (dx, dz) = [(1, 0), (0, -1), (-1, 0), (0, 1)][yaw];
            v.orientation = GridOrientation::from_yaw4(Yaw4::ALL[yaw]);
            points.clear();
            for x in 0..3 {
                for y in 0..2 {
                    points.push(P::new(a.x + dx * x, y, a.z + dz * x));
                }
            }
        } else if op >= 6 {
            points.push(P::new(a.x + 1, 0, a.z));
        }
        let touches = |e: &ExplicitPiece| e.points.iter().any(|p| points.contains(p));
        let end = *points.last().unwrap();
        match op {
            0..=2 => {
                let policy = if op == 0 { Reject } else { ReplaceWholePieces };
                let result = patch.place_piece(&m, a, v, policy);
                if op == 0 && pieces.values().any(touches) {
                    assert!(matches!(result, Err(E::Overlap(_))));
                    continue;
                }
                result.unwrap();
            }
            3 => {
                patch.set_cell(&m, a, v).unwrap();
            }
            4 => {
                patch.clear_cell(&m, a).unwrap();
            }
            5 => {
                patch.paint_layer(&m, a, a, id as u8).unwrap();
            }
            6 => {
                patch.clear_box(&m, a, end).unwrap();
            }
            _ => {
                patch.fill_box(&m, a, end, v).unwrap();
            }
        }
        if op == 5 {
            for piece in pieces.values_mut().filter(|e| touches(e)) {
                piece.value.layer = id as u8
            }
        } else {
            pieces.retain(|_, e| !touches(e));
            if op <= 3 {
                pieces.insert(
                    id * 2,
                    ExplicitPiece {
                        anchor: a,
                        value: v,
                        points,
                    },
                );
            } else if op == 7 {
                for (j, p) in points.into_iter().enumerate() {
                    pieces.insert(
                        id * 2 + j as u32,
                        ExplicitPiece {
                            anchor: p,
                            value: v,
                            points: vec![p],
                        },
                    );
                }
            }
        }
        patch.apply(&mut m).unwrap();
        let mut count = 0;
        for piece in pieces.values() {
            for &q in &piece.points {
                assert_eq!(m.anchor_at(q), Some((piece.anchor, piece.value)), "op {id}");
                count += 1;
            }
        }
        assert_eq!(
            m.occupied_chunks()
                .map(|c| m.chunk(c).unwrap().occupied_count as usize)
                .sum::<usize>(),
            count
        );
    }
}
#[test]
fn atomic_reinstall_and_stale_acknowledgement() {
    let mut m = grid();
    let p = P::new(15, 0, 0);
    let c = C::default();
    let right = C::new(1, 0, 0);
    GridMap3dPatch::new()
        .place_piece(&m, p, value(8), Reject)
        .unwrap()
        .apply(&mut m)
        .unwrap();
    let old = m.publication_token(c).unwrap();
    assert!(m.acknowledge(&old, ChunkDirtyDomains::ALL));
    assert!(m.chunk(c).unwrap().dirty.is_empty());
    let batch = m.unload_chunks(&[c, right]).unwrap();
    m.reload_chunks(batch).unwrap();
    assert!(!m.acknowledge(&old, ChunkDirtyDomains::ALL));
    assert_eq!(m.cells().count(), 6);
    assert_eq!(m.piece_spans().pins(right), 1);
    let batch = m.unload_chunks(&[c, right]).unwrap();
    m.load_chunk(c).unwrap();
    assert!(m.reload_chunks(batch).is_err());
    assert_eq!(m.residency(right), ChunkResidency::Unloaded);
    assert_eq!(m.cells().count(), 0);
}
#[test]
fn sparse_selections_detect_insertions_and_unloads() {
    let mut m = grid();
    let min = P::new(i32::MIN, 0, 0);
    let max = P::new(i32::MAX, 0, 0);
    let mut edit = GridMap3dPatch::new();
    edit.clear_box(&m, min, max).unwrap();
    put(&mut m, &[P::default()], 1);
    assert!(matches!(edit.apply(&mut m), Err(E::Conflict(_))));
    let mut edit = GridMap3dPatch::new();
    edit.paint_layer(&m, min, max, 3).unwrap();
    m.unload_chunk(C::new(-1, 0, 0)).unwrap();
    assert!(matches!(edit.apply(&mut m), Err(E::ChunkUnloaded(_))));
    assert_eq!(m.cell(P::default()), Some(value(1)));
}

#[test]
fn rule_tile_invalidates_the_chunk_beyond_the_resolved_neighbor() {
    for (solid, logical, edit, face) in [
        (15, 16, 17, PosX),
        (-17, -16, -15, PosX),
        (16, 15, 14, NegX),
        (16, 15, 14, NegY),
        (-17, -16, -15, PosZ),
    ] {
        let mut m = grid();
        let mut e = GridPaletteEntry::new(pid(10), "logical", Solid);
        e.visual = VisualRepr::AutoTileLogical {
            ruleset_id: 1,
            fallback_shape: Solid,
            faces: FaceMaterialSlots::all(GridMaterialSlotId(1)),
            uv_scale: 1.,
        };
        m.insert_palette_entry(e).unwrap();
        m.set_rules(RuleTileResolver {
            rules: vec![RuleTile {
                ruleset_id: 1,
                required: 1 << face as u8,
                forbidden: 0,
                target: pid(2),
                yaw: Yaw4::Rot0,
            }],
        })
        .unwrap();
        let cell = |v| match face {
            PosX | NegX => P::new(v, 5, 5),
            PosY | NegY => P::new(5, v, 5),
            PosZ | NegZ => P::new(5, 5, v),
        };
        let chunk = cell(solid).chunk_coord();
        put(&mut m, &[cell(solid)], 1);
        put(&mut m, &[cell(logical)], 10);
        let triangles = |m: &GridMap3d| {
            bake_chunk(&m.snapshot(chunk).unwrap())
                .unwrap()
                .mesh
                .unwrap()
                .mesh
                .draw_triangles()
                .count()
        };
        assert_eq!(triangles(&m), 10);
        let receipt = GridMap3dPatch::new()
            .set_cell(&m, cell(edit), value(1))
            .unwrap()
            .apply(&mut m)
            .unwrap();
        assert!(receipt.dirty_chunks[&chunk].contains(ChunkDirtyDomains::RENDER_TERRAIN));
        assert_eq!(triangles(&m), 12);
        assert!(
            receipt
                .inverse
                .apply(&mut m)
                .unwrap()
                .dirty_chunks
                .contains_key(&chunk)
        );
        assert_eq!(triangles(&m), 10);
    }
}

#[test]
fn collider_participation_affects_ao_and_tactical_digests() {
    let mut e = GridPaletteEntry::new(pid(1), "piece", Solid);
    let original = e.clone();
    e.solid_collider = false;
    assert_ne!(e.hash_render(), original.hash_render());
    assert_ne!(e.hash_tactical(), original.hash_tactical());
}

#[test]
fn intermediate_floor_blocks_both_directions_of_a_step() {
    let mut m = grid();
    let low = P::default();
    let high = P::new(1, 2, 0);
    put(&mut m, &[low, high], 1);
    let rules = TacticalRules {
        max_step_up: 16,
        max_drop_down: 16,
        ..Default::default()
    };
    let a = TacticalSpanId {
        column: low.into(),
        floor_substeps: 8,
    };
    let b = TacticalSpanId {
        column: high.into(),
        floor_substeps: 24,
    };
    let graph = TacticalGridGraph::build_from_map(&m, &rules);
    assert_eq!(
        graph.neighbors(a)[0].move_kind,
        TacticalMoveKind::StepUp(16)
    );
    assert_eq!(
        graph.neighbors(b)[0].move_kind,
        TacticalMoveKind::DropDown(16)
    );
    put(&mut m, &[P::new(0, 2, 0)], 1);
    let graph = TacticalGridGraph::build_from_map(&m, &rules);
    assert!(graph.has_clearance(a, 8) && graph.has_clearance(b, 8));
    assert!(!graph.neighbors(a).iter().any(|edge| edge.target == b));
    assert!(!graph.neighbors(b).iter().any(|edge| edge.target == a));
}

use super::*;
use nara_core::{Affine3A, Ray3d, source::AssetProductRef};
use nara_reflect::Schema;

const LATTICES: [GridTopology; 3] = [
    GridTopology::Cube,
    GridTopology::HexPointyPrism,
    GridTopology::HexFlatPrism,
];

#[test]
fn implicit_air_survives_later_reads_and_undo() {
    let lo = P::new(i32::MIN, 0, 0);
    let hi = P::new(i32::MAX, 0, 0);
    let p = P::new(16, 0, 0);
    for paint in [false, true] {
        for undo in [false, true] {
            for op in 0..5 {
                let mut m = grid();
                let mut edit = GridMap3dPatch::new();
                if paint {
                    edit.paint_layer(&m, lo, hi, 2).unwrap();
                } else {
                    edit.clear_box(&m, lo, hi).unwrap();
                }
                if undo {
                    edit = edit.apply(&mut m).unwrap().inverse;
                }
                put(&mut m, &[p], 1);
                let result = match op {
                    0 => edit.clear_cell(&m, p),
                    1 => edit.paint_layer(&m, lo, hi, 3),
                    2 => edit.fill_box(&m, p, p, value(2)),
                    3 => edit.place_piece(&m, P::new(15, 0, 0), value(8), ReplaceWholePieces),
                    _ => edit.clear_box(&m, lo, hi),
                };
                assert!(matches!(result, Err(E::Conflict(q)) if q == p));
                assert!(edit.read_set().is_empty());
                assert!(matches!(edit.apply(&mut m),Err(E::Conflict(q)) if q == p));
                assert_eq!(m.cell(p), Some(value(1)));
            }
        }
    }
    let mut m = grid();
    put(&mut m, &[p], 1);
    let receipt = GridMap3dPatch::new()
        .clear_box(&m, lo, hi)
        .unwrap()
        .place_piece(&m, P::new(15, 0, 0), value(8), Reject)
        .unwrap()
        .apply(&mut m)
        .unwrap();
    assert_eq!(m.cell(p), Some(value(8)));
    receipt.inverse.apply(&mut m).unwrap();
    assert_eq!(m.cell(p), Some(value(1)));
}

#[test]
fn patch_chunk_limit_is_signed_cumulative_and_atomic() {
    let m = grid();
    let mut edit = GridMap3dPatch::new();
    // Exactly 4096 chunk columns, then one extra across the negative boundary.
    assert!(matches!(
        edit.fill_box(&m, P::new(-1, 0, 0), P::new(65535, 0, 0), value(1)),
        Err(E::EditBudgetExceeded)
    ));
    assert!(edit.read_set().is_empty());
    for i in 0..4096 {
        edit.set_cell(&m, P::new(i * 16, 0, 0), value(1)).unwrap();
    }
    edit.set_cell(&m, P::new(1, 0, 0), value(1)).unwrap();
    let before = edit.read_set().clone();
    assert!(matches!(
        edit.place_piece(&m, P::new(-1, 0, 0), value(8), ReplaceWholePieces),
        Err(E::EditBudgetExceeded)
    ));
    assert_eq!(&before, edit.read_set());
}

#[test]
fn kit_slices_match_uncut_followers_for_every_orientation() {
    for t in LATTICES {
        let mut kit = GridPaletteEntry::new(pid(1), "kit", Solid);
        kit.footprint = [3, 2, 3];
        kit.visual = VisualRepr::KitMesh {
            mesh: AssetProductRef::from_bytes([9; 32]).unwrap(),
            pivot_offset: Vec3::ZERO,
            visual_bounds_overshoot: Vec3::ZERO,
            double_sided: false,
        };
        let mut pal = GridCellPalette::for_topology(t);
        pal.insert(kit).unwrap();
        for r in GridOrientation::all(t) {
            let dy = r.transform_offset(t, [2, 1, 2]).unwrap()[1];
            for boundary in [-16, 16] {
                let y = if dy > 0 {
                    boundary - dy
                } else {
                    boundary - 1 - dy
                };
                let a = P::new(0, y, 0);
                let mut m = GridMap3d::new(Vec3::ONE, t, pal.clone()).unwrap();
                let mut v = value(1);
                v.orientation = r;
                GridMap3dPatch::new()
                    .place_piece(&m, a, v, Reject)
                    .unwrap()
                    .apply(&mut m)
                    .unwrap();
                let p = P::new(0, y + dy, 0);
                let center = if t.is_hex() { 0. } else { 0.5 };
                let ray = Ray3d::new(
                    Vec3::new(center, p.y as f32 + 0.5, center),
                    Vec3::Y * dy.signum() as f32,
                )
                .unwrap();
                let pick = |slice| m.raycast_world_ray(Affine3A::IDENTITY, ray, 0.75, slice);
                let hit = pick(None).unwrap();
                assert_eq!(hit.coord, p);
                assert_eq!(
                    pick(Some(FloorLayerSlice::single(y))),
                    Some(hit),
                    "{t:?} {r:?} {a:?}"
                );
                assert!(pick(Some(FloorLayerSlice::single(p.y))).is_none());
            }
        }
    }
}

#[test]
fn nonunit_cap_is_a_closed_endpoint() {
    for t in LATTICES {
        let mut m = GridMap3d::new(Vec3::new(1., 1.5, 1.), t, GridCellPalette::new()).unwrap();
        m.insert_palette_entry(GridPaletteEntry::new(pid(1), "stone", Solid))
            .unwrap();
        put(&mut m, &[P::default()], 1);
        let ray = Ray3d::new(Vec3::new(0.5, 10., 0.5), Vec3::NEG_Y).unwrap();
        let cast = |limit, slice| {
            if t.is_hex() {
                raycast_hex_grid(&m, ray, limit, slice)
                    .unwrap()
                    .map(|h| h.distance)
            } else {
                raycast_grid(&m, ray, limit, slice)
                    .unwrap()
                    .map(|h| h.distance)
            }
        };
        assert_eq!(cast(8.5, None), Some(8.5), "{t:?}");
        assert_eq!(
            cast(
                8.5,
                Some(ActiveFloorSlice {
                    min_y: 1.5,
                    max_y: 1.5
                })
            ),
            Some(8.5)
        );
        assert_eq!(cast(8.5f64.next_down(), None), None);
    }
}

#[test]
fn short_interior_segments_block_in_both_directions() {
    for t in LATTICES {
        let mut m = GridMap3d::new(Vec3::ONE, t, GridCellPalette::new()).unwrap();
        m.insert_palette_entry(GridPaletteEntry::new(pid(1), "stone", Solid))
            .unwrap();
        put(&mut m, &[P::default()], 1);
        let a = Vec3::new(0.5, 1. - 2f32.powi(-21), 0.5);
        let b = Vec3::new(0.5, 1. - 2f32.powi(-22), 0.5);
        for (from, to) in [(a, b), (b, a), (b, b)] {
            assert!(!has_line_of_sight(&m, from, to).unwrap(), "{t:?}");
        }
    }
}

#[test]
fn cutaway_checks_both_products_before_emitting_vertices() {
    let mut m = grid();
    m.insert_palette_entry(GridPaletteEntry::new(
        pid(10),
        "heavy",
        Stairs { steps: 255 },
    ))
    .unwrap();
    GridMap3dPatch::new()
        .fill_box(&m, P::new(1, 0, 0), P::new(10, 9, 3), value(10))
        .unwrap()
        .apply(&mut m)
        .unwrap();
    let mut s = m.snapshot(C::default()).unwrap();
    // The very first face would overflow. Neither pass may start before admission.
    s.cell_size.x = f32::MAX;
    for floor_slice in [None, Some(FloorLayerSlice::up_to(9))] {
        assert!(matches!(
            bake_chunk_with_options(
                &s,
                BakeOptions {
                    floor_slice,
                    ..Default::default()
                }
            ),
            Err(E::BakeBudgetExceeded(_))
        ));
    }
    assert!(matches!(
        bake_render_chunk(&s, TerrainMeshingMode::CulledOnly, true),
        Err(E::InvalidGeometry(_))
    ));
}

#[test]
fn face_rule_budget_and_first_match_survive_schema_roundtrip() {
    let mut m = grid();
    let mut e = GridPaletteEntry::new(pid(10), "logical", Solid);
    e.visual = VisualRepr::AutoTileLogical {
        ruleset_id: 7,
        fallback_shape: Solid,
        faces: FaceMaterialSlots::all(GridMaterialSlotId(1)),
        uv_scale: 1.,
    };
    m.insert_palette_entry(e).unwrap();
    let first = RuleTile {
        ruleset_id: 7,
        required: 1,
        forbidden: 2,
        target: pid(2),
        yaw: Yaw4::Rot90,
    };
    let second = RuleTile {
        required: 0,
        forbidden: 0,
        target: pid(3),
        yaw: Yaw4::Rot270,
        ..first
    };
    m.set_rules(RuleTileResolver {
        rules: vec![first, second],
    })
    .unwrap();
    for bits in 0..64 {
        let p = P::new(4 * bits, 0, 0);
        put(&mut m, &[p], 10);
        for f in CubeFace::ALL {
            if bits & (1 << f as u8) != 0 {
                put(&mut m, &[p.neighbor(f).unwrap()], 1);
            }
        }
    }
    let bytes = m.encode_postcard().unwrap();
    let decoded = GridMap3d::decode_postcard(&bytes).unwrap();
    assert_eq!(bytes, decoded.encode_postcard().unwrap());
    for bits in 0..64 {
        let rule = if bits & 3 == 1 { first } else { second };
        let v = decoded
            .resolve_cell(P::new(4 * bits, 0, 0))
            .anchor()
            .unwrap()
            .value;
        assert_eq!(
            (v.palette_id, v.orientation),
            (rule.target, GridOrientation::from_yaw4(rule.yaw))
        );
    }
    let token = m.publication_token(C::default()).unwrap();
    assert!(matches!(
        m.set_rules(RuleTileResolver {
            rules: vec![first; 65537]
        }),
        Err(E::EditBudgetExceeded)
    ));
    assert!(m.is_token_current(&token));
}

#[test]
fn collapsed_decks_are_rejected_but_thin_visuals_remain_valid() {
    for t in LATTICES {
        let entry = |thickness| GridPaletteEntry::new(pid(1), "deck", BridgeDeck { thickness });
        assert!(matches!(
            entry(2f32.powi(-26)).validate(t),
            Err(E::InvalidEntry(1))
        ));
        entry(0.001).validate(t).unwrap();
        let mut m = GridMap3d::new(Vec3::ONE, t, GridCellPalette::new()).unwrap();
        m.insert_palette_entry(entry(0.001)).unwrap();
        let p = P::new(-3, 2, 7);
        put(&mut m, &[p], 1);
        let s = m.snapshot(p.chunk_coord()).unwrap();
        assert!(
            bake_render_chunk(&s, TerrainMeshingMode::CulledOnly, false)
                .unwrap()
                .mesh
                .is_some()
        );
        assert!(matches!(synthesize_chunk_collision(&s),Err(E::InvalidGeometry(q)) if q == p));
    }
}

#[test]
fn point_los_uses_oriented_envelopes_and_skips_open_followers() {
    for r in GridOrientation::all(GridTopology::Cube) {
        for (id, top) in [
            (1, 1.),
            (2, 0.4),
            (3, 0.375),
            (4, 0.5),
            (5, 1.),
            (6, 0.625),
            (7, 0.375),
        ] {
            let mut m = grid();
            let mut v = value(id);
            v.orientation = r;
            GridMap3dPatch::new()
                .set_cell(&m, P::default(), v)
                .unwrap()
                .apply(&mut m)
                .unwrap();
            let visible = |y| {
                let p = r.transform_unit_point(Vec3::new(0.625, y, 0.375));
                has_line_of_sight(&m, p, p).unwrap()
            };
            assert!(!visible(top - 0.0625), "{r:?} {id}");
            if id != 2 {
                assert!(visible(top), "{r:?} {id}");
            }
            if id == 5 {
                assert!(visible(0.5));
            }
            if top < 1. {
                assert!(visible(top + 0.0625));
            }
        }
    }
    let mut m = grid();
    GridMap3dPatch::new()
        .place_piece(&m, P::default(), value(8), Reject)
        .unwrap()
        .apply(&mut m)
        .unwrap();
    let p = Vec3::new(1.5, 0.5, 0.5);
    assert!(has_line_of_sight(&m, p, p).unwrap());
    for t in [GridTopology::HexPointyPrism, GridTopology::HexFlatPrism] {
        for r in GridOrientation::all(t) {
            let mut m = GridMap3d::new(Vec3::ONE, t, hex_palette(t)).unwrap();
            let mut v = value(4);
            v.orientation = r;
            GridMap3dPatch::new()
                .set_cell(&m, P::default(), v)
                .unwrap()
                .apply(&mut m)
                .unwrap();
            let up = r.rotate_hex_face(t, HexFace::PosY) == Some(HexFace::PosY);
            for (y, visible) in [(0.25, false), (0.5, true), (0.875, true)] {
                let p = Vec3::Y * if up { y } else { 1. - y };
                assert_eq!(
                    has_line_of_sight(&m, p, p).unwrap(),
                    visible,
                    "{t:?} {r:?} {y}"
                );
            }
        }
    }
}

#[test]
fn halo_tokens_track_distant_owners_across_decode_streaming_and_undo() {
    let mut m = grid();
    let a = P::new(32, 0, 0);
    let f = P::new(31, 0, 0);
    let mut v = value(8);
    v.orientation = GridOrientation::IDENTITY.with_mirror_x(true);
    GridMap3dPatch::new()
        .place_piece(&m, a, v, Reject)
        .unwrap()
        .apply(&mut m)
        .unwrap();
    let mut m = GridMap3d::decode_postcard(&m.encode_postcard().unwrap()).unwrap();
    let c = C::default();
    let owner_edit = P::new(43, 0, 0);
    for i in 1..=3 {
        let before = m.publication_token(c).unwrap();
        put(&mut m, &[owner_edit], i);
        assert!(!m.is_token_current(&before));
        assert_eq!(m.chunk_revision(c), before.chunk_revision);
        let batch = m
            .unload_chunks(&[a.chunk_coord(), f.chunk_coord()])
            .unwrap();
        assert_eq!(m.piece_spans().pins(f.chunk_coord()), 0);
        m.reload_chunks(batch).unwrap();
        assert_eq!(m.piece_spans().pins(f.chunk_coord()), 1);
        let undo = GridMap3dPatch::new()
            .clear_cell(&m, f)
            .unwrap()
            .apply(&mut m)
            .unwrap()
            .inverse;
        let removed = m.publication_token(c).unwrap();
        put(&mut m, &[owner_edit], 4);
        assert!(m.is_token_current(&removed));
        undo.apply(&mut m).unwrap();
    }
}

#[test]
fn sparse_clear_admission_is_consistent_around_dense_budget() {
    let lo = P::default();
    for z in [255, 256] {
        let hi = P::new(127, 127, z);
        let mut m = grid();
        let mut clear = GridMap3dPatch::new();
        clear.clear_box(&m, lo, hi).unwrap();
        assert!(clear.read_set().is_empty());
        put(&mut m, &[hi], 1);
        assert!(matches!(clear.apply(&mut m), Err(E::Conflict(p)) if p == hi));
        assert!(matches!(
            GridMap3dPatch::new().fill_box(&m, lo, hi, value(1)),
            Err(E::EditBudgetExceeded)
        ));
        GridMap3dPatch::new()
            .paint_layer(&m, lo, hi, 4)
            .unwrap()
            .apply(&mut m)
            .unwrap();
        assert_eq!(m.cell(hi).unwrap().layer, 4);
        let mut clear = GridMap3dPatch::new();
        for _ in 0..64 {
            clear.clear_box(&m, lo, hi).unwrap();
        }
        let before = clear.read_set().clone();
        let extra = P::new(128, 127, z);
        assert!(matches!(
            clear.paint_layer(&m, lo, extra, 5),
            Err(E::EditBudgetExceeded)
        ));
        assert_eq!(&before, clear.read_set());
        put(&mut m, &[extra], 1);
        assert_eq!(clear.apply(&mut m).unwrap().changed_cells, 1);
        assert_eq!(m.cell(hi), None);
        assert_eq!(m.cell(extra), Some(value(1)));
    }
}

#[test]
fn compiled_faces_reject_hex_context_and_changed_target_kind() {
    let rules = RuleTileResolver {
        rules: vec![RuleTile {
            ruleset_id: 7,
            required: 0,
            forbidden: 0,
            target: pid(1),
            yaw: Yaw4::Rot90,
        }],
    };
    let compiled = rules.clone().compile_faces(grid().palette()).unwrap();
    for topology in LATTICES {
        let mut palette = GridCellPalette::for_topology(topology);
        let mut logical = GridPaletteEntry::new(pid(2), "logical", Solid);
        logical.visual = VisualRepr::AutoTileLogical {
            ruleset_id: 7,
            fallback_shape: Solid,
            faces: FaceMaterialSlots::all(GridMaterialSlotId(1)),
            uv_scale: 1.,
        };
        palette.insert(logical).unwrap();
        let mut target = GridPaletteEntry::new(pid(1), "target", Solid);
        if !topology.is_hex() {
            target.visual = VisualRepr::KitMesh {
                mesh: AssetProductRef::from_bytes([9; 32]).unwrap(),
                pivot_offset: Vec3::ZERO,
                visual_bounds_overshoot: Vec3::ZERO,
                double_sided: false,
            };
        }
        palette.insert(target).unwrap();
        let mut m = GridMap3d::new(Vec3::ONE, topology, palette).unwrap();
        put(&mut m, &[P::default()], 2);
        assert!(m.set_rules(rules.clone()).is_err());
        let ctx = m.resolver_context();
        let original = ctx.authored(P::default());
        assert_eq!(compiled.resolve_cell(&ctx, P::default()), original);
        let snapshot =
            ResolvedChunkSnapshot::capture_with_resolver(&m, C::default(), &compiled).unwrap();
        assert_eq!(snapshot.cell([0; 3]), Some(original));
    }
}

#[test]
fn unloaded_face_does_not_match_an_exposed_tile() {
    let mut m = GridMap3d::default();
    let mut logical = GridPaletteEntry::new(pid(2), "logical", Solid);
    logical.visual = VisualRepr::AutoTileLogical {
        ruleset_id: 7,
        fallback_shape: Solid,
        faces: FaceMaterialSlots::all(GridMaterialSlotId(1)),
        uv_scale: 1.,
    };
    m.insert_palette_entry(logical).unwrap();
    m.insert_palette_entry(GridPaletteEntry::new(pid(1), "exposed", Solid))
        .unwrap();
    m.set_rules(RuleTileResolver {
        rules: vec![RuleTile {
            ruleset_id: 7,
            required: 0,
            forbidden: 1 << PosX as u8,
            target: pid(1),
            yaw: Yaw4::Rot90,
        }],
    })
    .unwrap();
    let p = P::new(15, 0, 0);
    put(&mut m, &[p], 2);
    let resolved = |m: &GridMap3d| m.resolve_cell(p).anchor().unwrap().value.palette_id;
    assert_eq!(resolved(&m), pid(1));
    put(&mut m, &[P::new(16, 0, 0)], 1);
    m.unload_chunks(&[C::new(1, 0, 0)]).unwrap();
    assert_eq!(resolved(&m), pid(2));
}

#[test]
fn hex_snapshot_validates_orientation_even_for_a_cached_palette_entry() {
    struct CubeOnlySecondCell;
    impl GridResolver for CubeOnlySecondCell {
        fn resolve_cell(&self, _: &ResolverContext<'_>, coord: P) -> ResolvedCell {
            let mut value = value(1);
            if coord.x == 1 {
                value.orientation = GridOrientation::from_raw_cube(12).unwrap();
            }
            ResolvedCell::Occupied {
                anchor: ResolvedAnchor { coord, value },
                local: [0; 3],
            }
        }
    }
    let topology = GridTopology::HexPointyPrism;
    let mut map = GridMap3d::new(Vec3::ONE, topology, hex_palette(topology)).unwrap();
    let mut logical = GridPaletteEntry::new(pid(10), "logical", Solid);
    logical.visual = VisualRepr::AutoTileLogical {
        ruleset_id: 7,
        fallback_shape: Solid,
        faces: FaceMaterialSlots::all(GridMaterialSlotId(1)),
        uv_scale: 1.,
    };
    map.insert_palette_entry(logical).unwrap();
    put(&mut map, &[P::default(), P::new(1, 0, 0)], 10);
    assert!(matches!(
        ResolvedChunkSnapshot::capture_with_resolver(&map, C::default(), &CubeOnlySecondCell),
        Err(E::InvalidOrientation)
    ));
}

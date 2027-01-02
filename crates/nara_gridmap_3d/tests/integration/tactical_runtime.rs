use super::*;
use SurfaceHazardKind::*;
use nara_core::Vec2;
use std::f32::consts::FRAC_PI_2;

const TOPOLOGIES: [GridTopology; 3] = [
    GridTopology::Cube,
    GridTopology::HexPointyPrism,
    GridTopology::HexFlatPrism,
];
fn board(t: GridTopology) -> GridMap3d {
    if t.is_hex() {
        GridMap3d::new(Vec3::ONE, t, hex_palette(t)).unwrap()
    } else {
        grid()
    }
}
fn span(a: i32, b: i32, floor_substeps: i64) -> TacticalSpanId {
    TacticalSpanId {
        column: ColumnCoord { a, b },
        floor_substeps,
    }
}
fn floor(a: i32) -> TacticalSpanId {
    span(a, 0, 8)
}
fn ladder(id: u64, from: TacticalSpanId, to: TacticalSpanId) -> DynamicTacticalEdge {
    DynamicTacticalEdge {
        id: DynamicTacticalEdgeId(id),
        from,
        to,
        move_kind: TacticalMoveKind::Ladder,
        bidirectional: true,
    }
}
fn surface(kind: SurfaceHazardKind, remaining_turns: u32) -> SurfaceHazard {
    SurfaceHazard {
        kind,
        intensity: 3,
        remaining_turns,
    }
}

#[test]
fn chunk_halo_deduplicates_stacks_and_checks_extremes() {
    for t in TOPOLOGIES {
        let mut map = board(t);
        let mut g = TacticalGridGraph::build_from_map(&map, &Default::default());
        put(
            &mut map,
            &[P::new(-1, 0, 4), P::new(16, 0, -1), P::new(3, 23, 16)],
            1,
        );
        let report = g
            .sync_dirty_chunks(&map, [C::default(), C::new(0, 1, 0), C::default()])
            .unwrap();
        assert_eq!(report.requested_columns, if t.is_hex() { 322 } else { 324 });
        assert_eq!(
            g,
            TacticalGridGraph::build_from_map(&map, &Default::default())
        );
        for x in [i32::MAX, i32::MIN] {
            let p = P::new(x, 0, x);
            put(&mut map, &[p], 1);
            g.sync_dirty_chunks(&map, [p.chunk_coord()]).unwrap();
            assert!(g.span(span(x, x, 8)).is_some());
        }
        let prior = g.clone();
        assert!(matches!(
            g.sync_dirty_chunks(&map, [C::default(), C::new(i32::MAX, 0, 0)]),
            Err(E::CoordinateOverflow)
        ));
        assert_eq!(prior, g);
        assert_eq!(
            g.sync_dirty_chunks(&map, []).unwrap(),
            TacticalDirtySyncReport::default()
        );
    }
}

#[test]
fn chunk_patch_sequence_matches_clean_rebuild_with_jump_dependencies() {
    for t in TOPOLOGIES {
        let mut map = board(t);
        let rules = TacticalRules {
            max_jump_gap: 2,
            diagonals: true,
            ..Default::default()
        };
        let mut g = TacticalGridGraph::build_from_map(&map, &rules);
        for x in [
            -17, -16, -15, -12, -14, -1, 0, 1, 14, 16, 15, 17, -16, -14, 16, 15, 0,
        ] {
            let p = P::new(x, 0, 0);
            let mut patch = GridMap3dPatch::new();
            if map.cell(p).is_none() {
                patch.set_cell(&map, p, value(1)).unwrap();
            } else {
                patch.clear_cell(&map, p).unwrap();
            }
            let receipt = patch.apply(&mut map).unwrap();
            g.sync_dirty_chunks(&map, receipt.dirty_chunks.into_keys())
                .unwrap();
            assert_eq!(g, TacticalGridGraph::build_from_map(&map, &rules));
        }
    }
}

#[test]
fn shortcuts_are_budget_optimal_and_directional_without_terrain_changes() {
    for t in TOPOLOGIES {
        let mut map = board(t);
        put(
            &mut map,
            &[P::default(), P::new(-1, 0, 0), P::new(100, 0, 0)],
            1,
        );
        let terrain = map.chunk_tactical_digest(C::default());
        let mut g = TacticalGridGraph::build_from_map(&map, &Default::default());
        let mut link = ladder(9, floor(-1), floor(100));
        link.bidirectional = false;
        assert!(g.add_dynamic_edge(ladder(2, floor(2), floor(100))).is_err());
        assert!(g.add_dynamic_edge(ladder(2, floor(0), floor(0))).is_err());
        g.add_dynamic_edge(link).unwrap();
        assert!(g.add_dynamic_edge(link).is_err());
        let mut scratch = TacticalSearchScratch::default();
        let filter = g.default_filter(8);
        let path = g
            .find_path(floor(0), floor(100), Some(24), &filter, &mut scratch)
            .unwrap();
        assert_eq!(path.total_cost, 24);
        assert_eq!(path.steps[1].move_kind, TacticalMoveKind::Ladder);
        assert_eq!(
            g.reachable_spans(floor(0), 24, &filter, &mut scratch)
                .reconstruct_path(floor(100)),
            Some(path)
        );
        assert!(
            g.find_path(floor(100), floor(0), None, &filter, &mut scratch)
                .is_none()
        );
        assert!(
            g.find_path(floor(0), floor(100), Some(23), &filter, &mut scratch)
                .is_none()
        );
        assert_eq!(g.remove_dynamic_edge(link.id), Some(link));
        assert_eq!(g.edges_from(floor(-1)).count(), 1);
        assert_eq!(map.chunk_tactical_digest(C::default()), terrain);
    }
}

#[test]
fn dynamic_restore_and_pruning_are_atomic_and_canonical() {
    let mut map = grid();
    put(
        &mut map,
        &[P::default(), P::new(0, 3, 0), P::new(20, 0, 0)],
        1,
    );
    let top = span(0, 0, 32);
    let rules = TacticalRules::default();
    let mut g = TacticalGridGraph::build_from_map(&map, &rules);
    let mut other = g.clone();
    let links = [
        ladder(10, top, floor(0)),
        ladder(4, floor(20), top),
        ladder(8, floor(20), floor(0)),
    ];
    for link in links {
        g.add_dynamic_edge(link).unwrap();
    }
    for link in links.into_iter().rev() {
        other.add_dynamic_edge(link).unwrap();
    }
    assert_eq!(g.dynamic_edge_digest(), other.dynamic_edge_digest());
    assert_eq!(g.dynamic_edge_snapshot(), other.dynamic_edge_snapshot());
    assert_eq!(
        g.edges_from(top).map(|e| e.target).collect::<Vec<_>>(),
        [floor(20), floor(0)]
    );
    let saved = g.dynamic_edge_snapshot();
    other.clear_dynamic_edges();
    assert_ne!(g.dynamic_edge_digest(), other.dynamic_edge_digest());
    other.restore_dynamic_edges(&saved).unwrap();
    assert_eq!(other, g);
    assert!(
        other
            .restore_dynamic_edges(&DynamicTacticalEdgeSnapshot(vec![links[0], links[0]]))
            .is_err()
    );
    assert_eq!(other, g);
    let mut budget = TacticalBuildBudget {
        edges: 1,
        ..Default::default()
    };
    assert!(matches!(
        g.try_update_dirty_columns(&map, &[top.column], &rules, &mut budget),
        Err(E::EditBudgetExceeded)
    ));
    assert_eq!(other, g);
    let receipt = GridMap3dPatch::new()
        .clear_cell(&map, P::new(0, 3, 0))
        .unwrap()
        .apply(&mut map)
        .unwrap();
    let report = g
        .sync_dirty_chunks(&map, receipt.dirty_chunks.into_keys())
        .unwrap();
    assert_eq!(report.pruned_dynamic_edges, [links[1].id, links[0].id]);
    assert_eq!(g.dynamic_edges().len(), 1);
    assert!(g.restore_dynamic_edges(&saved).is_err());
    assert_eq!(g.edges_from(floor(20)).next().unwrap().target, floor(0));
    put(&mut map, &[P::new(0, 1, 0)], 1);
    assert_eq!(
        g.update_dirty_columns(&map, &[floor(0).column], &rules)
            .pruned_dynamic_edges,
        [links[2].id]
    );
    assert!(g.dynamic_edges().is_empty());
}

#[cfg(feature = "serde")]
#[test]
fn snapshot_survives_postcard_replay() {
    use nara_reflect::runtime_wire::{decode_postcard_prefix, encode_postcard};
    let mut map = grid();
    put(&mut map, &[P::default(), P::new(0, 2, 0)], 1);
    let mut g = TacticalGridGraph::build_from_map(&map, &Default::default());
    g.add_dynamic_edge(ladder(1, floor(0), span(0, 0, 24)))
        .unwrap();
    let digest = g.dynamic_edge_digest();
    let bytes = encode_postcard(&g.dynamic_edge_snapshot()).unwrap();
    let (snapshot, tail) = decode_postcard_prefix(&bytes).unwrap();
    assert!(tail.is_empty());
    g.clear_dynamic_edges();
    g.restore_dynamic_edges(&snapshot).unwrap();
    assert_eq!(digest, g.dynamic_edge_digest());
}

#[test]
fn cursor_snaps_camera_axes_to_both_hex_orientations_and_square() {
    for t in TOPOLOGIES {
        let mut map = board(t);
        let dirs: &[[i32; 2]] = if t.is_hex() {
            &[[1, 0], [1, -1], [0, -1], [-1, 0], [-1, 1], [0, 1]]
        } else {
            &[[1, 0], [0, -1], [-1, 0], [0, 1]]
        };
        put(&mut map, &[P::default()], 1);
        for &[x, z] in dirs {
            put(&mut map, &[P::new(x, 0, z)], 1);
        }
        let graph = TacticalGridGraph::build_from_map(&map, &Default::default());
        for &[x, z] in dirs {
            let mut cursor = TacticalCursor::new(&graph, floor(0)).unwrap();
            let [dx, _, dz] = t.local_origin(P::new(x, 0, z), Vec3::ONE).unwrap();
            let input = MoveInput {
                right: 1,
                forward: 0,
            };
            assert_eq!(cursor.move_input(input, f32::NAN), None);
            assert_eq!(cursor.move_input(MoveInput::default(), 0.), None);
            assert_eq!(
                cursor.move_input(input, (-dz).atan2(dx) as f32),
                Some(span(x, z, 8))
            );
        }
    }
}

#[test]
fn cursor_prefers_step_then_cliff_and_switches_only_walkable_stories() {
    let mut map = grid();
    put(
        &mut map,
        &[
            P::default(),
            P::new(-1, 0, 0),
            P::new(-1, 2, 0),
            P::new(-1, 3, 0),
            P::new(-3, 7, 0),
        ],
        1,
    );
    let graph = TacticalGridGraph::build_from_map(
        &map,
        &TacticalRules {
            max_jump_gap: 1,
            ..Default::default()
        },
    );
    let mut cursor = TacticalCursor::new(&graph, floor(0)).unwrap();
    let input = MoveInput {
        right: 0,
        forward: 1,
    };
    assert_eq!(cursor.move_input(input, FRAC_PI_2), Some(floor(-1)));
    assert_eq!(cursor.step_floor(1), Some(span(-1, 0, 32)));
    assert_eq!(cursor.step_floor(i32::MIN), None);
    assert_eq!(cursor.step_floor(-1), Some(floor(-1)));
    assert_eq!(cursor.move_input(input, FRAC_PI_2), Some(span(-3, 0, 64)));
    assert_eq!(cursor.move_input(input, FRAC_PI_2), None);
    assert_eq!(cursor.current(), span(-3, 0, 64));
}

#[test]
fn oil_ignites_upwind_and_embers_advance_only_one_step() {
    for t in TOPOLOGIES {
        let mut map = board(t);
        for x in -2..=2 {
            put(&mut map, &[P::new(x, 0, 0)], 1);
        }
        put(&mut map, &[P::new(0, 3, 0)], 1);
        let mut graph = TacticalGridGraph::build_from_map(&map, &Default::default());
        graph
            .add_dynamic_edge(ladder(1, floor(0), span(0, 0, 32)))
            .unwrap();
        let rules = HazardPropagationRules::default();
        let mut field = SurfaceHazardField::default();
        field.apply(floor(0), surface(Fire, 1), &rules);
        field.apply(floor(-1), surface(Oil, 1), &rules);
        field.apply(span(0, 0, 32), surface(Oil, 3), &rules);
        let mut replay = field.clone();
        let delta = field.step_propagation(&graph, Vec2::X, &rules);
        assert_eq!(delta, replay.step_propagation(&graph, Vec2::X, &rules));
        assert_eq!(delta.changes.len(), 4);
        assert_eq!(field.get(floor(0)).unwrap().kind, Scorched);
        assert!(delta.intents.contains(&HazardIntent::ScorchDecal(floor(0))));
        assert_eq!(field.get(floor(-1)), Some(surface(Fire, 3)));
        assert_eq!(field.get(floor(1)).unwrap().intensity, 2);
        assert_eq!(field.get(floor(2)), None);
        assert_eq!(field.get(span(0, 0, 32)), Some(surface(Oil, 2)));
        assert!(delta.changes.windows(2).all(|w| w[0].span < w[1].span));
    }
}

#[test]
fn water_wins_over_ignition_and_effects_expire_or_unload() {
    let mut map = grid();
    put(
        &mut map,
        &[P::default(), P::new(1, 0, 0), P::new(-1, 0, 0)],
        1,
    );
    let graph = TacticalGridGraph::build_from_map(&map, &Default::default());
    let rules = HazardPropagationRules::default();
    let mut field = SurfaceHazardField::default();
    for (x, kind) in [(-1, Water), (0, Fire), (1, Oil), (20, Ice)] {
        field.apply(floor(x), surface(kind, 2), &rules);
    }
    let delta = field.step_propagation(&graph, Vec2::X, &rules);
    assert_eq!(delta.intents, [HazardIntent::Particles(floor(0), Smoke)]);
    assert_eq!(field.get(floor(20)), None);
    assert_eq!(field.get(floor(1)), Some(surface(Oil, 1)));
    for _ in 0..2 {
        field.step_propagation(&graph, Vec2::ZERO, &rules);
    }
    assert_eq!(field.iter().count(), 0);
    for (a, b) in [(Water, Fire), (Fire, Water)] {
        field.apply(floor(0), surface(a, 2), &rules);
        field.apply(floor(0), surface(b, 2), &rules);
        assert_eq!(field.get(floor(0)), Some(surface(Smoke, 2)));
        field.clear(floor(0));
    }
}

#[test]
fn preview_uses_real_path_and_directed_destination_cover() {
    let mut map = grid();
    put(
        &mut map,
        &[
            P::default(),
            P::new(1, 0, 0),
            P::new(2, 1, 0),
            P::new(3, 2, 0),
            P::new(4, 1, 0),
        ],
        1,
    );
    let graph = TacticalGridGraph::build_from_map(&map, &Default::default());
    let goal = span(2, 0, 16);
    let mut field = SurfaceHazardField::default();
    field.apply(floor(1), surface(Ice, 2), &Default::default());
    let zones = [
        TacticalThreatZone {
            source: span(4, 0, 16),
            spans: [floor(1), goal].into(),
        },
        TacticalThreatZone {
            source: floor(0),
            spans: [floor(0)].into(),
        },
    ];
    let preview = TacticalMovePreview::compute(
        &graph,
        floor(0),
        goal,
        &graph.default_filter(8),
        &mut Default::default(),
        &field,
        &zones,
    )
    .unwrap();
    assert_eq!(preview.elevation_delta_substeps, 8);
    assert_eq!(preview.path.total_cost, 24);
    assert_eq!(preview.hazards, [(floor(1), surface(Ice, 2))]);
    assert_eq!(preview.destination_cover, GridCoverClass::Full);
    assert_eq!(preview.threats[0].first_entry, Some(floor(1)));
    assert!(!preview.threats[0].flanks_source);
    assert!(preview.threats[1].flanks_source);
    assert_eq!(preview.threats[1].first_entry, None);
    assert!(
        TacticalMovePreview::compute(
            &graph,
            floor(0),
            floor(50),
            &graph.default_filter(8),
            &mut Default::default(),
            &field,
            &zones
        )
        .is_none()
    );
}

#[test]
fn undo_is_bounded_and_validates_token_and_payload_before_pop() {
    use std::{cell::Cell, rc::Rc};
    let digest = |s: &Rc<Cell<u8>>| [s.get(); 32];
    let mut stack = TacticalUndoStack::new(2, digest);
    stack.checkpoint(Rc::new(Cell::new(1)));
    let second = stack.checkpoint(Rc::new(Cell::new(2)));
    let state = Rc::new(Cell::new(3));
    let third = stack.checkpoint(state.clone());
    assert_eq!(stack.undo(second), Err(TacticalUndoError::DigestMismatch));
    state.set(7);
    assert_eq!(stack.undo(third), Err(TacticalUndoError::DigestMismatch));
    assert_eq!(stack.len(), 2);
    state.set(3);
    assert_eq!(stack.undo(third).unwrap().get(), 3);
    assert_eq!(stack.latest_digest(), Some(second));
    assert_eq!(stack.undo(second).unwrap().get(), 2);
    assert_eq!(stack.undo(second), Err(TacticalUndoError::Empty));
    let mut disabled = TacticalUndoStack::new(0, digest);
    disabled.checkpoint(state);
    assert!(disabled.is_empty());
}

#[test]
fn cursor_chooses_resident_half_of_hex_tie_without_turning_sideways() {
    let mut map = board(GridTopology::HexPointyPrism);
    put(&mut map, &[P::default(), P::new(0, 0, -1)], 1);
    let graph = TacticalGridGraph::build_from_map(&map, &Default::default());
    let mut cursor = TacticalCursor::new(&graph, floor(0)).unwrap();
    let forward = MoveInput {
        right: 0,
        forward: 1,
    };
    assert_eq!(cursor.move_input(forward, 0.), Some(span(0, -1, 8)));
    assert_eq!(cursor.move_input(forward, 0.), None);
}

#[test]
fn bidirectional_jump_reverses_elevation_and_rejects_unrepresentable_inverse() {
    let mut map = grid();
    put(&mut map, &[P::default(), P::new(2, 1, 0)], 1);
    let mut graph = TacticalGridGraph::build_from_map(&map, &Default::default());
    let upper = span(2, 0, 16);
    let mut link = ladder(9, floor(0), upper);
    link.move_kind = TacticalMoveKind::JumpGap {
        horizontal: 1,
        dy_substeps: i32::MIN,
    };
    assert!(graph.add_dynamic_edge(link).is_err());
    assert_eq!(graph.edges_from(floor(0)).count(), 0);
    link.move_kind = TacticalMoveKind::JumpGap {
        horizontal: 1,
        dy_substeps: 8,
    };
    graph.add_dynamic_edge(link).unwrap();
    let reverse = graph.edges_from(upper).next().unwrap();
    assert_eq!(
        reverse.move_kind,
        TacticalMoveKind::JumpGap {
            horizontal: 1,
            dy_substeps: -8
        }
    );
    assert_eq!(reverse.direction, 2);
    assert_eq!(graph.cost(reverse), 24);
    graph.remove_dynamic_edge(link.id).unwrap();
    assert_eq!(graph.edges_from(upper).count(), 0);
}

#[test]
fn rewind_then_replay_produces_identical_links_and_surface_delta() {
    let mut map = grid();
    put(
        &mut map,
        &[P::default(), P::new(1, 0, 0), P::new(0, 3, 0)],
        1,
    );
    let graph = TacticalGridGraph::build_from_map(&map, &Default::default());
    let rules = HazardPropagationRules::default();
    let mut fire = SurfaceHazardField::default();
    fire.apply(floor(0), surface(Fire, 1), &rules);
    let mut stack = TacticalUndoStack::new(2, |state: &(TacticalGridGraph, SurfaceHazardField)| {
        let mut hash = blake3::Hasher::new();
        hash.update(&state.0.dynamic_edge_digest());
        for (id, cell) in state.1.iter() {
            hash.update(&id.column.a.to_le_bytes());
            hash.update(&id.column.b.to_le_bytes());
            hash.update(&id.floor_substeps.to_le_bytes());
            hash.update(&[cell.kind as u8, cell.intensity]);
            hash.update(&cell.remaining_turns.to_le_bytes());
        }
        *hash.finalize().as_bytes()
    });
    let saved = stack.checkpoint((graph.clone(), fire.clone()));
    let play = |(mut g, mut field): (TacticalGridGraph, SurfaceHazardField)| {
        g.add_dynamic_edge(ladder(42, floor(0), span(0, 0, 32)))
            .unwrap();
        let delta = field.step_propagation(&g, Vec2::X, &rules);
        (g, field, delta)
    };
    let expected = play((graph, fire));
    assert_eq!(play(stack.undo(saved).unwrap()), expected);
}

#[test]
fn empty_dirty_input_rebuilds_changed_topology_and_cell_size() {
    let mut map = grid();
    put(&mut map, &[P::default(), P::new(1, 0, 0)], 1);
    let mut graph = TacticalGridGraph::build_from_map(&map, &Default::default());
    let link = ladder(5, floor(0), floor(1));
    graph.add_dynamic_edge(link).unwrap();
    let mut hex = board(GridTopology::HexFlatPrism);
    put(&mut hex, &[P::default()], 1);
    let report = graph.sync_dirty_chunks(&hex, []).unwrap();
    assert_eq!(report.pruned_dynamic_edges, [link.id]);
    assert_eq!(
        graph,
        TacticalGridGraph::build_from_map(&hex, &Default::default())
    );
    let mut scaled = GridMap3d::new(
        Vec3::new(2., 1.6, 1.),
        hex.topology(),
        hex_palette(hex.topology()),
    )
    .unwrap();
    put(&mut scaled, &[P::new(1, 0, 0)], 1);
    graph.sync_dirty_chunks(&scaled, []).unwrap();
    assert_eq!(
        graph,
        TacticalGridGraph::build_from_map(&scaled, &Default::default())
    );
}

#[test]
fn smoke_strength_is_commutative_for_unequal_fire_and_water() {
    let rules = HazardPropagationRules::default();
    for strong in [Fire, Water] {
        let weak = if strong == Fire { Water } else { Fire };
        let a = SurfaceHazard {
            intensity: 9,
            ..surface(strong, 2)
        };
        let b = surface(weak, 4);
        for [first, second] in [[a, b], [b, a]] {
            let mut field = SurfaceHazardField::default();
            field.apply(floor(0), first, &rules);
            let delta = field.apply(floor(0), second, &rules);
            let expected = SurfaceHazard {
                kind: Smoke,
                intensity: 9,
                remaining_turns: rules.smoke_turns,
            };
            assert_eq!(field.get(floor(0)), Some(expected));
            assert_eq!(delta.changes[0].after, Some(expected));
            assert_eq!(delta.intents, [HazardIntent::Particles(floor(0), Smoke)]);
        }
    }
}

#[test]
fn water_descends_one_way_drop_before_fire_can_ignite_oil() {
    for t in TOPOLOGIES {
        let mut map = board(t);
        put(
            &mut map,
            &[P::default(), P::new(1, 1, 0), P::new(-1, 0, 0)],
            1,
        );
        let graph = TacticalGridGraph::build_from_map(
            &map,
            &TacticalRules {
                max_step_up: 0,
                ..Default::default()
            },
        );
        let upper = span(1, 0, 16);
        assert!(!graph.neighbors(floor(0)).iter().any(|e| e.target == upper));
        assert!(
            graph
                .neighbors(upper)
                .iter()
                .any(|e| e.target == floor(0) && e.move_kind == TacticalMoveKind::DropDown(8))
        );
        let rules = HazardPropagationRules::default();
        let mut field = SurfaceHazardField::default();
        field.apply(floor(0), surface(Fire, 1), &rules);
        field.apply(floor(-1), surface(Oil, 2), &rules);
        field.apply(
            upper,
            SurfaceHazard {
                intensity: 7,
                ..surface(Water, 1)
            },
            &rules,
        );
        let mut dry = field.clone();
        dry.step_propagation(
            &graph,
            Vec2::ZERO,
            &HazardPropagationRules {
                max_height_difference: 7,
                ..rules
            },
        );
        assert_eq!(dry.get(floor(0)).unwrap().kind, Scorched);
        let delta = field.step_propagation(&graph, Vec2::ZERO, &rules);
        assert_eq!(
            field.get(floor(0)),
            Some(SurfaceHazard {
                intensity: 7,
                ..surface(Smoke, rules.smoke_turns)
            })
        );
        assert_eq!(field.get(floor(-1)), Some(surface(Oil, 1)));
        assert_eq!(field.get(upper), None);
        assert_eq!(delta.intents, [HazardIntent::Particles(floor(0), Smoke)]);
    }
}

#[test]
fn preview_budget_is_inclusive_and_prunes_over_budget_search() {
    let mut map = grid();
    put(
        &mut map,
        &[P::default(), P::new(1, 0, 0), P::new(2, 0, 0)],
        1,
    );
    let graph = TacticalGridGraph::build_from_map(&map, &Default::default());
    let mut scratch = TacticalSearchScratch::default();
    let mut preview = |goal, limit| {
        TacticalMovePreview::compute_within(
            &graph,
            (floor(0), goal),
            limit,
            &graph.default_filter(8),
            &mut scratch,
            &SurfaceHazardField::default(),
            &[],
        )
    };
    assert!(preview(floor(2), Some(15)).is_none());
    assert_eq!(preview(floor(2), Some(16)).unwrap().path.total_cost, 16);
    assert_eq!(preview(floor(2), None), preview(floor(2), Some(16)));
    assert_eq!(preview(floor(0), Some(0)).unwrap().path.total_cost, 0);
}

fn threat_at(
    graph: &TacticalGridGraph,
    goal: TacticalSpanId,
    source: TacticalSpanId,
) -> TacticalThreatPreview {
    let zone = TacticalThreatZone {
        source,
        spans: [goal].into(),
    };
    let preview = TacticalMovePreview::compute(
        graph,
        goal,
        goal,
        &graph.default_filter(8),
        &mut Default::default(),
        &Default::default(),
        &[zone],
    )
    .unwrap();
    assert_eq!(
        preview.destination_cover,
        preview.threats[0].destination_cover
    );
    preview.threats.into_iter().next().unwrap()
}

#[test]
fn rotated_square_and_hex_bisectors_use_strongest_cover_at_both_ends() {
    for t in TOPOLOGIES {
        let dirs: &[[i32; 2]] = if t.is_hex() {
            &[[1, 0], [1, -1], [0, -1], [-1, 0], [-1, 1], [0, 1]]
        } else {
            &[[1, 0], [0, -1], [-1, 0], [0, 1]]
        };
        for i in 0..dirs.len() {
            let [a, b] = dirs[i];
            let [c, d] = dirs[(i + 1) % dirs.len()];
            let (x, z) = (2 * (a + c), 2 * (b + d));
            let (goal, source) = (floor(0), span(x, z, 8));
            let mut map = board(t);
            put(&mut map, &[P::default(), P::new(x, 0, z)], 1);
            // Half-height slabs grant cover below eye level, isolating cover
            // selection from the LOS query on either side of the bisector.
            put(&mut map, &[P::new(a, 1, b)], 2);
            let graph = TacticalGridGraph::build_from_map(&map, &Default::default());
            let exposed = threat_at(&graph, goal, source);
            assert_eq!(exposed.destination_cover, GridCoverClass::Half);
            assert!(exposed.flanks_source);
            put(&mut map, &[P::new(x - c, 1, z - d)], 2);
            let graph = TacticalGridGraph::build_from_map(&map, &Default::default());
            assert!(graph.line_of_sight(goal, source, 7, None));
            let protected = threat_at(&graph, goal, source);
            assert_eq!(protected.destination_cover, GridCoverClass::Half);
            assert!(!protected.flanks_source);
            assert_eq!(
                threat_at(&graph, source, goal).destination_cover,
                GridCoverClass::Half
            );
        }
    }
}

#[test]
fn preview_does_not_count_a_corner_peek_as_a_direct_flank() {
    let mut map = grid();
    put(
        &mut map,
        &[
            P::default(),
            P::new(0, 0, -1),
            P::new(1, 1, 0),
            P::new(3, 0, 0),
        ],
        1,
    );
    let graph = TacticalGridGraph::build_from_map(&map, &Default::default());
    let (goal, source) = (floor(0), floor(3));
    assert!(!graph.line_of_sight(goal, source, 7, None));
    assert!(graph.line_of_sight(goal, source, 7, Some(0)));
    assert_eq!(graph.directional_cover(source, 2).0, GridCoverClass::None);
    assert!(!threat_at(&graph, goal, source).flanks_source);
    assert!(threat_at(&graph, span(0, -1, 8), source).flanks_source);
}

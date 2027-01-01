use super::*;
use nara_core::Ray3d;
use std::collections::BTreeSet;

fn span_id(a: i32, b: i32, floor_substeps: i64) -> TacticalSpanId {
    TacticalSpanId {
        column: ColumnCoord { a, b },
        floor_substeps,
    }
}

#[test]
fn multi_floor_cube_reachability_and_astar_agree() {
    let mut map = grid();
    // Ground floor y = 0 along x = 0..=4, z = 0 (floor_substeps = 8)
    for x in 0..=4 {
        put(&mut map, &[P::new(x, 0, 0)], 1);
    }
    // Stairs at (1, 1, 0) leading up to overpass bridge deck at (2..=3, 2, 0)
    // BridgeDeck thickness 0.125 at y = 2 hangs at cell top -> floor_substeps = 24,
    // leaving 15 substeps of headroom above ground floor (floor_substeps = 8)!
    put(&mut map, &[P::new(1, 1, 0)], 1); // step up to floor 16
    put(&mut map, &[P::new(2, 2, 0), P::new(3, 2, 0)], 5); // bridge deck at y=2 (floor 24)
    // Connect bridge back down via (4, 1, 0)
    put(&mut map, &[P::new(4, 1, 0)], 1); // floor 16

    let rules = TacticalRules {
        clearance_substeps: 8,
        max_step_up: 8,
        max_drop_down: 8,
        max_jump_gap: 0,
        diagonals: false,
    };
    let graph = TacticalGridGraph::build_from_map(&map, &rules);
    let filter = graph.default_filter(8);
    let mut scratch = TacticalSearchScratch::new();

    let start = span_id(0, 0, 8);
    let upper_bridge = span_id(3, 0, 24); // column (3, 0), upper floor 24
    let under_bridge = span_id(3, 0, 8); // column (3, 0), ground floor 8
    assert!(graph.span(upper_bridge).is_some());
    assert!(graph.span(under_bridge).is_some());

    let field = graph.reachable_spans(start, 64, &filter, &mut scratch);
    let p_upper_dijkstra = field.reconstruct_path(upper_bridge).unwrap();
    let p_upper_astar = graph
        .find_path(start, upper_bridge, Some(64), &filter, &mut scratch)
        .unwrap();
    assert_eq!(p_upper_dijkstra, p_upper_astar);
    assert_eq!(p_upper_astar.steps.last().unwrap().span, upper_bridge);
    assert!(
        p_upper_astar
            .steps
            .iter()
            .any(|s| matches!(s.move_kind, TacticalMoveKind::StepUp(_)))
    );

    // Underpass stays distinct from overpass on the exact same (3, 0) column!
    // Block direct ground path through (1, 0) since (1, 1) is solid -> must walk over bridge and drop down?
    // Wait: (1, 0) has solid at y=1, so ground floor at (1, 0) is covered! Thus under_bridge (3, 0, 8)
    // is reached only by going OVER the bridge to (4, 1, 0) -> wait (4, 0) has solid at y=1 too!
    assert!(!field.is_stoppable(under_bridge));
    assert!(
        graph
            .find_path(start, under_bridge, None, &filter, &mut scratch)
            .is_none()
    );
    // Start == goal returns a zero-cost empty path.
    let self_path = graph
        .find_path(start, start, Some(0), &filter, &mut scratch)
        .unwrap();
    assert_eq!(self_path.total_cost, 0);
    assert!(self_path.steps.is_empty());

    // 8-dir diagonal Cube + JumpGap: A* with octile heuristic must match Dijkstra exactly!
    let mut diag_map = grid();
    for x in 0..=4 {
        for z in 0..=4 {
            if !(x == 2 && (1..=3).contains(&z)) {
                put(&mut diag_map, &[P::new(x, 0, z)], 1);
            }
        }
    }
    let diag_rules = TacticalRules {
        diagonals: true,
        max_jump_gap: 1,
        ..TacticalRules::default()
    };
    let diag_graph = TacticalGridGraph::build_from_map(&diag_map, &diag_rules);
    let diag_filter = diag_graph.default_filter(8);
    let diag_start = span_id(0, 2, 8);
    let diag_goal = span_id(4, 2, 8);
    let diag_field = diag_graph.reachable_spans(diag_start, 200, &diag_filter, &mut scratch);
    let diag_dijkstra = diag_field.reconstruct_path(diag_goal).unwrap();
    let diag_astar = diag_graph
        .find_path(diag_start, diag_goal, None, &diag_filter, &mut scratch)
        .unwrap();
    assert_eq!(diag_astar.total_cost, diag_dijkstra.total_cost);
    assert_eq!(diag_astar.steps.last().unwrap().span, diag_goal);
    assert_eq!(
        diag_graph
            .find_path(diag_start, diag_goal, None, &diag_filter, &mut scratch)
            .unwrap(),
        diag_astar
    );
}

#[test]
fn pass_only_stop_on_enter_and_dual_cost_optimality() {
    let mut map = grid();
    // 3x2 flat corridor:
    // (0,0) - (1,0) - (2,0) - (3,0)
    //   |       |       |
    // (0,1) - (1,1) - (2,1)
    for (x, z) in [(0, 0), (1, 0), (2, 0), (3, 0), (0, 1), (1, 1), (2, 1)] {
        put(&mut map, &[P::new(x, 0, z)], 1);
    }
    let graph = TacticalGridGraph::build_from_map(&map, &TacticalRules::default());
    let start = span_id(0, 0, 8);
    let ally = span_id(1, 0, 8);
    let zoc = span_id(2, 0, 8);
    let behind_zoc = span_id(3, 0, 8);
    let detour_a = span_id(0, 1, 8);
    let detour_b = span_id(1, 1, 8);
    let detour_c = span_id(2, 1, 8);

    struct CustomFilter {
        ally: TacticalSpanId,
        zoc: TacticalSpanId,
        detour_c: TacticalSpanId,
    }
    impl TacticalTraversalFilter for CustomFilter {
        fn evaluate(&self, from: TacticalSpanId, edge: &TacticalEdge) -> TacticalStepPolicy {
            if edge.target == self.ally {
                // Ally-occupied: can pass through, cannot stop here.
                return TacticalStepPolicy::PassOnly { cost: 5 };
            }
            if edge.target == self.zoc && from == self.ally {
                // Entering ZOC directly from ally tile triggers StopOnEnter (cheap cost 2).
                return TacticalStepPolicy::StopOnEnter { cost: 2 };
            }
            if edge.target == self.zoc && from == self.detour_c {
                // Entering ZOC from flank is passable (higher cost 6).
                return TacticalStepPolicy::PassAndStop { cost: 6 };
            }
            TacticalStepPolicy::PassAndStop { cost: 5 }
        }
    }

    let filter = CustomFilter {
        ally,
        zoc,
        detour_c,
    };
    let mut scratch = TacticalSearchScratch::new();
    let field = graph.reachable_spans(start, 100, &filter, &mut scratch);

    // Ally tile is traversable but NOT stoppable!
    assert!(!field.is_stoppable(ally));
    assert_eq!(field.traversal_cost(ally), Some(5));
    assert!(field.reconstruct_path(ally).is_none());
    assert!(
        graph
            .find_path(start, ally, None, &filter, &mut scratch)
            .is_none()
    );

    // Stopping on ZOC takes the cheaper direct StopOnEnter route: start -> ally (5) -> zoc (7).
    let to_zoc = field.reconstruct_path(zoc).unwrap();
    assert_eq!(to_zoc.total_cost, 7);
    assert_eq!(
        to_zoc.steps.iter().map(|s| s.span).collect::<Vec<_>>(),
        vec![ally, zoc]
    );
    assert_eq!(
        graph
            .find_path(start, zoc, None, &filter, &mut scratch)
            .unwrap(),
        to_zoc
    );

    // Reaching `behind_zoc` CANNOT stitch through the cheap StopOnEnter entry into `zoc`;
    // it MUST route around the flank: start -> (0,1) -> (1,1) -> (2,1) -> zoc -> (3,0)!
    let to_behind = field.reconstruct_path(behind_zoc).unwrap();
    assert_eq!(
        to_behind.steps.iter().map(|s| s.span).collect::<Vec<_>>(),
        vec![detour_a, detour_b, detour_c, zoc, behind_zoc]
    );
    assert_eq!(to_behind.total_cost, 5 + 5 + 5 + 6 + 5);
    assert_eq!(
        graph
            .find_path(start, behind_zoc, None, &filter, &mut scratch)
            .unwrap(),
        to_behind
    );
}

#[test]
fn zero_cost_cycle_terminates_and_hex_astar_matches_dijkstra() {
    let mut hex_map = GridMap3d::new(
        Vec3::ONE,
        GridTopology::HexPointyPrism,
        hex_palette(GridTopology::HexPointyPrism),
    )
    .unwrap();
    for q in -2i32..=2 {
        for r in -2i32..=2 {
            if (q + r).abs() <= 2 {
                put(&mut hex_map, &[P::new(q, 0, r)], 1);
            }
        }
    }
    // Raise a central obstacle wall blocking direct line through (0, 0)
    put(&mut hex_map, &[P::new(0, 1, 0), P::new(0, 2, 0)], 1);

    let graph = TacticalGridGraph::build_from_map(&hex_map, &TacticalRules::default());
    let mut scratch = TacticalSearchScratch::new();
    let start = span_id(-2, 0, 8);
    let goal = span_id(2, 0, 8);

    // 1. Default admissible Hex A* must match Dijkstra exactly
    let default_filter = graph.default_filter(8);
    let field = graph.reachable_spans(start, 200, &default_filter, &mut scratch);
    let astar = graph
        .find_path(start, goal, None, &default_filter, &mut scratch)
        .unwrap();
    let dijkstra = field.reconstruct_path(goal).unwrap();
    assert_eq!(astar.total_cost, dijkstra.total_cost);
    assert_eq!(astar.steps.last().unwrap().span, goal);
    let mut prev = start;
    for step in &astar.steps {
        assert!(
            graph
                .neighbors(prev)
                .iter()
                .any(|e| e.target == step.span && e.move_kind == step.move_kind)
        );
        prev = step.span;
    }
    assert_eq!(
        graph
            .find_path(start, goal, None, &default_filter, &mut scratch)
            .unwrap(),
        astar
    );

    // 2. Zero-cost cycles must terminate cleanly without infinite re-enqueue
    struct ZeroCostFilter;
    impl TacticalTraversalFilter for ZeroCostFilter {
        fn evaluate(&self, _from: TacticalSpanId, _edge: &TacticalEdge) -> TacticalStepPolicy {
            TacticalStepPolicy::PassAndStop { cost: 0 }
        }
    }
    let zero_field = graph.reachable_spans(start, 0, &ZeroCostFilter, &mut scratch);
    assert_eq!(zero_field.cost(goal), Some(0));
    let visited: BTreeSet<_> = zero_field.stoppable_spans().map(|(id, _)| id).collect();
    assert!(visited.contains(&start) && visited.contains(&goal));
    let zero_path = graph
        .find_path(start, goal, Some(0), &ZeroCostFilter, &mut scratch)
        .unwrap();
    assert_eq!(zero_path.total_cost, 0);
}

#[test]
fn line_of_sight_respects_blocks_los_on_cube_and_hex() {
    // --- Cube: glass wall (solid_collider=true, blocks_los=false) vs stone wall (blocks_los=true) ---
    let mut cube = grid();
    let mut glass = GridPaletteEntry::new(pid(20), "glass", Solid);
    glass.blocks_los = false;
    cube.insert_palette_entry(glass).unwrap();
    put(&mut cube, &[P::new(2, 0, 0)], 20); // glass at x=2..3
    put(&mut cube, &[P::new(4, 0, 0)], 1); // opaque stone at x=4..5

    let ray = Ray3d::new(Vec3::new(0.5, 0.5, 0.5), Vec3::X).unwrap();
    // Physical raycast hits glass at x=2; LOS raycast skips glass and hits stone at x=4!
    let phys_hit = raycast_grid(&cube, ray, 10.0, None).unwrap().unwrap();
    assert_eq!(phys_hit.coord, P::new(2, 0, 0));
    let los_hit = raycast_grid_los(&cube, ray, 10.0, None).unwrap().unwrap();
    assert_eq!(los_hit.coord, P::new(4, 0, 0));

    // Through glass only -> visible; through stone -> blocked
    assert!(has_line_of_sight(&cube, Vec3::new(0.5, 0.5, 0.5), Vec3::new(3.5, 0.5, 0.5)).unwrap());
    assert!(!has_line_of_sight(&cube, Vec3::new(0.5, 0.5, 0.5), Vec3::new(5.5, 0.5, 0.5)).unwrap());
    // Both endpoints buried inside solid stone -> blocked!
    assert!(!has_line_of_sight(&cube, Vec3::new(4.2, 0.5, 0.5), Vec3::new(4.8, 0.5, 0.5)).unwrap());
    // Invalid non-finite endpoint -> typed error
    assert!(matches!(
        has_line_of_sight(&cube, Vec3::new(f32::NAN, 0.0, 0.0), Vec3::ZERO),
        Err(E::InvalidRay)
    ));

    // --- HexPointyPrism: glass hex vs opaque hex ---
    let mut hex_pal = hex_palette(GridTopology::HexPointyPrism);
    let mut hex_glass = GridPaletteEntry::new(pid(20), "hex-glass", Solid);
    hex_glass.blocks_los = false;
    hex_pal.insert(hex_glass).unwrap();
    let mut hex = GridMap3d::new(Vec3::ONE, GridTopology::HexPointyPrism, hex_pal).unwrap();
    put(&mut hex, &[P::new(1, 0, 0)], 20); // glass hex
    put(&mut hex, &[P::new(3, 0, 0)], 1); // opaque hex

    let c0 = hex
        .topology()
        .hex_center(P::new(0, 0, 0), Vec3::ONE)
        .unwrap();
    let c2 = hex
        .topology()
        .hex_center(P::new(2, 0, 0), Vec3::ONE)
        .unwrap();
    let c4 = hex
        .topology()
        .hex_center(P::new(4, 0, 0), Vec3::ONE)
        .unwrap();
    let p0 = Vec3::new(c0[0] as f32, c0[1] as f32, c0[2] as f32);
    let p2 = Vec3::new(c2[0] as f32, c2[1] as f32, c2[2] as f32);
    let p4 = Vec3::new(c4[0] as f32, c4[1] as f32, c4[2] as f32);

    assert!(has_line_of_sight(&hex, p0, p2).unwrap());
    assert!(!has_line_of_sight(&hex, p0, p4).unwrap());
    let hex_ray = Ray3d::new(p0, (p4 - p0).normalize()).unwrap();
    assert_eq!(
        raycast_hex_grid(&hex, hex_ray, 20.0, None)
            .unwrap()
            .unwrap()
            .coord,
        P::new(1, 0, 0)
    );
    assert_eq!(
        raycast_hex_grid_los(&hex, hex_ray, 20.0, None)
            .unwrap()
            .unwrap()
            .coord,
        P::new(3, 0, 0)
    );
}

#[test]
fn tactical_budget_bounds_height_windows_and_preserves_failed_updates() {
    let mut m = super::grid();
    let mut deck = GridPaletteEntry::new(pid(10), "deck", GridBlockShape::Solid);
    deck.solid_collider = false;
    deck.walkable_nav = true;
    m.insert_palette_entry(deck).unwrap();
    GridMap3dPatch::new()
        .fill_box(&m, P::default(), P::new(1, 63, 0), value(10))
        .unwrap()
        .apply(&mut m)
        .unwrap();
    let rules = TacticalRules {
        max_step_up: 0,
        max_drop_down: 0,
        ..Default::default()
    };
    let mut budget = TacticalBuildBudget {
        candidate_pairs: 128,
        edges: 128,
        ..Default::default()
    };
    let mut graph = TacticalGridGraph::try_build_from_map(&m, &rules, &mut budget).unwrap();
    assert_eq!((budget.candidate_pairs, budget.edges), (0, 0));
    let prior = graph.clone();
    put(&mut m, &[P::new(0, 64, 0)], 10);
    for mut budget in [
        TacticalBuildBudget {
            columns: 0,
            ..Default::default()
        },
        TacticalBuildBudget {
            floors: 1,
            ..Default::default()
        },
        TacticalBuildBudget {
            bytes: 1,
            ..Default::default()
        },
        TacticalBuildBudget {
            edges: 65,
            ..Default::default()
        },
        TacticalBuildBudget {
            candidate_pairs: 65,
            ..Default::default()
        },
    ] {
        assert!(matches!(
            graph.try_update_dirty_columns(&m, &[ColumnCoord::default()], &rules, &mut budget),
            Err(E::EditBudgetExceeded)
        ));
        assert_eq!(graph, prior);
    }
}

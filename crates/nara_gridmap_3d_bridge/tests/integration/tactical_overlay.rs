use TacticalPatternKind::*;
use nara_core::{Vec2, Vec3};
use nara_gridmap_3d::prelude::*;
use nara_gridmap_3d_bridge::tactical_overlay::*;

const TOPOLOGIES: [GridTopology; 3] = [
    GridTopology::Cube,
    GridTopology::HexPointyPrism,
    GridTopology::HexFlatPrism,
];
fn id(a: i32, b: i32, floor_substeps: i64) -> TacticalSpanId {
    TacticalSpanId {
        column: ColumnCoord { a, b },
        floor_substeps,
    }
}
fn fixture(topology: GridTopology) -> TacticalGridGraph {
    let mut palette = GridCellPalette::for_topology(topology);
    let solid = PaletteId::new(1).unwrap();
    let slab = PaletteId::new(2).unwrap();
    palette
        .insert(GridPaletteEntry::new(solid, "floor", GridBlockShape::Solid))
        .unwrap();
    palette
        .insert(GridPaletteEntry::new(
            slab,
            "slab",
            GridBlockShape::Slab { height: 0.5 },
        ))
        .unwrap();
    let mut map = GridMap3d::new(Vec3::new(1.2, 0.75, 0.9), topology, palette).unwrap();
    let mut patch = GridMap3dPatch::new();
    for (a, y, b) in [
        (-1, 0, 0),
        (0, 0, 0),
        (0, 3, 0),
        (0, 7, 0),
        (1, 2, 0),
        (2, 0, 0),
        (0, 0, 1),
        (1, 0, 1),
        (2, 0, 1),
    ] {
        patch
            .set_cell(&map, GridCellCoord::new(a, y, b), GridCellValue::new(solid))
            .unwrap();
    }
    patch
        .set_cell(&map, GridCellCoord::new(-1, 0, 1), GridCellValue::new(slab))
        .unwrap();
    patch.apply(&mut map).unwrap();
    TacticalGridGraph::build_from_map(&map, &Default::default())
}
fn sample(graph: &TacticalGridGraph, cut: Option<i64>) -> TacticalOverlayMesh {
    let mut builder = TacticalOverlayBuilder::new(
        graph,
        TacticalOverlayStyle {
            floor_cutaway_max_substeps: cut,
            ..Default::default()
        },
    );
    for (col, c) in graph.columns() {
        for floor in &c.floors {
            assert_eq!(floor.id.column, col);
            builder.reachable(floor.id);
        }
    }
    builder
        .threat(id(0, 0, 8))
        .danger(id(2, 0, 8))
        .marker(id(0, 1, 8), TacticalMarkerKind::Target)
        .marker(id(1, 1, 8), TacticalMarkerKind::Flank)
        .marker(id(2, 1, 8), TacticalMarkerKind::HighGround)
        .path([id(0, 0, 8), id(2, 0, 8)])
        .build()
        .unwrap()
}
#[test]
fn indexed_mesh_upload_preserves_all_streams_winding_and_patterns() {
    for topology in TOPOLOGIES {
        let graph = fixture(topology);
        let mesh = sample(&graph, None);
        assert_eq!(mesh, sample(&graph, None));
        for p in [Solid, BorderFrame, DiagonalHatch, CrossHatch, DottedArc] {
            assert!(mesh.patterns.contains(&p));
        }
        for tri in mesh.indices.as_chunks::<3>().0 {
            let [i, j, k] = tri.map(|n| n as usize);
            let (a, b, c) = (mesh.positions[i], mesh.positions[j], mesh.positions[k]);
            let normal = (b - a).cross(c - a).normalize();
            assert!(normal.y > 0. && normal.dot(mesh.normals[i]) > 0.999);
            assert_eq!(mesh.patterns[i], mesh.patterns[k]);
        }
        let asset = mesh.clone().into_mesh_asset().unwrap().unwrap();
        assert_eq!(asset.positions(), mesh.positions);
        let attrs = asset.attributes();
        assert_eq!(attrs.normals.as_ref(), Some(&mesh.normals));
        assert_eq!(attrs.colors.as_ref(), Some(&mesh.colors));
        assert_eq!(attrs.tex_coords_0.as_ref(), Some(&mesh.uvs));
        for (uv, kind) in attrs
            .tex_coords_1
            .as_ref()
            .unwrap()
            .iter()
            .zip(&mesh.patterns)
        {
            assert_eq!(uv.x, *kind as u8 as f32);
        }
        #[cfg(feature = "render")]
        assert!(mesh.into_mesh3d().unwrap().is_some());
    }
}
#[test]
fn floor_bias_stacking_and_inclusive_cutaway_match_partial_and_stacked_floors() {
    for topology in TOPOLOGIES {
        let graph = fixture(topology);
        let style = TacticalOverlayStyle {
            floor_cutaway_max_substeps: Some(8),
            ..Default::default()
        };
        let mut builder = TacticalOverlayBuilder::new(&graph, style);
        let low = id(-1, 1, 4);
        let high = id(0, 0, 32);
        assert!(
            builder
                .reachable(high)
                .path([low, high])
                .build()
                .unwrap()
                .into_mesh_asset()
                .unwrap()
                .is_none()
        );
        let frame = builder.reachable(low).build().unwrap();
        assert_eq!(
            frame.positions.len(),
            if topology.is_hex() { 30 } else { 20 }
        );
        assert!(frame.positions.iter().all(|p| (p.y - 0.4).abs() < 1e-6));
        let stacked = builder
            .threat(low)
            .danger(low)
            .reachable(low)
            .build()
            .unwrap();
        for i in 0..=3 {
            assert!(
                stacked
                    .positions
                    .iter()
                    .any(|p| (p.y - (0.4 + i as f32 * style.layer_stack_step)).abs() < 1e-6)
            );
        }
        assert!(sample(&graph, Some(8)).positions.iter().all(|p| p.y < 0.84));
    }
}
#[test]
fn dashed_arcs_clear_intermediate_tower_in_both_directions_and_vertical_ladders_have_area() {
    for t in TOPOLOGIES {
        let graph = fixture(t);
        for (a, b) in [(0, 2), (2, 0)] {
            let mesh = TacticalOverlayBuilder::new(&graph, Default::default())
                .path([id(a, 0, 8), id(b, 0, 8)])
                .build()
                .unwrap();
            let mut touched = false;
            for quad in mesh.positions.as_chunks::<4>().0 {
                if quad.iter().any(|p| {
                    t.cell_at_local(p.to_array().map(f64::from), graph.cell_size())
                        .unwrap()
                        .x
                        == 1
                }) {
                    touched = true;
                    assert!(quad.iter().all(|p| p.y > 2.25));
                }
            }
            assert!(touched);
            assert!(mesh.uvs[3].x < mesh.uvs[4].x);
            assert_eq!(mesh.uvs.first().unwrap().x, 0.);
            assert_eq!(mesh.uvs.last().unwrap().x, 1.);
        }
        let ladder = TacticalOverlayBuilder::new(&graph, Default::default())
            .path([id(0, 0, 8), id(0, 0, 32)])
            .build()
            .unwrap();
        assert!(!ladder.indices.is_empty());
        assert!(ladder.normals.iter().all(|n| n.is_normalized()));
    }
}
#[test]
fn sector_uses_projected_distances_and_rejects_invalid_geometry() {
    for t in TOPOLOGIES {
        let graph = fixture(t);
        let (origin, front) = (id(0, 0, 8), id(2, 0, 8));
        let [dx, _, dz] = t
            .local_origin(GridCellCoord::new(2, 0, 0), graph.cell_size())
            .unwrap();
        let facing = Vec2::new(dx as f32, dz as f32);
        let mut builder = TacticalOverlayBuilder::new(&graph, Default::default());
        builder
            .threat_sector(
                origin,
                facing,
                0.1,
                6.,
                [front, id(-1, 0, 8), id(0, 1, 8), origin],
            )
            .unwrap();
        assert_eq!(
            builder.build().unwrap(),
            TacticalOverlayBuilder::new(&graph, Default::default())
                .threat(front)
                .build()
                .unwrap()
        );
        assert!(
            builder
                .threat_sector(origin, Vec2::ZERO, 0.1, 6., [front])
                .is_err()
        );
        assert!(builder.reachable(id(99, 99, 8)).build().is_err());
        assert!(
            TacticalOverlayBuilder::new(
                &graph,
                TacticalOverlayStyle {
                    normal_bias: f32::NAN,
                    ..Default::default()
                }
            )
            .build()
            .is_err()
        );
    }
}

#[test]
fn vertical_ladder_bows_outside_an_intermediate_deck() {
    for t in TOPOLOGIES {
        let graph = fixture(t);
        let lower = id(0, 0, 8);
        let upper = id(0, 0, 64);
        let center = t.span_local_center(lower, graph.cell_size()).unwrap();
        let radius = if t.is_hex() { 1.2 } else { 0.6 };
        let mesh = TacticalOverlayBuilder::new(&graph, Default::default())
            .path([lower, upper])
            .build()
            .unwrap();
        let mut crossed = false;
        for &[a, _, b, _] in mesh.positions.as_chunks::<4>().0 {
            if a.y <= 3. && b.y >= 3. {
                let hit = a.lerp(b, (3. - a.y) / (b.y - a.y));
                assert!(hit.x - center.x > radius);
                crossed = true;
            }
        }
        assert!(crossed);
    }
}

#[test]
fn non_dyadic_elevations_pin_both_dash_endpoints() {
    for topology in TOPOLOGIES {
        let mut palette = GridCellPalette::for_topology(topology);
        let solid = PaletteId::new(1).unwrap();
        palette
            .insert(GridPaletteEntry::new(solid, "floor", GridBlockShape::Solid))
            .unwrap();
        let size = Vec3::new(1.2, 1.6, 0.9);
        let mut map = GridMap3d::new(size, topology, palette).unwrap();
        let mut patch = GridMap3dPatch::new();
        for point in [GridCellCoord::new(0, 2, 0), GridCellCoord::new(1, 0, 0)] {
            patch
                .set_cell(&map, point, GridCellValue::new(solid))
                .unwrap();
        }
        patch.apply(&mut map).unwrap();
        let graph = TacticalGridGraph::build_from_map(&map, &Default::default());
        let high = id(0, 0, 24);
        let low = id(1, 0, 8);
        for [from, to] in [[high, low], [low, high]] {
            let style = TacticalOverlayStyle::default();
            let mesh = TacticalOverlayBuilder::new(&graph, style)
                .path([from, to])
                .build()
                .unwrap();
            assert!(mesh.positions.iter().all(|p| p.is_finite()));
            let lift = style.normal_bias + 7. * style.layer_stack_step;
            for (span, p) in [
                (from, mesh.positions[0]),
                (to, *mesh.positions.last().unwrap()),
            ] {
                assert!((p.y - (map.span_local_center(span).unwrap().y + lift)).abs() < 1e-6);
            }
        }
    }
}

#[test]
fn ladder_dashes_have_opposing_winding_and_normals_in_both_directions() {
    for topology in TOPOLOGIES {
        let graph = fixture(topology);
        let (low, high) = (id(0, 0, 8), id(0, 0, 64));
        for path in [[low, high], [high, low]] {
            let mesh = TacticalOverlayBuilder::new(&graph, Default::default())
                .path(path)
                .build()
                .unwrap();
            let (dashes, tail) = mesh.indices.as_chunks::<12>();
            assert!(!dashes.is_empty() && tail.is_empty());
            for dash in dashes {
                let normal = |tri: &[u32; 3]| {
                    let [a, b, c] = tri.map(|i| mesh.positions[i as usize]);
                    let n = (b - a).cross(c - a).normalize();
                    for &i in tri {
                        assert!(mesh.normals[i as usize].dot(n) > 0.999);
                    }
                    n
                };
                let &[front, front2, back, back2] =
                    dash.as_chunks::<3>().0.first_chunk::<4>().unwrap();
                assert!(normal(&front).dot(normal(&front2)) > 0.999);
                assert!(normal(&back).dot(normal(&back2)) > 0.999);
                assert!(normal(&front).dot(normal(&back)) < -0.999);
                for &i in &dash[..6] {
                    assert!(dash[6..].iter().any(|&j| mesh.positions[i as usize]
                        == mesh.positions[j as usize]
                        && mesh.uvs[i as usize] == mesh.uvs[j as usize]));
                }
            }
            for side in [Vec3::X, Vec3::NEG_X, Vec3::Z, Vec3::NEG_Z] {
                assert!(mesh.normals.iter().any(|n| n.dot(side + Vec3::Y) > 0.1));
            }
            mesh.into_mesh_asset().unwrap().unwrap();
        }
    }
}

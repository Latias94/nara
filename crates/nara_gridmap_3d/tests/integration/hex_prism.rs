use super::*;
use GridTopology::{HexFlatPrism, HexPointyPrism};
const BOTH: [GridTopology; 2] = [HexPointyPrism, HexFlatPrism];

#[test]
fn burnside_reconstruction() {
    let mut counts = [0; 8];
    let mut mirrors = [0; 8];
    for (i, item) in HEX_DUAL_GRID_25D_LUT.into_iter().enumerate() {
        let input = [i % 3, i / 3 % 3, i / 9].map(|x| x as u8);
        assert_eq!(resolve_hex_dual_junction(input), item);
        let Some(hit) = item else {
            assert!(i == 0 || i == 26);
            continue;
        };
        let id = usize::from(hit.canonical_id);
        let r = hit.orientation();
        counts[id] += 1;
        mirrors[id] += usize::from(r.is_reflected());
        let dirs = [HexFace::Side5, HexFace::Side1, HexFace::Side3];
        let mut result = [0; 3];
        for (j, face) in dirs.into_iter().enumerate() {
            let dest = r.rotate_hex_face(HexFlatPrism, face).unwrap();
            result[dirs.iter().position(|f| *f == dest).unwrap()] = HEX_DUAL_TILES[id][j];
        }
        assert_eq!(result, input);
    }
    assert_eq!(counts, [3, 3, 3, 6, 3, 1, 3, 3]);
    assert_eq!(mirrors, [0, 0, 0, 3, 0, 0, 0, 0]);
    assert_eq!(resolve_hex_dual_junction([255, 1, 2]), None);
}

use nara_core::Ray3d;
use std::collections::BTreeMap;

fn center(map: &GridMap3d, p: P) -> Vec3 {
    Vec3::from_array(
        map.topology()
            .hex_center(p, map.cell_size())
            .unwrap()
            .map(|v| v as f32),
    )
}

#[test]
fn projection_ranges_and_cube_rejection() {
    let size = Vec3::new(2., 3., 0.75);
    for t in BOTH {
        for q in [i32::MIN, -17, -1, 0, 15, 16, i32::MAX] {
            for r in [i32::MIN, -16, 0, 17, i32::MAX] {
                let p = P::new(q, q, r);
                assert_eq!(
                    t.cell_at_local(t.hex_center(p, size).unwrap(), size),
                    Some(p)
                );
                for f in HexFace::ALL {
                    if let Some(n) = p.hex_neighbor(f) {
                        assert_eq!(n.hex_neighbor(f.opposite()), Some(p));
                    }
                }
            }
        }
        assert!(t.hex_center(P::default(), Vec3::ZERO).is_none());
        let p = P::new(-16, -4, 15);
        let ring = t.hex_corners(p, size, HexFace::PosY).unwrap();
        for (i, &f) in HexFace::ALL[..6].iter().enumerate() {
            let other = t
                .hex_corners(p.hex_neighbor(f).unwrap(), size, HexFace::PosY)
                .unwrap();
            for j in 0..3 {
                assert!((ring[i][j] - other[(i + 4) % 6][j]).abs() < 1e-12);
            }
        }
    }
    let map = grid();
    assert!(matches!(
        bake_hex_chunk(&map.snapshot(C::default()).unwrap()),
        Err(E::UnsupportedTopology)
    ));
    assert!(matches!(
        raycast_hex_grid(&map, Ray3d::new(Vec3::ZERO, Vec3::Y).unwrap(), 2., None),
        Err(E::UnsupportedTopology)
    ));
}

#[test]
fn cliff_has_six_quads_two_caps_and_a_closed_welded_collider() {
    for t in BOTH {
        let size = Vec3::new(1.25, 2., 0.75);
        let mut map = GridMap3d::new(size, t, hex_palette(t)).unwrap();
        let cells: Vec<_> = (0..10).map(|i| P::new(-17, i - 16, 19)).collect();
        put(&mut map, &cells, 1);
        let snap = map.snapshot(cells[0].chunk_coord()).unwrap();
        let out = bake_hex_chunk(&snap).unwrap();
        assert_eq!(out.token, snap.token);
        let mid = center(&map, cells[0]) - out.origin + Vec3::Y * 9.;
        let mesh = &out.mesh.as_ref().unwrap().mesh;
        let mut sides = [0; 6];
        let mut caps = [0; 2];
        for tri in mesh.draw_triangles() {
            let [a, b, c] = tri.map(|i| mesh.positions()[i as usize]);
            let n = (b - a).cross(c - a).normalize();
            assert!(n.dot(a - mid) > 0.);
            assert!(n.dot(mesh.attributes().normals.as_ref().unwrap()[tri[0] as usize]) > 0.99999);
            if n.y == 0. {
                let dir = (
                    [a, b, c].into_iter().map(|v| v.y).fold(0f32, f32::max),
                    [a, b, c].into_iter().map(|v| v.y).fold(20f32, f32::min),
                );
                assert_eq!(dir, (20., 0.));
                let side = HexFace::ALL[..6]
                    .iter()
                    .position(|&f| {
                        let delta = (center(&map, cells[0].hex_neighbor(f).unwrap())
                            - center(&map, cells[0]))
                            / size
                            / size;
                        n.dot(delta.normalize()) > 0.99999
                    })
                    .unwrap();
                sides[side] += 1;
            } else {
                caps[usize::from(n.y > 0.)] += 1;
            }
        }
        assert_eq!(sides, [2; 6]);
        assert_eq!(caps, [4; 2]);
        let collision = out.collision.unwrap();
        assert_eq!(collision.indices.len(), 20);
        assert_eq!(collision.vertices.len(), 12);
        assert_eq!(out.nav_source.indices, collision.indices);
        let mut edges = BTreeMap::new();
        for [a, b, c] in collision.indices {
            for (u, v) in [(a, b), (b, c), (c, a)] {
                *edges.entry((u, v)).or_insert(0) += 1;
            }
        }
        for (&(a, b), &count) in &edges {
            assert_eq!(count, 1);
            assert_eq!(edges.get(&(b, a)), Some(&1));
        }
        let walk = out.walkable_surface;
        assert_eq!(walk.vertices.len(), 6);
        let area: f32 = walk
            .indices
            .iter()
            .map(|tri| {
                let [a, b, c] = tri.map(|i| walk.vertices[i as usize]);
                let area = (b - a).cross(c - a).y * 0.5;
                assert!(area > 0. && a.y == 20.);
                area
            })
            .sum();
        assert!((area - 1.5 * 3f32.sqrt() * size.x * size.z).abs() < 1e-5);
        let neighbor = cells[9].hex_neighbor(HexFace::Side3).unwrap();
        put(&mut map, &[neighbor], 1);
        let adj = bake_hex_chunk(&map.snapshot(neighbor.chunk_coord()).unwrap()).unwrap();
        assert_eq!(adj.walkable_surface.vertices.len(), 10);
        assert!(
            adj.mesh
                .unwrap()
                .mesh
                .attributes()
                .colors
                .as_ref()
                .unwrap()
                .iter()
                .any(|c| c.w < 1.)
        );
    }
}

// Independent trig construction and Möller–Trumbore intersections. Neither
// the axial projection helpers nor the baker supply these triangles.
type Triangle = ([[f64; 3]; 3], P, HexFace);
fn oracle_prism(t: GridTopology, size: Vec3, p: P, lo: f64, hi: f64) -> Vec<Triangle> {
    let angle = if t == HexFlatPrism {
        std::f64::consts::FRAC_PI_6
    } else {
        0.
    };
    let step = std::f64::consts::FRAC_PI_3;
    let (q, r) = (f64::from(p.x), f64::from(p.z));
    let x = 3f64.sqrt() * (q * angle.cos() + r * (angle + step).cos());
    let z = 3f64.sqrt() * (q * angle.sin() + r * (angle + step).sin());
    let pt = |i: usize, y: f64| {
        let rad = angle + (0.5 - i as f64) * step;
        [
            (x + rad.cos()) * f64::from(size.x),
            (f64::from(p.y) + y) * f64::from(size.y),
            (z + rad.sin()) * f64::from(size.z),
        ]
    };
    let mut tris = vec![];
    for i in 0..6 {
        let j = (i + 1) % 6;
        tris.push(([pt(i, lo), pt(j, lo), pt(i, hi)], p, HexFace::ALL[i]));
        tris.push(([pt(i, hi), pt(j, lo), pt(j, hi)], p, HexFace::ALL[i]));
        if (1..5).contains(&i) {
            tris.push(([pt(0, lo), pt(j, lo), pt(i, lo)], p, HexFace::NegY));
            tris.push(([pt(0, hi), pt(i, hi), pt(j, hi)], p, HexFace::PosY));
        }
    }
    tris
}
fn oracle(
    tris: &[Triangle],
    ray: Ray3d,
    limit: f64,
    slice: Option<ActiveFloorSlice>,
) -> Option<(f64, P, HexFace)> {
    let d = ray.direction().as_dvec3();
    let o = ray.origin().as_dvec3();
    let mut best = None;
    for &(tri, cell, face) in tris {
        let [a, b, c] = tri.map(|v| {
            let mut p = o;
            for j in 0..3 {
                p[j] = v[j];
            }
            p
        });
        let (ab, ac) = (b - a, c - a);
        let det = ab.dot(d.cross(ac));
        if det.abs() < 1e-12 {
            continue;
        }
        let s = o - a;
        let u = s.dot(d.cross(ac)) / det;
        let v = d.dot(s.cross(ab)) / det;
        let distance = ac.dot(s.cross(ab)) / det;
        let y = o.y + d.y * distance;
        if u < -1e-10
            || v < -1e-10
            || u + v > 1. + 1e-10
            || !(0. ..=limit).contains(&distance)
            || slice.is_some_and(|s| y < s.min_y - 1e-10 || y > s.max_y + 1e-10)
        {
            continue;
        }
        if best.is_none_or(|(prev, p, f): (f64, P, HexFace)| {
            distance < prev - 1e-10
                || ((prev - distance).abs() < 1e-10 && (cell, face as u8) < (p, f as u8))
        }) {
            best = Some((distance, cell, face));
        }
    }
    best
}

#[test]
fn four_plane_dda_matches_independent_triangles() {
    let size = Vec3::new(1.75, 1.5, 0.875);
    for t in BOTH {
        let mut map = GridMap3d::new(size, t, hex_palette(t)).unwrap();
        let cells = [
            P::new(-17, -2, 16),
            P::new(-16, 3, -17),
            P::new(0, 0, 0),
            P::new(16, -17, -16),
            P::new(17, 16, 16),
            P::new(-1, 1, 1),
        ];
        let mut triangles = vec![];
        for (i, &p) in cells.iter().enumerate() {
            let (id, lo, hi) = match i % 3 {
                0 => (1, 0., 1.),
                1 => (2, 0., f64::from(0.4f32)),
                _ => (5, 0.875, 1.),
            };
            put(&mut map, &[p], id);
            triangles.extend(oracle_prism(t, size, p, lo, hi));
        }
        let mut state = 123456789u32;
        let mut random = || {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            (state >> 8) as f32 / 8388608. - 1.
        };
        let mut hits = 0;
        for i in 0..1536 {
            let p = cells[i % cells.len()];
            let mut target = center(&map, p);
            target.y += size.y * [0., -0.3, 0.4375][i % 3];
            let mut dir = Vec3::new(random(), random(), random());
            if i % 7 == 0 {
                dir.y = -0.;
            }
            if i % 13 == 0 {
                dir = Vec3::new(-0., -1., 0.);
            }
            let origin = if i % 11 == 0 {
                target
            } else {
                target - dir * 55.
            };
            if i % 5 == 0 {
                dir.x += 0.07;
            }
            let ray = Ray3d::new(origin, dir).unwrap();
            let slice = (i % 4 == 0).then_some(ActiveFloorSlice {
                min_y: -4.,
                max_y: 6.,
            });
            let limit = if i % 17 == 0 { 2. } else { 150. };
            let expected = oracle(&triangles, ray, limit, slice);
            let actual = raycast_hex_grid(&map, ray, limit, slice).unwrap();
            assert_eq!(
                actual.map(|h| (h.coord, h.face)),
                expected.map(|(_, p, f)| (p, f)),
                "{t:?} {i} {ray:?} {actual:?} {expected:?}"
            );
            if let (Some(hit), Some((distance, _, _))) = (actual, expected) {
                assert!((hit.distance - distance).abs() < 1e-8 && hit.normal.is_normalized());
                hits += 1;
            }
        }
        assert!(hits > 750);
    }
}

#[test]
fn closed_ties_floor_slice_and_cross_chunk_followers() {
    for t in BOTH {
        let mut m = GridMap3d::new(Vec3::ONE, t, hex_palette(t)).unwrap();
        put(&mut m, &[P::default()], 1);
        let (axis, face) = if t == HexPointyPrism {
            (Vec3::Z, HexFace::Side4)
        } else {
            (Vec3::X, HexFace::Side0)
        };
        let tris = oracle_prism(t, Vec3::ONE, P::default(), 0., 1.);
        for y in [0., 0.5, 1.] {
            let ray = Ray3d::new(axis * 3. + Vec3::Y * y, -axis).unwrap();
            let expected = oracle(&tris, ray, 5., None).unwrap();
            let hit = raycast_hex_grid(&m, ray, 2., None).unwrap().unwrap();
            assert_eq!(hit.face, face);
            assert_eq!(expected.2, face);
            assert!((expected.0 - hit.distance).abs() < 1e-10);
            assert!(raycast_hex_grid(&m, ray, 1.999, None).unwrap().is_none());
        }
        let ray = Ray3d::new(axis + Vec3::Y * 3., Vec3::new(-0., -1., 0.)).unwrap();
        for (y, face) in [(1., HexFace::PosY), (0., HexFace::NegY)] {
            let hit = raycast_hex_grid(&m, ray, 4., Some(ActiveFloorSlice { min_y: y, max_y: y }))
                .unwrap()
                .unwrap();
            assert_eq!((hit.distance, hit.face), (3. - y, face));
        }
        assert!(
            raycast_hex_grid(
                &m,
                ray,
                4.,
                Some(ActiveFloorSlice {
                    min_y: 0.3,
                    max_y: 0.8
                })
            )
            .unwrap()
            .is_none()
        );
        assert!(matches!(
            raycast_hex_grid(&m, ray, f64::NAN, None),
            Err(E::InvalidRay)
        ));
        let owner = P::new(-1, 15, -17);
        GridMap3dPatch::new()
            .place_piece(&m, owner, value(8), Reject)
            .unwrap()
            .apply(&mut m)
            .unwrap();
        let follower = P::new(1, 16, -17);
        assert_eq!(m.packed(follower).unwrap().raw() as u16, u16::MAX);
        let ray = Ray3d::new(center(&m, follower) + Vec3::Y * 3., -Vec3::Y).unwrap();
        let hit = raycast_hex_grid(&m, ray, 10., None).unwrap().unwrap();
        assert_eq!(
            (hit.coord, hit.anchor.coord, hit.distance),
            (follower, owner, 2.5)
        );
        let snapshot = m.snapshot(follower.chunk_coord()).unwrap();
        assert!(snapshot.external_anchors.contains_key(&owner));
        assert!(bake_hex_chunk(&snapshot).unwrap().collision.is_some());
        let hole = P::new(0, 15, -17);
        let ray = Ray3d::new(center(&m, hole), -Vec3::Y).unwrap();
        assert!(raycast_hex_grid(&m, ray, 2., None).unwrap().is_none());
    }
}

#[test]
fn stair_treads_risers_and_inverted_slab() {
    for t in BOTH {
        let mut m = GridMap3d::new(Vec3::ONE, t, hex_palette(t)).unwrap();
        put(&mut m, &[P::default()], 4);
        let extent = if t == HexPointyPrism {
            1.
        } else {
            3f32.sqrt() / 2.
        };
        for i in 0..4 {
            let z = extent * (-0.75 + 0.5 * i as f32);
            let ray = Ray3d::new(Vec3::new(0., 2., z), -Vec3::Y).unwrap();
            let hit = raycast_hex_grid(&m, ray, 3., None).unwrap().unwrap();
            assert_eq!(
                (hit.distance, hit.face),
                (2. - 0.25 * f64::from(i + 1), HexFace::PosY)
            );
        }
        let ray = Ray3d::new(Vec3::new(0., 0.625, -2.), Vec3::Z).unwrap();
        let hit = raycast_hex_grid(&m, ray, 3., None).unwrap().unwrap();
        assert!((hit.distance - 2.).abs() < 1e-10 && hit.normal.dot(-Vec3::Z) > 0.999);
        let out = bake_hex_chunk(&m.snapshot(C::default()).unwrap()).unwrap();
        let walk = out.walkable_surface;
        let mut area = 0.;
        for tri in walk.indices {
            let [a, b, c] = tri.map(|i| walk.vertices[i as usize]);
            let dy = (b - a).cross(c - a).y;
            assert!(dy > 0.);
            area += dy / 2.;
        }
        assert!((area - 1.5 * 3f32.sqrt()).abs() < 1e-5);
        let p = P::new(3, 0, 0);
        let mut v = value(2);
        v.orientation = GridOrientation::from_raw_hex(39).unwrap();
        GridMap3dPatch::new()
            .set_cell(&m, p, v)
            .unwrap()
            .apply(&mut m)
            .unwrap();
        let ray = Ray3d::new(center(&m, p) - Vec3::Y, Vec3::Y).unwrap();
        let hit = raycast_hex_grid(&m, ray, 3., None).unwrap().unwrap();
        assert!((hit.distance - 1.1).abs() < 1e-6 && hit.face == HexFace::NegY);
    }
}

#[test]
fn tactical_overpass_and_directional_cover() {
    for t in BOTH {
        let mut m = GridMap3d::new(Vec3::ONE, t, hex_palette(t)).unwrap();
        let p = P::new(-16, -1, 15);
        let mut lower = vec![p];
        lower.extend(
            HexFace::ALL[..6]
                .iter()
                .map(|&f| p.hex_neighbor(f).unwrap()),
        );
        let upper: Vec<_> = lower
            .iter()
            .map(|v| v.checked_add([0, 3, 0]).unwrap())
            .collect();
        put(&mut m, &lower, 1);
        put(&mut m, &upper, 5);
        let rules = TacticalRules {
            diagonals: true,
            ..Default::default()
        };
        let mut graph = TacticalGridGraph::build_from_map(&m, &rules);
        let col: &TacticalColumnSpans = graph.column(p.into()).unwrap();
        assert_eq!(col.floors.len(), 2);
        assert_eq!(col.floors[0].clearance, TacticalClearance::Bounded(23));
        assert_eq!(col.floors[1].clearance, TacticalClearance::Unbounded);
        for span in &col.floors {
            assert!(span.walkable);
            assert_eq!(span.edges.len(), 6);
            for (i, edge) in span.edges.iter().enumerate() {
                assert_eq!(edge.direction as usize, i);
                assert_eq!(edge.target.column, lower[i + 1].into());
                assert_eq!(edge.target.floor_substeps, span.floor_substeps);
            }
        }
        let id = col.floors[0].id;
        let deck = col.floors[1].id;
        for i in 0..6 {
            let q = lower[i + 1].hex_neighbor(HexFace::PosY).unwrap();
            put(&mut m, &[q], if i % 2 == 0 { 1 } else { 2 });
            graph.update_dirty_columns(&m, &[q.into()], &rules);
            assert_eq!(
                graph.directional_cover(id, i as u8).0,
                if i % 2 == 0 {
                    GridCoverClass::Full
                } else {
                    GridCoverClass::Half
                }
            );
            assert_eq!(
                graph.directional_cover(deck, i as u8).0,
                GridCoverClass::None
            );
        }
        assert_eq!(graph, TacticalGridGraph::build_from_map(&m, &rules));
    }
}

#[test]
fn kit_basis_matches_all_twenty_four_orientations() {
    for t in BOTH {
        let size = Vec3::new(2., 3., 0.75);
        let mut m = GridMap3d::new(size, t, hex_palette(t)).unwrap();
        let mut e = GridPaletteEntry::new(pid(10), "kit", Solid);
        e.visual = VisualRepr::KitMesh {
            mesh: nara_asset::AssetProductRef::primary(
                "0193f100-9999-7000-8000-000000000088".parse().unwrap(),
            ),
            pivot_offset: Vec3::Y * 0.5,
            visual_bounds_overshoot: Vec3::ZERO,
            double_sided: true,
        };
        m.insert_palette_entry(e).unwrap();
        let mut patch = GridMap3dPatch::new();
        for (i, orientation) in GridOrientation::all(t).enumerate() {
            let mut v = value(10);
            v.orientation = orientation;
            patch
                .set_cell(&m, P::new(i as i32 % 6, 0, i as i32 / 6), v)
                .unwrap();
        }
        patch.apply(&mut m).unwrap();
        let out = bake_hex_chunk(&m.snapshot(C::default()).unwrap()).unwrap();
        assert!(out.mesh.is_none() && out.collision.is_some());
        assert_eq!(out.kit_instances.len(), 24);
        for kit in out.kit_instances {
            let r = m.cell(kit.anchor).unwrap().orientation;
            assert_eq!(kit.reflected, r.is_reflected());
            let matrix = kit.local_transform;
            assert!(
                matrix
                    .transform_point3(Vec3::ZERO)
                    .distance(center(&m, kit.anchor))
                    < 1e-5
            );
            for f in HexFace::ALL {
                let delta = |face: HexFace| {
                    center(&m, kit.anchor.hex_neighbor(face).unwrap()) - center(&m, kit.anchor)
                };
                let expected = delta(r.rotate_hex_face(t, f).unwrap());
                assert!(matrix.transform_vector3(delta(f) / size).distance(expected) < 1e-5);
            }
        }
    }
}

#[test]
fn halo_masks_align_before_culling_and_keep_non_solid_collision() {
    for t in BOTH {
        for face in [HexFace::Side0, HexFace::PosY] {
            for matched in [false, true] {
                let mut m = GridMap3d::new(Vec3::ONE, t, hex_palette(t)).unwrap();
                let p = P::new(15, 15, 8);
                let q = p.hex_neighbor(face).unwrap();
                let r = GridOrientation::from_raw_hex(33).unwrap();
                let local = r
                    .inverse(t)
                    .unwrap()
                    .rotate_hex_face(t, face.opposite())
                    .unwrap();
                let mut a = GridPaletteEntry::new(pid(10), "out", Solid);
                let mut b = GridPaletteEntry::new(pid(11), "in", Solid);
                b.solid_collider = false;
                let mut row = [FaceOcclusionMask::EMPTY; 8];
                row[local as usize] = FaceOcclusionMask {
                    coverage_out: 0,
                    occlusion_in: 1,
                };
                b.occlusion.0.insert([0; 3], row);
                let mask = row[local as usize]
                    .rotate_hex(local, r, t)
                    .unwrap()
                    .align_opposite_hex(face);
                let mut row = [FaceOcclusionMask::EMPTY; 8];
                row[face as usize] = FaceOcclusionMask {
                    coverage_out: if matched { mask.occlusion_in } else { 3 },
                    occlusion_in: 0,
                };
                a.occlusion.0.insert([0; 3], row);
                m.insert_palette_entry(a).unwrap();
                m.insert_palette_entry(b).unwrap();
                let mut v = value(11);
                v.orientation = r;
                GridMap3dPatch::new()
                    .set_cell(&m, p, value(10))
                    .unwrap()
                    .set_cell(&m, q, v)
                    .unwrap()
                    .apply(&mut m)
                    .unwrap();
                let out = bake_hex_chunk(&m.snapshot(C::default()).unwrap()).unwrap();
                let removed = if !matched {
                    0
                } else if face == HexFace::PosY {
                    4
                } else {
                    2
                };
                assert_eq!(
                    out.mesh.unwrap().mesh.draw_triangles().count(),
                    20 - removed
                );
                assert_eq!(out.collision.unwrap().indices.len(), 20);
            }
        }
    }
}

#[test]
fn uv_phase_survives_rebasing_and_wall_policy_splits() {
    for t in BOTH {
        let size = Vec3::new(1.25, 0.875, 1.75);
        let mut m = GridMap3d::new(size, t, hex_palette(t)).unwrap();
        let mut e = GridPaletteEntry::new(pid(10), "no shadow", Solid);
        e.cast_shadow = false;
        e.visual = VisualRepr::ProceduralBlock {
            shape: Solid,
            faces: FaceMaterialSlots::all(GridMaterialSlotId(1)),
            uv_scale: 1.,
        };
        m.insert_palette_entry(e).unwrap();
        let p = P::new(-174000003, 15, 180000001);
        let below = p.hex_neighbor(HexFace::NegY).unwrap();
        let above = p.hex_neighbor(HexFace::PosY).unwrap();
        put(&mut m, &[below, above], 1);
        put(&mut m, &[p], 10);
        let low = bake_hex_chunk(&m.snapshot(p.chunk_coord()).unwrap())
            .unwrap()
            .mesh
            .unwrap();
        let high = bake_hex_chunk(&m.snapshot(above.chunk_coord()).unwrap())
            .unwrap()
            .mesh
            .unwrap();
        assert_eq!(low.slots.len(), 2);
        assert_eq!(low.mesh.draw_triangles().count(), 28);
        assert_eq!(high.mesh.draw_triangles().count(), 16);
        let seam = |mesh: &GridChunkMesh3d, y: f32| {
            let attr = mesh.mesh.attributes();
            mesh.mesh
                .positions()
                .iter()
                .enumerate()
                .filter_map(|(i, v)| {
                    if v.y != y {
                        return None;
                    }
                    let uv = attr.tex_coords_0.as_ref().unwrap()[i];
                    Some(((v.x, v.z, attr.normals.as_ref().unwrap()[i]), uv.to_array()))
                })
                .collect::<Vec<_>>()
        };
        let a = seam(&low, size.y * 16.);
        let b = seam(&high, 0.);
        assert_eq!((a.len(), b.len()), (12, 12));
        for (key, a) in a {
            let (_, b) = b.iter().find(|(other, _)| *other == key).unwrap();
            for j in 0..2 {
                let d = a[j] - b[j];
                assert!((d - d.round()).abs() < 1e-5);
            }
        }
    }
}

#[test]
fn distant_origin_does_not_stall_plane_counters() {
    for t in BOTH {
        let mut map = GridMap3d::new(Vec3::ONE, t, hex_palette(t)).unwrap();
        put(&mut map, &[P::new(4, 0, 4)], 1);
        let ray = Ray3d::new(Vec3::new(f32::MAX, 0.5, 0.), -Vec3::X).unwrap();
        assert!(
            raycast_hex_grid(&map, ray, f64::MAX, None)
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn procedural_collision_uses_oriented_hex_envelopes_and_rejects_thin_solids() {
    for t in BOTH {
        for id in [1, 2, 4, 5] {
            let mut m = GridMap3d::new(Vec3::ONE, t, hex_palette(t)).unwrap();
            put(&mut m, &[P::new(2, 1, 3)], id);
            let mut s = m.snapshot(C::default()).unwrap();
            let collision = synthesize_chunk_collision(&s).unwrap();
            assert!(collision.cuboids.is_empty() && collision.hulls.is_empty());
            let reference = bake_hex_chunk(&s).unwrap().collision.unwrap();
            assert_eq!(collision.trimesh.vertices, reference.vertices);
            assert_eq!(collision.trimesh.indices, reference.indices);
            if id == 4 {
                s.cell_size.z = 0.008;
                assert!(matches!(
                    synthesize_chunk_collision(&s),
                    Err(E::InvalidGeometry(_))
                ));
                s.cell_size.z = 1.;
            }
            s.cell_size.y = if id == 1 { 0.004 } else { 0.01 };
            assert!(matches!(
                synthesize_chunk_collision(&s),
                Err(E::InvalidGeometry(_))
            ));
        }
        for id in [3, 6, 7] {
            let mut m = grid();
            let mut pal = GridCellPalette::for_topology(t);
            assert!(matches!(
                pal.insert(m.palette().get(pid(id)).unwrap().clone()),
                Err(E::InvalidEntry(_))
            ));
            put(&mut m, &[P::default()], id);
            let mut s = m.snapshot(C::default()).unwrap();
            s.topology = t;
            assert!(matches!(
                synthesize_chunk_collision(&s),
                Err(E::UnsupportedTopology)
            ));
        }
    }
}

#[test]
fn kit_ao_samples_walls_at_anchor_height_above_a_flat_floor() {
    for t in BOTH {
        let mut m = GridMap3d::new(Vec3::ONE, t, hex_palette(t)).unwrap();
        let mut e = GridPaletteEntry::new(pid(10), "kit", Solid);
        e.visual = VisualRepr::KitMesh {
            mesh: nara_asset::AssetProductRef::primary(
                "0193f100-9999-7000-8000-000000000088".parse().unwrap(),
            ),
            pivot_offset: Vec3::Y * 0.5,
            visual_bounds_overshoot: Vec3::ZERO,
            double_sided: true,
        };
        m.insert_palette_entry(e).unwrap();
        let p = P::new(5, 1, 5);
        let mut patch = GridMap3dPatch::new();
        patch
            .fill_box(&m, P::new(4, 0, 4), P::new(6, 0, 6), value(1))
            .unwrap();
        patch
            .set_cell(&m, p, value(10))
            .unwrap()
            .apply(&mut m)
            .unwrap();
        let ambient = |m: &GridMap3d| {
            bake_hex_chunk(&m.snapshot(C::default()).unwrap())
                .unwrap()
                .kit_instances[0]
                .ambient_ao
        };
        assert_eq!(ambient(&m), 1.);
        let mut walls = GridMap3dPatch::new();
        for &face in &HexFace::ALL[..6] {
            walls
                .set_cell(&m, p.hex_neighbor(face).unwrap(), value(1))
                .unwrap();
        }
        walls.apply(&mut m).unwrap();
        assert!(ambient(&m) < 0.7);
    }
}

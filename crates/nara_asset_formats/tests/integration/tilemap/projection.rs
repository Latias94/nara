use super::*;
use TileGridProjection2d::*;
use TileStaggerAxis::{X, Y};
use TileStaggerIndex::{Even, Odd};

fn projections() -> Vec<TileGridProjection2d> {
    let mut layouts = vec![Orthogonal, IsometricDiamond];
    for index in [Odd, Even] {
        for axis in [X, Y] {
            layouts.push(IsometricStaggered { axis, index });
        }
        for hex_side_length in [-1., 0., 2., 11.] {
            layouts.push(HexPointy {
                stagger_index: index,
                hex_side_length,
            });
            layouts.push(HexFlat {
                stagger_index: index,
                hex_side_length,
            });
        }
    }
    layouts
}

const SIZE: Vec2 = Vec2::new(32., 16.);

#[test]
fn cell_corners_bound_exactly_the_inverse_projection() {
    for projection in projections() {
        for coord in [TileCoord::new(-3, 2), TileCoord::new(2, -3)] {
            let center = projection.cell_center_local(coord, SIZE);
            let (points, count) = projection.cell_corners_local(coord, SIZE);
            assert_eq!(
                count,
                if matches!(projection, HexFlat { .. } | HexPointy { .. }) {
                    6
                } else {
                    4
                }
            );
            for i in 0..count {
                let a = points[i];
                let b = points[(i + 1) % count];
                assert!((b - a).perp_dot(center - a) > 0.0);
                let midpoint = (a + b) * 0.5;
                for (factor, inside) in [(0.999, true), (1.001, false)] {
                    let probe = center.lerp(midpoint, factor);
                    assert_eq!(
                        projection.world_to_cell_local(probe, SIZE) == Some(coord),
                        inside,
                        "{projection:?}, {coord:?}, {i}"
                    );
                }
            }
        }
    }
}

#[test]
fn centers_and_interior_points_round_trip_in_every_quadrant() {
    for p in projections() {
        for x in -20..=20 {
            for y in -20..=20 {
                let coord = TileCoord::new(x, y);
                let center = p.cell_center_local(coord, SIZE);
                for offset in [
                    Vec2::ZERO,
                    Vec2::new(-6., 4.),
                    Vec2::new(8., -3.),
                    Vec2::new(-13., -1.),
                ] {
                    assert_eq!(
                        p.world_to_cell_local(center + offset, SIZE),
                        Some(coord),
                        "{p:?} {offset:?}"
                    );
                }
            }
        }
        for coord in [
            TileCoord::new(-500_001, 450_000),
            TileCoord::new(500_001, -450_000),
        ] {
            assert_eq!(
                p.world_to_cell_local(p.cell_center_local(coord, SIZE), SIZE),
                Some(coord)
            );
        }
        for (point, size) in [
            (Vec2::NAN, SIZE),
            (Vec2::splat(f32::MAX), SIZE),
            (SIZE, Vec2::ZERO),
            (SIZE, Vec2::NAN),
        ] {
            assert_eq!(p.world_to_cell_local(point, size), None);
        }
    }
}

#[test]
fn sloping_edges_use_the_actual_cap_length_on_either_axis() {
    for side in [0., 2., 8., 14.] {
        for axis in [X, Y] {
            let p = match (axis, side) {
                (_, 0.) => IsometricStaggered { axis, index: Odd },
                (Y, _) => HexPointy {
                    stagger_index: Odd,
                    hex_side_length: side,
                },
                (X, _) => HexFlat {
                    stagger_index: Odd,
                    hex_side_length: side,
                },
            };
            let size = if axis == Y { SIZE } else { Vec2::new(16., 32.) };
            let coord = TileCoord::new(-2, -2);
            let center = p.cell_center_local(coord, size);
            for a in [-1., 1.] {
                for b in [-1., 1.] {
                    let edge = 8. - (16. - side) * 0.25;
                    let at = |d| {
                        center
                            + if axis == Y {
                                Vec2::new(8. * a, (edge + d) * b)
                            } else {
                                Vec2::new((edge + d) * b, 8. * a)
                            }
                    };
                    let i = if a < 0. { -3 } else { -2 };
                    let j = -2 + b as i32;
                    let next = if axis == Y {
                        TileCoord::new(i, j)
                    } else {
                        TileCoord::new(j, i)
                    };
                    assert_eq!(p.world_to_cell_local(at(-0.001), size), Some(coord));
                    assert_eq!(p.world_to_cell_local(at(0.001), size), Some(next));
                    assert!([coord, next].contains(&p.world_to_cell_local(at(0.), size).unwrap()));
                }
            }
        }
    }
}

#[test]
fn bounds_match_exhaustive_quad_union_including_overhang_and_odd_parities() {
    let sprite = Vec2::new(44., 57.);
    for p in projections() {
        for n in [1, 2, 5, 32] {
            for (cx, cy) in [(-2, -3), (-1, 0), (0, 1), (2, 3)] {
                let mut lo = Vec2::splat(f32::INFINITY);
                let mut hi = -lo;
                for x in 0..n {
                    for y in 0..n {
                        let center =
                            p.cell_center_local(TileCoord::new(cx * n + x, cy * n + y), SIZE);
                        lo = lo.min(center - sprite * 0.5);
                        hi = hi.max(center + sprite * 0.5);
                    }
                }
                assert_eq!(
                    p.chunk_bounds_local((cx, cy), n, SIZE, sprite),
                    (lo, hi),
                    "{p:?}"
                );
            }
        }
    }
}

#[test]
fn hex_neighbors_share_edges_across_negative_offset_lines() {
    for p in projections() {
        let pointy = matches!(p, HexPointy { .. });
        if !pointy && !matches!(p, HexFlat { .. }) {
            continue;
        }
        for x in -5..=5 {
            for y in -5..=5 {
                let coord = TileCoord::new(x, y);
                let a = HexAxial::from_offset(coord, p);
                assert_eq!(a.to_offset(p), coord);
                let center = p.cell_center_local(coord, SIZE);
                for b in a.neighbors() {
                    assert!(b.neighbors().contains(&a));
                    assert_eq!(a.distance(b), 1);
                    let offset = b.to_offset(p);
                    let adjacent = p.cell_center_local(offset, SIZE);
                    assert_eq!(
                        p.world_to_cell_local(center.lerp(adjacent, 0.49), SIZE),
                        Some(coord)
                    );
                    assert_eq!(
                        p.world_to_cell_local(center.lerp(adjacent, 0.51), SIZE),
                        Some(offset)
                    );
                }
            }
        }
    }
    assert_eq!(
        HexAxial { q: -2, r: 1 }.distance(HexAxial { q: 2, r: 3 }),
        6
    );
}

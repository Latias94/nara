use super::{
    ExtractedLightOccluder2d, GlobalTransform, PendingOccluder, PendingVertices,
    TilemapOccluderSource2d, contour_bounds,
};
use crate::tilemap::{
    TileCoord, TileGridProjection2d, Tilemap, TilemapConsumer, TilemapMutationLog, TilemapSnapshot,
};
use nara_core::{Affine2, Vec2};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

/// Opt in to shadows from ordinary solid tiles. Cache runs or projected cell coordinates so
/// camera motion and parent transform changes never rescan the collision plane.
#[derive(Default, nara_ecs::Component)]
pub struct TilemapOccluder2d {
    /// Local inset on exposed orthogonal edges or toward each projected cell center.
    pub inset: f32,
    /// Length of the 45-degree cut at exposed orthogonal corners.
    pub corner_chamfer: f32,
    cache: Mutex<Cache>,
    #[cfg(feature = "tilemap-source-hydration")]
    hydrated: bool,
}

#[derive(Default)]
struct Cache {
    projection: crate::ProjectionKey,
    shape: TilemapOccluderSource2d,
    epoch: u64,
    revision: u64,
    log: Option<TilemapMutationLog>,
    chunks: BTreeMap<(i32, i32), Chunk>,
}

enum Chunk {
    Runs(Vec<Run>),
    Cells(Vec<TileCoord>),
}

impl Cache {
    fn refresh(&mut self, map: &Tilemap, shape: TilemapOccluderSource2d, shaped: bool) -> Vec2 {
        let log = map.mutation_log();
        let mut state = log.snapshot();
        // Dirty chunks are relative to the last lighting commit. Another capture
        // may already have consumed them, in which case this cache needs a full scan.
        let projection_key = crate::ProjectionKey::from(map.projection);
        let orthogonal = projection_key == crate::ProjectionKey::Orthogonal;
        let reset = self.projection != projection_key
            || (orthogonal && self.shape != shape)
            || self.log.as_ref() != Some(log)
            || self.epoch != state.epoch()
            || self.revision != state.revisions().lighting_rev;
        let dirty = state.pending_lighting_chunks();
        if reset || !dirty.is_empty() {
            // A breach can expose a face in the next chunk, even when the edited
            // chunk is now empty. Corner cuts depend only on cardinal neighbors.
            let expanded;
            let dirty = if orthogonal && shaped && !reset {
                expanded = dirty
                    .iter()
                    .flat_map(|&(x, y)| [(x, y), (x - 1, y), (x + 1, y), (x, y - 1), (x, y + 1)])
                    .collect::<BTreeSet<_>>();
                &expanded
            } else {
                dirty
            };
            self.projection = projection_key;
            self.shape = shape;
            self.log = Some(log.clone());
            self.epoch = state.epoch();
            if reset {
                self.chunks.clear();
            } else {
                for key in dirty {
                    self.chunks.remove(key);
                }
            }
            let mut scanned = 0;
            let mut rebuild = |key, cells: &BTreeMap<_, nara_asset::tilemap::TileDefinition>| {
                scanned += cells.len();
                let solids = cells.iter().filter_map(|(&(x, y), tile)| {
                    (tile.solid && !tile.one_way).then_some(TileCoord::new(x, y))
                });
                if !orthogonal {
                    self.chunks.insert(key, Chunk::Cells(solids.collect()));
                    return;
                }
                let mut runs = Vec::<Run>::new();
                for TileCoord { x, y } in solids {
                    let open = if shaped {
                        Exposure::at(&state, x, y)
                    } else {
                        Exposure::default()
                    };
                    if let Some(last) = runs.last_mut()
                        && last.x == x
                        && last.end.checked_add(1) == Some(y)
                        && (!shaped || (!open.top && !open.bottom && last.open == open))
                    {
                        last.end = y;
                    } else {
                        runs.push(Run {
                            x,
                            start: y,
                            end: y,
                            open,
                        });
                    }
                }
                self.chunks.insert(key, Chunk::Runs(runs));
            };
            if reset {
                for (key, cells) in state.collision_chunks() {
                    rebuild(key, cells);
                }
            } else {
                for &key in dirty {
                    if let Some(cells) = state.collision_chunk(key) {
                        rebuild(key, cells);
                    }
                }
            }
            state.commit(TilemapConsumer::Lighting, scanned);
            self.revision = state.revisions().lighting_rev;
        }
        state.tile_size()
    }
}

fn projected_cell(
    projection: TileGridProjection2d,
    coord: TileCoord,
    tile_size: Vec2,
    inset: f32,
    affine: Affine2,
    mirrored: bool,
    arena: &mut Vec<Vec2>,
) -> Option<PendingOccluder> {
    let (mut corners, count) = projection.cell_corners_local(coord, tile_size);
    if count == 0 {
        return None;
    }
    let points = &mut corners[..count];
    if inset > 0.0 {
        let center = projection.cell_center_local(coord, tile_size);
        // Leave at least 10% of each radius. A hex tip must also stay beyond
        // its shoulders, even on wide cells with almost full-length sides.
        let cap = match projection {
            TileGridProjection2d::HexPointy { .. } => points[1].y - points[0].y,
            TileGridProjection2d::HexFlat { .. } => points[2].x - points[1].x,
            _ => f32::INFINITY,
        };
        let distance = if count == 6 {
            inset.min(cap * 0.9)
        } else {
            inset
        };
        for point in points.iter_mut() {
            let delta = center - *point;
            *point += delta * (distance / delta.length()).min(0.9);
        }
    }
    for point in points.iter_mut() {
        *point = affine.transform_point2(*point);
    }
    if mirrored {
        points.reverse();
    }
    let (min, max) = contour_bounds(points)?;
    // Large translations can round neighboring vertices onto the same line.
    for i in 0..count {
        let a = points[i].as_dvec2();
        let b = points[(i + 1) % count].as_dvec2();
        let c = points[(i + 2) % count].as_dvec2();
        if (b - a).perp_dot(c - b) <= 0.0 {
            return None;
        }
    }
    let vertices = if let &[a, b, c, d] = &*points {
        PendingVertices::Quad([a, b, c, d])
    } else {
        PendingVertices::push_arena(arena, points)?
    };
    Some(PendingOccluder::new(min, max, vertices))
}

struct Run {
    x: i32,
    start: i32,
    end: i32,
    open: Exposure,
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Exposure {
    left: bool,
    right: bool,
    bottom: bool,
    top: bool,
}

impl Exposure {
    fn at(state: &TilemapSnapshot, x: i32, y: i32) -> Self {
        Self {
            left: x.checked_sub(1).is_none_or(|x| !state.solid((x, y))),
            right: x.checked_add(1).is_none_or(|x| !state.solid((x, y))),
            bottom: y.checked_sub(1).is_none_or(|y| !state.solid((x, y))),
            top: y.checked_add(1).is_none_or(|y| !state.solid((x, y))),
        }
    }

    fn chamfered(
        self,
        min: Vec2,
        max: Vec2,
        length: f32,
        affine: Affine2,
        mirrored: bool,
        arena: &mut Vec<Vec2>,
    ) -> Option<PendingOccluder> {
        // Use the shorter side for both legs to preserve 45 degrees on non-square tiles.
        let cut = length.min((0.48 * (max - min).min_element()).next_down());
        let dx = Vec2::X * cut;
        let dy = Vec2::Y * cut;
        let mut points = [Vec2::ZERO; 8];
        let mut count = 0;
        for (corner, exposed, incoming, outgoing) in [
            (min, self.left && self.bottom, dy, dx),
            (Vec2::new(max.x, min.y), self.right && self.bottom, -dx, dy),
            (max, self.right && self.top, -dy, -dx),
            (Vec2::new(min.x, max.y), self.left && self.top, dx, -dy),
        ] {
            let projected = affine.transform_point2(corner);
            if exposed {
                let a = affine.transform_point2(corner + incoming);
                let b = affine.transform_point2(corner + outgoing);
                // Large translations can round one leg of a tiny cut away.
                if a != projected && b != projected && a != b {
                    points[count] = a;
                    points[count + 1] = b;
                    count += 2;
                    continue;
                }
            }
            points[count] = projected;
            count += 1;
        }
        let points = &mut points[..count];
        if mirrored {
            points.reverse();
        }
        let (min, max) = contour_bounds(points)?;
        let vertices = if count > 4 {
            PendingVertices::push_arena(arena, points)?
        } else if affine.matrix2.x_axis.y != 0.0 || affine.matrix2.y_axis.x != 0.0 {
            let &[a, b, c, d] = &*points else {
                return None;
            };
            PendingVertices::Quad([a, b, c, d])
        } else {
            PendingVertices::Rect
        };
        Some(PendingOccluder::new(min, max, vertices))
    }
}

impl From<TilemapOccluderSource2d> for TilemapOccluder2d {
    fn from(source: TilemapOccluderSource2d) -> Self {
        Self::new()
            .with_inset(source.inset)
            .with_corner_chamfer(source.corner_chamfer)
    }
}

impl TilemapOccluder2d {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_inset(mut self, inset: f32) -> Self {
        self.inset = inset;
        self
    }

    pub fn with_corner_chamfer(mut self, corner_chamfer: f32) -> Self {
        self.corner_chamfer = corner_chamfer;
        self
    }

    pub fn capture(
        &self,
        map: &Tilemap,
        global: &GlobalTransform,
    ) -> Vec<ExtractedLightOccluder2d> {
        let mut arena = Vec::new();
        let mut pending = Vec::new();
        self.capture_into(map, global, &mut arena, &mut pending);
        let shared = (!arena.is_empty()).then(|| Arc::from(arena.as_slice()));
        pending
            .into_iter()
            .map(|blocker| blocker.freeze(shared.as_ref()))
            .collect()
    }

    pub(super) fn capture_into(
        &self,
        map: &Tilemap,
        global: &GlobalTransform,
        arena: &mut Vec<Vec2>,
        blockers: &mut Vec<PendingOccluder>,
    ) {
        let Some(affine) = crate::projected_affine(global) else {
            return;
        };
        let mut cache = crate::lock_or_reset(&self.cache);
        let shape = TilemapOccluderSource2d {
            inset: self.inset.max(0.0),
            corner_chamfer: self.corner_chamfer.max(0.0),
        };
        let shaped = shape.inset > 0.0 || shape.corner_chamfer > 0.0;
        let tile_size = cache.refresh(map, shape, shaped);
        let inset = (tile_size * 0.45).min(Vec2::splat(shape.inset));
        let axis_aligned = affine.matrix2.x_axis.y == 0. && affine.matrix2.y_axis.x == 0.;
        let basis = affine.matrix2;
        let mirrored = basis.x_axis.as_dvec2().perp_dot(basis.y_axis.as_dvec2()) < 0.0;
        for chunk in cache.chunks.values() {
            match chunk {
                Chunk::Cells(cells) => {
                    for &coord in cells {
                        if let Some(blocker) = projected_cell(
                            map.projection,
                            coord,
                            map.tile_size,
                            shape.inset,
                            affine,
                            mirrored,
                            arena,
                        ) {
                            blockers.push(blocker);
                        }
                    }
                }
                Chunk::Runs(runs) => {
                    for run in runs {
                        let mut min = Vec2::new(run.x as f32, run.start as f32) * tile_size;
                        let mut max = Vec2::new(run.x as f32 + 1., run.end as f32 + 1.) * tile_size;
                        if shaped {
                            let open = run.open;
                            if open.left {
                                min.x += inset.x;
                            }
                            if open.right {
                                max.x -= inset.x;
                            }
                            if open.bottom {
                                min.y += inset.y;
                            }
                            if open.top {
                                max.y -= inset.y;
                            }
                            if max.x <= min.x + 1e-4 || max.y <= min.y + 1e-4 {
                                continue;
                            }
                            if shape.corner_chamfer > 0.0
                                && (open.left || open.right)
                                && (open.bottom || open.top)
                            {
                                if let Some(blocker) = open.chamfered(
                                    min,
                                    max,
                                    shape.corner_chamfer,
                                    affine,
                                    mirrored,
                                    arena,
                                ) {
                                    blockers.push(blocker);
                                }
                                continue;
                            }
                        }
                        let mut points =
                            [min, Vec2::new(max.x, min.y), max, Vec2::new(min.x, max.y)]
                                .map(|point| affine.transform_point2(point));
                        let Some((min, max)) = contour_bounds(&points) else {
                            continue;
                        };
                        let vertices = if axis_aligned {
                            PendingVertices::Rect
                        } else {
                            if mirrored {
                                points.reverse();
                            }
                            PendingVertices::Quad(points)
                        };
                        blockers.push(PendingOccluder::new(min, max, vertices));
                    }
                }
            }
        }
    }
}

#[cfg(feature = "tilemap-source-hydration")]
mod hydration {
    use nara_ecs::{Commands, Entity, Has, Or, Query, With};

    use super::{Tilemap, TilemapOccluder2d};
    use crate::lighting::TilemapOccluderSource2d;

    type Occluders<'w, 's> = Query<
        'w,
        's,
        (
            Entity,
            Option<&'static TilemapOccluderSource2d>,
            Has<Tilemap>,
            Option<&'static mut TilemapOccluder2d>,
        ),
        Or<(With<TilemapOccluderSource2d>, With<TilemapOccluder2d>)>,
    >;

    pub(crate) fn hydrate_tilemap_occluders(
        mut commands: Commands,
        mut occluders: Occluders<'_, '_>,
    ) {
        for (entity, source, map, cache) in &mut occluders {
            if let Some(&source) = source.filter(|_| map) {
                if let Some(mut cache) = cache {
                    if crate::canonical_f32_bits(cache.inset)
                        != crate::canonical_f32_bits(source.inset)
                        || crate::canonical_f32_bits(cache.corner_chamfer)
                            != crate::canonical_f32_bits(source.corner_chamfer)
                    {
                        cache.inset = source.inset;
                        cache.corner_chamfer = source.corner_chamfer;
                    }
                } else {
                    commands.entity(entity).insert(TilemapOccluder2d {
                        hydrated: true,
                        ..TilemapOccluder2d::from(source)
                    });
                }
            } else if cache.is_some_and(|cache| cache.hydrated) {
                commands.entity(entity).remove::<TilemapOccluder2d>();
            }
        }
    }
}

#[cfg(feature = "tilemap-source-hydration")]
pub(crate) use hydration::hydrate_tilemap_occluders;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tilemap::{TileCell, TileDefinition, TileIndex, TileStaggerAxis, TileStaggerIndex};

    fn solids(cells: &[(i32, i32)]) -> Tilemap {
        let mut map = Tilemap::new(Vec2::splat(10.0));
        map.set_tile_definitions(&[TileDefinition {
            solid: true,
            ..Default::default()
        }]);
        for &(x, y) in cells {
            map.set_cell(TileCoord::new(x, y), TileCell::new(TileIndex::new(0)));
        }
        map
    }

    #[test]
    fn inset_moves_only_exposed_edges_and_keeps_shared_faces_flush() {
        let map = solids(&[(0, 0), (1, 0)]);
        let occluder = TilemapOccluder2d::new().with_inset(1.0);
        let capture = occluder.capture(&map, &GlobalTransform::IDENTITY);
        let [left, right] = capture.as_slice() else {
            panic!("two rectangles")
        };
        assert!(left.is_rect() && right.is_rect());
        assert_eq!(left.min, Vec2::ONE);
        assert_eq!(left.max, Vec2::new(10.0, 9.0));
        assert_eq!(left.max.x, right.min.x);
        assert_eq!(right.min.y, 1.0);
        assert_eq!(right.max, Vec2::new(19.0, 9.0));
    }

    #[test]
    fn shaped_runs_merge_only_matching_exposures_and_ignore_one_way_neighbors() {
        let mut map = solids(&[(0, 0), (0, 1), (0, 2), (0, 3), (0, 4), (1, 3)]);
        let solid = TileDefinition {
            solid: true,
            ..Default::default()
        };
        map.set_tile_definitions(&[
            solid,
            TileDefinition {
                one_way: true,
                ..solid
            },
        ]);
        map.set_cell(TileCoord::new(1, 2), TileCell::new(TileIndex::new(1)));
        let occluder = TilemapOccluder2d::new().with_inset(1.0);
        let capture = occluder.capture(&map, &GlobalTransform::IDENTITY);
        let [_, exposed, shared, _, side] = capture.as_slice() else {
            panic!("only the two open middle cells should merge")
        };
        assert_eq!(exposed.min, Vec2::new(1.0, 10.0));
        assert_eq!(exposed.max, Vec2::new(9.0, 30.0));
        assert_eq!(shared.min.y, exposed.max.y);
        assert_eq!(shared.max.x, side.min.x);
        assert_eq!(side.min.x, 10.0);
    }

    fn assert_convex_ccw(blocker: &ExtractedLightOccluder2d, count: usize) {
        assert!(!blocker.is_rect());
        let points: Vec<_> = blocker.vertices().collect();
        assert_eq!(points.len(), count);
        for (i, &a) in points.iter().enumerate() {
            let b = points[(i + 1) % count];
            for &p in &points {
                if p != a && p != b {
                    assert!((b - a).perp_dot(p - a) > 0.0, "{points:?}");
                }
            }
        }
    }

    fn projected_grids() -> [TileGridProjection2d; 4] {
        use TileGridProjection2d::*;
        [
            IsometricDiamond,
            IsometricStaggered {
                axis: TileStaggerAxis::X,
                index: TileStaggerIndex::Even,
            },
            HexPointy {
                stagger_index: TileStaggerIndex::Odd,
                hex_side_length: 4.0,
            },
            HexFlat {
                stagger_index: TileStaggerIndex::Even,
                hex_side_length: 6.0,
            },
        ]
    }

    #[test]
    fn projected_tiles_follow_cell_corners_inset_and_mirrored_winding() {
        use nara_scene::spatial::Transform;
        let mirrored = GlobalTransform::from_transform(
            Transform::from_rotation_z(0.3).with_scale(Vec2::new(-2.0, 1.0).extend(1.0)),
        );
        let coord = TileCoord::new(-2, 3);
        for projection in projected_grids() {
            let mut map = solids(&[coord.point()]).with_projection(projection);
            map.tile_size = Vec2::new(16.0, 10.0);
            let center = map.cell_center_local(coord);
            let (corners, count) = projection.cell_corners_local(coord, map.tile_size);
            assert_eq!(
                count,
                if matches!(
                    projection,
                    TileGridProjection2d::HexPointy { .. } | TileGridProjection2d::HexFlat { .. }
                ) {
                    6
                } else {
                    4
                }
            );
            let mut occluder = TilemapOccluder2d::new().with_corner_chamfer(2.0);
            for inset in [0.0, 1.0, 1000.0] {
                occluder.inset = inset;
                for (transform, reverse) in [(GlobalTransform::IDENTITY, false), (mirrored, true)] {
                    let capture = occluder.capture(&map, &transform);
                    let [cell] = capture.as_slice() else {
                        panic!("expected a single {projection:?} cell")
                    };
                    assert_convex_ccw(cell, count);
                    if count == 4 {
                        assert!(cell.is_quad());
                    } else {
                        assert!(cell.arena_arc().is_some());
                    }
                    let vertices: Vec<_> = cell.vertices().collect();
                    assert_eq!(contour_bounds(&vertices), Some((cell.min, cell.max)));
                    let affine = crate::projected_affine(&transform).unwrap();
                    for (i, &point) in vertices.iter().enumerate() {
                        let corner = corners[if reverse { count - 1 - i } else { i }];
                        if inset == 0.0 {
                            assert_eq!(point, affine.transform_point2(corner));
                        } else {
                            let local = affine.inverse().transform_point2(point);
                            assert!(local.distance(center) < corner.distance(center));
                            if inset == 1.0 {
                                let expected = corner + (center - corner).normalize();
                                assert!(local.abs_diff_eq(expected, 1e-5));
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn projected_chunks_update_incrementally_and_reset_when_projection_changes() {
        use nara_asset::tilemap::SYNC_CHUNK_SIDE;
        let edge = SYNC_CHUNK_SIDE;
        let mut map = solids(&[(0, 0), (0, 1), (edge, 1)]);
        let mut occluder = TilemapOccluder2d::new();
        let capture =
            |map: &Tilemap, o: &TilemapOccluder2d| o.capture(map, &GlobalTransform::IDENTITY);
        assert_eq!(capture(&map, &occluder).len(), 2);
        for projection in projected_grids() {
            map.set_projection(projection);
            let full = capture(&map, &occluder);
            assert_eq!(full.len(), 3);
            assert_eq!(map.sync_revisions().lighting.last_scanned_cells, 3);
            let (corners, count) =
                projection.cell_corners_local(TileCoord::new(0, 1), map.tile_size);
            assert_eq!(full[1].vertices().collect::<Vec<_>>(), &corners[..count]);
            occluder.inset = 0.5;
            map.remove_cell(TileCoord::new(0, 1));
            assert_eq!(capture(&map, &occluder).len(), 2);
            assert_eq!(map.sync_revisions().lighting.last_scanned_cells, 1);
            map.remove_cell(TileCoord::new(edge, 1));
            assert_eq!(capture(&map, &occluder).len(), 1);
            assert_eq!(map.sync_revisions().lighting.last_scanned_cells, 0);
            occluder.inset = 0.0;
            for x in [0, edge] {
                map.set_cell(TileCoord::new(x, 1), TileCell::new(TileIndex::new(0)));
            }
            assert_eq!(capture(&map, &occluder).len(), 3);
        }
        map.set_projection(TileGridProjection2d::Orthogonal);
        let runs = capture(&map, &occluder);
        assert_eq!(runs.len(), 2);
        assert!(runs.iter().all(ExtractedLightOccluder2d::is_rect));
        assert_eq!(runs[0].max.y, 20.0);
    }

    #[test]
    fn shallow_hex_caps_remain_convex_and_invalid_geometry_is_skipped() {
        use TileGridProjection2d::{HexFlat, HexPointy};
        let occluder = TilemapOccluder2d::new().with_inset(f32::MAX);
        let mut map = solids(&[(0, 0)]);
        let stagger_index = TileStaggerIndex::Odd;
        for (side, expected) in [
            (9.9, Some(6)),
            (10.0, Some(4)),
            (11.0, None),
            (f32::NAN, None),
        ] {
            for (projection, size) in [
                (
                    HexPointy {
                        stagger_index,
                        hex_side_length: side,
                    },
                    Vec2::new(100., 10.),
                ),
                (
                    HexFlat {
                        stagger_index,
                        hex_side_length: side,
                    },
                    Vec2::new(10., 100.),
                ),
            ] {
                map.tile_size = size;
                map.set_projection(projection);
                let capture = occluder.capture(&map, &GlobalTransform::IDENTITY);
                if let Some(count) = expected {
                    assert_convex_ccw(&capture[0], count);
                } else {
                    assert!(capture.is_empty());
                }
            }
        }
    }

    #[test]
    fn isolated_cell_is_a_convex_octagon_even_at_clamps_and_under_reflection() {
        use nara_scene::spatial::Transform;
        let map = solids(&[(0, 0)]);
        let mut occluder = TilemapOccluder2d::new()
            .with_inset(1.0)
            .with_corner_chamfer(2.0);
        let capture = occluder.capture(&map, &GlobalTransform::IDENTITY);
        assert_convex_ccw(&capture[0], 8);
        assert_eq!(
            capture[0].vertices().collect::<Vec<_>>(),
            [
                (1., 3.),
                (3., 1.),
                (7., 1.),
                (9., 3.),
                (9., 7.),
                (7., 9.),
                (3., 9.),
                (1., 7.),
            ]
            .map(|(x, y)| Vec2::new(x, y))
        );
        occluder.inset = 100.0;
        occluder.corner_chamfer = 100.0;
        let capture = occluder.capture(&map, &GlobalTransform::IDENTITY);
        assert_eq!(capture[0].min, Vec2::splat(4.5));
        assert_eq!(capture[0].max, Vec2::splat(5.5));
        assert_convex_ccw(&capture[0], 8);
        let mirrored = GlobalTransform::from_transform(
            Transform::from_rotation_z(0.3).with_scale(Vec2::new(-2.0, 1.0).extend(1.0)),
        );
        assert_convex_ccw(&occluder.capture(&map, &mirrored)[0], 8);
        occluder.corner_chamfer = 0.0;
        assert_convex_ccw(&occluder.capture(&map, &mirrored)[0], 4);
    }

    #[test]
    fn t_junction_keeps_concave_corners_and_shared_faces_square() {
        let map = solids(&[(0, 1), (1, 0), (1, 1), (2, 1)]);
        let occluder = TilemapOccluder2d::new()
            .with_inset(1.0)
            .with_corner_chamfer(2.0);
        let capture = occluder.capture(&map, &GlobalTransform::IDENTITY);
        let [left, stem, center, right] = capture.as_slice() else {
            panic!("T junction")
        };
        for end in [left, stem, right] {
            assert_convex_ccw(end, 6);
        }
        assert!(center.is_rect());
        assert_eq!(center.min, Vec2::new(10., 10.));
        assert_eq!(center.max, Vec2::new(20., 19.));
        assert_eq!(left.max.x, center.min.x);
        assert_eq!(right.min.x, center.max.x);
        assert_eq!(stem.max.y, center.min.y);
        assert!(left.vertices().any(|p| p == Vec2::new(10., 11.)));
        assert!(right.vertices().any(|p| p == Vec2::new(20., 11.)));
        assert!(stem.vertices().any(|p| p == Vec2::new(11., 10.)));
        assert!(stem.vertices().any(|p| p == Vec2::new(19., 10.)));
    }

    #[test]
    fn breach_rebuilds_neighbor_exposure_even_when_the_dirty_chunk_disappears() {
        use nara_asset::tilemap::SYNC_CHUNK_SIDE;
        for edge in [16, SYNC_CHUNK_SIDE, 0] {
            let mut map = solids(&[(edge - 1, 0), (edge, 0), (4 * SYNC_CHUNK_SIDE, 0)]);
            let occluder = TilemapOccluder2d::new()
                .with_inset(1.0)
                .with_corner_chamfer(2.0);
            let before = occluder.capture(&map, &GlobalTransform::IDENTITY);
            assert_eq!(before[0].max.x, before[1].min.x);
            assert_convex_ccw(&before[0], 6);
            map.remove_cell(TileCoord::new(edge, 0));
            let after = occluder.capture(&map, &GlobalTransform::IDENTITY);
            assert_eq!(after.len(), 2);
            assert_eq!(after[0].max.x, (edge * 10 - 1) as f32);
            assert_convex_ccw(&after[0], 8);
            assert_eq!(map.sync_revisions().lighting.last_scanned_cells, 1);
        }
    }

    #[cfg(feature = "tilemap-source-hydration")]
    #[test]
    fn source_edits_rebuild_cached_geometry_without_tile_mutations() {
        use nara_ecs::{Schedule, World};
        let mut world = World::new();
        let id = world
            .spawn((
                solids(&[(0, 0), (0, 1)]),
                TilemapOccluderSource2d::default(),
            ))
            .id();
        let mut schedule = Schedule::default();
        schedule.add_systems(hydrate_tilemap_occluders);
        let mut capture = |world: &mut World| {
            schedule.run(world);
            let runtime = world.get::<TilemapOccluder2d>(id).unwrap();
            let source = world.get::<TilemapOccluderSource2d>(id).unwrap();
            assert_eq!(
                (runtime.inset, runtime.corner_chamfer),
                (source.inset, source.corner_chamfer)
            );
            runtime.capture(
                world.get::<Tilemap>(id).unwrap(),
                &GlobalTransform::IDENTITY,
            )
        };
        assert_eq!(capture(&mut world).len(), 1);
        world.get_mut::<TilemapOccluderSource2d>(id).unwrap().inset = 1.0;
        let inset = capture(&mut world);
        assert_eq!(inset.len(), 2);
        assert_eq!(inset[0].min, Vec2::ONE);
        assert_eq!(inset[0].max.y, inset[1].min.y);
        assert!(inset[0].is_rect());
        world
            .get_mut::<TilemapOccluderSource2d>(id)
            .unwrap()
            .corner_chamfer = 2.0;
        assert_convex_ccw(&capture(&mut world)[0], 6);
        world
            .entity_mut(id)
            .insert(TilemapOccluderSource2d::default());
        let reset = capture(&mut world);
        assert_eq!(reset.len(), 1);
        assert_eq!(reset[0].min, Vec2::ZERO);
    }

    #[test]
    fn consecutive_captures_consume_only_changed_chunks_and_follow_definitions() {
        let mut map = Tilemap::new(Vec2::ONE);
        let solid = TileDefinition {
            solid: true,
            ..Default::default()
        };
        map.set_tile_definitions(&[solid, solid]);
        for (x, id) in [(0, 0), (1, 0), (64, 1)] {
            map.set_cell(TileCoord::new(x, 0), TileCell::new(TileIndex::new(id)));
        }
        let cache = TilemapOccluder2d::default();
        let capture = |map: &Tilemap| {
            cache
                .capture(map, &GlobalTransform::IDENTITY)
                .into_iter()
                .map(|rect| rect.min.x as i32)
                .collect::<Vec<_>>()
        };
        assert_eq!(capture(&map), [0, 1, 64]);
        map.remove_cell(TileCoord::new(1, 0));
        for _ in 0..2 {
            assert_eq!(capture(&map), [0, 64]);
            assert_eq!(map.sync_revisions().lighting.last_scanned_cells, 1);
        }
        let old = map.sync_revisions().logical_revision;
        map.set_tile_definitions(&[
            TileDefinition {
                one_way: true,
                ..solid
            },
            solid,
        ]);
        for _ in 0..2 {
            assert_eq!(capture(&map), [64]);
            let revisions = map.sync_revisions();
            assert!(revisions.logical_revision > old);
            assert_eq!(revisions.lighting_rev, revisions.logical_revision);
            assert_eq!(revisions.lighting.last_scanned_cells, 1);
        }
        map.set_tile_definitions(&[]);
        assert!(capture(&map).is_empty());
        map.set_tile_definitions(&[solid, solid]);
        let other = TilemapOccluder2d::default();
        assert_eq!(other.capture(&map, &GlobalTransform::IDENTITY).len(), 2);
        assert_eq!(capture(&map), [0, 64]);
    }

    #[test]
    #[cfg(panic = "unwind")]
    fn poisoned_occluder_cache_resets_and_rebuilds_cleanly() {
        let mut map = Tilemap::new(Vec2::splat(16.0));
        map.set_tile_definitions(&[TileDefinition {
            solid: true,
            ..Default::default()
        }]);
        map.set_cell(TileCoord::new(0, 0), TileCell::new(TileIndex::new(0)));
        let occluder = TilemapOccluder2d::default();
        assert_eq!(occluder.capture(&map, &GlobalTransform::IDENTITY).len(), 1);

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut cache = crate::lock_or_reset(&occluder.cache);
            cache.chunks.clear();
            panic!("simulated mid-update poison");
        }));
        assert!(panicked.is_err());
        assert!(occluder.cache.is_poisoned());

        let rebuilt = occluder.capture(&map, &GlobalTransform::IDENTITY);
        assert!(!occluder.cache.is_poisoned());
        assert_eq!(rebuilt.len(), 1);
    }
}

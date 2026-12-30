use super::{ExtractedLightOccluder2d, GlobalTransform, TilemapOccluderSource2d, contour_bounds};
use crate::tilemap::{Tilemap, TilemapConsumer, TilemapMutationLog, TilemapSnapshot};
use nara_core::{Affine2, Vec2};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
};

/// Opt in to shadows from ordinary solid tiles. Cache local vertical runs so
/// camera motion and parent transform changes never rescan the collision plane.
#[derive(Default, nara_ecs::Component)]
pub struct TilemapOccluder2d {
    /// Inward distance on exposed edges only, in local tilemap units.
    pub inset: f32,
    /// Length of the 45-degree cut along each exposed convex corner's edges.
    pub corner_chamfer: f32,
    cache: Mutex<Cache>,
    #[cfg(feature = "tilemap-source-hydration")]
    hydrated: bool,
}

#[derive(Default)]
struct Cache {
    shape: TilemapOccluderSource2d,
    epoch: u64,
    revision: u64,
    log: Option<TilemapMutationLog>,
    chunks: BTreeMap<(i32, i32), Vec<Run>>,
}

impl Cache {
    fn refresh(&mut self, map: &Tilemap, shape: TilemapOccluderSource2d, shaped: bool) -> Vec2 {
        let log = map.mutation_log();
        let mut state = log.snapshot();
        // Dirty chunks are relative to the last lighting commit. Another capture
        // may already have consumed them, in which case this cache needs a full scan.
        let reset = self.shape != shape
            || self.log.as_ref() != Some(log)
            || self.epoch != state.epoch()
            || self.revision != state.revisions().lighting_rev;
        let dirty = state.pending_lighting_chunks();
        if reset || !dirty.is_empty() {
            // A breach can expose a face in the next chunk, even when the edited
            // chunk is now empty. Corner cuts depend only on cardinal neighbors.
            let expanded;
            let dirty = if shaped && !reset {
                expanded = dirty
                    .iter()
                    .flat_map(|&(x, y)| [(x, y), (x - 1, y), (x + 1, y), (x, y - 1), (x, y + 1)])
                    .collect::<BTreeSet<_>>();
                &expanded
            } else {
                dirty
            };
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
                let mut runs = Vec::<Run>::new();
                for (&(x, y), tile) in cells {
                    scanned += 1;
                    if !tile.solid || tile.one_way {
                        continue;
                    }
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
                self.chunks.insert(key, runs);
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
    ) -> Option<ExtractedLightOccluder2d> {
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
        let mut blocker = ExtractedLightOccluder2d::rect(min, max);
        if count > 4 || affine.matrix2.x_axis.y != 0.0 || affine.matrix2.y_axis.x != 0.0 {
            blocker.polygon = Some(points.into());
        }
        Some(blocker)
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
        let Some(affine) = crate::projected_affine(global) else {
            return Vec::new();
        };
        let mut cache = match self.cache.lock() {
            Ok(guard) => guard,
            Err(err) => {
                let mut guard = err.into_inner();
                guard.log = None;
                guard.chunks.clear();
                self.cache.clear_poison();
                guard
            }
        };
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
        cache
            .chunks
            .values()
            .flatten()
            .filter_map(|run| {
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
                        return None;
                    }
                    if shape.corner_chamfer > 0.0
                        && (open.left || open.right)
                        && (open.bottom || open.top)
                    {
                        return open.chamfered(min, max, shape.corner_chamfer, affine, mirrored);
                    }
                }
                let mut points = [min, Vec2::new(max.x, min.y), max, Vec2::new(min.x, max.y)]
                    .map(|point| affine.transform_point2(point));
                let (min, max) = contour_bounds(&points)?;
                let mut blocker = ExtractedLightOccluder2d::rect(min, max);
                if !axis_aligned {
                    if mirrored {
                        points.reverse();
                    }
                    blocker.polygon = Some(points.into());
                }
                Some(blocker)
            })
            .collect()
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
                    if cache.inset != source.inset || cache.corner_chamfer != source.corner_chamfer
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
    use crate::tilemap::{TileCell, TileCoord, TileDefinition, TileIndex};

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
        assert!(left.polygon.is_none() && right.polygon.is_none());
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
        let points = blocker.polygon.as_deref().unwrap();
        assert_eq!(points.len(), count);
        for (i, &a) in points.iter().enumerate() {
            let b = points[(i + 1) % count];
            for &p in points {
                if p != a && p != b {
                    assert!((b - a).perp_dot(p - a) > 0.0, "{points:?}");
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
        assert!(center.polygon.is_none());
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
        assert!(inset[0].polygon.is_none());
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
            let mut cache = occluder.cache.lock().unwrap();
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

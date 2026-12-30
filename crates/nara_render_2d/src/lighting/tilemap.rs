use super::{ExtractedLightOccluder2d, GlobalTransform, contour_bounds};
use crate::tilemap::{Tilemap, TilemapConsumer, TilemapMutationLog};
use nara_core::Vec2;
use std::{collections::BTreeMap, sync::Mutex};

/// Opt in to shadows from ordinary solid tiles. Cache local vertical runs so
/// camera motion and parent transform changes never rescan the collision plane.
#[derive(Default, nara_ecs::Component)]
pub struct TilemapOccluder2d {
    cache: Mutex<Cache>,
    #[cfg(feature = "tilemap-source-hydration")]
    hydrated: bool,
}

#[derive(Default)]
struct Cache {
    epoch: u64,
    revision: u64,
    log: Option<TilemapMutationLog>,
    chunks: BTreeMap<(i32, i32), Vec<Run>>,
}

struct Run {
    x: i32,
    start: i32,
    end: i32,
}

impl TilemapOccluder2d {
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
        let log = map.mutation_log();
        let mut state = log.snapshot();
        // Dirty chunks are relative to the last lighting commit. Another capture
        // may already have consumed them, in which case this cache needs a full scan.
        let reset = cache.log.as_ref() != Some(log)
            || cache.epoch != state.epoch()
            || cache.revision != state.revisions().lighting_rev;
        let dirty = state.pending_lighting_chunks();
        if reset || !dirty.is_empty() {
            cache.log = Some(log.clone());
            cache.epoch = state.epoch();
            if reset {
                cache.chunks.clear();
            } else {
                for key in dirty {
                    cache.chunks.remove(key);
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
                    if let Some(last) = runs.last_mut()
                        && last.x == x
                        && last.end.checked_add(1) == Some(y)
                    {
                        last.end = y;
                    } else {
                        runs.push(Run {
                            x,
                            start: y,
                            end: y,
                        });
                    }
                }
                cache.chunks.insert(key, runs);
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
            cache.revision = state.revisions().lighting_rev;
        }
        let tile_size = state.tile_size();
        drop(state);
        let axis_aligned = affine.matrix2.x_axis.y == 0. && affine.matrix2.y_axis.x == 0.;
        cache
            .chunks
            .values()
            .flatten()
            .filter_map(|run| {
                let min = Vec2::new(run.x as f32, run.start as f32) * tile_size;
                let max = Vec2::new(run.x as f32 + 1., run.end as f32 + 1.) * tile_size;
                let points = [min, Vec2::new(max.x, min.y), max, Vec2::new(min.x, max.y)]
                    .map(|point| affine.transform_point2(point));
                let (min, max) = contour_bounds(&points)?;
                let mut blocker = ExtractedLightOccluder2d::rect(min, max);
                if !axis_aligned {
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
            Has<TilemapOccluderSource2d>,
            Has<Tilemap>,
            Option<&'static TilemapOccluder2d>,
        ),
        Or<(With<TilemapOccluderSource2d>, With<TilemapOccluder2d>)>,
    >;

    pub(crate) fn hydrate_tilemap_occluders(mut commands: Commands, occluders: Occluders<'_, '_>) {
        for (entity, source, map, cache) in &occluders {
            if source && map && cache.is_none() {
                commands.entity(entity).insert(TilemapOccluder2d {
                    hydrated: true,
                    ..Default::default()
                });
            } else if (!source || !map) && cache.is_some_and(|cache| cache.hydrated) {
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

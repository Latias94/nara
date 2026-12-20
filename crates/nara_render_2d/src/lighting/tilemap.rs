use super::{ExtractedLightOccluder2d, GlobalTransform2d};
use crate::tilemap::{Tilemap, TilemapConsumer, TilemapMutationLog};
use nara_core::Vec2;
use std::{collections::BTreeMap, sync::Mutex};

/// Opt in to shadows from ordinary solid tiles. Cache local vertical runs so
/// camera motion and parent transform changes never rescan the collision plane.
#[derive(Default, nara_ecs::Component)]
pub struct TilemapOccluder2d(Mutex<Cache>);

#[derive(Default)]
struct Cache {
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
        global: &GlobalTransform2d,
    ) -> Vec<ExtractedLightOccluder2d> {
        let mut cache = self.0.lock().unwrap_or_else(|err| err.into_inner());
        let log = map.mutation_log();
        let mut state = log.snapshot();
        let reset = cache.log.as_ref() != Some(log);
        let dirty = state
            .pending(TilemapConsumer::Lighting)
            .map(|rect| rect.chunks());
        if reset || dirty.is_some() {
            cache.log = Some(log.clone());
            cache
                .chunks
                .retain(|&key, _| !reset && !dirty.is_some_and(|r| r.contains(key)));
            let mut scanned = 0;
            for (key, cells) in state.collision_chunks() {
                if !reset && !dirty.is_some_and(|r| r.contains(key)) {
                    continue;
                }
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
            }
            state.commit(TilemapConsumer::Lighting, scanned);
        }
        drop(state);
        let affine = global.affine();
        let axis_aligned = affine.matrix2.x_axis.y == 0. && affine.matrix2.y_axis.x == 0.;
        cache
            .chunks
            .values()
            .flatten()
            .filter_map(|run| {
                let min = Vec2::new(run.x as f32, run.start as f32) * map.tile_size;
                let max = Vec2::new(run.x as f32 + 1., run.end as f32 + 1.) * map.tile_size;
                let points = [min, Vec2::new(max.x, min.y), max, Vec2::new(min.x, max.y)]
                    .map(|point| affine.transform_point2(point));
                let min = points.into_iter().reduce(Vec2::min)?;
                let max = points.into_iter().reduce(Vec2::max)?;
                if !min.is_finite() || !max.is_finite() || !min.cmplt(max).all() {
                    return None;
                }
                let mut blocker = ExtractedLightOccluder2d::rect(min, max);
                if !axis_aligned {
                    blocker.polygon = Some(points.into());
                }
                Some(blocker)
            })
            .collect()
    }
}

use nara_core::{Aabb3d, Vec3};
use nara_ecs::{EntityRef, World};
use nara_render_data::RenderLayers;
use nara_render_data_3d::AmbientCubeGrid3d;
use nara_scene::WorldOriginOffset3d;

use nara_ecs::{
    CachedQuery, Entity,
    bevy_ecs::{change_detection::Tick, world::WorldId},
};
use nara_render_data_3d::light_extraction::visible;
use std::{collections::HashMap, sync::Arc};

use super::MAX_PROBE_BYTES;

pub(super) const CUBES_PER_VIEW: usize = 16;

type GridQuery = (EntityRef<'static>, &'static AmbientCubeGrid3d);

#[derive(Default)]
pub(in crate::gpu) struct AmbientExtractor {
    query: CachedQuery<GridQuery>,
    world: Option<WorldId>,
    words: HashMap<Entity, (Tick, bool, Arc<[u32]>)>,
}

pub(in crate::gpu) struct AmbientCube {
    pub(super) bounds: Aabb3d,
    pub(super) resolution: [u32; 3],
    pub(super) words: Arc<[u32]>,
    pub(super) views: u32,
}

impl AmbientCube {
    pub(super) fn byte_size(words: usize) -> usize {
        3 * 16 + (words * size_of::<u32>()).next_multiple_of(16)
    }
}

#[derive(Default)]
pub(in crate::gpu) struct AmbientGridIssues {
    pub(in crate::gpu) invalid: u32,
    pub(in crate::gpu) capacity: u32,
}

impl AmbientExtractor {
    pub(in crate::gpu) fn capture(
        &mut self,
        world: &World,
        origin: WorldOriginOffset3d,
        views: &[Option<(RenderLayers, crate::gpu::batch::RelativeViewCull)>],
        cubes: &mut Vec<AmbientCube>,
    ) -> AmbientGridIssues {
        if self.world.replace(world.id()) != Some(world.id()) {
            self.words.clear();
        }
        self.words
            .retain(|&entity, _| world.get::<AmbientCubeGrid3d>(entity).is_some());
        let mut grids = Vec::new();
        let mut issues = AmbientGridIssues::default();
        for (entity, grid) in self.query.iter(world) {
            if !grid.enabled || !visible(&entity) {
                continue;
            }
            let exempt = nara_scene::spatial::is_origin_exempt(world, entity.id());
            let local = |point: Vec3| {
                if exempt {
                    point
                } else {
                    origin.world_f64_to_local(point.as_dvec3().to_array())
                }
            };
            let bounds = Aabb3d::new(local(grid.min), local(grid.max))
                .filter(|bounds| (bounds.max() - bounds.min()).cmpgt(Vec3::ZERO).all());
            let layers = entity.get::<RenderLayers>().copied().unwrap_or_default();
            let mask = views.iter().enumerate().fold(0u32, |mask, (index, view)| {
                mask | (u32::from(view.is_some_and(|(allow, frustum)| {
                    allow.intersects(layers)
                        && bounds.is_none_or(|bounds| frustum.intersects_aabb(bounds))
                })) << index)
            });
            if mask == 0 {
                continue;
            }
            if let Some(bounds) = bounds.filter(|_| grid.is_valid()) {
                let size = bounds.max().as_dvec3() - bounds.min().as_dvec3();
                grids.push((
                    size.x * size.y * size.z,
                    entity.id(),
                    entity
                        .get_change_ticks::<AmbientCubeGrid3d>()
                        .unwrap()
                        .changed,
                    bounds,
                    mask,
                    grid,
                ));
            } else {
                issues.invalid |= mask;
            }
        }
        // The shader takes the first covering grid for each shaded point.
        grids.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let mut counts = [0; nara_render_core::MAX_VIEWS_PER_TARGET];
        let mut bytes = 0;
        cubes.clear();
        for (_, id, tick, bounds, mask, grid) in grids {
            let size = AmbientCube::byte_size(grid.irradiance.0.len());
            let mut views = 0;
            for (i, count) in counts.iter_mut().enumerate() {
                let bit = 1 << i;
                if mask & bit == 0 {
                    continue;
                }
                if *count == CUBES_PER_VIEW || bytes + size > MAX_PROBE_BYTES {
                    issues.capacity |= bit;
                } else {
                    *count += 1;
                    views |= bit;
                }
            }
            if views != 0 {
                bytes += size;
                cubes.push(AmbientCube {
                    bounds,
                    resolution: grid.resolution.to_array(),
                    words: {
                        let current_tick = world.read_change_tick();
                        let (last, captured_same_tick, words) =
                            self.words.entry(id).or_insert_with(|| {
                                (
                                    tick,
                                    tick == current_tick,
                                    Arc::from(grid.irradiance.0.as_slice()),
                                )
                            });
                        if *last != tick || *captured_same_tick {
                            if **words != grid.irradiance.0 {
                                *words = Arc::from(grid.irradiance.0.as_slice());
                            }
                            *last = tick;
                            *captured_same_tick = tick == current_tick;
                        }
                        Arc::clone(words)
                    },
                    views,
                });
            }
        }
        issues
    }
}

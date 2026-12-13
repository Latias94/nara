use nara_core::{Aabb3d, Vec3};
use nara_ecs::{EntityRef, World};
use nara_render_data::{AmbientCubeGrid3d, RenderLayers};
use nara_scene::{WorldOriginOffset3d, spatial::Frustum};

use super::super::{CachedQuery, lighting::visible};

type GridQuery = (EntityRef<'static>, &'static AmbientCubeGrid3d);

#[derive(Default)]
pub(in crate::gpu) struct AmbientExtractor {
    query: CachedQuery<GridQuery>,
}

pub(in crate::gpu) struct AmbientCube {
    pub(super) bounds: Aabb3d,
    pub(super) resolution: [u32; 3],
    pub(super) words: Vec<u32>,
    pub(super) views: u32,
}

impl AmbientExtractor {
    pub(in crate::gpu) fn capture(
        &mut self,
        world: &World,
        origin: WorldOriginOffset3d,
        views: &[Option<(RenderLayers, Frustum)>],
        cubes: &mut Vec<AmbientCube>,
    ) {
        let mut grids = Vec::new();
        for (entity, grid) in self.query.iter(world) {
            if !grid.enabled || !visible(&entity) || !grid.is_valid() {
                continue;
            }
            let local = |point: Vec3| origin.world_f64_to_local(point.as_dvec3().to_array());
            let Some(bounds) = Aabb3d::new(local(grid.min), local(grid.max)) else {
                continue;
            };
            let size = bounds.max() - bounds.min();
            if !size.cmpgt(Vec3::ZERO).all() {
                continue;
            }
            let layers = entity.get::<RenderLayers>().copied().unwrap_or_default();
            let mask = views.iter().enumerate().fold(0u32, |mask, (index, view)| {
                mask | (u32::from(view.is_some_and(|(allow, frustum)| {
                    allow.intersects(layers) && frustum.intersects_aabb(bounds)
                })) << index)
            });
            if mask != 0 {
                grids.push((size.x * size.y * size.z, entity.id(), bounds, mask, grid));
            }
        }
        // The most local layer-matching grid wins per view.
        grids.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let mut covered = 0;
        cubes.clear();
        for (_, _, bounds, mask, grid) in grids {
            let views = mask & !covered;
            if views != 0 {
                covered |= views;
                cubes.push(AmbientCube {
                    bounds,
                    resolution: grid.resolution.to_array(),
                    words: grid.irradiance.0.clone(),
                    views,
                });
            }
        }
    }
}

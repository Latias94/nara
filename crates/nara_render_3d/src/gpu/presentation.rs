use super::{
    batch::{ViewBatches, too_small_projected},
    instances::InstanceTable,
};
use crate::presented_meshes::MeshSnapshot;
use nara_ecs::{CachedQuery, Entity, EntityHashMap, World};
use nara_render_core::{
    PresentedMeshDraw, PresentedMeshes3d, RenderFramePacket, RenderPresentationStamp, RenderTarget,
    RenderViewId, ViewDraws, gpu::TargetPresentations, runtime_integration::PresentedMeshPick3d,
};
use nara_render_data_3d::Pickable3d;
use std::{collections::HashMap, sync::Arc};

type TargetStamp = (RenderTarget, RenderPresentationStamp);

#[derive(Default)]
pub(super) struct MeshPresentation {
    enabled: bool,
    markers: CachedQuery<(Entity, &'static Pickable3d)>,
    pickable: EntityHashMap<PresentedMeshPick3d>,
    recorded: HashMap<TargetStamp, ViewDraws>,
}

impl MeshPresentation {
    pub(super) fn set_enabled(&mut self, world: &World) {
        self.enabled = world.contains_resource::<PresentedMeshes3d>();
        // Presentation can lag extraction by several frames. Copy eligibility before recording.
        self.pickable.clear();
        if self.enabled {
            for (entity, mode) in self.markers.iter(world) {
                let precision = match mode {
                    Pickable3d::Bounds => PresentedMeshPick3d::Bounds,
                    Pickable3d::Triangles => PresentedMeshPick3d::Triangles,
                };
                self.pickable.insert(entity, precision);
            }
        }
    }

    pub(super) fn abort_recording(&mut self) {
        self.recorded.clear();
    }

    pub(super) fn record(
        &mut self,
        frame: &RenderFramePacket,
        view: RenderViewId,
        instances: &InstanceTable,
        submitted: Option<(&ViewBatches, &[u32])>,
    ) {
        if !self.enabled {
            return;
        }
        let views = self.recorded.entry(key(frame)).or_default();
        let Some((batches, indices)) = submitted else {
            views.insert(view, Vec::new());
            return;
        };
        let cull = &batches.cull;
        let clip = cull.clip;
        let viewport = [
            batches.viewport.physical_width as f32,
            batches.viewport.physical_height as f32,
        ];

        let projection_scale = clip.row(1).truncate().length() * 0.5;
        let draws = batches.mesh_slots(indices).filter_map(|(slot, indirect)| {
            let draw = &instances.draws[slot];
            // Indirect draws may have deferred this test to the GPU.
            let bounds = draw.effective_bounds(cull, batches.camera.forward);
            if bounds.is_some_and(|bounds| {
                (indirect && !cull.frustum.intersects_aabb(bounds))
                    || (batches.min_screen_pixels > 0.
                        && too_small_projected(bounds, clip, viewport, batches.min_screen_pixels))
            }) {
                return None;
            }
            // Mirror cull_main in cull.wesl. Direct batches always submit the base mesh.
            let mut geometry = &draw.mesh;
            if indirect
                && draw.multi.is_some_and(|multi| multi.lod_count > 0)
                && let Some(bounds) = bounds
            {
                let center = bounds.min() * 0.5 + bounds.max() * 0.5;
                let distance = center.length();
                let w = (clip * center.extend(1.)).w.max(1e-6);
                let footprint = (bounds.max() - bounds.min()).length() * projection_scale / w;
                for level in instances.multi_lods(draw.entity) {
                    let [min_distance, max_fraction] = level.transition;
                    if !(distance >= min_distance && footprint <= max_fraction) {
                        break;
                    }
                    geometry = &level.mesh;
                }
            }
            let mesh = PresentedMeshDraw::new(
                draw.entity,
                Arc::clone(&geometry.0),
                draw.transform,
                draw.layers,
                instances.materials.get(draw.material).alpha_mode(),
                draw.double_sided,
                instances.data[slot].lod_fade(),
            );
            let mesh = match draw.instance_ordinal() {
                Some(index) => mesh.with_instance(
                    u32::try_from(index).ok()?,
                    instances.instance_revision(draw.entity),
                ),
                None => mesh,
            };
            Some(mesh.with_pickable(self.pickable.get(&draw.entity).copied()))
        });
        views.insert(view, draws.collect());
    }

    pub(super) fn collect(
        &mut self,
        frame: &RenderFramePacket,
        snapshots: &mut TargetPresentations,
    ) {
        if let Some(draws) = self.recorded.remove(&key(frame)) {
            snapshots.snapshot::<MeshSnapshot>().0.extend(draws);
        }
    }

    pub(super) fn invalidate(
        world: &World,
        target: RenderTarget,
        stamp: Option<RenderPresentationStamp>,
    ) {
        if let Some(presented) = world.get_resource::<PresentedMeshes3d>() {
            presented.invalidate(target, stamp);
        }
    }

    pub(super) fn detach(&mut self, world: &World) {
        self.markers.clear();
        self.pickable.clear();
        self.recorded.clear();
        if let Some(presented) = world.get_resource::<PresentedMeshes3d>() {
            presented.clear();
        }
    }
}

fn key(frame: &RenderFramePacket) -> TargetStamp {
    (frame.target().logical_id(), frame.presentation_stamp())
}

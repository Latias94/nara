use super::{
    batch::{ViewBatches, too_small_projected},
    instances::InstanceTable,
};
use crate::presented_meshes::MeshSnapshot;
use nara_ecs::World;
use nara_render_core::{
    PresentedMeshDraw, PresentedMeshes3d, RenderFramePacket, RenderPresentationStamp, RenderTarget,
    RenderViewId, ViewDraws, gpu::TargetPresentations,
};
use std::{collections::HashMap, sync::Arc};

type TargetStamp = (RenderTarget, RenderPresentationStamp);

#[derive(Default)]
pub(super) struct MeshPresentation {
    enabled: bool,
    recorded: HashMap<TargetStamp, ViewDraws>,
}

impl MeshPresentation {
    pub(super) fn set_enabled(&mut self, world: &World) {
        self.enabled = world.contains_resource::<PresentedMeshes3d>();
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
        let clip = batches.camera.mapping.world_to_clip_matrix();
        let viewport = [
            batches.viewport.physical_width as f32,
            batches.viewport.physical_height as f32,
        ];
        let draws = batches.mesh_slots(indices).filter_map(|slot| {
            let draw = &instances.draws[slot];
            // Indirect draws may have deferred this test to the GPU.
            if batches.min_screen_pixels > 0.0
                && draw.bounds.is_some_and(|bounds| {
                    too_small_projected(bounds, clip, viewport, batches.min_screen_pixels)
                })
            {
                return None;
            }
            Some(PresentedMeshDraw::new(
                draw.entity,
                Arc::clone(&draw.mesh.0),
                draw.transform,
                draw.layers,
                instances.materials.get(draw.material).alpha_mode(),
                draw.double_sided,
                instances.data[slot].lod_fade(),
            ))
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
        self.recorded.clear();
        if let Some(presented) = world.get_resource::<PresentedMeshes3d>() {
            presented.clear();
        }
    }
}

fn key(frame: &RenderFramePacket) -> TargetStamp {
    (frame.target().logical_id(), frame.presentation_stamp())
}

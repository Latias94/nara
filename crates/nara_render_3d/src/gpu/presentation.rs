use super::instances::InstanceTable;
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
        slots: impl Iterator<Item = usize>,
    ) {
        if !self.enabled {
            return;
        }
        let draws = slots.map(|slot| {
            let draw = &instances.draws[slot];
            PresentedMeshDraw::new(
                draw.entity,
                Arc::clone(&draw.mesh.0),
                draw.transform,
                draw.layers,
                instances.materials.get(draw.material).alpha_mode(),
                draw.double_sided,
                instances.data[slot].lod_fade(),
            )
        });
        self.recorded
            .entry(key(frame))
            .or_default()
            .insert(view, draws.collect());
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

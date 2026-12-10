use super::instances::InstanceTable;
use nara_ecs::World;
pub use nara_render_core::scene3d::{PresentedMeshDraw, PresentedMeshes3d};
use nara_render_core::scene3d::{TargetMeshes, ViewDraws};
use nara_render_core::{
    RenderFramePacket, RenderPresentationStamp, RenderTarget, RenderViewId, ViewLoadOp,
};
use std::{collections::HashMap, sync::Arc};

type TargetStamp = (RenderTarget, RenderPresentationStamp);

#[derive(Default)]
pub(super) struct MeshPresentation {
    enabled: bool,
    recorded: HashMap<TargetStamp, ViewDraws>,
    pending: HashMap<TargetStamp, TargetMeshes>,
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

    fn capture(&mut self, frame: &RenderFramePacket) -> TargetMeshes {
        let mut recorded = self.recorded.remove(&key(frame)).unwrap_or_default();
        let views = frame.views();
        let start = views
            .iter()
            .rposition(|view| matches!(view.load, ViewLoadOp::Clear(_)))
            .unwrap_or(0);
        let views: ViewDraws = views[start..]
            .iter()
            .filter(|view| view.mapping_3d().is_some())
            .map(|view| (view.id, recorded.remove(&view.id).unwrap_or_default()))
            .collect();
        let registration = frame.image_registration().cloned();
        let epoch = frame.presentation_epoch().cloned();
        TargetMeshes::new(
            frame.presentation_stamp(),
            frame.world_origin_offset(),
            views,
            move || {
                epoch.as_ref().is_none_or(|epoch| epoch.is_live())
                    && registration.as_ref().is_none_or(|image| image.is_live())
            },
        )
    }

    pub(super) fn window_submitted(&mut self, frame: &RenderFramePacket) {
        if self.enabled {
            let capture = self.capture(frame);
            self.pending.insert(key(frame), capture);
        }
    }

    pub(super) fn discard(&mut self, target: RenderTarget, stamp: RenderPresentationStamp) {
        self.pending.remove(&(target, stamp));
    }

    pub(super) fn present_window(&mut self, world: &World, frame: &RenderFramePacket) {
        let key = key(frame);
        if let Some(capture) = self.pending.remove(&key)
            && let Some(presented) = world.get_resource::<PresentedMeshes3d>()
        {
            presented.publish(key.0, capture);
        }
    }

    pub(super) fn submit_image(&mut self, world: &World, frame: &RenderFramePacket) {
        if let Some(presented) = world.get_resource::<PresentedMeshes3d>() {
            let capture = self.capture(frame);
            presented.publish(frame.target().logical_id(), capture);
        }
    }

    pub(super) fn invalidate(
        &mut self,
        world: &World,
        target: RenderTarget,
        stamp: Option<RenderPresentationStamp>,
    ) {
        self.pending.retain(|(window, _), _| *window != target);
        if let Some(presented) = world.get_resource::<PresentedMeshes3d>() {
            presented.invalidate(target, stamp);
        }
    }

    pub(super) fn detach(&mut self, world: &World) {
        self.pending.clear();
        self.recorded.clear();
        if let Some(presented) = world.get_resource::<PresentedMeshes3d>() {
            presented.clear();
        }
    }
}

fn key(frame: &RenderFramePacket) -> TargetStamp {
    (frame.target().logical_id(), frame.presentation_stamp())
}

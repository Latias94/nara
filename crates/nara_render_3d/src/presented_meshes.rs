use nara_ecs::World;
use nara_render_core::{
    PresentedMeshes3d, RenderFramePacket, TargetMeshes, ViewDraws, ViewLoadOp,
    gpu::TargetPresentation,
};

#[derive(Default)]
pub(crate) struct MeshSnapshot(pub(crate) ViewDraws);

impl TargetPresentation for MeshSnapshot {
    fn publish(mut self, world: &World, frame: &RenderFramePacket) {
        let Some(presented) = world.get_resource::<PresentedMeshes3d>() else {
            return;
        };
        let views = frame.views();
        let start = views
            .iter()
            .rposition(|view| matches!(view.load, ViewLoadOp::Clear(_)))
            .unwrap_or(0);
        let draws = views[start..]
            .iter()
            .filter_map(|view| self.0.remove(&view.id).map(|draws| (view.id, draws)))
            .collect();
        let registration = frame.image_registration().cloned();
        let epoch = frame.presentation_epoch().cloned();
        presented.publish(
            frame.target().logical_id(),
            TargetMeshes::new(
                frame.presentation_stamp(),
                frame.world_origin_offset(),
                draws,
                move || {
                    epoch.as_ref().is_none_or(|epoch| epoch.is_live())
                        && registration.as_ref().is_none_or(|image| image.is_live())
                },
            ),
        );
    }
}

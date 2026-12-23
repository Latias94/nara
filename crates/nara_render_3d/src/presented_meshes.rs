use nara_ecs::World;
use nara_render_core::{PresentedMeshes3d, RenderFramePacket, ViewDraws, gpu::TargetPresentation};

#[derive(Default)]
pub(crate) struct MeshSnapshot(pub(crate) ViewDraws);

impl TargetPresentation for MeshSnapshot {
    fn publish(self, world: &World, frame: &RenderFramePacket) {
        let Some(presented) = world.get_resource::<PresentedMeshes3d>() else {
            return;
        };
        presented.publish(
            frame.presentation_target(),
            nara_render_3d_extract::visibility::presented_meshes(frame, self.0),
        );
    }
}

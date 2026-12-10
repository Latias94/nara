pub use nara_render_core::gpu::post_process::{
    DepthOfFieldPass, DepthOfFieldSettings, MotionBlurPass, MotionBlurSettings, SsrPass,
    SsrSettings, TaaPass, TaaSettings,
};
use nara_render_core::{
    gpu::{PostProcessStage, RenderPassRegistry},
    graph::{GraphError, PassId},
};

use crate::Render3dShared;

/// Installs SSR, depth of field, motion blur, and TAA in view order before tone mapping.
/// [`crate::Render3dPlugin`] calls this automatically. Custom hosts with a [`crate::Gpu3dPass`]
/// can call it on their registry. Attach a settings component to an eligible camera to opt in.
/// [`TaaSettings`] enables motion vectors and the default eight-sample [`crate::TemporalJitter3d`]
/// sequence. Add an explicit jitter component to override the sequence or disable jitter.
/// [`MotionBlurSettings`] also enables motion vectors and leaves jitter under camera control.
pub fn register_camera_post_process(registry: &mut RenderPassRegistry) -> Result<(), GraphError> {
    let stage = PostProcessStage::AfterView;
    let depth = Render3dShared::DEPTH_LABEL;
    let velocity = Render3dShared::VELOCITY_LABEL;
    registry.register_post_process(
        PassId("nara.3d.ssr"),
        stage,
        SsrPass::new([
            depth,
            Render3dShared::SSR_SURFACE_LABEL,
            Render3dShared::SSR_F0_LABEL,
            Render3dShared::SSR_ENVIRONMENT_LABEL,
        ]),
    )?;
    registry.register_post_process(
        PassId("nara.3d.depth_of_field"),
        stage,
        DepthOfFieldPass::new([depth]),
    )?;
    registry.register_post_process(
        PassId("nara.3d.motion_blur"),
        stage,
        MotionBlurPass::new([depth, velocity]),
    )?;
    registry.register_post_process(
        PassId("nara.3d.taa"),
        stage,
        TaaPass::new([depth, velocity]),
    )
}

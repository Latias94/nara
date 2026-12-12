//! Camera-space effects composed after each 3D view and before tone mapping.

mod camera;

pub use camera::{DepthOfFieldPass, MotionBlurPass, SsrPass, TaaPass};
use nara_render_core::{
    gpu::{PostProcessStage, RenderPassRegistry},
    graph::{GraphError, PassId},
};

use nara_render_3d::{Gpu3dPass, ReflectanceReplay, Render3dShared};

/// Stock material replay inputs for SSR in a custom 3D pipeline.
pub const REFLECTANCE_REPLAY: ReflectanceReplay = ReflectanceReplay {
    full_pbr: include_str!(concat!(env!("OUT_DIR"), "/reflectance_full.wgsl")),
    lean_pbr: include_str!(concat!(env!("OUT_DIR"), "/reflectance_lean.wgsl")),
    unlit: include_str!(concat!(env!("OUT_DIR"), "/reflectance_unlit.wgsl")),
};

#[allow(dead_code)]
mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
}

/// Installs SSR, depth of field, motion blur, and TAA in view order before tone mapping.
/// The engine facade calls this automatically. Custom hosts can call it on their registry.
/// Attach a settings component to an eligible camera to opt in.
/// [`nara_render_data::TaaSettings`] enables motion vectors and the default eight-sample [`nara_render_3d::TemporalJitter3d`]
/// sequence. Add an explicit jitter component to override the sequence or disable jitter.
/// [`nara_render_data::MotionBlurSettings`] also enables motion vectors and leaves jitter under camera control.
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
    )?;
    if let Some(pass) =
        registry.view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
    {
        pass.set_reflectance_replay(REFLECTANCE_REPLAY);
    }
    Ok(())
}

//! Camera-space effects composed after each 3D view and before tone mapping.

mod camera;

pub use camera::{DepthOfFieldPass, MotionBlurPass, SsrPass, TaaPass};
use nara_render_core::{
    gpu::{PostProcessStage, RenderPassRegistry},
    graph::{GraphError, PassId},
};

use nara_pbr_shader::MaterialLayoutTier;
use nara_render_core::gpu::post_process::{DEPTH_LABEL, VELOCITY_LABEL};

pub const SSR_SURFACE_LABEL: &str = "3d.ssr.surface";
pub const SSR_F0_LABEL: &str = "3d.ssr.f0";
pub const SSR_ENVIRONMENT_LABEL: &str = "3d.ssr.environment";

/// Stock material replay inputs for the screen-space reflection pass.
pub fn reflectance_replay(tier: MaterialLayoutTier) -> &'static str {
    match tier {
        MaterialLayoutTier::FullPbr => {
            include_str!(concat!(env!("OUT_DIR"), "/reflectance_full.wgsl"))
        }
        MaterialLayoutTier::LeanPbr => {
            include_str!(concat!(env!("OUT_DIR"), "/reflectance_lean.wgsl"))
        }
        MaterialLayoutTier::UnlitCustom => {
            include_str!(concat!(env!("OUT_DIR"), "/reflectance_unlit.wgsl"))
        }
    }
}

#[allow(dead_code)]
mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
}

/// Installs SSR, depth of field, motion blur, and TAA in view order before tone mapping.
/// The stock 3D renderer installs these passes. Custom pipelines can install them on their registry.
/// Attach a settings component to an eligible camera to opt in.
/// [`nara_render_data::TaaSettings`] enables motion vectors and the default eight-sample [`nara_render_data::TemporalJitter3d`]
/// sequence. Add an explicit jitter component to override the sequence or disable jitter.
/// [`nara_render_data::MotionBlurSettings`] also enables motion vectors and leaves jitter under camera control.
pub fn register_camera_post_process(registry: &mut RenderPassRegistry) -> Result<(), GraphError> {
    let stage = PostProcessStage::AfterView;
    let depth = DEPTH_LABEL;
    let velocity = VELOCITY_LABEL;
    registry.register_post_process(
        PassId("nara.3d.ssr"),
        stage,
        SsrPass::new([
            depth,
            SSR_SURFACE_LABEL,
            SSR_F0_LABEL,
            SSR_ENVIRONMENT_LABEL,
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
    Ok(())
}

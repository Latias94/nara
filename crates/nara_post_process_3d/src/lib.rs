//! Camera-space effects composed after each 3D view and before tone mapping.

mod camera;
pub mod multi_pass;
mod stylized;

pub use camera::{
    DepthOfFieldPass, MotionBlurPass, SsrPass, SsrRuntimeStatus, SsrTracingBackend, TaaPass,
};
pub use multi_pass::{MultiPassEffect, MultiPassInput, MultiPassScratchSpec, MultiPassStage};
pub use nara_render_data_3d::{InkCreaseSettings3d, PainterlySettings3d};
pub use stylized::{InkCreasePass3d, PainterlyPass3d};

pub mod prelude {
    pub use crate::{
        DepthOfFieldPass, InkCreasePass3d, InkCreaseSettings3d, MotionBlurPass, MultiPassEffect,
        MultiPassInput, MultiPassScratchSpec, MultiPassStage, POST_PROCESS_3D_PLUGIN_ID,
        PainterlyPass3d, PainterlySettings3d, PostProcess3dPlugin, SsrPass, SsrRuntimeStatus,
        SsrTracingBackend, TaaPass, register_camera_post_process,
    };
    pub use nara_render_data_3d::{
        DepthOfFieldSettings, MotionBlurSettings, MotionVectors3d, SsrSettings, TaaSettings,
        TemporalJitter3d,
    };
}
use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_render_3d::{Gpu3dPass, RENDER_3D_CORE_PLUGIN_ID, Render3dShared};
use nara_render_core::{
    ViewPipelineId,
    gpu::{PostProcessStage, RenderPassRegistry, WgpuRenderError},
    graph::PassId,
};

pub const POST_PROCESS_3D_PLUGIN_ID: PluginId = PluginId::new("nara.post_process.3d");

/// Installs camera effects for the stock 3D pipeline.
#[derive(Debug, Default)]
pub struct PostProcess3dPlugin;

impl Plugin for PostProcess3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(POST_PROCESS_3D_PLUGIN_ID, PluginCategory::Render)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
                .requires_plugins(&[RENDER_3D_CORE_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.init_resource::<SsrRuntimeStatus>()?;
        #[cfg(not(target_family = "wasm"))]
        Gpu3dPass::install_rt_scene(app)?;
        let world = app.world_mut()?;
        let pipeline = ViewPipelineId::RENDER_3D;
        world
            .get_non_send_mut::<RenderPassRegistry>()
            .ok_or(CameraPostProcessRegistrationError::Missing3dPipeline(
                pipeline,
            ))
            .and_then(|mut registry| register_camera_post_process(&mut registry, pipeline))
            .map_err(|error| PluginError::SetupFailed {
                plugin: POST_PROCESS_3D_PLUGIN_ID,
                message: error.to_string(),
            })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CameraPostProcessRegistrationError {
    #[error("no Gpu3dPass registered for {0:?}")]
    Missing3dPipeline(ViewPipelineId),
    #[error(transparent)]
    Registration(#[from] WgpuRenderError),
}

mod builtin {
    include!(concat!(env!("OUT_DIR"), "/builtins.rs"));
}

/// Installs SSR, depth of field, motion blur, TAA, painterly filtering, and ink before tone mapping.
/// The target pipeline must already be owned by a [`Gpu3dPass`]. Attach a settings component to a
/// camera routed to that pipeline to opt in. Initialize [`SsrRuntimeStatus`] in custom worlds
/// for backend diagnostics.
/// [`nara_render_data_3d::TaaSettings`] enables motion vectors and the default eight-sample [`nara_render_data_3d::TemporalJitter3d`]
/// sequence. Add an explicit jitter component to override the sequence or disable jitter.
/// [`nara_render_data_3d::MotionBlurSettings`] also enables motion vectors and leaves jitter under camera control.
pub fn register_camera_post_process(
    registry: &mut RenderPassRegistry,
    pipeline: ViewPipelineId,
) -> Result<(), CameraPostProcessRegistrationError> {
    if registry.view_pass_mut::<Gpu3dPass>(pipeline).is_none() {
        return Err(CameraPostProcessRegistrationError::Missing3dPipeline(
            pipeline,
        ));
    }
    let mut effects = RenderPassRegistry::default();
    let stage = PostProcessStage::AfterView;
    let depth = Render3dShared::DEPTH_LABEL;
    let velocity = Render3dShared::VELOCITY_LABEL;
    effects
        .register_pipeline_post_process(
            pipeline,
            PassId("nara.3d.ssr"),
            PostProcessStage::BeforeTransparent,
            SsrPass::new([
                Render3dShared::SSR_DEPTH_LABEL,
                Render3dShared::SSR_SURFACE_LABEL,
                Render3dShared::SSR_F0_LABEL,
                Render3dShared::SSR_ENVIRONMENT_LABEL,
            ]),
        )
        .map_err(WgpuRenderError::from)?;
    // Resolve temporal subpixel jitter before spatial depth-of-field and motion blur.
    effects
        .register_pipeline_post_process(
            pipeline,
            PassId("nara.3d.taa"),
            stage,
            TaaPass::new([depth, velocity, Render3dShared::REACTIVE_MASK_LABEL]),
        )
        .map_err(WgpuRenderError::from)?;
    effects
        .register_pipeline_post_process(
            pipeline,
            PassId("nara.3d.depth_of_field"),
            stage,
            DepthOfFieldPass::new([depth]),
        )
        .map_err(WgpuRenderError::from)?;
    effects
        .register_pipeline_post_process(
            pipeline,
            PassId("nara.3d.motion_blur"),
            stage,
            MotionBlurPass::new([depth, velocity]),
        )
        .map_err(WgpuRenderError::from)?;
    effects
        .register_pipeline_post_process(
            pipeline,
            PassId("nara.3d.painterly"),
            stage,
            PainterlyPass3d::default(),
        )
        .map_err(WgpuRenderError::from)?;
    effects
        .register_pipeline_post_process(
            pipeline,
            PassId("nara.3d.ink_crease"),
            stage,
            InkCreasePass3d::default(),
        )
        .map_err(WgpuRenderError::from)?;
    registry.append(&mut effects)?;
    registry
        .view_pass_mut::<Gpu3dPass>(pipeline)
        .expect("validated 3D pipeline")
        .add_depth_effect_diagnostics(camera::DOF_DIAGNOSTICS);
    Ok(())
}

enum Coverage {
    Full,
    Viewport,
}
impl Coverage {
    fn load(self) -> wgpu::LoadOp<wgpu::Color> {
        match self {
            Self::Full => wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            Self::Viewport => wgpu::LoadOp::Load,
        }
    }
}
#[test]
fn intermediate_targets_discard_and_viewports_preserve_neighbors() {
    assert_eq!(
        Coverage::Full.load(),
        wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
    );
    assert_eq!(Coverage::Viewport.load(), wgpu::LoadOp::Load);
}

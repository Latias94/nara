//! Camera-space effects composed after each 3D view and before tone mapping.

#![forbid(unsafe_code)]

mod camera;
#[cfg(not(target_family = "wasm"))]
pub mod external_upscaler;
pub mod multi_pass;
mod stylized;
mod uniform_pages;
mod water_lens;

pub use camera::{
    BuiltinReconstruction, DepthOfFieldPass, MotionBlurPass, RcasPass, SsrPass, SsrRuntimeStatus,
    SsrTracingBackend,
};
pub use multi_pass::{MultiPassEffect, MultiPassInput, MultiPassScratchSpec, MultiPassStage};
pub use nara_render_data_3d::{InkCreaseSettings3d, PainterlySettings3d, WaterLensSettings3d};
pub use stylized::{InkCreasePass3d, PainterlyPass3d};
// Water-2A
pub use water_lens::{
    WaterLensBindingStats, WaterLensPass3d, WetLensStepInput, WetLensTracker, WetLensViewState,
};

pub mod prelude {
    pub use crate::{
        DepthOfFieldPass, InkCreasePass3d, InkCreaseSettings3d, MotionBlurPass, MultiPassEffect,
        MultiPassInput, MultiPassScratchSpec, MultiPassStage, POST_PROCESS_3D_PLUGIN_ID,
        PainterlyPass3d, PainterlySettings3d, PostProcess3dPlugin, RcasPass, SsrPass,
        SsrRuntimeStatus, SsrTracingBackend, WaterLensBindingStats, WaterLensPass3d,
        WaterLensSettings3d, register_camera_post_process,
    };
    pub use nara_render_data_3d::{
        AdmissionPolicy, DepthOfFieldSettings, MotionBlurSettings, MotionVectors3d,
        RenderScalePolicy, SsrSettings, TaaSettings, TemporalJitter3d, TemporalUpscaler,
        UpscalerPreference,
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
    let commits = camera::SsrCommits::default();
    let water_lens_commits = water_lens::WaterLensCommits::default();
    let stage = PostProcessStage::AfterView;
    let depth = Render3dShared::DEPTH_LABEL;
    let velocity = Render3dShared::VELOCITY_LABEL;
    let dof = DepthOfFieldPass::new([depth]);
    let diagnostics = dof.diagnostics();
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
            ])
            .with_commits(commits.clone()),
        )
        .map_err(WgpuRenderError::from)?;
    // Resolve temporal subpixel jitter before spatial depth-of-field and motion blur.
    effects
        .register_pipeline_post_process(pipeline, PassId("nara.3d.rcas"), stage, RcasPass::new())
        .map_err(WgpuRenderError::from)?;
    effects
        .register_pipeline_post_process(pipeline, PassId("nara.3d.depth_of_field"), stage, dof)
        .map_err(WgpuRenderError::from)?;
    effects
        .register_pipeline_post_process(
            pipeline,
            PassId("nara.3d.motion_blur"),
            stage,
            MotionBlurPass::new([depth, velocity]),
        )
        .map_err(WgpuRenderError::from)?;
    // Water-2A: Curved waterline meniscus & wet-lens emergence in Display space (0 scratch, 0 depth).
    effects
        .register_pipeline_post_process(
            pipeline,
            PassId("nara.3d.water_lens"),
            stage,
            WaterLensPass3d::new(water_lens_commits.clone()),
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
    registry.set_reconstruction_factory(|| Box::new(BuiltinReconstruction::camera_kernel()));
    let pass = registry
        .view_pass_mut::<Gpu3dPass>(pipeline)
        .expect("validated 3D pipeline");
    pass.register_feature(commits);
    pass.register_feature(water_lens_commits);
    pass.register_feature(diagnostics);
    Ok(())
}

enum Coverage {
    Full,
    Viewport,
}
impl Coverage {
    fn for_target(
        viewport: nara_render_core::ViewportRect,
        attachment: nara_render_core::Extent2d,
    ) -> Self {
        if Some(viewport) == nara_render_core::ViewportRect::from_extent(attachment) {
            Self::Full
        } else {
            Self::Viewport
        }
    }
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

#[test]
fn full_coverage_requires_matching_extent_and_origin() {
    use nara_render_core::{Extent2d, ViewportRect};
    let extent = Extent2d::new(80, 64).unwrap();
    let load =
        |x, y, w, h| Coverage::for_target(ViewportRect::new(x, y, w, h).unwrap(), extent).load();
    assert_eq!(
        load(0, 0, 80, 64),
        wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
    );
    assert_eq!(load(0, 0, 79, 64), wgpu::LoadOp::Load);
    assert_eq!(load(1, 0, 79, 64), wgpu::LoadOp::Load);
    assert_eq!(load(0, 1, 80, 63), wgpu::LoadOp::Load);
}

fn supports_resolved_depth(gpu: &nara_render_core::gpu::GpuContext) -> bool {
    gpu.format_features(wgpu::TextureFormat::Depth32Float)
        .allowed_usages
        .contains(wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT)
}

fn camera_view(
    context: &nara_render_core::gpu::RenderPassContext<'_>,
    graph: nara_render_core::gpu::GraphPass<'_>,
    render_domain: bool,
    needs_depth: bool,
) -> Result<
    (
        nara_render_core::RenderViewId,
        nara_render_core::gpu::ViewFrameContext3d,
    ),
    WgpuRenderError,
> {
    use nara_render_core::gpu::{post_process::HDR_SCENE_FORMAT, validate_viewport};
    let id = context
        .active_view_id()
        .ok_or(WgpuRenderError::InvalidTarget(
            "missing post-process camera",
        ))?;
    let mut view = *context
        .view_frame_context_3d(id)
        .ok_or(WgpuRenderError::InvalidTarget("missing 3D camera context"))?;
    let color = graph.read(0)?.target;
    if needs_depth {
        let depth = graph.read(1)?.target;
        let render = render_region(context, &view)?;
        if !depth.format.has_depth_aspect() || depth.extent != render.allocation {
            return Err(WgpuRenderError::InvalidTarget("incompatible camera depth"));
        }
        validate_viewport(render.active, depth.extent)?;
    }
    let output = graph.write(0)?.target;
    let plan = context
        .resolved_view_plan()
        .filter(|p| p.reconstruction != nara_render_core::gpu::ReconstructionMode::Identity);
    if let Some(plan) = plan {
        let r = plan.resolution;
        view.viewport = if render_domain {
            r.render_rect
        } else {
            r.display_rect
        };
        view.attachment_extent = if render_domain {
            r.render_allocation
        } else {
            r.display_allocation
        };
        view.jitter_pixels = plan.sampling.current.jitter_pixels;
        let region = nara_render_core::ImageRegion {
            active: view.viewport,
            allocation: view.attachment_extent,
        };
        let (lo, hi) = region.texel_center_clamp_bounds();
        view.scene_color_bounds = nara_core::Vec4::new(lo.x, lo.y, hi.x, hi.y);
    } else if Some(view.viewport) != context.active_viewport() {
        return Err(WgpuRenderError::InvalidTarget("missing camera viewport"));
    }
    if color.format != HDR_SCENE_FORMAT
        || output.format != HDR_SCENE_FORMAT
        || output.extent != view.attachment_extent
        || color.extent != output.extent
    {
        return Err(WgpuRenderError::InvalidTarget(
            "incompatible HDR color, depth or camera viewport",
        ));
    }
    validate_viewport(view.viewport, output.extent)?;
    Ok((id, view))
}

fn render_region(
    context: &nara_render_core::gpu::RenderPassContext<'_>,
    view: &nara_render_core::gpu::ViewFrameContext3d,
) -> Result<nara_render_core::ImageRegion, WgpuRenderError> {
    let mut region = nara_render_core::ImageRegion {
        active: view.viewport,
        allocation: view.attachment_extent,
    };
    if let Some(p) = context.resolved_view_plan()
        && p.reconstruction != nara_render_core::gpu::ReconstructionMode::Identity
    {
        region.active = p.resolution.render_rect;
        region.allocation = p.resolution.render_allocation;
    }
    nara_render_core::gpu::RegionUniform::try_from(region)
        .map_err(|_| WgpuRenderError::InvalidTarget("invalid geometry region"))?;
    Ok(region)
}
fn geometry_jitter(
    context: &nara_render_core::gpu::RenderPassContext<'_>,
    view: &nara_render_core::gpu::ViewFrameContext3d,
) -> [f32; 2] {
    if context.scene_color_dejittered()
        || context.resolved_view_plan().is_some_and(|p| {
            p.reconstruction != nara_render_core::gpu::ReconstructionMode::Identity
        })
    {
        view.jitter_pixels.to_array()
    } else {
        [0.; 2]
    }
}

fn geometry_uniform(
    context: &nara_render_core::gpu::RenderPassContext<'_>,
    view: &nara_render_core::gpu::ViewFrameContext3d,
) -> Result<nara_render_core::gpu::RegionUniform, WgpuRenderError> {
    render_region(context, view)?
        .try_into()
        .map_err(|_| WgpuRenderError::InvalidTarget("invalid geometry region"))
}

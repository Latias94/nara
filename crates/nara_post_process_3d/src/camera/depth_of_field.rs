use super::*;
use nara_render_3d::{FeatureDescriptor, RenderFeature3d, RenderFeature3dStage};
use nara_render_core::{RenderPresentationStamp, RenderTarget};
use std::sync::{Arc, Mutex};

/// Gathers near- and far-field HDR bokeh before tone mapping. The label is resolved depth.
pub struct DepthOfFieldPass(CameraPostAdapter<DepthOfFieldSettings, 1, DofWarning>);
delegate_camera_post_pass!(DepthOfFieldPass);
impl DepthOfFieldPass {
    #[must_use]
    pub fn new(labels: [&'static str; 1]) -> Self {
        Self(CameraPostAdapter::build(
            labels,
            None,
            Kernel::DepthOfField,
            DofWarning::default(),
        ))
    }
    pub(crate) fn diagnostics(&self) -> DofWarning {
        self.0.state.clone()
    }
}
const DOF_DEMAND: &str = "nara.3d.dof.resolved_depth";

fn dof_active(settings: &DepthOfFieldSettings) -> bool {
    settings.enabled && bounded(settings.max_blur_px, 0.0, 48.0) >= 0.5
}

#[derive(Default, Clone)]
pub(crate) struct DofWarning(Arc<Mutex<DepthRequests>>);
#[derive(Default)]
struct DepthRequests {
    warned: bool,
    pending: std::collections::HashSet<(RenderTarget, RenderPresentationStamp, RenderViewId)>,
    #[cfg(test)]
    warnings: usize,
}

// The graph can remove a candidate before it reaches the post-process planner
// (no HDR scene) or recorder (no resolved depth producer). Check only submitted
// targets and share the warning latch with that pipeline's pass instance.
impl RenderFeature3d for DofWarning {
    fn name(&self) -> &'static str {
        "3d.post.dof_warning"
    }

    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
    }
    fn is_active_for_view(&self, _: &nara_render_core::ExtractedView) -> bool {
        false
    }
    fn begin_frame_extraction(&mut self, world: &World, frames: &[&RenderFramePacket], _: bool) {
        let mut state = lock(&self.0);
        state.pending.clear();
        if state.warned {
            return;
        }
        for frame in frames {
            for view in frame.views() {
                if view.mapping_3d().is_some()
                    && <CameraPostAdapter<DepthOfFieldSettings, 1, DofWarning> as CameraEffect<
                        DepthOfFieldSettings,
                    >>::resolve(world, frame, view)
                    .is_some_and(dof_active)
                {
                    state.pending.insert((
                        frame.logical_target(),
                        frame.presentation_stamp(),
                        view.id,
                    ));
                }
            }
        }
    }
    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        let mut state = lock(&self.0);
        if state.pending.is_empty() {
            return;
        }
        let missing = frame.views().iter().any(|view| {
            state
                .pending
                .remove(&(frame.logical_target(), frame.presentation_stamp(), view.id))
        });
        drop(state);
        if missing && submitted && frame.image_registration().is_none_or(|r| r.is_live()) {
            self.warn();
        }
    }
}
impl DofWarning {
    #[cfg(test)]
    pub(super) fn warnings(&self) -> usize {
        lock(&self.0).warnings
    }
    pub(super) fn inputs_available(&self, hdr: bool, depth: bool) -> bool {
        if hdr && depth {
            return true;
        }
        self.warn();
        false
    }
    pub(super) fn warn(&self) -> bool {
        let mut state = lock(&self.0);
        if state.warned {
            return false;
        }
        state.warned = true;
        #[cfg(test)]
        {
            state.warnings += 1;
        }
        drop(state);
        nara_app::diagnostics::emit_diagnostic_to_tracing(&nara_core::Diagnostic {
            severity: nara_core::DiagnosticSeverity::Warning,
            code: Some("dof_missing_inputs".into()),
            message:
                "Depth of field requires HDR scene color and resolved depth from the same view."
                    .into(),
            location: None,
        });
        true
    }
}
pub(super) fn coc_radius_scale(
    projection: Mat4,
    viewport: ViewportRect,
    focal_length: f32,
    focus: f32,
    f_stop: f32,
) -> f32 {
    let sensor_height = 2.0 * focal_length / projection.y_axis.y.abs();
    let pixels_per_meter =
        if projection.z_axis.w != 0.0 && sensor_height.is_finite() && sensor_height > 0.0 {
            viewport.physical_height as f32 / sensor_height
        } else {
            viewport.physical_width as f32 / 0.036
        };
    // Convert the thin-lens circle's diameter in meters to a radius in physical pixels.
    focal_length * focal_length * pixels_per_meter / (2.0 * f_stop * (focus - focal_length))
}

pub(super) fn tilt_parameters(
    settings: DepthOfFieldSettings,
    hook: Option<(nara_render_data::TiltShiftHook, f32)>,
) -> ([f32; 4], [f32; 2], f32) {
    let finite = |x: f32, fallback| if x.is_finite() { x } else { fallback };
    let height = bounded(settings.focus_band_height, 0.0, 1.0);
    let (center, half_width, feather, weight) = if height > 0.0 {
        (
            finite(settings.focus_band_center_y, 0.5).clamp(0.0, 1.0),
            height * 0.5,
            0.35,
            1.0,
        )
    } else if let Some((hook, weight)) = hook.filter(|(h, _)| h.is_valid()) {
        (
            hook.center_y,
            hook.half_width.clamp(0.0, 1.0),
            hook.feather,
            bounded(weight, 0.0, 1.0),
        )
    } else {
        (0.5, 0.0, 0.35, 0.0)
    };
    let angle = finite(settings.tilt_angle_radians, 0.0).clamp(-1.2, 1.2);
    let scales =
        [settings.near_blur_scale, settings.far_blur_scale].map(|x| finite(x, 1.0).clamp(0.0, 4.0));
    ([angle, center, half_width, feather], scales, weight)
}

impl CameraEffect<DepthOfFieldSettings> for CameraPostAdapter<DepthOfFieldSettings, 1, DofWarning> {
    type Settings = DepthOfFieldSettings;
    const KIND: Kernel = Kernel::DepthOfField;
    const LABEL: &'static str = "3d.depth_of_field";
    fn capture(_: &World, settings: DepthOfFieldSettings) -> DepthOfFieldSettings {
        settings
    }
    const DEMANDS: &'static [&'static str] = &[DOF_DEMAND];
    fn active(settings: &DepthOfFieldSettings) -> bool {
        dof_active(settings)
    }
    fn inputs_available(&self, hdr: bool, depth: bool) -> bool {
        self.state.inputs_available(hdr, depth)
    }
    fn missing_inputs(&self) {
        self.state.warn();
    }
    fn reset(&mut self) {
        *lock(&self.state.0) = DepthRequests::default();
    }
    fn resolve<'a>(
        world: &'a World,
        frame: &'a RenderFramePacket,
        view: &nara_render_core::ExtractedView,
    ) -> Option<&'a DepthOfFieldSettings> {
        if frame.post_process_mode() == nara_render_core::PostProcessMode::Disabled {
            return None;
        }
        match frame.view_override::<nara_render_data_3d::ResolvedAtmosphere>(view.id) {
            Some(atmosphere) => atmosphere.dof.as_ref(),
            None => world.get::<DepthOfFieldSettings>(view.camera_entity),
        }
    }
    fn scratch(&self, _: DepthOfFieldSettings, extent: Extent2d, _: &GpuContext) -> Option<Plan> {
        let half = Extent2d {
            width: extent.width.div_ceil(2),
            height: extent.height.div_ceil(2),
        };
        let layer = PooledTextureDescriptor::target(half, HDR_SCENE_FORMAT);
        Some(vec![
            layer,
            layer,
            PooledTextureDescriptor::target(half, wgpu::TextureFormat::Rg16Float),
            layer,
            layer,
        ])
    }
    fn record_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
        id: RenderViewId,
        settings: DepthOfFieldSettings,
        view: ViewFrameContext3d,
    ) -> Result<(), WgpuRenderError> {
        lock(&self.state.0).pending.remove(&(
            context.frame.logical_target(),
            context.frame.presentation_stamp(),
            id,
        ));
        let radius = bounded(settings.max_blur_px, 0.0, 48.0);
        let focal_length = bounded(settings.focal_length_mm, 1.0, 1000.0) * 0.001;
        let focus = bounded(settings.focus_distance, focal_length + 0.001, 1e8);
        let f_stop = bounded(settings.aperture_f_stop, 0.5, 128.0);
        let scale = coc_radius_scale(view.projection, view.viewport, focal_length, focus, f_stop);
        let [dx, dy] = if context.scene_color_dejittered() {
            view.jitter_pixels.to_array()
        } else {
            [0.0; 2]
        };
        let hook = context
            .frame
            .view_override::<nara_render_data_3d::ResolvedAtmosphere>(id)
            .and_then(|a| Some((a.tilt_shift?, a.tilt_shift_weight)));
        let (tilt, [near, far], weight) = tilt_parameters(settings, hook);
        let mut uniform =
            CameraUniform::new(view, [focus, scale, radius, weight], [dx, dy, near, far]);
        uniform.tilt = tilt;
        let scene = CameraTexture::from(graph.read(0)?);
        let depth = CameraTexture::from(graph.read(1)?);
        let layers = [
            CameraTexture::from(graph.write(1)?),
            CameraTexture::from(graph.write(2)?),
        ];
        let radii = CameraTexture::from(graph.write(3)?);
        let gathered = [
            CameraTexture::from(graph.write(4)?),
            CameraTexture::from(graph.write(5)?),
        ];
        let mut kernel = self.kernel.upload(context, &uniform)?;
        kernel.draw_layers(
            context,
            [layers[0].view, layers[1].view, radii.view],
            [scene, depth, scene, scene, scene],
        );
        kernel.draw_layers(
            context,
            gathered.map(|t| t.view),
            [scene, depth, layers[0], layers[1], radii],
        );
        kernel.draw(
            context,
            false,
            (
                graph.write(0)?.target.view,
                uniform.scissor(),
                crate::Coverage::for_target(view.viewport, view.attachment_extent),
            ),
            [scene, depth, gathered[0], gathered[1], scene],
        );
        Ok(())
    }
}

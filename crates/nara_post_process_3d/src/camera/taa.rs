use super::*;

/// Reprojects viewport-local HDR history before tone mapping. The labels are depth and velocity.
pub struct TaaPass(CameraPostAdapter<TaaSettings, 2>);
delegate_camera_post_pass!(TaaPass);
impl TaaPass {
    #[must_use]
    pub const fn new(labels: [&'static str; 3]) -> Self {
        Self(CameraPostAdapter::build(
            [labels[0], labels[1]],
            Some(labels[2]),
            Kernel::Taa,
            (),
        ))
    }
}
const TAA_HISTORY: &str = "nara.taa.color";
impl CameraEffect<TaaSettings> for CameraPostAdapter<TaaSettings, 2> {
    type Settings = TaaSettings;
    const KIND: Kernel = Kernel::Taa;
    const LABEL: &'static str = "3d.taa";
    fn capture(_: &World, settings: TaaSettings) -> TaaSettings {
        settings
    }
    const DEMANDS: &'static [&'static str] = &[MOTION_VECTORS_DEMAND, TEMPORAL_AA_DEMAND];
    fn active(settings: &TaaSettings) -> bool {
        settings.enabled
            && (bounded(settings.blend_factor, 0., 0.99) > 0.
                || bounded(settings.sharpen_strength, 0., 1.) > 0.)
    }
    fn history(extent: Extent2d) -> History {
        vec![(
            TAA_HISTORY,
            PooledTextureDescriptor::target(extent, HDR_SCENE_FORMAT),
        )]
    }
    fn record_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
        id: RenderViewId,
        settings: TaaSettings,
        view: ViewFrameContext3d,
    ) -> Result<(), WgpuRenderError> {
        let viewport = view.viewport;
        let extent = Extent2d {
            width: viewport.physical_width,
            height: viewport.physical_height,
        };
        let descriptor = PooledTextureDescriptor::target(extent, HDR_SCENE_FORMAT);
        let scene = CameraTexture::from(graph.read(0)?);
        let depth = CameraTexture::from(graph.read(1)?);
        let velocity = CameraTexture::from(graph.read(2)?);
        let reactive = if graph.has_read(3) {
            CameraTexture::from(graph.read(3)?)
        } else {
            scene
        };
        let (current, current_id, previous, previous_id, valid) = {
            // Lighting changes invalidate the sample, but the resident texture can stay bound.
            // The shader skips reprojection and writes the current scene as the new history.
            let [pair] = context.prepare_history_group(
                id,
                [(TAA_HISTORY, descriptor, view.temporal.reset_geometry)],
            )?;
            (
                pair.current.clone(),
                pair.current_residency,
                pair.prev.cloned(),
                pair.prev_residency,
                pair.history_valid && !view.temporal.reset_lighting,
            )
        };
        let [dx, dy] = view.jitter_pixels.to_array();
        let blend = bounded(settings.blend_factor, 0.0, 0.99);
        let sharpen = bounded(settings.sharpen_strength, 0.0, 1.0);
        let uniform = CameraUniform::new(
            view,
            [
                blend,
                bounded(settings.variance_gamma, 0.0, 4.0),
                sharpen,
                0.0,
            ],
            [
                dx,
                dy,
                u8::from(valid).into(),
                u8::from(graph.has_read(3)).into(),
            ],
        );
        let mut kernel = self.kernel.upload(context, &uniform)?;
        kernel.draw(
            context,
            false,
            (
                &current,
                [0, 0, extent.width, extent.height],
                crate::Coverage::Full,
            ),
            [
                scene,
                depth,
                velocity,
                previous
                    .as_ref()
                    .map_or(scene, |prev| CameraTexture::new(prev, previous_id)),
                reactive,
            ],
        );
        kernel.draw(
            context,
            true,
            (
                graph.write(0)?.target.view,
                uniform.scissor(),
                crate::Coverage::for_target(view.viewport, view.attachment_extent),
            ),
            [
                CameraTexture::new(&current, Some(current_id)),
                depth,
                velocity,
                scene,
                scene,
            ],
        );
        context.mark_history_written(id, TAA_HISTORY);
        if valid && (blend > 0.0 || sharpen > 0.0) {
            context.mark_scene_color_dejittered();
        }
        Ok(())
    }
}

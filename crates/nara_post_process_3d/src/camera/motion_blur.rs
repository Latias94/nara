use super::*;

/// Gathers shutter-weighted motion before tone mapping. The labels are depth and velocity.
pub struct MotionBlurPass(CameraPostAdapter<MotionBlurSettings, 2>);
delegate_camera_post_pass!(MotionBlurPass);
impl MotionBlurPass {
    #[must_use]
    pub const fn new(labels: [&'static str; 2]) -> Self {
        Self(CameraPostAdapter::build(
            labels,
            None,
            Kernel::MotionBlur,
            (),
        ))
    }
}

struct TileLayout {
    size: u32,
    extent: Extent2d,
}
impl TileLayout {
    fn new(viewport: Extent2d, radius: f32) -> Self {
        let size = (bounded(radius, 0., 64.).ceil() as u32).max(16);
        Self {
            size,
            extent: Extent2d {
                width: viewport.width.div_ceil(size),
                height: viewport.height.div_ceil(size),
            },
        }
    }
}
impl CameraEffect<MotionBlurSettings> for CameraPostAdapter<MotionBlurSettings, 2> {
    type Settings = MotionBlurSettings;
    const KIND: Kernel = Kernel::MotionBlur;
    const LABEL: &'static str = "3d.motion_blur";
    fn capture(_: &World, settings: MotionBlurSettings) -> MotionBlurSettings {
        settings
    }
    const DEMANDS: &'static [&'static str] = &[MOTION_VECTORS_DEMAND];
    fn active(settings: &MotionBlurSettings) -> bool {
        settings.enabled
            && bounded(settings.shutter_scale, 0., 4.) > 0.
            && bounded(settings.max_blur_px, 0., 64.) >= 0.5
    }
    fn scratch(
        &self,
        settings: MotionBlurSettings,
        extent: Extent2d,
        _: &GpuContext,
    ) -> Option<Plan> {
        Some(vec![PooledTextureDescriptor::target(
            TileLayout::new(extent, settings.max_blur_px).extent,
            wgpu::TextureFormat::Rg16Float,
        )])
    }
    fn record_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
        _id: RenderViewId,
        settings: MotionBlurSettings,
        view: ViewFrameContext3d,
    ) -> Result<(), WgpuRenderError> {
        let shutter = bounded(settings.shutter_scale, 0.0, 4.0);
        let radius = bounded(settings.max_blur_px, 0.0, 64.0);
        let reset = view.temporal.reset_geometry || shutter == 0.0 || radius < 0.5;
        let [dx, dy] = if context.scene_color_dejittered() {
            view.jitter_pixels.to_array()
        } else {
            [0.0; 2]
        };
        let layout = TileLayout::new(view.viewport.extent(), radius);
        let uniform = CameraUniform::new(
            view,
            [
                if reset { 0.0 } else { shutter },
                radius,
                settings.sample_count.clamp(2, 32) as f32,
                bounded(settings.velocity_threshold, 0.0, 64.0),
            ],
            [layout.size as f32, dx, dy, 0.0],
        );
        let scene = CameraTexture::from(graph.read(0)?);
        let depth = CameraTexture::from(graph.read(1)?);
        let velocity = CameraTexture::from(graph.read(2)?);
        let tiles = CameraTexture::from(graph.write(1)?);
        let mut kernel = self.kernel.upload(context, &uniform)?;
        if reset {
            // Write every viewport pixel on a camera cut, without a tile pass.
            kernel.draw(
                context,
                false,
                (
                    graph.write(0)?.target.view,
                    uniform.scissor(),
                    crate::Coverage::for_target(view.viewport, view.attachment_extent),
                ),
                [scene, depth, velocity, scene, scene],
            );
            return Ok(());
        }
        kernel.draw(
            context,
            true,
            (
                tiles.view,
                [0, 0, layout.extent.width, layout.extent.height],
                crate::Coverage::Full,
            ),
            [scene, depth, velocity, scene, scene],
        );
        kernel.draw(
            context,
            false,
            (
                graph.write(0)?.target.view,
                uniform.scissor(),
                crate::Coverage::for_target(view.viewport, view.attachment_extent),
            ),
            [scene, depth, velocity, tiles, scene],
        );
        Ok(())
    }
}

#[test]
fn tile_layout_rounds_up_using_local_extent_and_bounded_radius() {
    let viewport = ViewportRect::new(3200, 1600, 320, 180).unwrap();
    for (radius, size, w, h) in [
        (0.5, 16, 20, 12),
        (16.1, 17, 19, 11),
        (64., 64, 5, 3),
        (128., 64, 5, 3),
    ] {
        let layout = TileLayout::new(viewport.extent(), radius);
        assert_eq!(layout.size, size);
        assert_eq!(layout.extent, Extent2d::new(w, h).unwrap());
    }
}

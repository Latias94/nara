use super::*;
use std::sync::OnceLock;

/// Sharpens the unjittered display image without modifying history.
pub struct RcasPass(CameraPostAdapter<TaaSettings, 0>);
delegate_camera_post_pass!(RcasPass);
impl Default for RcasPass {
    fn default() -> Self {
        Self::new()
    }
}
impl RcasPass {
    #[must_use]
    pub const fn new() -> Self {
        Self(CameraPostAdapter::build([], None, Kernel::Rcas, ()))
    }
}
impl CameraEffect<TaaSettings> for CameraPostAdapter<TaaSettings, 0> {
    type Settings = TaaSettings;
    const KIND: Kernel = Kernel::Rcas;
    const LABEL: &'static str = "3d.rcas";
    fn capture(_: &World, settings: TaaSettings) -> TaaSettings {
        settings
    }
    fn inputs_available(&self, hdr: bool, _: bool) -> bool {
        hdr
    }
    fn resolve<'a>(
        world: &'a World,
        _frame: &RenderFramePacket,
        view: &nara_render_core::ExtractedView,
    ) -> Option<&'a TaaSettings> {
        static DEFAULT: OnceLock<TaaSettings> = OnceLock::new();
        world.get::<TaaSettings>(view.camera_entity).or_else(|| {
            world
                .get::<nara_render_data_3d::TemporalUpscaler>(view.camera_entity)
                .map(|_| DEFAULT.get_or_init(Default::default))
        })
    }
    fn plan_reconstruction(
        &self,
        world: &World,
        view: &nara_render_core::ExtractedView,
        plan: &ResolvedViewPlan,
    ) -> bool {
        if !matches!(
            plan.reconstruction,
            ReconstructionMode::BuiltinTier0 | ReconstructionMode::BuiltinTier1
        ) {
            return false;
        }
        let settings = world
            .get::<TaaSettings>(view.camera_entity)
            .copied()
            .unwrap_or_default();
        bounded(settings.sharpen_strength, 0., 1.) > 0.
    }
    fn active(settings: &TaaSettings) -> bool {
        settings.enabled && bounded(settings.sharpen_strength, 0., 1.) > 0.
    }
    fn record_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
        _id: RenderViewId,
        settings: TaaSettings,
        view: ViewFrameContext3d,
    ) -> Result<(), WgpuRenderError> {
        let scene = CameraTexture::from(graph.read(0)?);
        // Core publishes the stored D candidate directly. Only a nonzero RCAS strength
        // schedules this separate neighborhood pass, leaving history unsharpened.
        let uniform = CameraUniform::new(
            view,
            [0., 0., bounded(settings.sharpen_strength, 0., 1.), 1.],
            [0.; 4],
        );
        self.kernel.upload(context, &uniform)?.draw(
            context,
            false,
            (
                graph.write(0)?.target.view,
                uniform.scissor(),
                crate::Coverage::for_target(view.viewport, view.attachment_extent),
            ),
            [scene],
        );
        Ok(())
    }
}

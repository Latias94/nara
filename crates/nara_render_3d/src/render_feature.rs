use nara_core::{Mat4, Vec3};
use nara_ecs::World;
use nara_render_core::{
    ExtractedView, RenderFramePacket, ViewportRect,
    gpu::{RenderPassContext, WgpuRenderError},
};

/// An insertion point for draws that can update scene color and reverse-Z depth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderFeature3dStage {
    /// Inside the opaque raster pass after the sky and opaque/masked meshes, before decals,
    /// transparent meshes, and VFX. Later depth tests observe writes from this stage.
    /// GTAO evaluates against the stock opaque depth prepass before `AfterOpaque`.
    AfterOpaque,
    /// After transparent meshes and VFX, before single-sample depth publication and view overlays.
    /// The pass loads the same color and depth attachments at the camera's sample count.
    AfterTransparent,
}

/// Camera and attachment information shared by a feature's preparation and recording.
#[derive(Clone, Copy, Debug)]
pub struct RenderFeature3dView<'a> {
    pub view: &'a ExtractedView,
    pub view_proj: Mat4,
    pub inv_view_proj: Mat4,
    /// World-space eye. A manually supplied orthographic view without a camera transform
    /// uses its near-plane center.
    pub camera_position: Vec3,
    pub viewport: ViewportRect,
    /// Linear HDR scene color (`Rgba16Float`), even on targets with post-processing disabled.
    pub color_format: wgpu::TextureFormat,
    /// `Depth32Float`, cleared to zero. Use `Greater` or `GreaterEqual` for reverse-Z tests.
    pub depth_format: wgpu::TextureFormat,
    pub sample_count: u32,
}

/// GPU services available before beginning the active raster pass.
pub struct RenderFeature3dPrepare<'a, 'frame> {
    pub(crate) context: &'a mut RenderPassContext<'frame>,
}

impl RenderFeature3dPrepare<'_, '_> {
    pub fn device(&self) -> &wgpu::Device {
        self.context.device
    }

    /// Queue writes run before the entire submission. Use [`Self::upload_buffer`] when
    /// different views in the same submission need different contents.
    pub fn queue(&self) -> &wgpu::Queue {
        self.context.queue
    }

    /// Uploads nonempty, four-byte-aligned data using the renderer's frame ring.
    pub fn upload_buffer(
        &mut self,
        label: &'static str,
        usage: wgpu::BufferUsages,
        bytes: &[u8],
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        self.context.upload_buffer(label, usage, bytes)
    }

    /// Creates a feature-owned buffer and counts it in the render report.
    pub fn create_buffer(&mut self, descriptor: &wgpu::BufferDescriptor<'_>) -> wgpu::Buffer {
        self.context.create_buffer(descriptor)
    }

    /// Creates a feature-owned texture and counts it in the render report.
    pub fn create_texture(&mut self, descriptor: &wgpu::TextureDescriptor<'_>) -> wgpu::Texture {
        self.context.create_texture(descriptor)
    }
}

/// Injects draws into a 3D view through [`crate::Gpu3dPass::register_feature`].
///
/// Prepare GPU resources before the pass begins. Recording receives an active color and depth
/// attachment through the render pass, with the view's viewport and scissor already set.
/// Bind a pipeline compatible with the supplied formats and sample count. Write scene-linear
/// color with premultiplied alpha and keep draws within the view's viewport.
/// An error rejects the frame through the renderer's normal error path.
pub trait RenderFeature3d: Send + Sync + 'static {
    /// Captures ECS data for the target being prepared before GPU command recording.
    fn extract(&mut self, _world: &World, _frame: &RenderFramePacket) {}

    fn prepare(
        &mut self,
        _view: &RenderFeature3dView<'_>,
        _gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    fn record(
        &mut self,
        view: &RenderFeature3dView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError>;

    /// Drops device-bound caches after a device error or device change.
    fn clear_caches(&mut self) {}
}

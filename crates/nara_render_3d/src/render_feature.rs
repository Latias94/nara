use nara_core::{Mat4, Vec3, Vec4};
use nara_ecs::World;
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, ViewportRect,
    gpu::{RenderPassContext, WgpuRenderError},
};

use crate::Fog3d;

/// An insertion point for draws that can update scene color and reverse-Z depth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderFeature3dStage {
    /// Inside the opaque raster pass after the sky and opaque/masked meshes, before decals,
    /// transparent meshes, and VFX. Later depth tests observe writes from this stage.
    /// GTAO evaluates against the stock opaque depth prepass before `AfterOpaque`.
    AfterOpaque,
    /// After opaque meshes, decals, and scene-color opaque meshes, but before transparent meshes
    /// and VFX. Loads color and writable depth at the camera's sample count so surfaces such as
    /// refractive water can read the finalized opaque scene color and depth while writing their own
    /// depth for foreground transparent draws and VFX to test against.
    BeforeTransparent,
    /// After transparent meshes and VFX, before single-sample depth publication and view overlays.
    /// The pass loads the same color and depth attachments at the camera's sample count.
    AfterTransparent,
}

/// Primary lighting and atmosphere summary for custom 3D render features.
#[derive(Clone, Copy, Debug)]
pub struct RenderFeature3dLighting {
    /// World-space unit direction of light travel from the dominant directional light.
    pub sun_direction: Vec3,
    /// Linear HDR sun radiance (`color * intensity`); zero when no directional light is active.
    pub sun_radiance: Vec3,
    /// Linear ambient illumination for the active camera layers.
    pub ambient_color: Vec3,
    /// Linear sky horizon color for reflection/atmosphere fallback.
    pub sky_horizon: Vec3,
    /// Linear sky zenith color for reflection/atmosphere fallback.
    pub sky_zenith: Vec3,
    /// Optional fog profile authored on the active camera.
    pub fog: Option<Fog3d>,
}

impl Default for RenderFeature3dLighting {
    fn default() -> Self {
        Self {
            sun_direction: Vec3::new(0.35, -0.85, -0.40).normalize(),
            sun_radiance: Vec3::ZERO,
            ambient_color: Vec3::ZERO,
            sky_horizon: Vec3::ZERO,
            sky_zenith: Vec3::ZERO,
            fog: None,
        }
    }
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
    /// Full physical dimensions of the color/depth attachments owning `viewport`.
    pub attachment_extent: Extent2d,
    /// Normalized `[min_u, min_v, max_u, max_v]` inset by half a texel for safe `opaque_scene_color`
    /// and `opaque_depth` sampling without bleeding across split-screen viewports.
    pub scene_color_bounds: Vec4,
    /// Linear HDR scene color (`Rgba16Float`), even on targets with post-processing disabled.
    pub color_format: wgpu::TextureFormat,
    /// `Depth32Float`, cleared to zero. Use `Greater` or `GreaterEqual` for reverse-Z tests.
    pub depth_format: wgpu::TextureFormat,
    pub sample_count: u32,
    /// Single-sample opaque HDR scene color copy when a `BeforeTransparent` or `AfterTransparent`
    /// feature requests [`RenderFeature3d::needs_scene_color`].
    pub opaque_scene_color: Option<&'a wgpu::TextureView>,
    /// Single-sample reverse-Z opaque depth copy when a `BeforeTransparent` or `AfterTransparent`
    /// feature requests [`RenderFeature3d::needs_opaque_depth`]. Includes prior `AfterOpaque` draws
    /// (and `BeforeTransparent` depth writes when observed from `AfterTransparent`).
    pub opaque_depth: Option<&'a wgpu::TextureView>,
    /// Dominant sun, ambient, sky, and fog context for the active view.
    pub lighting: RenderFeature3dLighting,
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
    /// Requests a single-sample opaque scene color snapshot for `BeforeTransparent` or
    /// `AfterTransparent` features.
    fn needs_scene_color(&self) -> bool {
        false
    }

    /// Requests a single-sample reverse-Z opaque depth snapshot for `BeforeTransparent` or
    /// `AfterTransparent` features.
    fn needs_opaque_depth(&self) -> bool {
        false
    }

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

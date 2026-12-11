use std::sync::{Arc, Weak};

use nara_asset::image::ImageAsset;
use nara_core::{Aabb3d, Mat4, Vec2, Vec3, Vec4};
use nara_ecs::World;
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, ViewportRect,
    gpu::{GpuContext, PooledTextureDescriptor, RenderPassContext, WgpuRenderError},
};

use crate::{Fog3d, WorldWind3dView};

pub const CLOUD_SHADOW_LABEL: &str = "world3d.cloud_shadow";

/// Screen-aligned 3D attachments for `PostProcessPass::required_view_transients`.
///
/// Texels use physical scene raster coordinates. On a target with several 3D views,
/// each producer replaces the data inside its viewport. A producer that clears color also
/// clears data outside its viewport.
pub struct Render3dShared;

impl Render3dShared {
    /// 1× `Depth32Float`, readable as `texture_depth_2d`. Reverse-Z maps near to one
    /// and far/background to zero. A 4× view resolves to its closest covered sample.
    /// Includes opaque and alpha-masked coverage and depth written by stage hooks.
    pub const DEPTH_LABEL: &str = nara_render_core::gpu::post_process::DEPTH_LABEL;

    /// 1× `Rgba16Float`, readable as `texture_2d<f32>`.
    /// RGB is a signed, camera-facing view-space unit normal (+X right, +Y up, +Z back).
    /// Opaque and alpha-masked meshes supply their material shading normals. For depth
    /// written by other draws, normals are reconstructed from reverse-Z depth.
    /// Alpha is zero for background and one for a covered pixel.
    pub const NORMAL_LABEL: &str = nara_render_core::gpu::post_process::NORMAL_LABEL;

    /// SSR-only `Rgba16Float` bent normal (view-space XYZ) scaled by one plus the
    /// anisotropic spread. Alpha is the narrow-axis perceptual roughness.
    /// Zero-length normals denote surfaces without SSR. A 4× view uses the closest depth sample.
    pub const SSR_SURFACE_LABEL: &str = "3d.ssr.surface";
    /// SSR-only `Rgba16Float` RGB Fresnel F0 and material reflection weight (A).
    pub const SSR_F0_LABEL: &str = "3d.ssr.f0";
    /// SSR-only `Rgba16Float` RGB environment specular in exposed scene units.
    /// Alpha is the anisotropic spread angle in the bent normal's tangent plane.
    pub const SSR_ENVIRONMENT_LABEL: &str = "3d.ssr.environment";

    /// `Rgba16Float` 3D LUT of cumulative in-scattering (RGB) and optical depth (A).
    /// The `OpaqueComposite` producer fills it before transparent shading.
    pub const FROXEL_FOG_LABEL: &str = "3d.froxel_fog";

    /// 1× `Depth32Float` `D2Array` (3 layers), readable as `texture_depth_2d_array`.
    /// Produced when a shadow-casting directional light and shadow casters are active.
    pub const CSM_LABEL: &str = "3d.cascades";

    /// 1× `Rg16Float` at the same raster extent as [`Self::DEPTH_LABEL`].
    /// XY stores `curr_uv - prev_uv` from **unjittered** clip positions. Viewport-local UV
    /// is `ndc * vec2(0.5, -0.5) + 0.5`, so reproject with `prev_uv = curr_uv - velocity`.
    /// For jittered raster UVs, also add `(previous_pixels - current_pixels) / viewport_size`
    /// using [`crate::ViewJitters3d::get`]. Background texels use camera rotation. Coordinates
    /// behind the previous camera and all texels on a history reset have zero velocity.
    /// A 4× view takes velocity from the closest depth sample. Scope consumers to the
    /// cameras with enabled [`crate::MotionVectors3d`].
    pub const VELOCITY_LABEL: &str = nara_render_core::gpu::post_process::VELOCITY_LABEL;
}

/// Square world-XZ projection of a red-channel sunlight transmittance texture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CloudShadowProjection {
    pub origin_xz: Vec2,
    pub inv_extent: f32,
    pub strength: f32,
    /// World-space direction of light travel used to project the texture.
    /// `Vec3::ZERO` selects the view's dominant directional light.
    pub light_direction: Vec3,
}

impl CloudShadowProjection {
    pub(crate) fn with_default_direction(mut self, sun_direction: Vec3) -> Self {
        self.light_direction = self
            .light_direction
            .try_normalize()
            .unwrap_or(sun_direction);
        self
    }

    pub fn uniform(self) -> [f32; 4] {
        if self.origin_xz.is_finite()
            && self.inv_extent.is_finite()
            && self.inv_extent > 0.0
            && self.strength.is_finite()
        {
            [
                self.origin_xz.x,
                self.origin_xz.y,
                self.inv_extent,
                self.strength.clamp(0.0, 1.0),
            ]
        } else {
            [0.0; 4]
        }
    }
}

pub(crate) type SharedTexture<'a> = (&'static str, &'a wgpu::TextureView, Weak<()>);

pub(crate) fn shared_texture<'a>(
    textures: &[SharedTexture<'a>],
    label: &'static str,
) -> Option<(&'a wgpu::TextureView, Weak<()>)> {
    textures
        .iter()
        .find(|entry| entry.0 == label)
        .map(|entry| (entry.1, entry.2.clone()))
}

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
    /// Composites opaque color after all depth-writing stages and before transparents.
    /// The per-sample depth attachment is read-only and may be sampled directly.
    OpaqueComposite,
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

/// Stock light buffer and cookie atlas bindings for a feature that shades directional lights.
#[derive(Clone, Debug)]
pub struct RenderFeature3dLightCookies<'a> {
    /// Shared lightmap and cookie texture in the stock `texture_2d_array<f32>` layout.
    pub atlas: &'a wgpu::TextureView,
    /// Uniform buffer range in the stock `ViewData` layout. `counts.w` is the directional light
    /// count, and `counts.z` is the one-based cascade caster index (zero when absent).
    pub view: wgpu::BufferBinding<'a>,
    /// Read-only storage buffer range in the stock `array<Light>` layout. The dominant sun is
    /// the first directional light. Cookie projection uses the origin in `ViewData`.
    pub lights: wgpu::BufferBinding<'a>,
}

/// Directional cascaded shadow map view and projection parameters for custom 3D render features.
#[derive(Clone, Copy, Debug)]
pub struct RenderFeature3dCascades<'a> {
    /// `Depth32Float` `D2Array` texture view with 3 layers (`0..3`).
    pub shadow_map: &'a wgpu::TextureView,
    /// World-to-light-clip matrices for each cascade (`0..3`).
    pub matrices: [Mat4; 3],
    /// World-space unit direction of light travel.
    pub light_direction: Vec3,
    pub light_radiance: Vec3,
    /// Whether this caster is also the dominant directional light.
    pub is_dominant: bool,
    /// Depth bias, normal bias, and filtering radius in texels.
    pub filter: Vec3,
    /// View-space split distances `[s0, s1, s2]` and cascade blend overlap in `w`.
    pub splits: Vec4,
    /// World-space texel size for each cascade (`0..3`).
    pub texel_sizes: [f32; 3],
    /// Inverse light-space depth span for each cascade (`0..3`).
    pub inverse_depth_spans: [f32; 3],
    /// Camera depth axis (`xyz`) and near-plane offset (`w`): `dot(world_pos, xyz) + w`.
    pub depth_axis: Vec4,
}

/// Projection and target parameters for one directional CSM layer.
#[derive(Clone, Debug)]
pub struct RenderFeature3dShadowCasterView<'a> {
    pub camera: RenderFeature3dView<'a>,
    pub cascade_index: usize,
    pub(crate) projection: ShadowProjection,
    pub resolution: u32,
}

impl RenderFeature3dShadowCasterView<'_> {
    /// Cascade projection for positions expressed relative to `origin` in the local world.
    #[must_use]
    pub fn clip_from_origin(&self, origin: Vec3) -> Mat4 {
        self.projection.relative_to(origin)
    }
}

/// A shadow projection anchored before its translation can lose precision in f32.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ShadowProjection {
    pub(crate) origin: Vec3,
    pub(crate) relative: Mat4,
}

impl ShadowProjection {
    pub(crate) fn relative_to(self, origin: Vec3) -> Mat4 {
        let delta = origin.as_dvec3() - self.origin.as_dvec3();
        let translation = self.relative.as_dmat4() * delta.extend(1.0);
        Mat4::from_cols(
            self.relative.x_axis,
            self.relative.y_axis,
            self.relative.z_axis,
            translation.as_vec4(),
        )
    }
}

/// Camera and attachment information shared by a feature's preparation and recording.
#[derive(Clone, Debug)]
pub struct RenderFeature3dView<'a> {
    pub view: &'a ExtractedView,
    pub view_proj: Mat4,
    pub inv_view_proj: Mat4,
    /// Current jittered projection from the current camera-relative origin.
    pub raster_relative_world_to_clip: Mat4,
    /// Last committed jittered projection from `temporal.prev_origin`.
    pub prev_raster_relative_world_to_clip: Mat4,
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
    /// Opaque depth at the raster sample count, available in `OpaqueComposite`.
    pub raster_depth: Option<&'a wgpu::TextureView>,
    pub raster_depth_residency: Option<Weak<()>>,
    pub(crate) froxel_range: [f32; 4],
    /// Active directional CSM shadow map and projection data when a feature requests
    /// [`RenderFeature3d::needs_shadow_cascades`] and a shadow-casting directional light exists.
    pub shadow_cascades: Option<RenderFeature3dCascades<'a>>,
    /// Stock PBR view bindings for a late stage that requests [`RenderFeature3d::needs_scene_lighting`].
    pub scene_lighting_group: Option<&'a wgpu::BindGroup>,
    /// Cookie resources for a color stage that requests [`RenderFeature3d::needs_directional_light_cookies`].
    pub light_cookies: Option<RenderFeature3dLightCookies<'a>>,
    /// Dominant sun, ambient, sky, and fog context for the active view.
    pub lighting: RenderFeature3dLighting,
    /// Global wind field captured for this submission.
    pub wind: WorldWind3dView<'a>,
    /// World-XZ projection of the active [`CLOUD_SHADOW_LABEL`] texture, if produced for this view.
    pub cloud_shadow: Option<CloudShadowProjection>,
    pub(crate) shared: &'a [SharedTexture<'a>],
    /// Weak allocation tokens for caches holding graph texture bindings.
    pub opaque_scene_color_residency: Option<Weak<()>>,
    pub opaque_depth_residency: Option<Weak<()>>,
    pub shadow_cascades_residency: Option<Weak<()>>,
    /// Stock camera visibility, available to opaque feature shading when GTAO runs.
    pub ambient_visibility: Option<&'a wgpu::TextureView>,
    /// Sanitized camera fog and linear exposure in the stock WESL `ViewFog` layout.
    pub fog_uniform: [[f32; 4]; 5],
    pub eye: Vec4,
    pub forward: Vec3,
    // --- Wave 10B-1: Temporal ---
    pub temporal: nara_render_core::gpu::ViewTemporalContext,
}

impl<'a> RenderFeature3dView<'a> {
    /// Local origin of `raster_relative_world_to_clip`.
    #[must_use]
    pub fn raster_origin(&self) -> Vec3 {
        self.view
            .mapping_3d()
            .and_then(nara_render_core::ViewMapping3d::camera_world_position)
            .unwrap_or(self.camera_position)
    }

    /// Returns a declared shared texture and its graph allocation's residency token.
    ///
    /// Callers caching bind groups across frames MUST compare the returned token with their cached
    /// token via [`Weak::ptr_eq`] in addition to checking `token.strong_count() > 0`, because a
    /// reassigned pool slot can leave an older allocation temporarily alive while in-flight.
    pub fn shared_texture(&self, label: &'static str) -> Option<(&'a wgpu::TextureView, Weak<()>)> {
        shared_texture(self.shared, label)
    }
}

/// GPU services available before beginning the active raster pass.
pub struct RenderFeature3dPrepare<'a, 'frame> {
    pub(crate) context: &'a mut RenderPassContext<'frame>,
    pub(crate) scratch: Option<(&'a wgpu::TextureView, Weak<()>)>,
    pub(crate) shared: &'a [SharedTexture<'a>],
    pub(crate) scene_lighting_layout: Option<&'a wgpu::BindGroupLayout>,
}

impl<'a, 'frame> RenderFeature3dPrepare<'a, 'frame> {
    /// Acquires a ping-pong history texture for this feature's view.
    pub fn acquire_persistent_texture(
        &mut self,
        view: nara_render_core::RenderViewId,
        slot: &'static str,
        descriptor: PooledTextureDescriptor,
        reset_history: bool,
    ) -> Result<nara_render_core::gpu::PersistentTexturePair<'_>, WgpuRenderError> {
        self.context
            .acquire_persistent_texture(view, slot, descriptor, reset_history)
    }

    /// Borrows a named pooled texture during preparation.
    pub fn shared_texture(&self, label: &'static str) -> Option<(&'a wgpu::TextureView, Weak<()>)> {
        shared_texture(self.shared, label)
    }

    /// Borrows the pooled transient declared by this feature for its current color stage.
    /// The view handle identifies its physical allocation across submissions.
    pub fn scratch_texture(&self) -> Option<&'a wgpu::TextureView> {
        self.scratch.as_ref().map(|(view, _)| *view)
    }

    /// Expires when the graph pool retires the scratch allocation.
    pub fn scratch_residency(&self) -> Option<Weak<()>> {
        self.scratch.as_ref().map(|(_, token)| token.clone())
    }

    /// Shared device/adapter context for the active submission.
    pub fn gpu_context(&self) -> &'frame GpuContext {
        self.context.gpu_context()
    }

    pub fn device(&self) -> &'frame wgpu::Device {
        self.context.device
    }

    /// Queue writes run before the entire submission. Use [`Self::upload_buffer`] when
    /// different views in the same submission need different contents.
    pub fn queue(&self) -> &'frame wgpu::Queue {
        self.context.queue
    }

    /// Active command encoder for recording compute passes or GPU buffer/texture copies before the
    /// raster pass starts.
    pub fn encoder(&mut self) -> &mut wgpu::CommandEncoder {
        self.context.encoder
    }

    /// Begins a compute pass on the active frame encoder before the raster pass starts.
    pub fn begin_compute_pass<'pass>(
        &'pass mut self,
        descriptor: &wgpu::ComputePassDescriptor<'_>,
    ) -> wgpu::ComputePass<'pass> {
        self.context.encoder.begin_compute_pass(descriptor)
    }

    /// Writes bytes to a GPU buffer via the frame queue.
    pub fn write_buffer(&mut self, buffer: &wgpu::Buffer, offset: u64, data: &[u8]) {
        self.context.write_buffer(buffer, offset, data);
    }

    /// Records draw calls emitted by a custom feature into the frame render report.
    pub fn record_draw_calls(&mut self, draws: usize) {
        self.context.record_draw_calls(draws);
    }

    /// Returns the shared 1×1 white fallback texture view.
    pub fn white_image(&mut self) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.context.white_image()
    }

    /// Returns a sampled 2D array view of matching image layers through the shared image cache.
    pub fn sampled_image_array(
        &mut self,
        layers: &Arc<[ImageAsset]>,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.context.sampled_image_array(layers)
    }

    /// Returns the stock group 0 PBR layout matching the active view's scene lighting group.
    pub fn scene_lighting_layout(&self) -> Option<&wgpu::BindGroupLayout> {
        self.scene_lighting_layout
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
    /// Stages frame-wide resource retirement against the admitted destination set.
    fn begin_frame_extraction(
        &mut self,
        _world: &World,
        _frames: &[&RenderFramePacket],
        _complete: bool,
    ) {
    }

    fn finish_frame_extraction(&mut self, _submitted: bool) {}

    /// Visits each admitted target before recording begins, in target execution order.
    /// Unlike `begin_frame_extraction`, this excludes targets without a recording job.
    fn plan_target(&mut self, _world: &World, _frame: &RenderFramePacket) {}

    /// Commits or discards results recorded for this destination.
    fn finish_target(&mut self, _frame: &RenderFramePacket, _submitted: bool) {}

    /// Releases submitted resources for outputs whose presentation lifetime has ended.
    fn retire_targets(
        &mut self,
        _retired: &dyn Fn(
            nara_render_core::RenderTarget,
            nara_render_core::RenderPresentationStamp,
        ) -> bool,
    ) {
    }

    /// The answer must remain stable from extraction through recording.
    fn is_active_for_view(&self, _view: &ExtractedView) -> bool {
        true
    }

    /// Skips the feature when directional cascades cannot be produced for the view.
    fn requires_shadow_cascades(&self) -> bool {
        false
    }

    /// Declares scratch used within the feature's color stage. Compute or copy into it during
    /// preparation before sampling it during recording.
    fn scratch_texture(&self, _view: &ExtractedView) -> Option<PooledTextureDescriptor> {
        None
    }

    /// Declares outputs written by `prepare_shared_textures`, or by `prepare` in `OpaqueComposite`.
    /// Labels must have a single producer per view.
    fn shared_texture_outputs(
        &self,
        _view: &ExtractedView,
    ) -> Vec<(&'static str, PooledTextureDescriptor)> {
        Vec::new()
    }

    /// Names inputs consumed during preparation or color recording. Absent producers yield `None`.
    fn shared_texture_inputs(&self) -> &'static [&'static str] {
        &[]
    }

    /// View-axis near, far, slice exponent, and log(far / near) of the froxel LUT.
    fn froxel_fog_range(&self, _view: &ExtractedView) -> Option<[f32; 4]> {
        None
    }

    fn cloud_shadow_projection(&self, _view: &ExtractedView) -> Option<CloudShadowProjection> {
        None
    }

    /// Records outputs before opaque shading, after any declared upstream producers.
    fn prepare_shared_textures(
        &mut self,
        _view: &RenderFeature3dView<'_>,
        _gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    fn participates_in_depth_prepass(&self) -> bool {
        false
    }

    fn prepare_depth_prepass(
        &mut self,
        _view: &RenderFeature3dView<'_>,
        _gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    fn record_depth_prepass(
        &mut self,
        _view: &RenderFeature3dView<'_>,
        _pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    fn casts_shadows(&self) -> bool {
        false
    }

    /// Supplies conservative world bounds to include off-camera casters in the cascades.
    fn shadow_caster_bounds(&self, _view: &ExtractedView, _visit: &mut dyn FnMut(Aabb3d)) {}

    fn prepare_shadow_caster(
        &mut self,
        _cascade: &RenderFeature3dShadowCasterView<'_>,
        _gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    fn record_shadow_caster(
        &mut self,
        _cascade: &RenderFeature3dShadowCasterView<'_>,
        _pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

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

    /// Requests the stock PBR view bindings for a color stage after opaque shading.
    fn needs_scene_lighting(&self) -> bool {
        false
    }

    /// Requests the stock directional light cookies for this feature's color stage.
    fn needs_directional_light_cookies(&self) -> bool {
        false
    }

    /// Requests the active view's directional CSM shadow map (`Depth32Float` `D2Array`) and
    /// cascade projection matrices when a shadow-casting directional light is present.
    fn needs_shadow_cascades(&self) -> bool {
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

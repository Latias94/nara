use nara_render_core::gpu::GpuAllocationId;
use std::{
    any::{Any, TypeId},
    collections::HashMap,
    sync::Arc,
};

use nara_app::{App, PluginError};
use nara_asset::{image::ImageAsset, model::MeshAsset};
use nara_core::{Aabb3d, LinearRgb, Mat4, Vec2, Vec3, Vec4};
use nara_ecs::World;
use nara_render_core::{
    ExtractedView, RenderFramePacket, ViewPipelineId,
    gpu::{
        GpuContext, GpuMesh, GraphResourceKey, GraphTexture, PooledTextureDescriptor,
        RenderPassContext, RenderPassRegistry, ResidencyBindGroupCache, ViewFrameContext3d,
        ViewPassResources, WgpuRenderError,
    },
};

use crate::Fog3d;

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

    /// Single-sample reverse-Z depth of the opaque raster used by SSR.
    pub const SSR_DEPTH_LABEL: &str = "3d.ssr.depth";
    /// SSR-only `Rgba16Float` bent normal (view-space XYZ) scaled by one plus the
    /// anisotropic spread. Alpha is the narrow-axis perceptual roughness.
    /// Zero-length normals denote surfaces without SSR. A 4× view uses the closest depth sample.
    pub const SSR_SURFACE_LABEL: &str = "3d.ssr.surface";
    /// SSR-only `Rgba16Float` RGB Fresnel F0 and material reflection weight (A).
    pub const SSR_F0_LABEL: &str = "3d.ssr.f0";
    /// SSR-only `Rgba16Float` RGB environment specular in exposed scene units.
    /// Alpha is the anisotropic spread angle in the bent normal's tangent plane.
    pub const SSR_ENVIRONMENT_LABEL: &str = "3d.ssr.environment";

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

/// An insertion point for draws that can update scene color and reverse-Z depth.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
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

/// The hook that accesses a feature's shared texture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FeatureHook {
    ShadowPrepare,
    ShadowDraw,
    DepthPrepare,
    DepthDraw,
    Compute,
    Prepare,
    Draw,
}

/// A shared texture input at a specific hook. Optional inputs can be absent for a view.
#[derive(Clone, Copy, Debug)]
pub struct FeatureTextureRead {
    pub key: GraphResourceKey,
    pub hook: FeatureHook,
    pub optional: bool,
}

/// A shared texture's first write. Compute and preparation hooks can encode writes.
#[derive(Clone, Copy, Debug)]
pub struct FeatureTextureWrite {
    pub key: GraphResourceKey,
    pub hook: FeatureHook,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FeatureLocation {
    pub feature: &'static str,
    pub stage: RenderFeature3dStage,
    pub hook: FeatureHook,
    pub index: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeatureTextureErrorKind {
    MissingProducer,
    DuplicateProducer,
    PrematureRead,
    Cycle,
    InvalidWriteHook,
    UndeclaredAccess,
    UnavailableTexture,
}

#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("{kind:?} for {key:?} at {consumer:?} (producer: {producer:?})")]
pub struct FeatureTextureError {
    pub key: GraphResourceKey,
    pub producer: Option<FeatureLocation>,
    pub consumer: FeatureLocation,
    pub kind: FeatureTextureErrorKind,
}

impl From<FeatureTextureError> for WgpuRenderError {
    fn from(error: FeatureTextureError) -> Self {
        Self::Pass(Arc::new(error))
    }
}

bitflags::bitflags! {
    /// Scene attachments, auxiliary draws, and execution options for a feature.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct FeatureFlags: u16 {
        const SCENE_COLOR = 1 << 0;
        const OPAQUE_DEPTH = 1 << 1;
        const SCENE_LIGHTING = 1 << 2;
        const DIRECTIONAL_COOKIES = 1 << 3;
        const SHADOW_CASCADES = 1 << 4;
        const REQUIRE_SHADOW_CASCADES = 1 << 5;
        const DEPTH_PREPASS = 1 << 6;
        const CAST_SHADOWS = 1 << 7;
        const EARLY_COMPUTE = 1 << 8;
        /// Run after ordinary features in the same stage, in registration order.
        const LATE_DRAW = 1 << 9;
    }
}

/// Static graph contract for a feature. Shared textures belong to one view.
#[derive(Clone, Copy, Debug)]
pub struct FeatureDescriptor {
    pub stage: RenderFeature3dStage,
    pub flags: FeatureFlags,
    pub shared_reads: &'static [FeatureTextureRead],
    pub shared_writes: &'static [FeatureTextureWrite],
}

impl FeatureDescriptor {
    pub const fn new(stage: RenderFeature3dStage) -> Self {
        Self {
            stage,
            flags: FeatureFlags::empty(),
            shared_reads: &[],
            shared_writes: &[],
        }
    }
}

/// Projected direct-light transmittance in the red channel of a filterable 2D texture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProjectedLightMask {
    pub texture: GraphResourceKey,
    pub origin_xz: Vec2,
    pub inv_extent: f32,
    pub strength: f32,
    /// Direction of light travel. Zero selects the dominant light.
    pub light_direction: Vec3,
}

impl ProjectedLightMask {
    pub(crate) fn with_default_direction(mut self, sun: Vec3) -> Self {
        self.light_direction = self.light_direction.try_normalize().unwrap_or(sun);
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

/// Composite-stage volume of cumulative in-scattering (RGB) and optical depth (A).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AtmosphereLut {
    /// Near, far, slice exponent, and log(far / near) in view-axis coordinates.
    pub range: [f32; 4],
}

impl AtmosphereLut {
    pub const TEXTURE: GraphResourceKey =
        GraphResourceKey::new("nara.atmosphere", "scattering_lut");
}

/// Per-view metadata published during planning and carried through recording.
#[derive(Default)]
pub struct ViewMetadata {
    values: HashMap<TypeId, Box<dyn Any + Send + Sync>>,
    pub(crate) producers: HashMap<GraphResourceKey, FeatureLocation>,
}

impl ViewMetadata {
    pub fn insert<T: Any + Send + Sync>(&mut self, value: T) {
        self.values.insert(TypeId::of::<T>(), Box::new(value));
    }

    pub fn get<T: Any>(&self) -> Option<&T> {
        self.values.get(&TypeId::of::<T>())?.downcast_ref()
    }

    pub(crate) fn texture_error(
        &self,
        key: GraphResourceKey,
        consumer: FeatureLocation,
        kind: FeatureTextureErrorKind,
    ) -> FeatureTextureError {
        FeatureTextureError {
            key,
            producer: self.producers.get(&key).copied(),
            consumer,
            kind,
        }
    }
}

/// Metadata and declared textures available to one feature hook.
pub struct ViewBlackboard<'a, 'scope> {
    pub(crate) metadata: &'scope mut ViewMetadata,
    pub(crate) graph: ViewPassResources<'a>,
    pub(crate) attachments: &'scope RenderFeature3dView<'a>,
    descriptor: FeatureDescriptor,
    location: FeatureLocation,
}

impl<'a, 'scope> ViewBlackboard<'a, 'scope> {
    pub(crate) fn new(
        metadata: &'scope mut ViewMetadata,
        graph: ViewPassResources<'a>,
        attachments: &'scope RenderFeature3dView<'a>,
        feature: &dyn RenderFeature3d,
        index: usize,
        hook: FeatureHook,
    ) -> Self {
        let descriptor = feature.descriptor();
        Self {
            metadata,
            graph,
            attachments,
            descriptor,
            location: FeatureLocation {
                feature: feature.name(),
                stage: descriptor.stage,
                hook,
                index,
            },
        }
    }

    pub fn insert<T: Any + Send + Sync>(&mut self, value: T) {
        self.metadata.insert(value);
    }

    pub fn get<T: Any>(&self) -> Option<&T> {
        self.metadata.get()
    }

    pub fn attachments(&self) -> &RenderFeature3dView<'a> {
        self.attachments
    }

    /// Borrows a required input whose producer has already written it.
    pub fn read(
        &self,
        key: GraphResourceKey,
    ) -> Result<(&'a wgpu::TextureView, GpuAllocationId), FeatureTextureError> {
        self.read_input(key, false)
    }

    /// Borrows an optional input. `None` means this view has no active producer for it.
    pub fn optional_read(
        &self,
        key: GraphResourceKey,
    ) -> Result<Option<(&'a wgpu::TextureView, GpuAllocationId)>, FeatureTextureError> {
        if !self.declares_read(key, true) {
            return Err(self.error(key, FeatureTextureErrorKind::UndeclaredAccess));
        }
        self.metadata
            .producers
            .contains_key(&key)
            .then(|| self.read_input(key, true))
            .transpose()
    }

    /// Borrows the allocation to be initialized by the current producer hook.
    pub fn write(
        &self,
        key: GraphResourceKey,
    ) -> Result<(&'a wgpu::TextureView, GpuAllocationId), FeatureTextureError> {
        if self.metadata.producers.get(&key) != Some(&self.location) {
            return Err(self.error(key, FeatureTextureErrorKind::UndeclaredAccess));
        }
        self.binding(key, self.graph.write(key))
    }

    fn declares_read(&self, key: GraphResourceKey, optional: bool) -> bool {
        self.descriptor.shared_reads.iter().any(|input| {
            input.key == key && input.hook == self.location.hook && input.optional == optional
        })
    }

    fn read_input(
        &self,
        key: GraphResourceKey,
        optional: bool,
    ) -> Result<(&'a wgpu::TextureView, GpuAllocationId), FeatureTextureError> {
        if !self.declares_read(key, optional) {
            return Err(self.error(key, FeatureTextureErrorKind::UndeclaredAccess));
        }
        // Several feature hooks can record inside one graph step. Planning has already
        // verified the intra-step order, and the step owns the output allocation.
        let texture = if self.graph.has_write(key) {
            self.graph.write(key)
        } else {
            self.graph.read(key)
        };
        self.binding(key, texture)
    }

    fn binding(
        &self,
        key: GraphResourceKey,
        binding: Result<GraphTexture<'a>, WgpuRenderError>,
    ) -> Result<(&'a wgpu::TextureView, GpuAllocationId), FeatureTextureError> {
        let error = || self.error(key, FeatureTextureErrorKind::UnavailableTexture);
        let texture = binding.map_err(|_| error())?;
        Ok((
            texture.target.view,
            texture.allocation_id.ok_or_else(error)?,
        ))
    }

    fn error(&self, key: GraphResourceKey, kind: FeatureTextureErrorKind) -> FeatureTextureError {
        self.metadata.texture_error(key, self.location, kind)
    }
}

/// Primary lighting and atmosphere summary for custom 3D render features.
#[derive(Clone, Copy, Debug)]
pub struct RenderFeature3dLighting {
    /// World-space unit direction of light travel from the dominant directional light.
    pub sun_direction: Vec3,
    /// Linear HDR sun radiance (`color * intensity`); zero when no directional light is active.
    pub sun_radiance: LinearRgb,
    /// Linear ambient illumination for the active camera layers.
    pub ambient_color: LinearRgb,
    /// Linear sky horizon color for reflection/atmosphere fallback.
    pub sky_horizon: LinearRgb,
    /// Linear sky zenith color for reflection/atmosphere fallback.
    pub sky_zenith: LinearRgb,
    /// Optional fog profile authored on the active camera.
    pub fog: Option<Fog3d>,
}

impl Default for RenderFeature3dLighting {
    fn default() -> Self {
        Self {
            sun_direction: Vec3::new(0.35, -0.85, -0.40).normalize(),
            sun_radiance: LinearRgb::BLACK,
            ambient_color: LinearRgb::BLACK,
            sky_horizon: LinearRgb::BLACK,
            sky_zenith: LinearRgb::BLACK,
            fog: None,
        }
    }
}

/// Stock light buffer and cookie atlas bindings for a feature that shades directional lights.
#[derive(Clone, Debug)]
pub struct RenderFeature3dLightCookies<'a> {
    /// Shared lightmap and cookie texture in the stock `texture_2d_array<f32>` layout.
    pub atlas: &'a wgpu::TextureView,
    pub atlas_residency: GpuAllocationId,
    /// Uniform buffer range in the stock `ViewData` layout. `counts.w` is the directional light
    /// count, and `counts.z` is the one-based cascade caster index (zero when absent).
    pub view: wgpu::BufferBinding<'a>,
    /// Read-only storage buffer range in the stock `array<Light>` layout. The dominant sun is
    /// the first directional light. Cookie projection uses the origin in `ViewData`.
    pub lights: wgpu::BufferBinding<'a>,
    /// Backing allocation shared by the view and light ranges.
    pub buffer_residency: GpuAllocationId,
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
    pub light_radiance: LinearRgb,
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
    pub viewport: nara_render_core::ViewportRect,
    /// Current jittered projection from the current camera-relative origin.
    pub raster_relative_world_to_clip: Mat4,
    /// Last committed jittered projection from `temporal.prev_origin`.
    pub prev_raster_relative_world_to_clip: Mat4,
    /// Linear HDR scene color (`Rgba16Float`), even on targets with post-processing disabled.
    pub color_format: wgpu::TextureFormat,
    /// `Depth32Float`, cleared to zero. Use `Greater` or `GreaterEqual` for reverse-Z tests.
    pub depth_format: wgpu::TextureFormat,
    pub sample_count: u32,
    /// Single-sample opaque HDR scene color copy when a `BeforeTransparent` or `AfterTransparent`
    /// feature requests [`FeatureFlags::SCENE_COLOR`].
    pub opaque_scene_color: Option<&'a wgpu::TextureView>,
    /// Single-sample reverse-Z opaque depth copy when a `BeforeTransparent` or `AfterTransparent`
    /// feature requests [`FeatureFlags::OPAQUE_DEPTH`]. Includes prior `AfterOpaque` draws
    /// (and `BeforeTransparent` depth writes when observed from `AfterTransparent`).
    pub opaque_depth: Option<&'a wgpu::TextureView>,
    /// Opaque depth at the raster sample count, available in `OpaqueComposite`.
    pub raster_depth: Option<&'a wgpu::TextureView>,
    pub raster_depth_residency: Option<GpuAllocationId>,
    /// Active directional CSM shadow map and projection data when a feature requests
    /// [`FeatureFlags::SHADOW_CASCADES`] and a shadow-casting directional light exists.
    pub shadow_cascades: Option<RenderFeature3dCascades<'a>>,
    /// Stock PBR view bindings for a late stage that requests [`FeatureFlags::SCENE_LIGHTING`].
    pub scene_lighting_group: Option<&'a wgpu::BindGroup>,
    /// Cookie resources for a color stage that requests [`FeatureFlags::DIRECTIONAL_COOKIES`].
    pub light_cookies: Option<RenderFeature3dLightCookies<'a>>,
    /// Dominant sun, ambient, sky, and fog context for the active view.
    pub lighting: RenderFeature3dLighting,
    /// Allocation identities for caches holding graph texture bindings.
    pub opaque_scene_color_residency: Option<GpuAllocationId>,
    pub opaque_depth_residency: Option<GpuAllocationId>,
    pub shadow_cascades_residency: Option<GpuAllocationId>,
    /// Stock camera visibility, available to opaque feature shading when GTAO runs.
    pub ambient_visibility: Option<&'a wgpu::TextureView>,
    pub ambient_visibility_residency: Option<GpuAllocationId>,
    /// Sanitized camera fog and linear exposure in the stock WESL `ViewFog` layout.
    pub fog_uniform: [[f32; 4]; 5],
    pub eye: Vec4,
    pub forward: Vec3,
    pub(crate) frame: &'a ViewFrameContext3d,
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
}

impl std::ops::Deref for RenderFeature3dView<'_> {
    type Target = ViewFrameContext3d;

    fn deref(&self) -> &Self::Target {
        self.frame
    }
}

/// GPU services available before beginning the active raster pass.
pub struct RenderFeature3dPrepare<'a, 'frame> {
    pub(crate) context: &'a mut RenderPassContext<'frame>,
    pub(crate) scratch: Option<(&'a wgpu::TextureView, GpuAllocationId)>,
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

    /// Prepares all histories in a group before any of its writes are recorded.
    pub fn prepare_history_group<const N: usize>(
        &mut self,
        view: nara_render_core::RenderViewId,
        requests: [(&'static str, PooledTextureDescriptor, bool); N],
    ) -> Result<[nara_render_core::gpu::PersistentTexturePair<'_>; N], WgpuRenderError> {
        self.context.prepare_history_group(view, requests)
    }

    /// Marks a prepared slot after its write has been recorded.
    pub fn mark_history_written(
        &mut self,
        view: nara_render_core::RenderViewId,
        slot: &'static str,
    ) {
        self.context.mark_history_written(view, slot);
    }

    /// Borrows the pooled transient declared by this feature for its current color stage.
    /// The view handle identifies its physical allocation across submissions.
    pub fn scratch_texture(&self) -> Option<&'a wgpu::TextureView> {
        self.scratch.as_ref().map(|(view, _)| *view)
    }

    /// Expires when the graph pool retires the scratch allocation.
    pub fn scratch_residency(&self) -> Option<GpuAllocationId> {
        self.scratch.map(|(_, id)| id)
    }

    /// Shared device/adapter context for the active submission.
    pub fn gpu_context(&self) -> &'frame GpuContext {
        self.context.gpu_context()
    }

    pub fn device(&self) -> &'frame wgpu::Device {
        self.context.device
    }

    /// Destination packet for the active feature hook.
    pub fn frame_packet(&self) -> &'frame RenderFramePacket {
        self.context.frame
    }

    /// Keeps a resource alive through verified completion of this target's commands.
    pub fn retain_for_submission(&mut self, resource: impl Send + Sync + 'static) {
        self.context.retain_for_submission(resource);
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

    /// Records a named scope on the frame encoder. Enable scope profiling to sample it.
    pub fn record_scope<R>(
        &mut self,
        label: &'static str,
        record: impl FnOnce(&mut RenderFeature3dPrepare<'_, 'frame>) -> R,
    ) -> R {
        self.context.record_scope(label, |context| {
            record(&mut RenderFeature3dPrepare {
                context,
                scratch: self.scratch,
                scene_lighting_layout: self.scene_lighting_layout,
            })
        })
    }

    /// Returns the submission's reserved counter bank when a slot is available.
    pub fn gpu_counter_buffer(&mut self) -> Option<&wgpu::Buffer> {
        self.context.gpu_counter_buffer()
    }

    /// Returns the immutable buffers for the stock packed mesh layout.
    pub fn mesh_buffers(&mut self, mesh: &Arc<MeshAsset>) -> Result<GpuMesh, WgpuRenderError> {
        self.context.mesh_buffers(mesh)
    }

    pub fn residency_bind_groups(&mut self) -> &mut ResidencyBindGroupCache {
        self.context.residency_bind_groups()
    }

    /// Returns a sampled view using the renderer's shared image cache.
    pub fn sampled_image(
        &mut self,
        image: &ImageAsset,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        self.context.sampled_image(image)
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

/// Installs features on 3D pipelines during app setup, before the host adopts their passes.
pub trait RenderFeature3dAppExt {
    fn add_render_feature_3d(
        &mut self,
        pipeline: ViewPipelineId,
        feature: impl RenderFeature3d,
    ) -> Result<&mut Self, PluginError>;
}

impl RenderFeature3dAppExt for App {
    fn add_render_feature_3d(
        &mut self,
        pipeline: ViewPipelineId,
        feature: impl RenderFeature3d,
    ) -> Result<&mut Self, PluginError> {
        let world = self.world_mut()?;
        let mut registry = world
            .get_non_send_mut::<RenderPassRegistry>()
            .ok_or_else(|| missing_feature_pipeline(pipeline))?;
        registry
            .view_pass_mut::<crate::Gpu3dPass>(pipeline)
            .ok_or_else(|| missing_feature_pipeline(pipeline))?
            .register_feature(feature);
        Ok(self)
    }
}

fn missing_feature_pipeline(pipeline: ViewPipelineId) -> PluginError {
    PluginError::SetupFailed {
        plugin: crate::RENDER_3D_CORE_PLUGIN_ID,
        message: format!("register a Gpu3dPass for {pipeline:?} before adding its feature"),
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

    fn descriptor(&self) -> FeatureDescriptor;

    fn name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }

    /// Declares scratch used within the feature's color stage. Compute or copy into it during
    /// preparation before sampling it during recording.
    fn scratch_texture(&self, _view: &ExtractedView) -> Option<PooledTextureDescriptor> {
        None
    }

    /// Declares view histories for submission-wide admission before recording.
    fn declare_history(
        &self,
        _view: &ExtractedView,
        _graph: &mut nara_render_core::gpu::ViewGraph<'_>,
    ) {
    }

    /// Describes one declared output when it is needed by this view.
    fn texture_descriptor(
        &self,
        _view: &ExtractedView,
        _key: GraphResourceKey,
    ) -> Option<PooledTextureDescriptor> {
        None
    }

    fn publish_view_metadata(&self, _view: &ExtractedView, _metadata: &mut ViewMetadata) {}

    /// Records early shared outputs in dependency order before opaque shading.
    fn compute(
        &mut self,
        _gpu: &mut RenderFeature3dPrepare<'_, '_>,
        _board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    fn prepare_depth_prepass(
        &mut self,
        _gpu: &mut RenderFeature3dPrepare<'_, '_>,
        _board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    fn depth_prepass(
        &mut self,
        _pass: &mut wgpu::RenderPass<'_>,
        _board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    /// Supplies conservative world bounds to include off-camera casters in the cascades.
    fn shadow_caster_bounds(&self, _view: &ExtractedView, _visit: &mut dyn FnMut(Aabb3d)) {}

    fn prepare_shadow_cascade(
        &mut self,
        _cascade: &RenderFeature3dShadowCasterView<'_>,
        _gpu: &mut RenderFeature3dPrepare<'_, '_>,
        _board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    fn shadow_cascade(
        &mut self,
        _cascade: &RenderFeature3dShadowCasterView<'_>,
        _pass: &mut wgpu::RenderPass<'_>,
        _board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    /// Captures ECS data once for the submission's views, before graph planning.
    fn extract(&mut self, _world: &World, _frames: &[&RenderFramePacket]) {}

    fn prepare(
        &mut self,
        _gpu: &mut RenderFeature3dPrepare<'_, '_>,
        _board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    fn draw(
        &mut self,
        _pass: &mut wgpu::RenderPass<'_>,
        _board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    /// Drops device-bound caches after a device error or device change.
    fn clear_caches(&mut self) {}
}

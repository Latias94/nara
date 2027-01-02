use nara_render_core::gpu::GpuAllocationId;
use std::{
    any::{Any, TypeId},
    collections::HashMap,
    sync::Arc,
};

use nara_app::{App, PluginError};
use nara_core::{Aabb3d, LinearRgb, Mat4, Vec2, Vec3, Vec4};
use nara_ecs::World;
use nara_render_core::{
    ExtractedView, RenderFramePacket, ViewPipelineId,
    gpu::{
        GraphResourceKey, GraphTexture, PooledTextureDescriptor, RenderPassRegistry,
        SubmissionFieldTexture, SubmissionPassContext, SubmissionPassPlan, ViewFrameContext3d,
        ViewPassResources, WgpuRenderError,
    },
};

use crate::Fog3d;

mod prepare;
pub use prepare::RenderFeature3dPrepare;

/// Screen-aligned 3D attachments for `PostProcessPass::required_view_transients`.
///
/// Texels use physical scene raster coordinates. On a target with several 3D views,
/// each producer replaces the data inside its viewport. A producer that clears color also
/// clears data outside its viewport.
pub struct Render3dShared;

impl Render3dShared {
    /// Early compute R32Float storage output, covering the viewport in attachment coordinates.
    pub const CONTACT_SHADOWS: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.contact_shadows");
    /// Early filterable float output (RGB irradiance and A visibility), covering the viewport.
    pub const SCREEN_INDIRECT: GraphResourceKey =
        GraphResourceKey::new("nara.3d", "3d.screen_indirect");
    /// Scene-linear opaque color and matching reverse-Z depth from the last committed frame.
    pub const OPAQUE_RADIANCE_HISTORY: &str = crate::gpu::screen_lighting::OPAQUE_RADIANCE_HISTORY;
    pub const OPAQUE_DEPTH_HISTORY: &str = crate::gpu::screen_lighting::OPAQUE_DEPTH_HISTORY;

    /// History formats retained by features declaring [`FeatureFlags::OPAQUE_HISTORY`].
    pub fn opaque_history_descriptors(
        extent: nara_render_core::Extent2d,
    ) -> [(&'static str, PooledTextureDescriptor); 2] {
        crate::gpu::screen_lighting::opaque_history_descriptors(extent)
    }
    /// 1× `Depth32Float`, readable as `texture_depth_2d`. Reverse-Z maps near to one
    /// and far/background to zero. A 4× view resolves to its closest covered sample.
    /// Includes opaque and alpha-masked coverage and depth written by stage hooks.
    pub const DEPTH_LABEL: &str = nara_render_core::gpu::post_process::DEPTH_LABEL;

    /// 1× `Rgba16Float`, readable as `texture_2d<f32>`.
    /// RGB is a signed, camera-facing view-space unit normal (+X right, +Y up, +Z back).
    /// Opaque and alpha-masked meshes supply their material shading normals. For depth
    /// written by other draws, normals are reconstructed unless a feature supplies an override.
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
    /// The three color outputs are produced and consumed together, in shader location order.
    pub(crate) const SSR_COLORS: [&str; 3] = [
        Self::SSR_SURFACE_LABEL,
        Self::SSR_F0_LABEL,
        Self::SSR_ENVIRONMENT_LABEL,
    ];

    /// 1× `Depth32Float` `D2Array` (3 layers), readable as `texture_depth_2d_array`.
    /// Produced when a shadow-casting directional light and shadow casters are active.
    pub const CSM_LABEL: &str = "3d.cascades";

    /// 1× Rgba16Float. Z stores log2 previous view depth. W is 0 for invalid, 1 for geometry or 2 for sky.
    /// XY stores `curr_uv - prev_uv` from **unjittered** clip positions. Viewport-local UV
    /// is `ndc * vec2(0.5, -0.5) + 0.5`, so reproject with `prev_uv = curr_uv - velocity`.
    /// For jittered raster UVs, also add `(previous_pixels - current_pixels) / viewport_size`
    /// using [`crate::ViewJitters3d::get`]. Background texels use camera rotation. Coordinates
    /// behind the previous camera and all texels on a history reset have zero velocity.
    /// A 4× view takes velocity from the closest depth sample. Scope consumers to the
    /// cameras with enabled [`crate::MotionVectors3d`].
    pub const VELOCITY_LABEL: &str = nara_render_core::gpu::post_process::VELOCITY_LABEL;
    /// On-demand 1× `R8Unorm`. Zero is stable and one is fully reactive.
    pub const REACTIVE_MASK_LABEL: &str = "3d.reactive_mask";
    /// On-demand 1× `R8Unorm` selective bloom weight (`0.0` = exempt, `1.0` = full bloom).
    /// Cleared to `1.0` and allocated only when a view has bloom enabled and at least one
    /// material or feature opts in with `bloom_contribution < 1.0`.
    pub const BLOOM_MASK_LABEL: &str = nara_render_core::gpu::post_process::BLOOM_MASK_LABEL;
}

/// Auxiliary surface outputs drawn against read-only reverse-Z depth.
/// Normals and velocity replay at the raster sample count before nearest-depth resolve.
/// Reactive coverage and selective bloom masks use the resolved depth. Pipelines must
/// specialize on `view.color_format` and `view.sample_count`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeatureSurfaceOutputs {
    Normals,
    Velocity,
    /// Write reactivity in the red channel. Use max blending for overlapping contributions.
    ReactiveMask,
    /// Write selective bloom contribution (`0.0..=1.0`) in the red channel. Cleared to `1.0`.
    BloomMask,
}

/// An insertion point for submission work or view draws.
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
    /// Once per submission, before any destination's shadows, culling, depth, or shading.
    /// Uses `plan_pre_visibility` and `record_pre_visibility` with submission-scoped fields.
    PreVisibility,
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
    /// Preparation and drawing inside the local shadow atlas node.
    LocalShadow,
    /// Preparation inside the main GPU cull node.
    Cull,
    /// Preparation inside the motion-vector geometry node.
    Motion,
    /// Preparation inside the stock transparent node.
    Transparent,
}

/// A shared texture input at a specific hook. Optional inputs can be absent for a view.
#[derive(Clone, Copy, Debug)]
pub struct FeatureTextureRead {
    pub key: GraphResourceKey,
    pub hook: FeatureHook,
    pub optional: bool,
}

/// A shared texture's first write, at Compute, DepthPrepare or Prepare.
/// ShadowPrepare can be skipped for every cascade and only supports reads.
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
    ReservedAttachment,
    PrematureRead,
    Cycle,
    InvalidWriteHook,
    InvalidDimension,
    InvalidSampleCount,
    InvalidFormat,
    InvalidUsage,
    InvalidExtent,
    InvalidMipCount,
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

/// Raster hooks or attachment flags declared by a compute-only render feature.
#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("compute-only feature {feature} declares raster flags {flags:?} or hook {hook:?}")]
pub struct ComputeOnlyFeatureError {
    pub feature: &'static str,
    pub flags: FeatureFlags,
    pub hook: Option<FeatureHook>,
}

bitflags::bitflags! {
    /// Scene attachments, auxiliary draws, and execution options for a feature.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct FeatureFlags: u32 {
        const SCENE_COLOR = 1 << 0;
        const OPAQUE_DEPTH = 1 << 1;
        const SCENE_LIGHTING = 1 << 2;
        const DIRECTIONAL_COOKIES = 1 << 3;
        const SHADOW_CASCADES = 1 << 4;
        const REQUIRE_SHADOW_CASCADES = 1 << 5;
        /// Participate in the depth prepass. Color draws may still add nearer surfaces.
        const DEPTH_PREPASS = 1 << 6;
        const CAST_SHADOWS = 1 << 7;
        const EARLY_COMPUTE = 1 << 8;
        /// Run after ordinary features in the same stage, in registration order.
        const LATE_DRAW = 1 << 9;
        /// Make single-sample prepass depth available to the early compute hook.
        const SCREEN_DEPTH = 1 << 10;
        /// Skip raster hooks and color attachment planning for a compute-only feature.
        const COMPUTE_ONLY = 1 << 11;
        /// Retain the opaque scene-linear radiance and depth for next-frame compute.
        const OPAQUE_HISTORY = 1 << 12;
        /// Draw depth into each active local-light shadow tile.
        const CAST_LOCAL_SHADOWS = 1 << 13;
        const WRITE_SURFACE_NORMALS = 1 << 14;
        const WRITE_SURFACE_VELOCITY = 1 << 16;
        const WRITE_REACTIVE_MASK = 1 << 17;
        const WRITE_BLOOM_MASK = 1 << 18;
        /// Request all source scopes for a simulation shared by multiple cameras.
        const SHARED_SIMULATION = 1 << 15;
    }
}

impl FeatureFlags {
    pub(crate) fn affects_shadow_plan(self) -> bool {
        self.intersects(
            Self::SCENE_LIGHTING
                | Self::CAST_SHADOWS
                | Self::CAST_LOCAL_SHADOWS
                | Self::SHADOW_CASCADES
                | Self::REQUIRE_SHADOW_CASCADES,
        )
    }
}

/// Static graph contract for a feature. View hooks can read submission fields by name.
/// `PreVisibility` uses submission declarations in `RenderFeature3d::plan_pre_visibility`.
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

    /// Rebase before packing, preserving the zero sentinel for invalid projections.
    #[must_use]
    pub fn relative_to(mut self, origin: Vec3) -> Self {
        self.origin_xz =
            (self.origin_xz.as_dvec2() - Vec2::new(origin.x, origin.z).as_dvec2()).as_vec2();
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

/// Camera-relative media shared by composite and surface passes. The optional last
/// LUT plane holds directional source radiance and path scale. Earlier planes store
/// radiance relative to that source and local opacity.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct AtmosphereLut {
    /// Near, far, slice exponent, and log(far / near) in view-axis coordinates.
    pub range: [f32; 4],
    /// RGB Rayleigh (or water) extinction and achromatic Mie extinction per metre.
    pub extinction: [f32; 4],
    /// Horizon blend start, end, strength, and presence of the directional source plane.
    pub horizon: [f32; 4],
    /// Depth-attenuated water tint and camera depth below the surface in metres.
    pub water: [f32; 4],
}

const _: () = {
    assert!(size_of::<AtmosphereLut>() == 64);
    assert!(std::mem::offset_of!(AtmosphereLut, extinction) == 16);
    assert!(std::mem::offset_of!(AtmosphereLut, horizon) == 32);
    assert!(std::mem::offset_of!(AtmosphereLut, water) == 48);
};

impl AtmosphereLut {
    pub const TEXTURE: GraphResourceKey =
        GraphResourceKey::new("nara.atmosphere", "scattering_lut");
}

/// Per-view metadata published during planning and carried through recording.
#[derive(Default)]
pub struct ViewMetadata {
    pub(crate) scopes: HashMap<GraphResourceKey, Vec<GraphResourceKey>>,
    local: HashMap<GraphResourceKey, GraphResourceKey>,
    values: HashMap<TypeId, Box<dyn Any + Send + Sync>>,
    pub(crate) producers: HashMap<GraphResourceKey, FeatureLocation>,
}

type SimulationField<'a, T> = ((&'a wgpu::TextureView, GpuAllocationId), T);

struct ScopedField<T> {
    key: GraphResourceKey,
    value: T,
    visibility: Vec<crate::ViewVisibility>,
}

impl ViewMetadata {
    /// Publish each source set once. Ordinary consumers see the local field only.
    pub fn world_field<T: Copy + Send + Sync + 'static>(
        &mut self,
        field: GraphResourceKey,
        scope: crate::WorldFieldScope,
        value: T,
        local: bool,
        visibility: Vec<crate::ViewVisibility>,
    ) {
        let key = scope.key(field);
        if local {
            self.local.insert(field, key);
            self.insert(value);
        }
        self.scopes.entry(field).or_default().push(key);
        let entries = self
            .values
            .entry(TypeId::of::<Vec<ScopedField<T>>>())
            .or_insert_with(|| Box::new(Vec::<ScopedField<T>>::new()));
        entries
            .downcast_mut::<Vec<ScopedField<T>>>()
            .unwrap()
            .push(ScopedField {
                key,
                value,
                visibility,
            });
    }
    pub(crate) fn field_key(&self, field: GraphResourceKey) -> GraphResourceKey {
        self.local.get(&field).copied().unwrap_or(field)
    }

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
    pub(crate) location: FeatureLocation,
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

    /// Reports a DDGI history allocation fallback for this view.
    pub fn report_ddgi_history_budget(&mut self, probes_available: bool) {
        self.insert(crate::gpu::gi_status::DdgiHistoryBudget(probes_available));
    }

    /// Reports whether diffuse GI probes are actively updating/resolving for this view
    /// (distinct from debug/low-tier indoor fallback fills writing `SCREEN_INDIRECT`).
    pub fn report_ddgi_active(&mut self, probes_active: bool) {
        self.insert(crate::gpu::gi_status::DdgiProbeState(probes_active));
    }

    /// Pick the narrowest matching camera layer set deterministically for shared simulation.
    pub fn simulation_field<T: Copy + 'static>(
        &self,
        field: GraphResourceKey,
        entity: nara_ecs::Entity,
        layers: nara_render_data::RenderLayers,
    ) -> Result<Option<SimulationField<'a, T>>, FeatureTextureError> {
        if !self
            .descriptor
            .flags
            .contains(FeatureFlags::SHARED_SIMULATION)
            || !self.declares_read(field, true)
        {
            return Err(self.error(field, FeatureTextureErrorKind::UndeclaredAccess));
        }
        let Some(entries) = self.get::<Vec<ScopedField<T>>>() else {
            return Ok(self.optional_read(field)?.zip(self.get::<T>().copied()));
        };
        let chosen = entries
            .iter()
            .filter_map(|entry| {
                let rank = entry
                    .visibility
                    .iter()
                    .filter(|v| v.sees(entity, layers))
                    .map(|v| (v.layers().bits() ^ layers.bits()).count_ones())
                    .min()?;
                Some((rank, entry))
            })
            .min_by_key(|(rank, _)| *rank);
        chosen
            .map(|(_, entry)| {
                self.binding(field, self.graph.read(entry.key))
                    .map(|texture| (texture, entry.value))
            })
            .transpose()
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
        (self.metadata.producers.contains_key(&key)
            || self
                .graph
                .submission_field(self.metadata.field_key(key))
                .is_some())
        .then(|| self.read_input(key, true))
        .transpose()
    }

    /// Returns the generation and dirty tiles of a world field declared as a hook input.
    pub fn submission_field(
        &self,
        key: GraphResourceKey,
    ) -> Result<Option<SubmissionFieldTexture<'a>>, FeatureTextureError> {
        if !self.declares_read(key, false) && !self.declares_read(key, true) {
            return Err(self.error(key, FeatureTextureErrorKind::UndeclaredAccess));
        }
        Ok(self.graph.submission_field(self.metadata.field_key(key)))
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
            self.graph.read(self.metadata.field_key(key))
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
    /// Origin-relative cascade projections matching the stock PBR shadow path at large coordinates.
    pub projections: [ShadowProjection; 3],
    /// World-space unit direction of light travel.
    pub light_direction: Vec3,
    pub light_radiance: LinearRgb,
    /// Whether this caster is also the dominant directional light.
    pub is_dominant: bool,
    /// Depth bias, normal bias, and filtering radius in texels.
    pub filter: Vec3,
    /// Minimum directional shadow distance from the camera's near plane, in world units.
    pub near_distance: f32,
    /// Optional PCSS parameters `[light_angular_radius_rad, penumbra_scale]`; zero disables PCSS.
    pub pcss: [f32; 2],
    /// View-space split distances `[s0, s1, s2]` and cascade blend overlap in `w`.
    pub splits: Vec4,
    /// World-space texel size for each cascade (`0..3`).
    pub texel_sizes: [f32; 3],
    /// Inverse light-space depth span for each cascade (`0..3`).
    pub inverse_depth_spans: [f32; 3],
    /// Split near-plane anchor, kept separate to preserve sub-pixel offsets.
    pub origin: Vec3,
    pub near_center_relative: Vec3,
    /// Camera depth axis (`xyz`) and near-plane offset (`w`): `dot(world_pos, xyz) + w`.
    pub depth_axis: Vec4,
}

pub(crate) fn cascade_depth_axis(axis: Vec3, anchor: Vec3, near: Vec3, origin: Vec3) -> Vec4 {
    let offset = (origin.as_dvec3() - anchor.as_dvec3()) - near.as_dvec3();
    axis.extend(offset.dot(axis.as_dvec3()) as f32)
}

impl RenderFeature3dCascades<'_> {
    /// Receiver depth plane for positions measured from the raster origin.
    #[must_use]
    pub fn depth_axis_relative_to(&self, origin: Vec3) -> Vec4 {
        cascade_depth_axis(
            self.depth_axis.truncate(),
            self.origin,
            self.near_center_relative,
            origin,
        )
    }

    /// Cascade light-clip matrices expressed relative to `origin` without an absolute f32 round-trip.
    #[must_use]
    pub fn matrices_relative_to(&self, origin: Vec3) -> [Mat4; 3] {
        self.projections
            .map(|projection| projection.relative_to(origin))
    }
}

/// Directional light selected by the renderer for cascaded shadows in this view.
#[derive(Clone, Copy, Debug)]
pub struct DirectionalShadowCaster3d {
    /// Zero-based index in the view's directional light list.
    pub index: u32,
    pub toward_light: Vec3,
}

/// Projection and target parameters for one directional cascade or local shadow tile.
#[derive(Clone, Debug)]
pub struct RenderFeature3dShadowCasterView<'a, const LOCAL: bool = false> {
    pub camera: RenderFeature3dView<'a>,
    pub cascade_index: usize,
    pub(crate) projection: ShadowProjection,
    pub resolution: u32,
    pub(crate) tile: Option<nara_core::ViewportRect>,
}

/// Local shadow projection. Public hooks can name this as `RenderFeature3dShadowCasterView<'_, true>`.
pub type RenderFeature3dLocalShadowView<'a> = RenderFeature3dShadowCasterView<'a, true>;

impl<const LOCAL: bool> RenderFeature3dShadowCasterView<'_, LOCAL> {
    /// Shadow projection for positions expressed relative to `origin` in the local world.
    #[must_use]
    pub fn clip_from_origin(&self, origin: Vec3) -> Mat4 {
        self.projection.relative_to(origin)
    }
}

impl RenderFeature3dLocalShadowView<'_> {
    pub fn tile_index(&self) -> usize {
        self.cascade_index
    }

    pub fn tile_viewport(&self) -> nara_core::ViewportRect {
        self.tile.expect("local shadow atlas tile")
    }
}

pub use nara_render_data_3d::local_shadows::ShadowProjection;
/// Camera and attachment information shared by a feature's preparation and recording.
#[derive(Clone, Debug)]
pub struct RenderFeature3dView<'a> {
    pub plan: nara_render_core::gpu::ResolvedViewPlan,
    pub view: &'a ExtractedView,
    /// The captured camera belongs to an origin-exempt spatial domain.
    pub camera_origin_exempt: bool,
    pub viewport: nara_render_core::ViewportRect,
    /// Current jittered projection from the current camera-relative origin.
    pub raster_relative_world_to_clip: Mat4,
    /// Last committed jittered projection from `temporal.prev_origin`.
    pub prev_raster_relative_world_to_clip: Mat4,
    /// Active color attachment format, including surface outputs and linear scene fallbacks.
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
    /// Stock PBR view bindings for a color stage that requests [`FeatureFlags::SCENE_LIGHTING`].
    pub scene_lighting_group: Option<&'a wgpu::BindGroup>,
    /// Cookie resources for a color stage that requests [`FeatureFlags::DIRECTIONAL_COOKIES`].
    pub light_cookies: Option<RenderFeature3dLightCookies<'a>>,
    /// Dominant sun, ambient, sky, and fog context for the active view.
    pub lighting: RenderFeature3dLighting,
    /// Allocation identities for caches holding graph texture bindings.
    pub opaque_scene_color_residency: Option<GpuAllocationId>,
    pub opaque_depth_residency: Option<GpuAllocationId>,
    pub shadow_cascades_residency: Option<GpuAllocationId>,
    /// Screen-space diffuse irradiance in RGB and ambient visibility in alpha, when available.
    pub screen_indirect_ao: Option<&'a wgpu::TextureView>,
    pub screen_indirect_ao_residency: Option<GpuAllocationId>,
    /// Screen-space contact mask for `directional_shadow_caster`.
    pub contact_shadows: Option<&'a wgpu::TextureView>,
    pub contact_shadows_residency: Option<GpuAllocationId>,
    pub directional_shadow_caster: Option<DirectionalShadowCaster3d>,
    /// Sanitized camera fog and linear exposure in the stock WESL `ViewFog` layout.
    pub fog_uniform: [[f32; 4]; 5],
    pub eye: Vec4,
    pub forward: Vec3,
    pub(crate) frame: &'a ViewFrameContext3d,
}

impl<'a> RenderFeature3dView<'a> {
    /// Validated physical texel bounds of the raster attachments.
    pub fn render_region(&self) -> nara_render_core::gpu::RegionUniform {
        nara_render_core::gpu::RegionUniform::try_from(nara_render_core::ImageRegion {
            active: self.plan.resolution.render_rect,
            allocation: self.plan.resolution.render_allocation,
        })
        .expect("validated render region")
    }

    /// Gradient bias for reconstructed material surfaces only.
    pub fn temporal_mip_bias(&self) -> f32 {
        use nara_render_core::gpu::ReconstructionMode::*;
        match self.plan.reconstruction {
            BuiltinTier0 | BuiltinTier1 | External(_) => self.plan.sampling.current.mip_lod_bias,
            _ => 0.0,
        }
    }

    /// Local origin of `raster_relative_world_to_clip`.
    #[must_use]
    pub fn raster_origin(&self) -> Vec3 {
        self.view
            .mapping_3d()
            .and_then(nara_render_core::ViewMapping3d::camera_world_position)
            .unwrap_or(self.camera_position)
    }

    /// Absolute wind origin for `origin`, honoring `camera_origin_exempt` across rebases.
    #[must_use]
    pub fn wind_origin(&self, origin: Vec3) -> [f64; 3] {
        crate::wind::wind_origin(&self.temporal, origin, self.camera_origin_exempt)
    }
}

impl std::ops::Deref for RenderFeature3dView<'_> {
    type Target = ViewFrameContext3d;

    fn deref(&self) -> &Self::Target {
        self.frame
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

/// Depth contribution of a feature to one directional shadow cascade.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum ShadowStability {
    /// Redraw on every submission, including time-dependent displacement.
    #[default]
    Dynamic,
    /// Increment the revision whenever depth or coverage can change. Bounds are
    /// conservative world-space caster bounds and participate in invalidation.
    /// Also report off-camera casters through `shadow_caster_bounds` for fitting.
    Stable { revision: u64, bounds: Aabb3d },
    /// Neither prepare nor draw this feature for the specified cascade.
    Inactive,
}

// Each optional raster hook has a preparation phase and a recording phase.
macro_rules! raster_hooks {
    ($prepare:ident, $draw:ident $(, $view:ty)?) => {
        fn $prepare(
            &mut self,
            $(_view: &$view,)?
            _gpu: &mut RenderFeature3dPrepare<'_, '_>,
            _board: &mut ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }

        fn $draw(
            &mut self,
            $(_view: &$view,)?
            _pass: &mut wgpu::RenderPass<'_>,
            _board: &mut ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    };
}

/// Injects draws into a 3D view through [`crate::Gpu3dPass::register_feature`].
///
/// Prepare GPU resources before the pass begins. Recording receives an active color and depth
/// attachment through the render pass, with the view's viewport and scissor already set.
/// Bind a pipeline compatible with the supplied formats and sample count. Write scene-linear
/// color with premultiplied alpha and keep draws within the view's viewport.
/// An error rejects the frame through the renderer's normal error path.
pub trait RenderFeature3d: Send + Sync + 'static {
    crate::render_effects::effect_pso_hooks!();

    /// Stage CPU history once per admitted camera, including frames without visible draws.
    fn stage_view_history(
        &mut self,
        _handle: nara_render_core::gpu::HistoryTransactionHandle,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    /// Resolve device-dependent demand before extraction and graph resource declarations.
    fn prepare_device(
        &mut self,
        _capabilities: nara_render_core::gpu::GpuCapabilitiesSummary,
        _backend: wgpu::Backend,
    ) {
    }

    /// Prepares the requested attachment using its format and camera data.
    fn prepare_surface_output(
        &mut self,
        _output: FeatureSurfaceOutputs,
        _gpu: &mut RenderFeature3dPrepare<'_, '_>,
        _view: &RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    /// Draw visible feature coverage with depth writes disabled.
    fn draw_surface_output(
        &mut self,
        _output: FeatureSurfaceOutputs,
        _pass: &mut wgpu::RenderPass<'_>,
        _view: &RenderFeature3dView<'_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    /// Stages frame-wide resource retirement against the admitted destination set.
    fn begin_frame_extraction(
        &mut self,
        _world: &World,
        _frames: &[&RenderFramePacket],
        _complete: bool,
    ) {
    }

    /// Settles CPU extraction at submission admission. World-field writes settle on the GPU ticket.
    fn finish_frame_extraction(&mut self, _submitted: bool) {}

    /// Settle GPU work even if a dependency prevented publication.
    fn finish_target(&mut self, _frame: &RenderFramePacket, _submitted: bool) {}

    /// Settle CPU observations after GPU settlement. Only published destinations may
    /// advance visible history. Window picks still wait for a presentation receipt.
    fn history_hook(&mut self) -> Option<&mut dyn nara_render_core::gpu::HistoryHook> {
        None
    }
    fn finish_target_publication(&mut self, _frame: &RenderFramePacket, _published: bool) {}

    /// Drop one outstanding window receipt without retiring the destination.
    fn discard_presentation(
        &mut self,
        _target: nara_render_core::RenderTarget,
        _stamp: nara_render_core::RenderPresentationStamp,
    ) {
    }

    /// Releases submitted resources for outputs whose presentation lifetime has ended.
    fn retire_targets(
        &mut self,
        _retired: &dyn Fn(
            nara_render_core::RenderTarget,
            nara_render_core::RenderPresentationStamp,
        ) -> bool,
    ) {
    }

    /// The answer must remain stable from extraction through recording. Features that affect
    /// shadows supply their activity during [`Self::inspect_demand`] for image ordering.
    fn is_active_for_view(&self, _view: &ExtractedView) -> bool {
        true
    }

    /// Whether this feature requires stock scene lighting (and shadows) for `view`.
    /// Dynamic receivers without `SCENE_LIGHTING` must make demand available at
    /// [`Self::inspect_demand`] and preserve it through [`Self::extract_inspected`].
    fn needs_scene_lighting_for_view(&self, view: &ExtractedView) -> bool {
        self.descriptor()
            .flags
            .contains(FeatureFlags::SCENE_LIGHTING)
            && self.is_active_for_view(view)
    }

    /// Whether this feature has selective bloom-mask writes (`bloom_contribution < 1.0`) for
    /// `view`. Defaults to `true` whenever [`FeatureFlags::WRITE_BLOOM_MASK`] is declared and
    /// the feature is active; dynamic features (such as 3D sprites) can override this to return
    /// `false` on views where every visible instance uses default `bloom_contribution == 1.0`,
    /// keeping `3d.bloom_mask` unallocated.
    fn writes_bloom_mask_for_view(&self, view: &ExtractedView) -> bool {
        self.descriptor()
            .flags
            .contains(FeatureFlags::WRITE_BLOOM_MASK)
            && self.is_active_for_view(view)
    }

    /// Discrete revision of a lighting effect after per-view raster admission.
    /// Continuous parameters such as intensities and blending weights must be excluded.
    fn lighting_history_key(&self, _view: &ExtractedView) -> Option<u64> {
        None
    }

    fn descriptor(&self) -> FeatureDescriptor;

    fn name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }

    /// Declares this `PreVisibility` feature's named field dependencies after extraction.
    fn plan_pre_visibility(
        &self,
        _pass: &mut SubmissionPassPlan<'_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    /// Encodes this `PreVisibility` feature's compute, copy, or raster work once per submission.
    fn record_pre_visibility(
        &mut self,
        _gpu: &mut SubmissionPassContext<'_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    /// Prepares declared inputs inside a local shadow, cull, motion, or transparent graph node.
    fn prepare_pass_inputs(
        &mut self,
        _hook: FeatureHook,
        _gpu: &mut RenderFeature3dPrepare<'_, '_>,
        _board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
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

    raster_hooks!(prepare_depth_prepass, depth_prepass);

    /// Supplies conservative world bounds to include off-camera casters in the cascades.
    fn shadow_caster_bounds(&self, _view: &ExtractedView, _visit: &mut dyn FnMut(Aabb3d)) {}

    /// Queried before command preparation. Stable features must account for all
    /// inputs to their shadow pass, including shader animation and streamed assets.
    fn shadow_stability(&self, _cascade: &RenderFeature3dShadowCasterView<'_>) -> ShadowStability {
        ShadowStability::Dynamic
    }

    raster_hooks!(
        prepare_shadow_cascade,
        shadow_cascade,
        RenderFeature3dShadowCasterView<'_>
    );

    /// Snapshot visibility, lighting demand and caster bounds before image ordering.
    /// The default runs `extract` here for features whose flags affect shadow planning.
    /// This may run for a redraw query alone. Leave simulation, GPU state and history untouched.
    fn inspect_demand(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        if self.descriptor().flags.affects_shadow_plan() {
            self.extract(world, frames);
        }
    }

    /// Finish extraction for admitted targets after dependency ordering. Override both hooks
    /// to split shadow demand from work that needs the ordered packets or submission stamp.
    /// A split must preserve the shadow image reads declared during inspection.
    fn extract_inspected(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        if !self.descriptor().flags.affects_shadow_plan() {
            self.extract(world, frames);
        }
    }

    /// Captures ECS data for the views before graph planning. The default inspection calls this
    /// with candidate views before ordering when the feature's flags affect shadow planning.
    fn extract(&mut self, _world: &World, _frames: &[&RenderFramePacket]) {}

    // Keep per-tile draw state from preparation until atlas recording.
    raster_hooks!(
        prepare_local_shadow,
        local_shadow,
        RenderFeature3dLocalShadowView<'_>
    );
    raster_hooks!(prepare, draw);

    /// Drops device-bound caches after a device error or device change.
    fn clear_caches(&mut self) {}
}

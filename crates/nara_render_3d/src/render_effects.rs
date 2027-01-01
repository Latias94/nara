use nara_ecs::World;
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderTarget,
    gpu::{GpuAllocationId, RenderPassContext, RenderTargetView, WgpuRenderError},
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::Frustum;

use crate::{ViewJitter3d, view_fog::ViewFog};

/// Camera-relative receiver frustum used during decal extraction and pass planning.
#[derive(Clone, Copy)]
pub struct DecalFrustum3d {
    pub origin: nara_core::Vec3,
    pub frustum: Frustum,
}

impl DecalFrustum3d {
    pub fn from_mapping(
        mapping: nara_core::ViewMapping3d,
        camera_position: Option<nara_core::Vec3>,
    ) -> Option<Self> {
        let camera = nara_render_data_3d::view_geometry::CameraGeometry3d::new(mapping)?;
        let origin = camera.relative_origin(camera_position);
        let frustum = Frustum::from_clip_matrix(camera.relative_clip(origin))?;
        Some(Self { origin, frustum })
    }

    pub fn intersects_sphere(&self, bounds: nara_core::BoundingSphere) -> bool {
        let center = (bounds.center().as_dvec3() - self.origin.as_dvec3()).as_vec3();
        nara_core::BoundingSphere::new(center, bounds.radius())
            .is_none_or(|sphere| self.frustum.intersects_sphere(sphere))
    }
}

/// Transparency rendering strategy for stock alpha-blended 3D meshes.
/// Insert as a world resource. Defaults to back-to-front sorted blending.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, nara_ecs::Resource)]
pub enum TransparencyMode {
    /// Classic back-to-front per-object sorted alpha blending.
    #[default]
    Sorted,
    /// McGuire & Bavoil (2013) weighted blended order-independent transparency.
    /// Stock straight and premultiplied layers composite before sorted refraction,
    /// custom materials, additive draws and effects.
    WeightedBlendedOit,
}

/// Stable, namespaced identifier supplied by a feature or raster effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EffectPsoOwnerId(pub &'static str);

impl EffectPsoOwnerId {
    /// Hashes a stable, ordered list of shader modules without exposing the hash implementation.
    #[must_use]
    pub fn shader_fingerprint(self, sources: &[&str]) -> [u8; 32] {
        let mut hash = blake3::Hasher::new();
        hash.update(b"nara.effect.pso.v1");
        for part in std::iter::once(self.0).chain(sources.iter().copied()) {
            hash.update(&(part.len() as u64).to_le_bytes());
            hash.update(part.as_bytes());
        }
        hash.finalize().into()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EffectPsoPassKind {
    Compute,
    ProjectedDecal,
    SortedTransparency,
    AfterTransparent,
    ReactiveMask,
    OpaqueComposite,
}

/// Attachment identity shared by collection and dispatch, independent of a live view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EffectPsoView3d {
    pub color_format: wgpu::TextureFormat,
    pub depth_format: Option<wgpu::TextureFormat>,
    pub sample_count: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EffectPsoRecipeKey3d {
    pub owner: EffectPsoOwnerId,
    pub pass: EffectPsoPassKind,
    pub view: EffectPsoView3d,
    /// Owner-defined specialization bits, stable across frames.
    pub variant: u64,
}
pub struct EffectPsoContext3d<'a> {
    pub device: &'a wgpu::Device,
    pub scene_lighting_layout: Option<&'a wgpu::BindGroupLayout>,
    pub pipeline_cache: Option<&'a wgpu::PipelineCache>,
    /// Adapter support for sample-rate shading, independent of the requested sample count.
    pub per_sample_shading: bool,
    /// False when polling validation without a cold-dispatch slot.
    pub allow_dispatch: bool,
}

/// The camera state and frame age used when preparing a raster effect.
#[derive(Clone, Copy)]
pub struct EffectView3d<'a> {
    pub scene_lighting_layout: Option<&'a wgpu::BindGroupLayout>,
    pub scene_lighting_group: Option<&'a wgpu::BindGroup>,
    pub view: &'a ExtractedView,
    pub visibility: &'a crate::ViewVisibility,
    pub raster_origin: nara_core::Vec3,
    pub jitter: ViewJitter3d,
    pub fog: ViewFog,
    pub frame: u64,
}

/// Attachments for projected decals, at the opaque pass's raster sample count.
pub struct DecalTargets3d<'a> {
    pub depth: RenderTargetView<'a>,
    pub depth_residency: Option<GpuAllocationId>,
    /// Reverse-Z depth of visible surfaces marked as decal exclusions.
    pub excluded: Option<RenderTargetView<'a>>,
    pub excluded_residency: Option<GpuAllocationId>,
    pub color: RenderTargetView<'a>,
    pub resolve: Option<RenderTargetView<'a>>,
    pub preserve_color: bool,
}

/// Prepared transparent draws in descending depth order, measured from the camera's near plane.
/// The renderer interleaves these draws with mesh batches, including scene-color transmission.
pub trait SortedTransparency3d: 'static {
    fn instance_count(&self) -> usize;

    /// Records the pending draws strictly farther away than `depth` and returns the draw count.
    fn draw_before(&mut self, pass: &mut wgpu::RenderPass<'_>, depth: f32) -> usize;
}

// Features and effects expose the same optional prewarm contract.
macro_rules! effect_pso_hooks {
    () => {
        fn collect_pso_recipes(
            &self,
            _view: &crate::EffectPsoView3d,
            _out: &mut Vec<crate::EffectPsoRecipeKey3d>,
        ) {
        }
        fn prewarm_pso(
            &mut self,
            _ctx: &crate::EffectPsoContext3d<'_>,
            _recipe: &crate::EffectPsoRecipeKey3d,
        ) -> crate::PsoPrewarmOutcome {
            crate::PsoPrewarmOutcome::Unsupported
        }
        fn pso_shader_fingerprint(&self) -> [u8; 32] {
            [0; 32]
        }
    };
}
pub(crate) use effect_pso_hooks;

/// Optional raster effects with positions fixed by the scene color and depth graph.
/// Decals project onto opaque depth before scene-color sampling. Sorted transparency
/// draws into the stock transparent pass with matching color and read-only reverse-Z depth.
pub trait RenderEffects3d: Send + Sync + 'static {
    fn lit_decals_snapshot(&self) -> &[nara_render_data_3d::LitDecalItem3d] {
        &[]
    }
    fn needs_scene_lighting(&self) -> bool {
        false
    }

    /// Reports lighting demand before extraction for this target.
    fn inspect_lighting_demand(&self, _world: &World, _target: RenderTarget) -> bool {
        false
    }

    fn needs_scene_lighting_for_target(&self, _target: RenderTarget) -> bool {
        self.needs_scene_lighting()
    }

    /// Reports per-view lighting demand before extraction.
    fn inspect_lighting_demand_for_view(&self, world: &World, view: &ExtractedView) -> bool {
        self.inspect_lighting_demand(world, view.target)
    }

    /// Reports per-view lighting demand after extraction for this view.
    fn needs_scene_lighting_for_view(&self, view: &ExtractedView) -> bool {
        self.needs_scene_lighting_for_target(view.target)
    }

    effect_pso_hooks!();
    fn begin_frame(&mut self, frame: u64, targets: &[&RenderFramePacket]);
    fn abort_frame(&mut self);
    fn clear_caches(&mut self);

    /// Capture the target before its graph is planned. `receivers` lists views with opaque depth.
    fn extract(
        &mut self,
        world: &World,
        target: RenderTarget,
        layers: RenderLayers,
        eligible: &dyn Fn(
            nara_ecs::Entity,
            RenderLayers,
            Option<nara_core::BoundingSphere>,
        ) -> bool,
        receivers: &mut dyn Iterator<Item = (RenderLayers, DecalFrustum3d)>,
    );

    /// Select a capture for graph planning or recording.
    fn select_target(&mut self, target: RenderTarget);
    fn has_decals(&self, visibility: &crate::ViewVisibility, frustum: &DecalFrustum3d) -> bool;
    fn has_transparency(&self, visibility: &crate::ViewVisibility) -> bool;
    fn record_decals(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: EffectView3d<'_>,
        targets: DecalTargets3d<'_>,
    ) -> Result<(), WgpuRenderError>;
    fn prepare_transparency(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: EffectView3d<'_>,
        color: RenderTargetView<'_>,
        depth: RenderTargetView<'_>,
        depth_residency: Option<GpuAllocationId>,
    ) -> Result<Option<&mut dyn SortedTransparency3d>, WgpuRenderError>;
}

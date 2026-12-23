use nara_ecs::World;
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderTarget,
    gpu::{GpuAllocationId, RenderPassContext, RenderTargetView, WgpuRenderError},
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::Frustum;

use crate::{ViewJitter3d, view_fog::ViewFog};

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

/// The camera state and frame age used when preparing a raster effect.
#[derive(Clone, Copy)]
pub struct EffectView3d<'a> {
    pub view: &'a ExtractedView,
    pub visibility: &'a crate::ViewVisibility,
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

/// Optional raster effects with positions fixed by the scene color and depth graph.
/// Decals project onto opaque depth before scene-color sampling. Sorted transparency
/// draws into the stock transparent pass with matching color and read-only reverse-Z depth.
pub trait RenderEffects3d: Send + Sync + 'static {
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
        receivers: &mut dyn Iterator<Item = (RenderLayers, Frustum)>,
    );

    /// Select a capture for graph planning or recording.
    fn select_target(&mut self, target: RenderTarget);
    fn has_decals(&self, visibility: &crate::ViewVisibility, frustum: &Frustum) -> bool;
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

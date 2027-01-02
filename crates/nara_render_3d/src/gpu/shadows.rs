pub(super) use crate::gpu::instances::coverage_alpha;
use nara_core::{
    Aabb3d, Affine3A, LinearRgb, Mat4, Vec2, Vec3, Vec4, camera::rh::view::look_to_mat4,
};
use nara_pbr_shader::PsoAlphaMode;
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, RenderFrameSourceGeneration, RenderTarget,
    ViewMapping3d,
    gpu::{GpuAllocation, PooledTextureDescriptor, RenderPassContext},
};
use nara_render_data_3d::{cascade_fit::fit_cascade, local_shadows::projection_margin};
use nara_scene::spatial::Frustum;
use std::sync::Arc;

use crate::{RenderFeature3dCascades, ShadowConfig3d, render_feature::ShadowProjection};

use super::{
    instances::{Draw, pad_vertex_bounds},
    pipeline::DEPTH_FORMAT,
    scene::{Scene, ViewData, ViewGeometry, ViewVisibility},
};

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/shadows/render_tests.rs"]
mod render_tests;

pub(super) const CASCADE_COUNT: usize = 3;
mod fit;
pub(super) use fit::{CascadeProjection, Cascades, FrozenCascade};
#[cfg(test)]
use fit::{StaticFit, fit_static_cascade};

pub(super) fn env_static_key(env: nara_scene::EnvironmentFrame3d) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut key = std::collections::hash_map::DefaultHasher::new();
    let surface = env.surface_targets;
    for value in env.climate_weights.into_iter().chain([
        env.cyclic_phase,
        env.temperature_c,
        env.moisture,
        env.precipitation,
        surface.snow,
        surface.wetness,
        surface.litter,
        surface.frost,
    ]) {
        (value + 0.0).to_bits().hash(&mut key);
    }
    key.finish()
}

fn origin_key(offset: [f64; 3]) -> [u64; 3] {
    offset.map(|v| (v + 0.0).to_bits())
}

pub(super) struct StaticPlanHint {
    resolution: u32,
    config: ShadowConfig3d,
    light_entity: Option<nara_ecs::Entity>,
    light_direction: Vec3,
    filter: Vec3,
    pcss: [f32; 2],
    visibility: ViewVisibility,
    static_bounds: Arc<fit::CachedStaticLightBounds>,
    frozen: [Option<FrozenCascade>; CASCADE_COUNT],
}

pub(super) fn casts_shadow(scene: &Scene, draw: &Draw) -> bool {
    scene.instances.casts_shadow(draw)
}

pub(super) fn descriptor(resolution: u32) -> PooledTextureDescriptor {
    let size = Extent2d {
        width: resolution,
        height: resolution,
    };
    let mut desc = PooledTextureDescriptor::target(size, DEPTH_FORMAT);
    desc.size.depth_or_array_layers = CASCADE_COUNT as u32;
    desc.usage = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING;
    desc.view_dimension = Some(wgpu::TextureViewDimension::D2Array);
    desc
}

pub(super) struct Depth {
    pub(super) view: wgpu::TextureView,
    pub(super) id: GpuAllocation,
    pub(super) layers: [wgpu::TextureView; CASCADE_COUNT],
}

impl Depth {
    fn new(context: &mut RenderPassContext<'_>, side: u32) -> Self {
        let usage =
            descriptor(side).usage | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST;
        Self::allocate(context, side, "nara_3d_persistent_cascades", usage)
    }
    fn new_static(context: &mut RenderPassContext<'_>, side: u32) -> Self {
        let usage = wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST;
        Self::allocate(context, side, "nara_3d_persistent_static_cascades", usage)
    }
    fn allocate(
        context: &mut RenderPassContext<'_>,
        side: u32,
        label: &str,
        usage: wgpu::TextureUsages,
    ) -> Self {
        let desc = super::bindings::texture(label, descriptor(side).size, DEPTH_FORMAT, usage);
        Self::from_texture(context.create_texture(&desc))
    }

    fn from_texture(texture: wgpu::Texture) -> Self {
        Self {
            view: texture.create_view(&Default::default()),
            id: GpuAllocation::default(),
            layers: std::array::from_fn(|i| {
                texture.create_view(&wgpu::TextureViewDescriptor {
                    dimension: Some(wgpu::TextureViewDimension::D2),
                    base_array_layer: i as u32,
                    array_layer_count: Some(1),
                    ..Default::default()
                })
            }),
        }
    }
}

/// Checks whether the active backend supports single-layer `Depth32Float` texture-to-texture copy.
pub(super) fn supports_static_depth_copy(adapter: &wgpu::Adapter) -> bool {
    // NOOP reports empty format usages. Exercise split CSM command validation in tests.
    #[cfg(test)]
    if adapter.get_info().backend == wgpu::Backend::Noop {
        return true;
    }
    let required = wgpu::TextureUsages::RENDER_ATTACHMENT
        | wgpu::TextureUsages::COPY_SRC
        | wgpu::TextureUsages::COPY_DST;
    adapter
        .get_texture_format_features(DEPTH_FORMAT)
        .allowed_usages
        .contains(required)
}

/// Copies one full `Depth32Float` cascade array layer (`mip_level = 0`, `aspect = All`).
pub(super) fn copy_cascade_layer(
    encoder: &mut wgpu::CommandEncoder,
    source: &wgpu::Texture,
    destination: &wgpu::Texture,
    cascade_index: u32,
    resolution: u32,
) {
    encoder.copy_texture_to_texture(
        wgpu::TexelCopyTextureInfo {
            texture: source,
            mip_level: 0,
            origin: wgpu::Origin3d {
                x: 0,
                y: 0,
                z: cascade_index,
            },
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyTextureInfo {
            texture: destination,
            mip_level: 0,
            origin: wgpu::Origin3d {
                x: 0,
                y: 0,
                z: cascade_index,
            },
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::Extent3d {
            width: resolution,
            height: resolution,
            depth_or_array_layers: 1,
        },
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CascadeAction {
    /// Reuse final depth when clean or during a scheduled anchored-only skip.
    ReuseFinal,
    /// Static valid, prev dynamic, curr !dynamic -> copy `static_depth[i] -> depth[i]` to clear stale dynamic shadow.
    CopyStaticOnly,
    /// Static valid, curr dynamic -> copy `static_depth[i] -> depth[i]`, then dynamic overlay (`LoadOp::Load`).
    CopyThenDynamic,
    /// Static invalid, curr !dynamic -> clear & render static into `static_depth[i]`, copy to `depth[i]`.
    RedrawStaticThenCopy,
    /// Static invalid, curr dynamic -> clear & render static into `static_depth[i]`, copy to `depth[i]`, dynamic overlay.
    RedrawStaticCopyDynamic,
}

impl CascadeAction {
    /// Only a continuously occupied, anchored-only middle layer may miss an update.
    const fn resolve_with_cadence(
        valid: bool,
        previous: (bool, bool),
        current: (bool, bool),
        skip_ticks: u32,
        interval: u32,
    ) -> Self {
        let (was_rigid, was_anchored) = previous;
        let (rigid, anchored) = current;
        if valid
            && !rigid
            && !was_rigid
            && anchored
            && was_anchored
            && skip_ticks.saturating_add(1) < interval
        {
            Self::ReuseFinal
        } else {
            Self::resolve(valid, was_rigid || was_anchored, rigid || anchored)
        }
    }

    #[inline]
    pub(super) const fn resolve(
        static_valid: bool,
        prev_had_dynamic: bool,
        curr_has_dynamic: bool,
    ) -> Self {
        match (static_valid, prev_had_dynamic, curr_has_dynamic) {
            (false, _, false) => Self::RedrawStaticThenCopy,
            (false, _, true) => Self::RedrawStaticCopyDynamic,
            (true, false, false) => Self::ReuseFinal,
            (true, false, true) | (true, true, true) => Self::CopyThenDynamic,
            (true, true, false) => Self::CopyStaticOnly,
        }
    }

    #[inline]
    pub(super) const fn needs_static_redraw(self) -> bool {
        matches!(
            self,
            Self::RedrawStaticThenCopy | Self::RedrawStaticCopyDynamic
        )
    }

    #[inline]
    pub(super) const fn needs_copy(self) -> bool {
        !matches!(self, Self::ReuseFinal)
    }

    #[inline]
    pub(super) const fn needs_dynamic_overlay(self) -> bool {
        matches!(self, Self::CopyThenDynamic | Self::RedrawStaticCopyDynamic)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CascadeRedraw {
    Near,
    Cold,
    Unverified,
    Cut,
    Settings,
    Light,
    Casters,
    Origin,
    Animated,
    Projection,
}

impl CascadeRedraw {
    const COUNT: usize = Self::Projection as usize + 1;
}

fn reason_counts(reasons: [Option<CascadeRedraw>; CASCADE_COUNT]) -> [u8; CascadeRedraw::COUNT] {
    let mut counts = [0; CascadeRedraw::COUNT];
    for cause in reasons.into_iter().flatten() {
        counts[cause as usize] += 1;
    }
    counts
}

// Static page identity is independent of render resolution and temporal sampling.
type StaticCasters = (u64, ViewVisibility, [u64; 3]);
fn static_change(previous: &StaticCasters, current: &StaticCasters) -> Option<CascadeRedraw> {
    if previous.2 != current.2 {
        Some(CascadeRedraw::Origin)
    } else if previous != current {
        Some(CascadeRedraw::Casters)
    } else {
        None
    }
}

/// Per-layer counts and primary redraw causes for the last submitted view.
#[derive(Debug, Clone, Copy)]
pub struct CascadeStats {
    /// Split-cache actions. Combined draws report no split operations.
    pub actions: [CascadeAction; CASCADE_COUNT],
    /// A new final cascade texture was allocated for this submission.
    pub final_page_allocated: bool,
    pub static_candidates: [u32; CASCADE_COUNT],
    pub dynamic_candidates: [u32; CASCADE_COUNT],
    pub wind_frozen_candidates: [u32; CASCADE_COUNT],
    pub proxy_candidates: [u32; CASCADE_COUNT],
    pub direct_spans: [u32; CASCADE_COUNT],
    pub copy_bytes: [u64; CASCADE_COUNT],
    pub redrawn_cascades: [u8; CASCADE_COUNT],
    pub reused_cascades: [u8; CASCADE_COUNT],
    /// Layer cameras emitted into the indirect culling stream.
    pub prepared_layers: [u8; CASCADE_COUNT],
    /// Logical clear, instance test and finalize counts in the dispatched workload.
    pub cull_work: [[u32; 3]; CASCADE_COUNT],
    pub reasons: [Option<CascadeRedraw>; CASCADE_COUNT],
    /// Static cascade pages redrawn this frame (when `static_cascade_cache` is active).
    pub static_redrawn_cascades: [u8; CASCADE_COUNT],
    /// Static cascade pages reused from cache this frame (when `static_cascade_cache` is active).
    pub static_reused_cascades: [u8; CASCADE_COUNT],
    /// Cascades that ran a dynamic overlay pass (`LoadOp::Load`) over cached static depth.
    pub dynamic_overlay_cascades: [u8; CASCADE_COUNT],
    /// Static-page invalidation reasons per cascade (`None` when reused or cache disabled).
    pub final_invalidations: [u8; CascadeRedraw::COUNT],
    /// Static base pages only, indexed by CascadeRedraw, excluding dynamic overlays.
    pub static_invalidations: [u8; CascadeRedraw::COUNT],
    pub static_reasons: [Option<CascadeRedraw>; CASCADE_COUNT],
}

impl super::Gpu3dPass {
    pub fn cascade_stats(&self, view: nara_render_core::RenderViewId) -> Option<CascadeStats> {
        self.csm.submitted(view).map(|cache| cache.stats)
    }
}

type StableFeatureKey = Option<(u64, [u32; 6])>;

fn stable_feature_key(stability: &crate::ShadowStability) -> StableFeatureKey {
    match *stability {
        crate::ShadowStability::Stable { revision, bounds } => Some((
            revision,
            [
                bounds.min().x,
                bounds.min().y,
                bounds.min().z,
                bounds.max().x,
                bounds.max().y,
                bounds.max().z,
            ]
            .map(|v| (v + 0.0).to_bits()),
        )),
        crate::ShadowStability::Dynamic | crate::ShadowStability::Inactive => None,
    }
}

// A committed cache and every in-flight candidate own their page until physical
// retirement. The pool is scoped to one transaction chain and one resolution.
#[derive(Default)]
struct DepthPages {
    banks: [std::sync::Mutex<Vec<Arc<Depth>>>; 2],
}
impl DepthPages {
    fn acquire(
        &self,
        base: bool,
        limit: usize,
        allocate: impl FnOnce() -> Arc<Depth>,
    ) -> super::GpuResult<Arc<Depth>> {
        let mut pages = self.banks[usize::from(base)]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Shrink only idle pages after a budget downgrade. A page with a lease
        // in HistoryCandidates (including an aborted candidate) cannot be reused.
        while pages.len() > limit {
            let Some(i) = pages.iter().position(|p| Arc::strong_count(p) == 1) else {
                return Err(nara_render_core::gpu::WgpuRenderError::TargetsBusy);
            };
            pages.swap_remove(i);
        }
        if let Some(idle) = pages.iter().find(|p| Arc::strong_count(p) == 1) {
            return Ok(idle.clone());
        }
        if pages.len() == limit {
            return Err(nara_render_core::gpu::WgpuRenderError::TargetsBusy);
        }
        let page = allocate();
        pages.push(page.clone());
        Ok(page)
    }
}

#[cfg_attr(test, derive(Clone))]
pub(super) struct Cache {
    pages: Option<Arc<DepthPages>>,
    pub(super) depth: Arc<Depth>,
    pub(super) static_depth: Option<Arc<Depth>>,
    pub(super) stats: CascadeStats,
    pub(super) static_mode: bool,
    static_valid: [bool; CASCADE_COUNT],
    final_contains_rigid_dynamic: [bool; CASCADE_COUNT],
    final_contains_anchored_dynamic: [bool; CASCADE_COUNT],
    anchored_skip_ticks: [u32; CASCADE_COUNT],
    env_static_key: u64,
    static_shadow_key: u64,
    anchored_masks_digest: u64,
    static_bounds: Arc<fit::CachedStaticLightBounds>,
    frozen: [Option<FrozenCascade>; CASCADE_COUNT],
    resolution: u32,
    settings: (
        ShadowConfig3d,
        crate::RenderQualityTier,
        super::GpuDrivenConfig,
        usize,
    ),
    light: (Option<nara_ecs::Entity>, Vec3, Vec3, [f32; 2]),
    casters: (u64, ViewVisibility, Vec3),
    static_casters: StaticCasters,
    had_shadow_fades: bool,
    projections: [(Mat4, Vec3); CASCADE_COUNT],
    pub(super) features: [Vec<crate::ShadowStability>; CASCADE_COUNT],
    stable_features: [Vec<StableFeatureKey>; CASCADE_COUNT],
    animated: u64,
    pending: std::sync::Weak<()>,
    plan_meta: (
        RenderTarget,
        nara_ecs::Entity,
        RenderFrameSourceGeneration,
        Option<u64>,
        Option<u64>,
    ),
}

impl Cache {
    pub(super) fn plan_hint(
        &self,
        frame: &RenderFramePacket,
        view: &ExtractedView,
        cut: Option<u64>,
        lighting_cut: Option<u64>,
    ) -> Option<StaticPlanHint> {
        if !self.static_mode || self.pending.upgrade().is_some() {
            return None;
        }
        let (target, camera, generation, prev_cut, prev_lighting_cut) = self.plan_meta;
        if target != frame.temporal_target()
            || camera != view.camera_entity
            || generation != frame.source_generation()
            || prev_cut != cut
            || prev_lighting_cut != lighting_cut
        {
            return None;
        }
        Some(StaticPlanHint {
            resolution: self.resolution,
            config: self.settings.0,
            light_entity: self.light.0,
            light_direction: self.light.1,
            filter: self.light.2,
            pcss: self.light.3,
            visibility: self.static_casters.1.clone(),
            static_bounds: self.static_bounds.clone(),
            frozen: std::array::from_fn(|i| {
                self.static_valid[i].then_some(self.frozen[i]).flatten()
            }),
        })
    }

    pub(super) fn anchor_eyes(&self, fallback: Vec3) -> [Vec3; CASCADE_COUNT] {
        std::array::from_fn(|i| self.frozen[i].map_or(fallback, |f| f.anchor_eye))
    }

    pub(super) fn prepare(
        context: &mut RenderPassContext<'_>,
        history: &mut super::history::Producer<Self>,
        record: super::ViewRecord<'_>,
        temporal: crate::ViewTemporalContext,
        (driven, policy, env_static_key, static_shadow_key): (
            super::GpuDrivenConfig,
            &super::shadow_pass::AnchoredPolicy,
            u64,
            u64,
        ),
        features: [Vec<crate::ShadowStability>; CASCADE_COUNT],
        budget: nara_render_core::gpu::RenderMemoryBudget,
    ) -> super::GpuResult<Self> {
        use CascadeRedraw::*;
        let scene = record.scene;
        let plan = &record.batches.shadows;
        let visibility = &record.batches.visibility;
        let cascades = plan.cascades.as_ref().expect("planned CSM");
        let cameras = record.data.cascades(record.view.id);
        let side = cascades.resolution;
        let use_static_cache = scene.shadow_config.static_cascade_cache
            && supports_static_depth_copy(context.gpu_context().adapter());

        let projections = std::array::from_fn(|i| (cameras[i].relative_clip, cameras[i].origin));
        let settings = (scene.shadow_config, scene.quality, driven, cameras.len());
        let light = (
            scene.lighting(visibility.layers).sun_entity(),
            cascades.light_direction,
            cascades.filter,
            cascades.pcss,
        );
        let casters = (
            scene.instances.caster_revision,
            visibility.clone(),
            plan.eye(),
        );
        let static_casters = (
            scene.instances.static_caster_revision,
            visibility.clone(),
            origin_key(scene.camera_origin(record.view.id).accumulated_offset),
        );
        let stable_features: [Vec<StableFeatureKey>; CASCADE_COUNT] =
            std::array::from_fn(|i| features[i].iter().map(stable_feature_key).collect());
        let id = record.view.id;
        let old = history.prior(context, record.view, temporal);
        let handle = context.view_plan(id).and_then(|p| p.transaction);
        let transactional = handle.is_some();
        // A camera cut invalidates history contents but retains the transaction's
        // page bank. Only a missing bank or a resolution change is a cold start.
        let storage = (if let Some(tx) = handle {
            history.parent(tx)
        } else {
            history.submitted(id)
        })
        .filter(|s| s.depth.view.texture().width() == side);
        let plan_meta = (
            temporal.target,
            record.view.camera_entity,
            context.frame.source_generation(),
            scene.views.get(&id).and_then(|s| s.cut),
            plan.raw_lighting_cut,
        );

        let has_shadow_fades = scene.instances.has_shadow_fades(id);
        // Near cascades are always redrawn without a static cache. Only test
        // geometry for layers that might be retained or need an overlay.
        let instances = &scene.instances;
        let intersects = |i: usize, draw: &Draw, bounds: Option<Aabb3d>| {
            let padding = draw
                .multi
                .filter(|_| i == 2)
                .and_then(|_| instances.shadow_proxy(draw.entity))
                .map_or(0., |p| p.padding);
            bounds
                .and_then(|b| pad_vertex_bounds(b, padding))
                .is_none_or(|b| cameras[i].intersects(b))
        };
        let rigid = std::array::from_fn::<_, CASCADE_COUNT, _>(|i| {
            if !use_static_cache && i < 2 {
                return false;
            }
            if has_shadow_fades || features[i].contains(&crate::ShadowStability::Dynamic) {
                return true;
            }
            if use_static_cache {
                return instances.dynamic_caster_hosts.iter().any(|&index| {
                    let draw = &instances.draws[index];
                    visibility.sees(draw.entity, draw.layers)
                        && instances.caster_intersects(draw, |b| intersects(i, draw, Some(b)))
                });
            }
            instances.host_spans().any(|(draw, slots)| {
                if !visibility.sees(draw.entity, draw.layers) || !casts_shadow(scene, draw) {
                    return false;
                }
                let animated = instances.draw_materials(draw).any(|(material, tx)| {
                    let alpha = coverage_alpha(material.alpha, tx);
                    material.custom.is_some()
                        || (alpha == PsoAlphaMode::Mask
                            && (material.images.targets().next().is_some()
                                || material.has_animated_mtoon_uv()))
                }) || draw.dithered
                    || draw.mesh.0.attributes().skin.is_some()
                    || !draw.mesh.0.morph_targets().is_empty();
                animated
                    && slots
                        .iter()
                        .any(|&slot| intersects(i, draw, instances.draws[slot].bounds))
            })
        });
        let anchored = std::array::from_fn::<_, CASCADE_COUNT, _>(|i| {
            use_static_cache
                && instances.anchored_caster_hosts.iter().any(|&slot| {
                    let draw = &instances.draws[slot];
                    if !visibility.sees(draw.entity, draw.layers) || policy.mask(draw).contains(i) {
                        return false;
                    }
                    instances.caster_intersects(draw, |b| intersects(i, draw, Some(b)))
                })
        });
        let dynamic = std::array::from_fn::<_, CASCADE_COUNT, _>(|i| rigid[i] || anchored[i]);
        let animated = dynamic
            .iter()
            .enumerate()
            .fold(0, |mask, (i, &active)| mask | (u64::from(active) << i));
        let static_storage = storage
            .filter(|_| use_static_cache)
            .and_then(|s| s.static_depth.as_ref())
            .filter(|sd| sd.view.texture().width() == side);
        let invalid = std::array::from_fn(|i| {
            Some(match old {
                _ if !use_static_cache && i < 2 => Near,
                _ if storage.is_none() || (use_static_cache && static_storage.is_none()) => Cold,
                _ if temporal.reset_lighting => Cut,
                None => Cold,
                Some(s) if use_static_cache && (!s.static_mode || !s.static_valid[i]) => Cold,
                Some(s) if s.static_mode != use_static_cache => Settings,
                Some(s) if s.pending.upgrade().is_some() => Unverified,
                Some(s) if settings != s.settings => Settings,
                Some(s) if light != s.light => Light,
                Some(s)
                    if s.env_static_key != env_static_key
                        || s.static_shadow_key != static_shadow_key
                        || s.anchored_masks_digest != policy.digest =>
                {
                    Casters
                }
                Some(s)
                    if use_static_cache
                        && let Some(change) = static_change(&s.static_casters, &static_casters) =>
                {
                    change
                }
                Some(s)
                    if use_static_cache
                        && (has_shadow_fades
                            || s.had_shadow_fades
                            || stable_features[i] != s.stable_features[i]) =>
                {
                    Casters
                }
                Some(s) if !use_static_cache && (animated | s.animated) & (1 << i) != 0 => Animated,
                Some(s)
                    if !use_static_cache
                        && (casters != s.casters || features[i] != s.features[i]) =>
                {
                    Casters
                }
                Some(s) if projections[i] != s.projections[i] => Projection,
                _ => return None,
            })
        });
        let actions = std::array::from_fn(|i| {
            if use_static_cache {
                let previous = old.map_or((false, false), |s| {
                    (
                        s.final_contains_rigid_dynamic[i],
                        s.final_contains_anchored_dynamic[i],
                    )
                });
                let interval =
                    if i == 1 && scene.shadow_config.anchored_displacement_freeze_texels > 0.0 {
                        scene.shadow_config.anchored_mid_cascade_interval
                    } else {
                        1
                    };
                CascadeAction::resolve_with_cadence(
                    invalid[i].is_none(),
                    previous,
                    (rigid[i], anchored[i]),
                    old.map_or(0, |s| s.anchored_skip_ticks[i]),
                    interval,
                )
            } else {
                CascadeAction::ReuseFinal
            }
        });
        let reasons = std::array::from_fn(|i| match actions[i] {
            CascadeAction::CopyStaticOnly | CascadeAction::CopyThenDynamic => Some(Animated),
            _ => invalid[i],
        });
        let mut stats = CascadeStats {
            actions,
            final_page_allocated: false,
            static_candidates: [0; CASCADE_COUNT],
            dynamic_candidates: [0; CASCADE_COUNT],
            wind_frozen_candidates: [0; CASCADE_COUNT],
            proxy_candidates: [0; CASCADE_COUNT],
            direct_spans: [0; CASCADE_COUNT],
            copy_bytes: actions.map(|a| u64::from(a.needs_copy()) * u64::from(side).pow(2) * 4),
            redrawn_cascades: reasons.map(|r| u8::from(r.is_some())),
            reused_cascades: reasons.map(|r| u8::from(r.is_none())),
            prepared_layers: [0; CASCADE_COUNT],
            cull_work: [[0; 3]; CASCADE_COUNT],
            reasons,
            static_redrawn_cascades: invalid.map(|r| u8::from(use_static_cache && r.is_some())),
            static_reused_cascades: invalid.map(|r| u8::from(use_static_cache && r.is_none())),
            dynamic_overlay_cascades: actions.map(|a| u8::from(a.needs_dynamic_overlay())),
            final_invalidations: reason_counts(reasons),
            static_invalidations: reason_counts(invalid.map(|r| r.filter(|_| use_static_cache))),
            static_reasons: invalid.map(|r| r.filter(|_| use_static_cache)),
        };
        // A camera cut invalidates content, but does not change storage ownership.
        let pages = handle.map(|tx| {
            history
                .parent(tx)
                .filter(|s| s.resolution == side)
                .and_then(|s| s.pages.clone())
                .unwrap_or_default()
        });
        let limit = usize::from(
            nara_render_core::gpu::HistoryVersionPoolConfig::for_preset(budget.preset)
                .version_count(),
        );
        let mut page = |old: Option<&Arc<Depth>>,
                        dirty: [bool; CASCADE_COUNT],
                        base: bool|
         -> super::GpuResult<Arc<Depth>> {
            if let Some(depth) = old
                && (!transactional || !dirty.contains(&true))
            {
                return Ok(depth.clone());
            }
            let mut allocate = || {
                stats.final_page_allocated |= !base;
                Arc::new(if base {
                    Depth::new_static(context, side)
                } else {
                    Depth::new(context, side)
                })
            };
            let depth = match &pages {
                Some(pool) => pool.acquire(base, limit, allocate)?,
                None => allocate(),
            };
            if let Some(old) = old {
                for (i, redraw) in dirty.into_iter().enumerate() {
                    if !redraw {
                        stats.copy_bytes[i] += u64::from(side).pow(2) * 4;
                        context.record_sampled_scope(
                            super::shadow_pass::COPY_LABELS[i],
                            |context| {
                                copy_cascade_layer(
                                    context.encoder,
                                    old.view.texture(),
                                    depth.view.texture(),
                                    i as u32,
                                    side,
                                );
                            },
                        );
                    }
                }
            }
            Ok(depth)
        };
        let depth = page(
            storage.map(|s| &s.depth),
            reasons.map(|r| r.is_some()),
            false,
        )?;
        let static_depth = use_static_cache
            .then(|| page(static_storage, invalid.map(|r| r.is_some()), true))
            .transpose()?;
        // WebGPU retains this token until VerifyWeb settles a reusable write.
        let mut pending = std::sync::Weak::new();
        if cfg!(target_family = "wasm")
            && (if use_static_cache {
                reasons.iter().any(Option::is_some)
            } else {
                reasons[2].is_some()
            })
        {
            let token = Arc::new(());
            pending = Arc::downgrade(&token);
            context.retain_for_submission(token);
        }
        Ok(Self {
            pending,
            pages,
            depth,
            static_depth,
            stats,
            static_mode: use_static_cache,
            static_valid: [use_static_cache; CASCADE_COUNT],
            final_contains_rigid_dynamic: rigid.map(|d| use_static_cache && d),
            final_contains_anchored_dynamic: anchored,
            anchored_skip_ticks: std::array::from_fn(|i| {
                if anchored[i] && actions[i] == CascadeAction::ReuseFinal {
                    old.map_or(0, |s| s.anchored_skip_ticks[i] + 1)
                } else {
                    0
                }
            }),
            env_static_key,
            static_shadow_key,
            anchored_masks_digest: policy.digest,
            static_bounds: cascades.static_bounds.clone(),
            frozen: if use_static_cache {
                cascades.frozen
            } else {
                [None; CASCADE_COUNT]
            },
            resolution: side,
            settings,
            light,
            casters,
            static_casters,
            had_shadow_fades: has_shadow_fades,
            projections,
            features,
            stable_features,
            animated,
            plan_meta,
        })
    }
}

pub(super) struct ShadowFallback {
    pub(super) cascades: wgpu::TextureView,
    pub(super) atlas: wgpu::TextureView,
}

impl ShadowFallback {
    pub(super) fn new(context: &mut RenderPassContext<'_>) -> Self {
        let depth = Depth::new(context, 1);
        let [atlas, ..] = depth.layers;
        Self {
            cascades: depth.view,
            atlas,
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/shadows/inline_tests.rs"]
mod tests;

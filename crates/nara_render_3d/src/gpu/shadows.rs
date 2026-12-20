use nara_asset::model::MeshTopology;
use nara_core::{
    Aabb3d, Affine3A, LinearRgb, Mat4, Vec2, Vec3, Vec4, camera::rh::view::look_to_mat4,
};
use nara_pbr_shader::PsoAlphaMode;
use nara_render_core::{
    Extent2d, ViewMapping3d,
    gpu::{GpuAllocation, PooledTextureDescriptor, RenderPassContext, ViewHistory},
};
use nara_render_data::{cascade_fit::fit_cascade, local_shadows::projection_margin};
use std::sync::Arc;

use crate::{RenderFeature3dCascades, ShadowConfig3d, render_feature::ShadowProjection};

use super::{
    instances::{Draw, pad_vertex_bounds},
    pipeline::DEPTH_FORMAT,
    scene::{Camera, Scene, ViewData, ViewVisibility},
};

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/shadows/render_tests.rs"]
mod render_tests;

pub(super) const CASCADE_COUNT: usize = 3;
const NORMAL_OFFSET_TEXELS: f32 = 0.6;

pub(super) struct Cascades {
    pub(super) matrices: [ShadowProjection; CASCADE_COUNT],
    near_center_relative: Vec3,
    splits: [f32; CASCADE_COUNT],
    texel_sizes: [f32; CASCADE_COUNT],
    inverse_depth_spans: [f32; CASCADE_COUNT],
    light: usize,
    light_direction: Vec3,
    light_radiance: LinearRgb,
    filter: Vec3,
    pcss: [f32; 2],
    overlap: f32,
}

pub(super) struct CascadeProjection {
    rays: [nara_core::Ray3d; 4],
    near_center_relative: Vec3,
    splits: [f32; CASCADE_COUNT],
}

impl CascadeProjection {
    pub(super) fn new(camera: Camera, config: ShadowConfig3d) -> Option<Self> {
        let origin = camera.relative_origin(None);
        let mapping = ViewMapping3d::new(camera.relative_clip(origin))?;
        let near_center_relative = mapping.ray(Vec2::ZERO)?.origin();
        let distance = |point: Vec3| (point - near_center_relative).dot(camera.depth_axis);
        let far_center_clip = mapping.clip_to_world_matrix().w_axis;
        let far_center = far_center_clip.truncate() / far_center_clip.w;
        let finite_far = distance(far_center);
        let last = if finite_far.is_finite() && finite_far > 0.0 {
            finite_far.min(config.shadow_distance)
        } else {
            config.shadow_distance
        };
        if last <= 0.0 {
            return None;
        }

        let relative_eye = mapping.clip_to_world_matrix().z_axis;
        let near = if relative_eye.w == 0.0 {
            0.01
        } else {
            distance(relative_eye.truncate() / relative_eye.w)
                .abs()
                .max(0.01)
        };
        let splits = std::array::from_fn(|i| {
            let fraction = (i + 1) as f32 / CASCADE_COUNT as f32;
            let linear = last * fraction;
            if camera.eye.w == 0.0 || i + 1 == CASCADE_COUNT {
                linear
            } else {
                let logarithmic = near * ((1.0 + last / near).powf(fraction) - 1.0);
                0.35 * linear + 0.65 * logarithmic
            }
        });
        let rays = [
            Vec2::NEG_ONE,
            Vec2::new(-1.0, 1.0),
            Vec2::new(1.0, -1.0),
            Vec2::ONE,
        ]
        .map(|corner| mapping.ray(corner));
        let [Some(a), Some(b), Some(c), Some(d)] = rays else {
            return None;
        };
        let rays = [a, b, c, d];
        // Oblique near planes can put a corner behind the eye. Test the same
        // unprojected rays used for fitting before collecting any caster geometry.
        if rays
            .iter()
            .any(|ray| ray.direction().dot(camera.depth_axis) <= 0.0)
        {
            return None;
        }
        Some(Self {
            rays,
            near_center_relative,
            splits,
        })
    }
}

impl Cascades {
    pub(super) fn new(
        scene: &Scene,
        camera: Camera,
        projection: &CascadeProjection,
        visibility: &ViewVisibility,
        resolution: u32,
        feature_bounds: &[Aabb3d],
    ) -> Option<Self> {
        let lighting = scene.lighting(visibility.layers);
        let light = lighting.sun_shadow()?;
        let config = scene.shadow_config;
        let [x, y, z, _] = lighting.data()[light].direction_outer;
        let [depth_bias, normal_bias, softness, _] = lighting.data()[light].shadow_filter;
        let pcss = scene.shadow_filter.parameters();
        // Match the maximum PCSS footprint in view_lighting.wesl.
        let radius = if pcss[0] > 0.0 { 12.0 } else { softness };
        let margin = projection_margin(NORMAL_OFFSET_TEXELS * normal_bias, radius, resolution);
        let light_direction = Vec3::new(x, y, z);
        let up = if light_direction.y.abs() < 0.95 {
            Vec3::Y
        } else {
            Vec3::Z
        };
        let light_from_world = look_to_mat4(Vec3::ZERO, light_direction, up);
        let light_transform = Affine3A::from_mat4(light_from_world);
        let origin = camera.relative_origin(None);
        let absolute_origin = scene.world_origin.local_to_world_f64(origin);
        let CascadeProjection {
            rays,
            near_center_relative,
            splits,
        } = *projection;
        let distance = |point: Vec3| (point - near_center_relative).dot(camera.depth_axis);
        let relative_to_light = |bounds: Aabb3d| {
            bounds
                .transformed(Affine3A::from_translation(-origin))?
                .transformed(light_transform)
        };
        let mut caster_bounds = Vec::new();
        let mut proxy_bounds = Vec::new();
        for (draw, slots) in scene.instances.host_spans() {
            if !visibility.includes(draw) || !casts_shadow(scene, draw) {
                continue;
            }
            if draw.multi.is_some()
                && let Some(buckets) = scene.instances.multi_caster_buckets(draw.entity)
            {
                let instances = || {
                    slots
                        .iter()
                        .filter_map(|&slot| scene.instances.draws[slot].bounds)
                };
                append_caster_bounds(&mut caster_bounds, buckets, instances(), relative_to_light);
                if let Some(proxy) = scene.instances.shadow_proxy(draw.entity)
                    && proxy.padding > 0.0
                {
                    append_caster_bounds(&mut proxy_bounds, buckets, instances(), |b| {
                        relative_to_light(pad_vertex_bounds(b, proxy.padding)?)
                    });
                }
            } else if let Some(bounds) = draw.bounds.and_then(relative_to_light) {
                caster_bounds.push(bounds);
            }
        }
        caster_bounds.extend(feature_bounds.iter().copied().filter_map(relative_to_light));

        let mut matrices = [ShadowProjection {
            origin,
            relative: Mat4::IDENTITY,
        }; CASCADE_COUNT];
        let mut texel_sizes = [0.0; CASCADE_COUNT];
        let mut inverse_depth_spans = [0.0; CASCADE_COUNT];
        for (index, matrix) in matrices.iter_mut().enumerate() {
            let start = if index == 0 {
                0.0
            } else {
                let prior = if index == 1 { 0.0 } else { splits[index - 2] };
                splits[index - 1] * (1.0 - config.cascade_overlap) + prior * config.cascade_overlap
            };
            let end = splits[index];
            let mut corners = [Vec3::ZERO; 8];
            for (corner, ray) in rays.into_iter().enumerate() {
                let rate = ray.direction().dot(camera.depth_axis);
                let distance = distance(ray.origin());
                corners[corner] = ray.point_at((start - distance) / rate);
                corners[corner + 4] = ray.point_at((end - distance) / rate);
            }
            if index == 2 {
                caster_bounds.append(&mut proxy_bounds);
            }
            let fit = fit_cascade(
                corners,
                light_from_world,
                &caster_bounds,
                resolution,
                margin,
                absolute_origin,
            )?;
            matrix.relative = fit.matrix;
            texel_sizes[index] = fit.texel_size;
            inverse_depth_spans[index] = fit.inverse_depth_span;
        }
        Some(Self {
            matrices,
            near_center_relative,
            splits,
            texel_sizes,
            inverse_depth_spans,
            light,
            light_direction,
            light_radiance: lighting.data()[light].radiance.into(),
            filter: Vec3::new(depth_bias, normal_bias, softness),
            pcss,
            overlap: config.cascade_overlap,
        })
    }

    pub(super) fn write_view(&self, data: &mut ViewData, camera: Camera) {
        let origin = Vec4::from_array(data.camera_world_origin).truncate();
        data.shadow_matrices = self
            .matrices
            .map(|matrix| matrix.relative_to(origin).to_cols_array_2d());
        data.shadow_splits[..CASCADE_COUNT].copy_from_slice(&self.splits);
        data.shadow_splits[3] = self.overlap;
        data.shadow_texel_sizes[..CASCADE_COUNT].copy_from_slice(&self.texel_sizes);
        data.shadow_inverse_depth_spans[..CASCADE_COUNT].copy_from_slice(&self.inverse_depth_spans);
        data.shadow_texel_sizes[3] = self.pcss[0];
        data.shadow_inverse_depth_spans[3] = self.pcss[1];
        data.shadow_depth_axis = camera
            .depth_axis
            .extend(
                (origin - self.matrices[0].origin - self.near_center_relative)
                    .dot(camera.depth_axis),
            )
            .to_array();
        data.counts[2] = self.light as u32 + 1;
    }

    pub(super) fn toward_light(&self) -> Vec3 {
        -self.light_direction
    }

    pub(super) fn caster(&self) -> crate::DirectionalShadowCaster3d {
        crate::DirectionalShadowCaster3d {
            index: self.light as u32,
            toward_light: self.toward_light(),
        }
    }

    pub(super) fn to_feature_cascades<'a>(
        &self,
        shadow_map: &'a wgpu::TextureView,
        camera: Camera,
    ) -> RenderFeature3dCascades<'a> {
        RenderFeature3dCascades {
            shadow_map,
            matrices: self.matrices.map(|matrix| matrix.relative_to(Vec3::ZERO)),
            light_direction: self.light_direction,
            light_radiance: self.light_radiance,
            is_dominant: self.light == 0,
            filter: self.filter,
            splits: Vec4::new(self.splits[0], self.splits[1], self.splits[2], self.overlap),
            texel_sizes: self.texel_sizes,
            inverse_depth_spans: self.inverse_depth_spans,
            depth_axis: camera
                .depth_axis
                .extend(-camera.near_center.dot(camera.depth_axis)),
        }
    }
}

// A merged box can overflow even when some members still fit. Roll back only
// this host's contribution and retry each member under the same projection.
fn append_caster_bounds(
    output: &mut Vec<Aabb3d>,
    buckets: &[Aabb3d],
    instances: impl Iterator<Item = Aabb3d>,
    project: impl Fn(Aabb3d) -> Option<Aabb3d>,
) {
    let start = output.len();
    for &bucket in buckets {
        let Some(bounds) = project(bucket) else {
            output.truncate(start);
            output.extend(instances.filter_map(project));
            return;
        };
        output.push(bounds);
    }
}

pub(super) fn coverage_alpha(alpha: PsoAlphaMode, stock_transmission: bool) -> PsoAlphaMode {
    if alpha == PsoAlphaMode::Opaque && stock_transmission {
        PsoAlphaMode::Mask
    } else {
        alpha
    }
}

pub(super) fn casts_shadow(scene: &Scene, draw: &Draw) -> bool {
    let alpha = scene.instances.materials.get(draw.material).alpha;
    caster_geometry(draw) && alpha.blend().is_none()
}

pub(super) fn caster_geometry(draw: &Draw) -> bool {
    !draw.no_shadow_caster && draw.mesh.0.topology() == MeshTopology::TriangleList
}

pub(super) fn resolution(config: ShadowConfig3d, device: &wgpu::Device) -> u32 {
    config
        .cascade_resolution
        .min(device.limits().max_texture_dimension_2d)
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
        let desc = descriptor(side);
        let texture = context.create_texture(&wgpu::TextureDescriptor {
            label: Some("nara_3d_persistent_cascades"),
            size: desc.size,
            format: DEPTH_FORMAT,
            dimension: wgpu::TextureDimension::D2,
            mip_level_count: 1,
            sample_count: 1,
            usage: desc.usage | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CascadeRedraw {
    Near,
    Cold,
    Unverified,
    Cut,
    Settings,
    Light,
    Casters,
    Animated,
    Projection,
}

/// Per-layer counts and primary redraw causes for the last submitted view.
#[derive(Debug, Clone, Copy)]
pub struct CascadeStats {
    pub redrawn_cascades: [u8; CASCADE_COUNT],
    pub reused_cascades: [u8; CASCADE_COUNT],
    /// Layer cameras emitted into the indirect culling stream.
    pub prepared_layers: [u8; CASCADE_COUNT],
    /// Logical clear, instance test and finalize counts in the dispatched workload.
    pub cull_work: [[u32; 3]; CASCADE_COUNT],
    pub reasons: [Option<CascadeRedraw>; CASCADE_COUNT],
}

impl super::Gpu3dPass {
    pub fn cascade_stats(&self, view: nara_render_core::RenderViewId) -> Option<CascadeStats> {
        self.csm.submitted(view).map(|cache| cache.stats)
    }
}

#[cfg_attr(test, derive(Clone))]
pub(super) struct Cache {
    pub(super) depth: Arc<Depth>,
    pub(super) stats: CascadeStats,
    settings: (
        ShadowConfig3d,
        crate::RenderQualityTier,
        super::GpuDrivenConfig,
        usize,
    ),
    light: (Option<nara_ecs::Entity>, Vec3, Vec3),
    casters: (u64, ViewVisibility, Vec3),
    projections: [(Mat4, Vec3); CASCADE_COUNT],
    pub(super) features: [Vec<crate::ShadowStability>; CASCADE_COUNT],
    animated: u64,
    pending: std::sync::Weak<()>,
}

impl Cache {
    pub(super) fn prepare(
        context: &mut RenderPassContext<'_>,
        history: &mut ViewHistory<Self>,
        record: super::ViewRecord<'_>,
        temporal: crate::ViewTemporalContext,
        driven: super::GpuDrivenConfig,
        features: [Vec<crate::ShadowStability>; CASCADE_COUNT],
    ) -> Self {
        use CascadeRedraw::*;
        let scene = record.scene;
        let plan = &record.batches.shadows;
        let visibility = &record.batches.visibility;
        let cascades = plan.cascades.as_ref().expect("planned CSM");
        let cameras = record.data.cascades(record.view.id);
        let mut animated = 0;
        // Near cascades are redrawn unconditionally. Only test animated geometry
        // against a layer that could actually be retained.
        for (i, camera) in cameras.iter().enumerate().skip(2) {
            if features[i].contains(&crate::ShadowStability::Dynamic)
                || scene.instances.host_spans().any(|(draw, slots)| {
                    if !visibility.includes(draw) || !casts_shadow(scene, draw) {
                        return false;
                    }
                    let material = scene.instances.materials.get(draw.material);
                    let alpha = coverage_alpha(material.alpha, draw.route.stock_transmission);
                    let dynamic = material.custom.is_some()
                        || (alpha == PsoAlphaMode::Mask
                            && material.images.targets().next().is_some())
                        || draw.dithered
                        || draw.mesh.0.attributes().skin.is_some()
                        || !draw.mesh.0.morph_targets().is_empty();
                    if !dynamic {
                        return false;
                    }
                    let padding = draw
                        .multi
                        .and_then(|_| scene.instances.shadow_proxy(draw.entity))
                        .map_or(0.0, |proxy| proxy.padding);
                    slots.iter().any(|&index| {
                        scene.instances.draws[index]
                            .bounds
                            .and_then(|b| pad_vertex_bounds(b, padding))
                            .is_none_or(|bounds| camera.intersects(bounds))
                    })
                })
            {
                animated |= 1 << i;
            }
        }
        let projections = std::array::from_fn(|i| (cameras[i].relative_clip, cameras[i].origin));
        let settings = (scene.shadow_config, scene.quality, driven, cameras.len());
        let light = (
            scene.lighting(visibility.layers).sun_entity(),
            cascades.light_direction,
            cascades.filter,
        );
        let casters = (
            scene.instances.caster_revision,
            visibility.clone(),
            plan.eye(),
        );
        let side = resolution(scene.shadow_config, context.device);
        let id = record.view.id;
        // Only encoded depth passes write this array. Queue order preserves earlier
        // readers. Submitted but discarded targets explicitly retire their history.
        let old = history.previous(context.frame, record.view, temporal);
        let storage = history
            .submitted(id)
            .filter(|s| s.depth.view.texture().width() == side);
        let reasons = std::array::from_fn(|i| {
            Some(match old {
                _ if i < 2 => Near,
                _ if storage.is_none() => Cold,
                _ if temporal.reset_lighting => Cut,
                None => Cold,
                Some(s) if s.pending.upgrade().is_some() => Unverified,
                Some(s) if settings != s.settings => Settings,
                Some(s) if light != s.light => Light,
                Some(s) if (animated | s.animated) & (1 << i) != 0 => Animated,
                Some(s) if casters != s.casters || features[i] != s.features[i] => Casters,
                Some(s) if projections[i] != s.projections[i] => Projection,
                _ => return None,
            })
        });
        let stats = CascadeStats {
            redrawn_cascades: reasons.map(|r| r.is_some() as u8),
            reused_cascades: reasons.map(|r| r.is_none() as u8),
            prepared_layers: [0; CASCADE_COUNT],
            cull_work: [[0; 3]; CASCADE_COUNT],
            reasons,
        };
        let depth =
            storage.map_or_else(|| Arc::new(Depth::new(context, side)), |s| s.depth.clone());
        // WebGPU retains this token until VerifyWeb settles the write. Failed tickets
        // also reset core temporal history, so previous() rejects them after release.
        let mut pending = std::sync::Weak::new();
        if cfg!(target_family = "wasm") && reasons[2].is_some() {
            let token = Arc::new(());
            pending = Arc::downgrade(&token);
            context.retain_for_submission(token);
        }
        Self {
            pending,
            depth,
            stats,
            settings,
            light,
            casters,
            projections,
            features,
            animated,
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/shadows/inline_tests.rs"]
mod tests;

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

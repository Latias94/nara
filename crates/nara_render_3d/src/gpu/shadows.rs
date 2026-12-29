pub(super) use crate::gpu::instances::coverage_alpha;
use nara_core::{
    Aabb3d, Affine3A, LinearRgb, Mat4, Vec2, Vec3, Vec4, camera::rh::view::look_to_mat4,
};
use nara_pbr_shader::PsoAlphaMode;
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, RenderFrameSourceGeneration, RenderTarget,
    ViewMapping3d,
    gpu::{GpuAllocation, PooledTextureDescriptor, RenderPassContext, ViewHistory},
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
const NORMAL_OFFSET_TEXELS: f32 = 0.6;

#[derive(Clone, Copy, Debug)]
pub(in crate::gpu) struct FrozenCascade {
    pub(super) projection: ShadowProjection,
    pub(super) texel_size: f32,
    pub(super) inverse_depth_span: f32,
    light_from_world: Mat4,
    min_xy: Vec2,
    max_xy: Vec2,
    min_z: f32,
    max_z: f32,
    radius: f32,
    filter_margin_world: f32,
    world_origin_offset: [u64; 3],
    pub(super) anchor_eye: Vec3,
}

impl FrozenCascade {
    fn contains(
        &self,
        corners: [Vec3; 8],
        origin: Vec3,
        caster_bounds: &[Aabb3d],
        current_radius: f32,
        world_origin_offset: [u64; 3],
    ) -> bool {
        if self.world_origin_offset != world_origin_offset
            || !current_radius.is_finite()
            || current_radius > self.radius
            || current_radius < self.radius * 0.5
        {
            return false;
        }
        let delta_origin = origin.as_dvec3() - self.projection.origin.as_dvec3();
        let shift_light = self
            .light_from_world
            .as_dmat4()
            .transform_vector3(delta_origin)
            .as_vec3();
        let min_xy_inner = self.min_xy + Vec2::splat(self.filter_margin_world);
        let max_xy_inner = self.max_xy - Vec2::splat(self.filter_margin_world);
        for corner in corners {
            let p = self.light_from_world.transform_point3(corner) + shift_light;
            if !p.is_finite()
                || p.x < min_xy_inner.x
                || p.x > max_xy_inner.x
                || p.y < min_xy_inner.y
                || p.y > max_xy_inner.y
                || p.z < self.min_z
                || p.z > self.max_z
            {
                return false;
            }
        }
        // Any caster overlapping the cached XY span whose light-side depth exceeds `max_z`
        // forces a clean Projection refit so static, dynamic, and receiver depths stay aligned.
        for bounds in caster_bounds {
            let b_min = bounds.min() + shift_light;
            let b_max = bounds.max() + shift_light;
            if b_max.truncate().cmpge(self.min_xy).all()
                && b_min.truncate().cmple(self.max_xy).all()
                && b_max.z > self.max_z
            {
                return false;
            }
        }
        true
    }
}

pub(super) struct StaticPlanHint {
    resolution: u32,
    config: ShadowConfig3d,
    light_entity: Option<nara_ecs::Entity>,
    light_direction: Vec3,
    filter: Vec3,
    pcss: [f32; 2],
    visibility: ViewVisibility,
    frozen: [Option<FrozenCascade>; CASCADE_COUNT],
}

pub(super) struct Cascades {
    pub(super) matrices: [ShadowProjection; CASCADE_COUNT],
    pub(super) frozen: [Option<FrozenCascade>; CASCADE_COUNT],
    origin: Vec3,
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
    origin: Vec3,
    near_center_relative: Vec3,
    splits: [f32; CASCADE_COUNT],
}

impl CascadeProjection {
    pub(super) fn new(camera: ViewGeometry, config: ShadowConfig3d) -> Option<Self> {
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
            origin,
            near_center_relative,
            splits,
        })
    }
}

impl Cascades {
    #[cfg(test)]
    pub(super) fn new(
        scene: &Scene,
        camera: ViewGeometry,
        projection: &CascadeProjection,
        visibility: &ViewVisibility,
        resolution: u32,
        feature_bounds: &[Aabb3d],
    ) -> Option<Self> {
        Self::new_with_cache(
            scene,
            camera,
            projection,
            visibility,
            resolution,
            feature_bounds,
            None,
        )
    }

    pub(super) fn new_with_cache(
        scene: &Scene,
        camera: ViewGeometry,
        projection: &CascadeProjection,
        visibility: &ViewVisibility,
        resolution: u32,
        feature_bounds: &[Aabb3d],
        hint: Option<&StaticPlanHint>,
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
        let filter = Vec3::new(depth_bias, normal_bias, softness);
        let up = if light_direction.y.abs() < 0.95 {
            Vec3::Y
        } else {
            Vec3::Z
        };
        let light_from_world = look_to_mat4(Vec3::ZERO, light_direction, up);
        let light_transform = Affine3A::from_mat4(light_from_world);
        let origin = camera.relative_origin(None);
        let absolute_origin = scene.world_origin.local_to_world_f64(origin);
        let world_origin_offset = scene.world_origin.accumulated_offset.map(f64::to_bits);
        let CascadeProjection {
            rays,
            origin: projection_origin,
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
            if !visibility.sees(draw.entity, draw.layers) || !casts_shadow(scene, draw) {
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

        let compatible_hint = hint.filter(|h| {
            config.static_cascade_cache
                && h.resolution == resolution
                && h.config == config
                && h.light_entity == lighting.sun_entity()
                && h.light_direction == light_direction
                && h.filter == filter
                && h.pcss == pcss
                && h.visibility == *visibility
        });

        let mut matrices = [ShadowProjection {
            origin,
            relative: Mat4::IDENTITY,
        }; CASCADE_COUNT];
        let mut frozen = [None; CASCADE_COUNT];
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
            if config.static_cascade_cache {
                let center: Vec3 = corners.iter().map(|&c| c * 0.125).sum();
                let raw_radius = corners
                    .iter()
                    .map(|c| c.distance(center))
                    .fold(0.0, f32::max);
                let base_radius =
                    ((raw_radius * 16.0).ceil() / 16.0) / (1.0 - 2.0 * margin / resolution as f32);
                if let Some(prev) = compatible_hint.and_then(|h| h.frozen[index])
                    && prev.contains(
                        corners,
                        origin,
                        &caster_bounds,
                        base_radius,
                        world_origin_offset,
                    )
                {
                    *matrix = prev.projection;
                    texel_sizes[index] = prev.texel_size;
                    inverse_depth_spans[index] = prev.inverse_depth_span;
                    frozen[index] = Some(prev);
                    continue;
                }
                let fitted = fit_static_cascade(
                    corners,
                    light_from_world,
                    &caster_bounds,
                    resolution,
                    margin,
                    absolute_origin,
                    config.static_cascade_guard_band,
                    config.static_cascade_snap_texels,
                    origin,
                    world_origin_offset,
                )?;
                *matrix = fitted.projection;
                texel_sizes[index] = fitted.texel_size;
                inverse_depth_spans[index] = fitted.inverse_depth_span;
                frozen[index] = Some(fitted);
            } else {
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
        }
        Some(Self {
            matrices,
            frozen,
            origin: projection_origin,
            near_center_relative,
            splits,
            texel_sizes,
            inverse_depth_spans,
            light,
            light_direction,
            light_radiance: lighting.data()[light].radiance.into(),
            filter,
            pcss,
            overlap: config.cascade_overlap,
        })
    }

    pub(super) fn write_view(&self, data: &mut ViewData, camera: ViewGeometry) {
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
        // Freeze only light-space cascade projections; keep receiver depth selection
        // anchored to the current camera's near plane (`self.origin + self.near_center_relative`).
        data.shadow_depth_axis = camera
            .depth_axis
            .extend((origin - self.origin - self.near_center_relative).dot(camera.depth_axis))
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
        camera: ViewGeometry,
    ) -> RenderFeature3dCascades<'a> {
        RenderFeature3dCascades {
            shadow_map,
            matrices: self.matrices.map(|matrix| matrix.relative_to(Vec3::ZERO)),
            light_direction: self.light_direction,
            light_radiance: self.light_radiance,
            is_dominant: self.light == 0,
            filter: self.filter,
            pcss: self.pcss,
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

pub(super) fn casts_shadow(scene: &Scene, draw: &Draw) -> bool {
    scene.instances.casts_shadow(draw)
}

pub(super) fn is_static_shadow_caster(scene: &Scene, draw: &Draw) -> bool {
    scene.instances.is_static_shadow_caster(draw)
}

#[allow(clippy::too_many_arguments)]
fn fit_static_cascade(
    corners: [Vec3; 8],
    light_from_world: Mat4,
    caster_bounds: &[Aabb3d],
    resolution: u32,
    margin: f32,
    absolute_origin: [f64; 3],
    guard_band: f32,
    snap_texels: u32,
    origin: Vec3,
    world_origin_offset: [u64; 3],
) -> Option<FrozenCascade> {
    let center: Vec3 = corners.iter().map(|&corner| corner * 0.125).sum();
    let radius = corners
        .iter()
        .map(|corner| corner.distance(center))
        .fold(0.0, f32::max);
    if !radius.is_finite() || radius <= 0.0 || resolution < ShadowConfig3d::MIN_CASCADE_RESOLUTION {
        return None;
    }
    let raw_radius_q = (radius * 16.0).ceil() / 16.0;
    let res_f = resolution as f32;
    let usable_fraction = 1.0 - 2.0 * margin / res_f;
    if !usable_fraction.is_finite() || usable_fraction <= 0.0 {
        return None;
    }
    let base_radius = raw_radius_q / usable_fraction;
    let guard = if guard_band.is_finite() {
        guard_band.clamp(0.0, 0.5)
    } else {
        0.15
    };
    let usable_texels = (res_f - 2.0 * margin).max(0.0);
    // Bound snap step against resolution, filter margin, and guard band so the worst-case
    // half-step shift never clips receiver frustum corners or consumes the whole guard band.
    let guard_snap_cap = (usable_texels * 0.5 * guard / (1.0 + guard)).floor() as u32;
    let resolution_snap_cap = (usable_texels * 0.5).floor() as u32;
    let max_safe_snap = guard_snap_cap.min(resolution_snap_cap).clamp(1, 64);
    let effective_snap = snap_texels.clamp(1, max_safe_snap);
    let snap_denom = 1.0 - (2.0 * margin + effective_snap as f32) / res_f;
    let guarded_radius = base_radius * (1.0 + guard);
    let radius = if snap_denom > 0.0 {
        // Add 1 ULP headroom so exact half-step boundary snaps stay inside `filter_margin_world`.
        guarded_radius.max((raw_radius_q / snap_denom).next_up())
    } else {
        guarded_radius
    };
    let texel = 2.0 * radius / res_f;
    let snap_step = f64::from(texel) * f64::from(effective_snap);
    let center = light_from_world.transform_point3(center);
    let [x, y, z] = absolute_origin;
    let abs_origin = Vec3::ZERO.as_dvec3().with_x(x).with_y(y).with_z(z);
    let grid_origin = light_from_world
        .as_dmat4()
        .transform_vector3(abs_origin)
        .truncate();
    let center_xy = center.truncate();
    let snap_vec = Vec2::ONE.as_dvec2() * snap_step;
    let phase = (center_xy.as_dvec2() + grid_origin.rem_euclid(snap_vec)) / snap_step;
    let center_xy = center_xy + ((phase.round() - phase) * snap_step).as_vec2();
    let min_xy = center_xy - Vec2::splat(radius);
    let max_xy = center_xy + Vec2::splat(radius);

    let light_depth = |point| light_from_world.transform_point3(point).z;
    let mut min_z = f32::INFINITY;
    let mut max_z = f32::NEG_INFINITY;
    for point in corners {
        let depth = light_depth(point);
        min_z = min_z.min(depth);
        max_z = max_z.max(depth);
    }
    for bounds in caster_bounds {
        if bounds.max().truncate().cmpge(min_xy).all()
            && bounds.min().truncate().cmple(max_xy).all()
        {
            max_z = max_z.max(bounds.max().z);
        }
    }
    let z_margin = (radius * (0.02 + guard)).max(0.05);
    min_z -= z_margin;
    max_z += z_margin;
    let inverse_depth = (max_z - min_z).recip();
    let xy_scale = radius.recip();
    let clip_from_light = Mat4::from_cols(
        Vec4::new(xy_scale, 0.0, 0.0, 0.0),
        Vec4::new(0.0, xy_scale, 0.0, 0.0),
        Vec4::new(0.0, 0.0, inverse_depth, 0.0),
        Vec4::new(
            -center_xy.x * xy_scale,
            -center_xy.y * xy_scale,
            -min_z * inverse_depth,
            1.0,
        ),
    );
    let matrix = clip_from_light * light_from_world;
    Frustum::from_clip_matrix(matrix)?;
    Some(FrozenCascade {
        projection: ShadowProjection {
            origin,
            relative: matrix,
        },
        texel_size: texel,
        inverse_depth_span: inverse_depth,
        light_from_world,
        min_xy,
        max_xy,
        min_z,
        max_z,
        radius,
        filter_margin_world: margin * texel,
        world_origin_offset,
        anchor_eye: origin,
    })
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
            usage: desc.usage | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        Self::from_texture(texture)
    }

    fn new_static(context: &mut RenderPassContext<'_>, side: u32) -> Self {
        let desc = descriptor(side);
        let texture = context.create_texture(&wgpu::TextureDescriptor {
            label: Some("nara_3d_persistent_static_cascades"),
            size: desc.size,
            format: DEPTH_FORMAT,
            dimension: wgpu::TextureDimension::D2,
            mip_level_count: 1,
            sample_count: 1,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        Self::from_texture(texture)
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
pub(super) enum CascadeAction {
    /// Static valid, prev !dynamic, curr !dynamic -> reuse final `depth[i]` untouched.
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
    /// Static cascade pages redrawn this frame (when `static_cascade_cache` is active).
    pub static_redrawn_cascades: [u8; CASCADE_COUNT],
    /// Static cascade pages reused from cache this frame (when `static_cascade_cache` is active).
    pub static_reused_cascades: [u8; CASCADE_COUNT],
    /// Cascades that ran a dynamic overlay pass (`LoadOp::Load`) over cached static depth.
    pub dynamic_overlay_cascades: [u8; CASCADE_COUNT],
    /// Static-page invalidation reasons per cascade (`None` when reused or cache disabled).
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
                bounds.min().x.to_bits(),
                bounds.min().y.to_bits(),
                bounds.min().z.to_bits(),
                bounds.max().x.to_bits(),
                bounds.max().y.to_bits(),
                bounds.max().z.to_bits(),
            ],
        )),
        crate::ShadowStability::Dynamic | crate::ShadowStability::Inactive => None,
    }
}

#[cfg_attr(test, derive(Clone))]
pub(super) struct Cache {
    pub(super) depth: Arc<Depth>,
    pub(super) static_depth: Option<Arc<Depth>>,
    pub(super) stats: CascadeStats,
    pub(super) static_mode: bool,
    pub(super) actions: [CascadeAction; CASCADE_COUNT],
    static_valid: [bool; CASCADE_COUNT],
    final_contains_dynamic: [bool; CASCADE_COUNT],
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
    static_casters: (u64, ViewVisibility, [u64; 3]),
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
        let side = resolution(scene.shadow_config, context.device);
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
            scene.world_origin.accumulated_offset.map(f64::to_bits),
        );
        let stable_features: [Vec<StableFeatureKey>; CASCADE_COUNT] =
            std::array::from_fn(|i| features[i].iter().map(stable_feature_key).collect());
        let id = record.view.id;
        let old = history.previous(context.frame, record.view, temporal);
        let storage = history
            .submitted(id)
            .filter(|s| s.depth.view.texture().width() == side);
        let plan_meta = (
            temporal.target,
            record.view.camera_entity,
            context.frame.source_generation(),
            scene.views.get(&id).and_then(|s| s.cut),
            plan.raw_lighting_cut,
        );

        if use_static_cache {
            let mut curr_has_dynamic = [false; CASCADE_COUNT];
            let has_shadow_fades = scene.instances.has_shadow_fades(id);
            for (i, camera) in cameras.iter().enumerate() {
                if has_shadow_fades
                    || features[i].contains(&crate::ShadowStability::Dynamic)
                    || scene.instances.host_spans().any(|(draw, slots)| {
                        if !visibility.sees(draw.entity, draw.layers)
                            || !casts_shadow(scene, draw)
                            || is_static_shadow_caster(scene, draw)
                        {
                            return false;
                        }
                        let padding = if i == 2 {
                            draw.multi
                                .and_then(|_| scene.instances.shadow_proxy(draw.entity))
                                .map_or(0.0, |proxy| proxy.padding)
                        } else {
                            0.0
                        };
                        slots.iter().any(|&index| {
                            scene.instances.draws[index]
                                .bounds
                                .and_then(|b| pad_vertex_bounds(b, padding))
                                .is_none_or(|bounds| camera.intersects(bounds))
                        })
                    })
                {
                    curr_has_dynamic[i] = true;
                }
            }

            let static_storage = storage
                .and_then(|s| s.static_depth.as_ref())
                .filter(|sd| sd.view.texture().width() == side);
            let static_reasons = std::array::from_fn(|i| {
                Some(match old {
                    _ if storage.is_none() || static_storage.is_none() => Cold,
                    _ if temporal.reset_lighting => Cut,
                    None => Cold,
                    Some(s) if !s.static_mode || !s.static_valid[i] => Cold,
                    Some(s) if s.pending.upgrade().is_some() => Unverified,
                    Some(s) if settings != s.settings => Settings,
                    Some(s) if light != s.light => Light,
                    Some(s)
                        if static_casters != s.static_casters
                            || has_shadow_fades
                            || s.had_shadow_fades
                            || stable_features[i] != s.stable_features[i] =>
                    {
                        Casters
                    }
                    Some(s) if projections[i] != s.projections[i] => Projection,
                    _ => return None,
                })
            });
            let actions = std::array::from_fn(|i| {
                let prev_had_dynamic = old.is_some_and(|s| s.final_contains_dynamic[i]);
                CascadeAction::resolve(
                    static_reasons[i].is_none(),
                    prev_had_dynamic,
                    curr_has_dynamic[i],
                )
            });
            let reasons = std::array::from_fn(|i| match actions[i] {
                CascadeAction::ReuseFinal => None,
                CascadeAction::CopyStaticOnly | CascadeAction::CopyThenDynamic => Some(Animated),
                CascadeAction::RedrawStaticThenCopy | CascadeAction::RedrawStaticCopyDynamic => {
                    static_reasons[i]
                }
            });
            let stats = CascadeStats {
                redrawn_cascades: actions.map(|a| u8::from(a != CascadeAction::ReuseFinal)),
                reused_cascades: actions.map(|a| u8::from(a == CascadeAction::ReuseFinal)),
                prepared_layers: [0; CASCADE_COUNT],
                cull_work: [[0; 3]; CASCADE_COUNT],
                reasons,
                static_redrawn_cascades: static_reasons.map(|r| u8::from(r.is_some())),
                static_reused_cascades: static_reasons.map(|r| u8::from(r.is_none())),
                dynamic_overlay_cascades: actions.map(|a| u8::from(a.needs_dynamic_overlay())),
                static_reasons,
            };
            let depth =
                storage.map_or_else(|| Arc::new(Depth::new(context, side)), |s| s.depth.clone());
            let static_depth = Some(
                static_storage
                    .map_or_else(|| Arc::new(Depth::new_static(context, side)), Arc::clone),
            );
            let mut pending = std::sync::Weak::new();
            if cfg!(target_family = "wasm")
                && actions.iter().any(|&a| a != CascadeAction::ReuseFinal)
            {
                let token = Arc::new(());
                pending = Arc::downgrade(&token);
                context.retain_for_submission(token);
            }
            return Self {
                depth,
                static_depth,
                stats,
                static_mode: true,
                actions,
                static_valid: [true; CASCADE_COUNT],
                final_contains_dynamic: curr_has_dynamic,
                frozen: cascades.frozen,
                resolution: side,
                settings,
                light,
                casters,
                static_casters,
                had_shadow_fades: has_shadow_fades,
                projections,
                features,
                stable_features,
                animated: curr_has_dynamic
                    .iter()
                    .enumerate()
                    .fold(0, |mask, (i, &dyn_i)| mask | (u64::from(dyn_i) << i)),
                pending,
                plan_meta,
            };
        }

        let mut animated = 0;
        // Near cascades are redrawn unconditionally. Only test animated geometry
        // against a layer that could actually be retained.
        for (i, camera) in cameras.iter().enumerate().skip(2) {
            if scene.instances.has_shadow_fades(record.view.id)
                || features[i].contains(&crate::ShadowStability::Dynamic)
                || scene.instances.host_spans().any(|(draw, slots)| {
                    if !visibility.sees(draw.entity, draw.layers) || !casts_shadow(scene, draw) {
                        return false;
                    }
                    let material = scene.instances.materials.get(draw.material);
                    let alpha = coverage_alpha(material.alpha, draw.route.stock_transmission);
                    let dynamic = material.custom.is_some()
                        || (alpha == PsoAlphaMode::Mask
                            && (material.images.targets().next().is_some()
                                || material.has_animated_mtoon_uv()))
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
        let reasons = std::array::from_fn(|i| {
            Some(match old {
                _ if i < 2 => Near,
                _ if storage.is_none() => Cold,
                _ if temporal.reset_lighting => Cut,
                None => Cold,
                Some(s) if s.static_mode => Settings,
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
            static_redrawn_cascades: [0; CASCADE_COUNT],
            static_reused_cascades: [0; CASCADE_COUNT],
            dynamic_overlay_cascades: [0; CASCADE_COUNT],
            static_reasons: [None; CASCADE_COUNT],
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
            static_depth: None,
            stats,
            static_mode: false,
            actions: [CascadeAction::ReuseFinal; CASCADE_COUNT],
            static_valid: [false; CASCADE_COUNT],
            final_contains_dynamic: [false; CASCADE_COUNT],
            frozen: [None; CASCADE_COUNT],
            resolution: side,
            settings,
            light,
            casters,
            static_casters,
            had_shadow_fades: scene.instances.has_shadow_fades(record.view.id),
            projections,
            features,
            stable_features,
            animated,
            plan_meta,
        }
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

#[cfg(test)]
mod static_cache_unit_tests {
    use super::*;

    #[test]
    fn six_row_cascade_action_table_matches_contract() {
        // Row 1: Invalid, any, !dyn -> Clear + Static draw + Copy.
        assert_eq!(
            CascadeAction::resolve(false, false, false),
            CascadeAction::RedrawStaticThenCopy
        );
        assert_eq!(
            CascadeAction::resolve(false, true, false),
            CascadeAction::RedrawStaticThenCopy
        );
        // Row 2: Invalid, any, dyn -> Clear + Static draw + Copy + Dynamic Load.
        assert_eq!(
            CascadeAction::resolve(false, false, true),
            CascadeAction::RedrawStaticCopyDynamic
        );
        assert_eq!(
            CascadeAction::resolve(false, true, true),
            CascadeAction::RedrawStaticCopyDynamic
        );
        // Row 3: Valid, !prev_dyn, !curr_dyn -> Reuse final depth.
        assert_eq!(
            CascadeAction::resolve(true, false, false),
            CascadeAction::ReuseFinal
        );
        // Row 4: Valid, !prev_dyn, curr_dyn -> Copy + Dynamic Load.
        assert_eq!(
            CascadeAction::resolve(true, false, true),
            CascadeAction::CopyThenDynamic
        );
        // Row 5: Valid, prev_dyn, curr_dyn -> Copy + Dynamic Load.
        assert_eq!(
            CascadeAction::resolve(true, true, true),
            CascadeAction::CopyThenDynamic
        );
        // Row 6: Valid, prev_dyn, !curr_dyn -> Copy static to clear stale dynamic shadow.
        assert_eq!(
            CascadeAction::resolve(true, true, false),
            CascadeAction::CopyStaticOnly
        );
        assert!(!CascadeAction::CopyStaticOnly.needs_static_redraw());
        assert!(CascadeAction::CopyStaticOnly.needs_copy());
        assert!(!CascadeAction::CopyStaticOnly.needs_dynamic_overlay());
    }
}

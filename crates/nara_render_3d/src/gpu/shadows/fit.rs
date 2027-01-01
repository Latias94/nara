use super::*;

fn usable_fraction(resolution: u32, margin: f32) -> Option<f32> {
    if resolution == 0 || !margin.is_finite() || margin < 0.0 {
        return None;
    }
    let fraction = 1.0 - 2.0 * margin / resolution as f32;
    (fraction.is_finite() && fraction > 0.0).then_some(fraction)
}

const NORMAL_OFFSET_TEXELS: f32 = 0.6;

#[derive(Clone, Copy, Debug)]
pub(in crate::gpu) struct FrozenCascade {
    pub(in crate::gpu) projection: ShadowProjection,
    pub(in crate::gpu) texel_size: f32,
    pub(in crate::gpu) inverse_depth_span: f32,
    light_from_world: Mat4,
    min_xy: Vec2,
    max_xy: Vec2,
    min_z: f32,
    max_z: f32,
    radius: f32,
    filter_margin_world: f32,
    world_origin_offset: [u64; 3],
    pub(in crate::gpu) anchor_eye: Vec3,
}

impl FrozenCascade {
    pub(super) fn contains(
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

pub(in crate::gpu) struct Cascades {
    pub(in crate::gpu) resolution: u32,
    pub(in crate::gpu) matrices: [ShadowProjection; CASCADE_COUNT],
    pub(in crate::gpu) frozen: [Option<FrozenCascade>; CASCADE_COUNT],
    origin: Vec3,
    near_center_relative: Vec3,
    splits: [f32; CASCADE_COUNT],
    pub(super) texel_sizes: [f32; CASCADE_COUNT],
    pub(super) inverse_depth_spans: [f32; CASCADE_COUNT],
    light: usize,
    pub(super) light_direction: Vec3,
    light_radiance: LinearRgb,
    pub(super) filter: Vec3,
    pub(super) pcss: [f32; 2],
    overlap: f32,
}

pub(in crate::gpu) struct CascadeProjection {
    rays: [nara_core::Ray3d; 4],
    origin: Vec3,
    near_center_relative: Vec3,
    splits: [f32; CASCADE_COUNT],
}

impl CascadeProjection {
    pub(in crate::gpu) fn new(camera: ViewGeometry, config: ShadowConfig3d) -> Option<Self> {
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
    pub(in crate::gpu) fn new(
        scene: &Scene,
        camera: ViewGeometry,
        projection: &CascadeProjection,
        visibility: &ViewVisibility,
        resolution: u32,
        feature_bounds: &[Aabb3d],
    ) -> Option<Self> {
        Self::new_with_cache(
            scene,
            (camera, scene.world_origin),
            projection,
            visibility,
            resolution,
            feature_bounds,
            None,
        )
    }

    pub(in crate::gpu) fn new_with_cache(
        scene: &Scene,
        (camera, basis): (ViewGeometry, nara_scene::WorldOriginOffset3d),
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
        let absolute_origin = basis.local_to_world_f64(origin);
        let world_origin_offset = origin_key(basis.accumulated_offset);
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
                    ((raw_radius * 16.0).ceil() / 16.0) / usable_fraction(resolution, margin)?;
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
                    StaticFit {
                        resolution,
                        margin,
                        absolute_origin,
                        guard_band: config.static_cascade_guard_band,
                        snap_texels: config.static_cascade_snap_texels,
                        origin,
                        world_origin_offset,
                    },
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
            resolution,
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

    pub(in crate::gpu) fn write_view(&self, data: &mut ViewData, camera: ViewGeometry) {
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
        data.shadow_depth_axis = crate::render_feature::cascade_depth_axis(
            camera.depth_axis,
            self.origin,
            self.near_center_relative,
            origin,
        )
        .to_array();
        data.counts[2] = self.light as u32 + 1;
    }

    pub(in crate::gpu) fn toward_light(&self) -> Vec3 {
        -self.light_direction
    }

    pub(in crate::gpu) fn caster(&self) -> crate::DirectionalShadowCaster3d {
        crate::DirectionalShadowCaster3d {
            index: self.light as u32,
            toward_light: self.toward_light(),
        }
    }

    pub(in crate::gpu) fn to_feature_cascades<'a>(
        &self,
        shadow_map: &'a wgpu::TextureView,
        camera: ViewGeometry,
    ) -> RenderFeature3dCascades<'a> {
        RenderFeature3dCascades {
            shadow_map,
            matrices: self.matrices.map(|matrix| matrix.relative_to(Vec3::ZERO)),
            projections: self.matrices,
            light_direction: self.light_direction,
            light_radiance: self.light_radiance,
            is_dominant: self.light == 0,
            filter: self.filter,
            pcss: self.pcss,
            splits: Vec4::new(self.splits[0], self.splits[1], self.splits[2], self.overlap),
            texel_sizes: self.texel_sizes,
            inverse_depth_spans: self.inverse_depth_spans,
            origin: self.origin,
            near_center_relative: self.near_center_relative,
            depth_axis: crate::render_feature::cascade_depth_axis(
                camera.depth_axis,
                self.origin,
                self.near_center_relative,
                Vec3::ZERO,
            ),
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

pub(super) struct StaticFit {
    pub(super) resolution: u32,
    pub(super) margin: f32,
    pub(super) absolute_origin: [f64; 3],
    pub(super) guard_band: f32,
    pub(super) snap_texels: u32,
    pub(super) origin: Vec3,
    pub(super) world_origin_offset: [u64; 3],
}

pub(super) fn fit_static_cascade(
    corners: [Vec3; 8],
    light_from_world: Mat4,
    caster_bounds: &[Aabb3d],
    fit: StaticFit,
) -> Option<FrozenCascade> {
    let StaticFit {
        resolution,
        margin,
        absolute_origin,
        guard_band,
        snap_texels,
        origin,
        world_origin_offset,
    } = fit;
    if !origin.is_finite()
        || !light_from_world.is_finite()
        || light_from_world.row(3) != Vec4::W
        || !absolute_origin.into_iter().all(f64::is_finite)
        || corners.iter().any(|p| !p.is_finite())
        || caster_bounds
            .iter()
            .any(|b| !b.min().is_finite() || !b.max().is_finite())
    {
        return None;
    }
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
    let usable_fraction = usable_fraction(resolution, margin)?;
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
    if !snap_denom.is_finite() || snap_denom <= 0.0 {
        return None;
    }
    let guarded_radius = base_radius * (1.0 + guard);
    // Add 1 ULP headroom so exact half-step boundary snaps stay inside `filter_margin_world`.
    let radius = guarded_radius.max((raw_radius_q / snap_denom).next_up());
    let texel = 2.0 * radius / res_f;
    if !texel.is_finite() || texel <= 0.0 {
        return None;
    }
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
    if !matrix.is_finite()
        || !inverse_depth.is_finite()
        || inverse_depth <= 0.0
        || !min_xy.is_finite()
        || !max_xy.is_finite()
    {
        return None;
    }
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

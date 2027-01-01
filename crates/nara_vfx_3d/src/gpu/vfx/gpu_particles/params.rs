use super::*;
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct Params {
    pub(super) view_proj: [[f32; 4]; 4],
    pub(super) inv_view_proj: [[f32; 4]; 4],
    pub(super) emitter: [[f32; 4]; 4],
    pub(super) rotation: [f32; 4],
    pub(super) right: [f32; 4],
    pub(super) up: [f32; 4],
    pub(super) viewport: [f32; 4],
    pub(super) shape: [f32; 4],
    pub(super) initial_velocity: [f32; 4],
    pub(super) spread: [f32; 4],
    pub(super) gravity_drag: [f32; 4],
    pub(super) life_size: [f32; 4],
    pub(super) start_color: [f32; 4],
    pub(super) end_color: [f32; 4],
    pub(super) collision: [f32; 4],
    pub(super) time_wind: [f32; 4],
    pub(super) counts: [u32; 4],
    pub(super) control: [u32; 4],
    pub(super) atmosphere: nara_render_3d::AtmosphereLut,
    pub(super) depth_axis: [f32; 4],
    pub(super) camera_high: [f32; 4],
    pub(super) camera_low: [f32; 4],
    pub(super) emitter_low: [f32; 4],
    pub(super) gust_origin: [f32; 4],
    pub(super) curl_origin: [f32; 4],
    pub(super) angular_min: [f32; 4],
    pub(super) angular_max: [f32; 4],
    pub(super) aerodynamics: [f32; 4],
    pub(super) world_control: [u32; 4],
    pub(super) rest: [f32; 4],
    pub(super) terrain_uv: [f32; 4],
    pub(super) hydrology_uv: [f32; 4],
    pub(super) accumulation_uv: [[f32; 4]; 3],
    pub(super) field_heights: [f32; 4],
    pub(super) globals: GlobalShaderParams,
    pub(super) mesh_scale: [f32; 4],
    pub(super) sun_direction: [f32; 4],
    pub(super) sun_radiance: [f32; 4],
    pub(super) ambient: [f32; 4],
    pub(super) stream: [u32; 4],
    pub(super) interaction: [u32; 4],
    pub(super) rules: [[u32; 4]; 16],
    pub(super) sdf_from_relative: [[f32; 4]; 4],
    pub(super) trail: [f32; 4],
    pub(super) trail_counts: [u32; 4],
    pub(super) emitter_minus_anchor: [f32; 4],
    pub(super) atlas: [u32; 4],
}

impl Params {
    pub(super) fn new(
        view: &RenderFeature3dView<'_>,
        emitter: &Emitter,
        time: VirtualTime,
        sim_dt: f32,
        atmosphere: nara_render_3d::AtmosphereLut,
        ParticleCamera {
            clip,
            viewport: vp,
            origin,
        }: ParticleCamera,
        field_origin: [f64; 3],
    ) -> Self {
        let settings = emitter.settings;
        let inverse = clip.inverse();
        let center = inverse.project_point3(Vec3::Z);
        let right = (inverse.project_point3(Vec3::X + Vec3::Z) - center).normalize_or(Vec3::X);
        let up = (inverse.project_point3(Vec3::Y + Vec3::Z) - center).normalize_or(Vec3::Y);
        let [a, b] = settings
            .lifetime_range
            .to_array()
            .map(|value| nonnegative(value).clamp(0.001, 3600.0));
        let capacity = settings.capacity();
        let (shape, size) = match settings.spawn_shape {
            GpuParticleSpawnShape3d::Point => (0, Vec3::ZERO),
            GpuParticleSpawnShape3d::Box { half_extents } => (1, sane_vec(half_extents).abs()),
            GpuParticleSpawnShape3d::Sphere { radius } => {
                (2, Vec3::splat(nonnegative(radius).min(1.0e5)))
            }
            GpuParticleSpawnShape3d::Ring {
                inner_radius,
                outer_radius,
            } => {
                let outer = nonnegative(outer_radius).min(1.0e5);
                (
                    3,
                    Vec3::new(nonnegative(inner_radius).min(outer), outer, 0.0),
                )
            }
        };
        let basis = emitter.origin.basis(view.temporal.world_origin_offset);
        let local = emitter.transform.translation().as_dvec3().to_array();
        let emitter_position = std::array::from_fn(|axis| local[axis] + basis[axis]);
        let [emitter_high, emitter_low] = split_position(emitter_position);
        let [camera_high, camera_low] =
            split_position(std::array::from_fn(|axis| origin[axis] + basis[axis]));
        let mut emitter_matrix = Mat4::from(emitter.transform.affine()).to_cols_array_2d();
        emitter_matrix[3] = emitter_high;
        let curl_scale = nonnegative(settings.curl_turbulence_scale).min(1.0e4);
        let phase = |frequency: f32, [x, y, z]: [f64; 3]| {
            [x, y, z, 0.0]
                .map(|axis| (axis * f64::from(frequency)).rem_euclid(std::f64::consts::TAU) as f32)
        };
        let angular_min = sane_vec(settings.angular_velocity_min);
        let angular_max = sane_vec(settings.angular_velocity_max);
        let world = settings.world_interaction;
        let atlas = match settings.renderer {
            GpuParticleRenderer3d::Atlas {
                columns,
                rows,
                random_frame,
                frame_rate,
            } => [
                columns.max(1),
                rows.max(1),
                u32::from(random_frame),
                nonnegative(frame_rate).min(1.0e6).to_bits(),
            ],
            _ => [1, 1, 0, 0],
        };
        Self {
            view_proj: clip.to_cols_array_2d(),
            inv_view_proj: inverse.to_cols_array_2d(),
            emitter: emitter_matrix,
            rotation: emitter.transform.rotation().to_array(),
            right: right.extend(0.0).to_array(),
            up: up.extend(0.0).to_array(),
            viewport: [
                vp.physical_x as f32,
                vp.physical_y as f32,
                vp.physical_width as f32,
                vp.physical_height as f32,
            ],
            shape: size.extend(0.0).to_array(),
            initial_velocity: sane_vec(settings.initial_velocity).extend(0.0).to_array(),
            spread: sane_vec(settings.velocity_spread)
                .abs()
                .extend(0.0)
                .to_array(),
            gravity_drag: sane_vec(settings.gravity)
                .extend(nonnegative(settings.drag).min(1.0e4))
                .to_array(),
            life_size: [
                a.min(b),
                a.max(b),
                nonnegative(settings.start_size).min(1.0e5),
                nonnegative(settings.end_size).min(1.0e5),
            ],
            start_color: visible_color(settings.start_color)
                .map(|value| value.min(nara_core::MAX_HALF_FLOAT)),
            end_color: visible_color(settings.end_color)
                .map(|value| value.min(nara_core::MAX_HALF_FLOAT)),
            collision: [
                0.0,
                nonnegative(settings.restitution).min(1.0),
                nonnegative(settings.collision_friction).min(1.0),
                nonnegative(settings.soft_depth),
            ],
            time_wind: [
                sim_dt,
                emitter.clock.elapsed_seconds.rem_euclid(65536.0) as f32,
                nonnegative(settings.wind_influence).min(1.0e5),
                view.fog_uniform[4][3],
            ],
            counts: [
                capacity,
                emitter.clock.total,
                0, // Fresh-pool emission baseline, filled during recording.
                time.frame as u32,
            ],
            control: [
                shape,
                emitter.entity.to_bits() as u32,
                dispatch::dispatch_workgroups_1d(
                    capacity,
                    GPU_PARTICLES_CS_RANK_DEAD_WORKGROUP_SIZE,
                )[0],
                u32::from(settings.blend == VfxBlendMode::Additive),
            ],
            atmosphere,
            camera_high,
            camera_low,
            emitter_low,
            gust_origin: phase(0.61, [field_origin[2], field_origin[0], field_origin[1]]),
            curl_origin: phase(curl_scale, field_origin),
            angular_min: angular_min.min(angular_max).extend(0.0).to_array(),
            angular_max: angular_min.max(angular_max).extend(0.0).to_array(),
            aerodynamics: [
                nonnegative(settings.aerodynamic_drag).min(1.0e4),
                nonnegative(settings.flutter_lift).min(1.0e4),
                nonnegative(settings.curl_turbulence_strength).min(1.0e4),
                curl_scale,
            ],
            world_control: [
                u32::from(world.collide_terrain_field),
                u32::from(world.float_on_hydrology),
                0,
                0,
            ],
            rest: [
                nonnegative(world.settle_lifetime_seconds),
                nonnegative(world.rest_normal_align).min(1.0),
                nonnegative(world.flow_drag),
                nonnegative(world.ice_thickness_threshold),
            ],
            terrain_uv: [0.0; 4],
            hydrology_uv: [0.0; 4],
            accumulation_uv: [[0.0; 4]; 3],
            field_heights: [0.0, 0.0, f32::from(world.melt_on_warm_surface), 0.0],
            globals: GlobalShaderParams::default(),
            mesh_scale: sane_vec(settings.mesh_scale)
                .max(Vec3::splat(1.0e-5))
                .extend(0.0)
                .to_array(),
            sun_direction: view.lighting.sun_direction.extend(0.0).to_array(),
            sun_radiance: [
                view.lighting.sun_radiance.r,
                view.lighting.sun_radiance.g,
                view.lighting.sun_radiance.b,
                0.0,
            ],
            ambient: [
                view.lighting.ambient_color.r,
                view.lighting.ambient_color.g,
                view.lighting.ambient_color.b,
                0.0,
            ],
            stream: [0; 4],
            interaction: [0; 4],
            rules: emitter.options.rules,
            sdf_from_relative: [[0.; 4]; 4],
            trail: [0.; 4],
            trail_counts: [0; 4],
            emitter_minus_anchor: Vec3::ZERO
                .extend(emitter.options.family.map_or(0., |f| f.radius))
                .to_array(),
            atlas,
            depth_axis: view
                .view
                .mapping_3d()
                .and_then(|mapping| mapping.world_to_view_normal_matrix())
                .map_or(view.forward, |basis| -basis.transpose().z_axis)
                .normalize_or_zero()
                .extend(0.0)
                .to_array(),
        }
    }

    pub(super) fn set_interaction_origin(
        &mut self,
        snapshot: &interactions::Snapshot,
        emitter: Vec3,
    ) {
        self.emitter_minus_anchor[..3]
            .copy_from_slice(&snapshot.emitter_offset(emitter).to_array());
    }

    pub(super) fn world_fields(
        &mut self,
        terrain: Option<nara_render_3d::WorldFieldBounds3d>,
        hydrology: Option<nara_render_3d::WorldFieldBounds3d>,
        accumulation: Option<nara_render_3d::WorldAccumulationFieldMetadata>,
        origin: [f64; 3],
    ) {
        if let Some(bounds) = terrain.filter(|bounds| bounds.height_origin_y.is_finite()) {
            self.terrain_uv = uv_bounds(bounds, origin);
            self.field_heights[0] = bounds.camera_relative_height_offset(origin);
        }
        if let Some(bounds) = hydrology.filter(|bounds| bounds.height_origin_y.is_finite()) {
            self.hydrology_uv = uv_bounds(bounds, origin);
            self.field_heights[1] = bounds.camera_relative_height_offset(origin);
        }
        if let Some(accumulation) = accumulation {
            self.world_control[2] = accumulation.cascade_count.min(3);
            self.accumulation_uv = accumulation
                .cascades
                .map(|bounds| uv_bounds(bounds, origin));
        }
    }
}

pub(super) fn split_position([world_x, world_y, world_z]: [f64; 3]) -> [[f32; 4]; 2] {
    let position = [world_x, world_y, world_z, 0.0];
    let high = position.map(|axis| axis as f32);
    let low = std::array::from_fn(|axis| (position[axis] - f64::from(high[axis])) as f32);
    [high, low]
}

pub(super) fn sane_vec(value: Vec3) -> Vec3 {
    Vec3::from_array(value.to_array().map(|v| {
        if v.is_finite() {
            v.clamp(-1.0e5, 1.0e5)
        } else {
            0.0
        }
    }))
}

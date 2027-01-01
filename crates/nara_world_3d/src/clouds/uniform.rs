use super::*;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct CloudUniform {
    pub(super) view: VolumeView,
    pub(super) sun_direction: [f32; 4],
    pub(super) sun_radiance: [f32; 4],
    pub(super) moon_direction: [f32; 4],
    pub(super) moon_radiance: [f32; 4],
    pub(super) ambient: [f32; 4],
    pub(super) wind: VolumeWind,
    pub(super) layer: [f32; 4],
    pub(super) noise: [f32; 4],
    pub(super) weather: [f32; 4],
    pub(super) shape: [f32; 4],
    pub(super) shadow: [f32; 4],
    pub(super) steps: [u32; 4],
    pub(super) authored_weather: [f32; 4],
    pub(super) hero_noise_phase: [f32; 4],
    pub(super) heroes: [HeroUniform; MAX_HEROES],
    pub(super) tiles: [[u32; 4]; 32],
    pub(super) hero_min: [f32; 4],
    pub(super) hero_max: [f32; 4],
    pub(super) aerial: AerialMedium,
}

// Conservative projected AABBs on a 16 x 8 grid. A box crossing the eye plane
// covers every tile. Pad for rounding to the scene-depth pixel used by volume_ray.
pub(super) fn hero_tiles(
    heroes: &[HeroUniform],

    clip: nara_core::Mat4,
    width: u32,
    height: u32,
) -> [[u32; 4]; 32] {
    let mut tiles = [[0; 4]; 32];
    let padding = Vec2::new(1.0 / width as f32, 1.0 / height as f32);
    for (index, hero) in heroes.iter().enumerate() {
        let center = Vec3::from_slice(&hero.center_density);
        let radii = Vec3::from_slice(&hero.radii_billow);
        let mut lo = Vec2::splat(f32::INFINITY);
        let mut hi = -lo;
        let mut behind = 0;
        for corner in 0..8 {
            let sign = |bit| if corner & bit == 0 { -1. } else { 1. };
            let point = center + radii * Vec3::new(sign(1), sign(2), sign(4));
            let projected = clip * point.extend(1.);
            if projected.w <= 1e-5 {
                behind += 1;
                continue;
            }
            let uv = projected.truncate().truncate() / projected.w * Vec2::new(0.5, -0.5) + 0.5;
            lo = lo.min(uv);
            hi = hi.max(uv);
        }
        if behind == 8 {
            continue;
        }
        if behind != 0 {
            lo = Vec2::ZERO;
            hi = Vec2::ONE;
        }
        let grid = Vec2::new(16., 8.);
        let first = ((lo - padding).clamp(Vec2::ZERO, Vec2::ONE) * grid).as_uvec2();
        let end = ((hi + padding).clamp(Vec2::ZERO, Vec2::ONE) * grid)
            .ceil()
            .as_uvec2();
        for y in first.y..end.y {
            for x in first.x..end.x {
                tiles[(y * 4 + x / 4) as usize][(x % 4) as usize] |= 1 << index;
            }
        }
    }
    tiles
}

impl CloudUniform {
    pub(super) fn new(
        clouds: VolumetricClouds3d,
        elapsed: f64,
        view: &RenderFeature3dView<'_>,
        atmosphere: Option<&DayNightSample>,
        (wind, light_mask): ((WorldWind3d, WindPhase3d), Option<ProjectedLightMask>),
        authored: &AuthoredClouds,
    ) -> Self {
        let origin = VolumeView::origin(view);
        let height = crate::gpu::effective_temporal(view)
            .world_position_f64(origin)
            .y;
        let altitude = height as f32;
        let lighting = view.lighting;
        let sky_irradiance = (lighting.ambient_color * 0.45
            + lighting.sky_zenith.lerp(lighting.sky_horizon, 0.20))
        .to_vec3();
        let direct = lighting.sun_radiance.to_vec3();
        let direction = -lighting.sun_direction;
        let (sun_direction, sun_radiance, moon_direction, moon_radiance) =
            atmosphere.map_or((direction, direct, Vec3::ZERO, Vec3::ZERO), |sky| {
                let mut sun = rgb(sky.sun_color) * sky.sun_intensity;
                let mut moon = rgb(sky.moon_color) * sky.moon_intensity;
                if direct.max_element() > 0.0 {
                    // Respect the active light's radiance up to the sky's local illumination.
                    if direction.dot(sky.sun_direction) >= direction.dot(sky.moon_direction) {
                        sun = bounded_celestial_radiance(sun, direct);
                    } else {
                        moon = bounded_celestial_radiance(moon, direct);
                    }
                }
                (sky.sun_direction, sun, sky.moon_direction, moon)
            });
        let tangent = |height: f32| (height * (2.0 * clouds.planet_radius + height)).sqrt();
        let top = (clouds.base_altitude + clouds.layer_thickness).max(0.0);
        let distance = (1.25 * (tangent(altitude.max(0.0)) + tangent(top))).max(20_000.0);
        // A small isotropic term approximates light scattered back into the layer.
        let ambient = sky_irradiance + 0.05 * (sun_radiance + moon_radiance);
        let phase = |view, frequency| {
            VolumeView::advected_phase(
                view,
                &wind.1,
                (clouds.wind_velocity, elapsed),
                clouds.use_world_wind,
                f64::from(frequency),
                1.0,
            )
        };
        let noise = phase(Some(view), clouds.cloud_scale);
        let weather = phase(Some(view), clouds.weather_scale);
        let hero_phase = phase(None, clouds.cloud_scale);
        let mut shadow = [0.0; 4];
        if let Some(projection) = light_mask {
            let relative = projection.relative_to(origin);
            let encoded = relative.uniform();
            if encoded[2] > 0.0 {
                let extent = encoded[2].recip();
                if extent.is_finite() {
                    shadow = [encoded[0], encoded[1], extent, 0.0];
                }
            }
        }
        let (heroes, count) = authored.uniforms(view.view.id, origin);
        let active = &heroes[..count as usize];
        let mut hero_min = Vec3::splat(f32::MAX);
        let mut hero_max = Vec3::splat(f32::MIN);
        for hero in active {
            let center = Vec3::from_slice(&hero.center_density);
            let radii = Vec3::from_slice(&hero.radii_billow);
            hero_min = hero_min.min(center - radii);
            hero_max = hero_max.max(center + radii);
        }
        let authored_weather = authored.weather.as_ref().map_or([0.0; 4], |weather| {
            shadow[3] = weather.blend();
            weather.uniform(view)
        });
        Self {
            view: VolumeView::new(
                view,
                volume_extent(view.view, clouds.resolution_scale),
                distance,
                clouds.temporal_blend,
            ),
            sun_direction: sun_direction.extend(0.0).to_array(),
            sun_radiance: sun_radiance.extend(0.0).to_array(),
            moon_direction: moon_direction.extend(0.0).to_array(),
            moon_radiance: moon_radiance.extend(0.0).to_array(),
            ambient: (rgb(clouds.ambient_tint) * ambient).extend(0.0).to_array(),
            wind: if clouds.use_world_wind {
                VolumeWind::new(view, wind)
            } else {
                VolumeWind::CALM
            },
            layer: [
                (f64::from(clouds.base_altitude) - height) as f32,
                clouds.layer_thickness,
                clouds.coverage,
                clouds.density,
            ],
            noise: [noise.x, noise.y, clouds.cloud_scale, clouds.detail_erosion],
            weather: [
                weather.x,
                weather.y,
                clouds.weather_scale,
                clouds.weather_contrast,
            ],
            shape: [
                crate::gpu::finite((f64::from(clouds.planet_radius) + height) as f32, 1.).max(1.),
                clouds.anvil_bias,
                clouds.forward_scattering,
                clouds.silver_lining,
            ],
            shadow,
            steps: [
                clouds.ray_steps,
                clouds.light_steps,
                altitude.to_bits(),
                count,
            ],
            authored_weather,
            hero_noise_phase: [hero_phase.x, hero_phase.y, 0.0, 0.0],
            heroes,
            hero_min: hero_min.extend(0.).to_array(),
            aerial: AerialMedium::default(),
            hero_max: hero_max.extend(0.).to_array(),
            tiles: hero_tiles(
                active,
                view.raster_relative_world_to_clip,
                view.viewport.physical_width,
                view.viewport.physical_height,
            ),
        }
    }
}

use std::f32::consts::{FRAC_PI_2, PI, TAU};

use bytemuck::{Pod, Zeroable};
use nara_app::VirtualTime;
use nara_core::{Color, Vec2, Vec3};
use nara_ecs::{
    ChildOf, Component, DetectChanges, DetectChangesMut, Entity, Has, Or, Query, Res, With,
};
use nara_scene::spatial::{
    GlobalTransform3d, InheritedVisibility, SpatialPropagation3d, Transform3d, propagate_spatial_3d,
};

use crate::{AmbientLight, Camera3d, DirectionalLight, EnvironmentSettings3d, Fog3d};

const YEAR_DAYS: f32 = 365.2422;
const SOLSTICE_DAY: f32 = 172.0;
const LUNAR_MONTH_DAYS: f32 = 29.53059;
// The GPU evaluates the cirrus pattern in this periodic world-space domain.
const CIRRUS_TILE_METRES: f64 = 262_144.0;
pub(crate) const DEFAULT_IBL_SUN_ANGLE: f32 = 0.025;
pub(crate) const MAX_RADIANCE: f32 = 65_504.0;

/// Scene-linear, sea-level atmosphere for the [`Camera3d`] on the same entity.
/// The celestial directions are world-space vectors pointing toward each body.
#[derive(Clone, Copy, Debug, PartialEq, Component)]
pub struct AtmosphericSky3d {
    pub sun_direction: Vec3,
    /// Solar illuminance scale above the atmosphere.
    pub sun_intensity: f32,
    pub sun_color: Color,
    pub sun_angular_radius: f32,
    pub moon_direction: Vec3,
    /// Fraction of a synodic month. `0` is new and `0.5` is full.
    pub moon_phase: f32,
    pub moon_intensity: f32,
    pub moon_color: Color,
    pub moon_angular_radius: f32,
    /// Vertical optical depth of molecular scattering in linear RGB.
    pub rayleigh_scattering: Vec3,
    /// Vertical optical depth of aerosol scattering before turbidity.
    pub mie_scattering: f32,
    pub mie_anisotropy: f32,
    /// Vertical optical depth of ozone absorption in linear RGB.
    pub ozone_absorption: Vec3,
    pub turbidity: f32,
    pub ground_albedo: Color,
    pub horizon_haze: f32,
    pub star_intensity: f32,
    /// Local sidereal angle of the meridian, measured eastward from the equinox.
    pub sidereal_angle_rad: f32,
    /// Observer latitude in radians, positive north of the equator.
    pub observer_latitude_rad: f32,
    pub milky_way_intensity: f32,
    pub cirrus_coverage: f32,
    /// Horizontal advection of the cirrus pattern in world-space XZ metres.
    pub cirrus_wind_offset: Vec2,
    /// Exposure in stops applied to the sky and its environment lighting.
    pub exposure: f32,
    /// Minimum number of rendered frames between environment updates. Zero permits every frame.
    pub ibl_update_interval_frames: u32,
    /// Smallest celestial displacement from the baked directions that requests a new bake.
    pub ibl_sun_angle_threshold_rad: f32,
}

impl Default for AtmosphericSky3d {
    fn default() -> Self {
        Self::noon()
    }
}

impl AtmosphericSky3d {
    const CLEAR: Self = Self {
        sun_direction: Vec3::Y,
        sun_intensity: 8.0,
        sun_color: Color::WHITE,
        sun_angular_radius: 0.014,
        moon_direction: Vec3::NEG_Y,
        moon_phase: 0.5,
        moon_intensity: 0.11,
        moon_color: Color::rgb(0.74, 0.82, 1.0),
        moon_angular_radius: 0.018,
        rayleigh_scattering: Vec3::new(0.046, 0.107, 0.255),
        mie_scattering: 0.026,
        mie_anisotropy: 0.76,
        ozone_absorption: Vec3::new(0.014, 0.035, 0.003),
        turbidity: 1.0,
        ground_albedo: Color::rgb(0.19, 0.17, 0.14),
        horizon_haze: 0.28,
        star_intensity: 1.0,
        sidereal_angle_rad: 0.0,
        observer_latitude_rad: 35.0_f32.to_radians(),
        milky_way_intensity: 1.0,
        cirrus_coverage: 0.28,
        cirrus_wind_offset: Vec2::ZERO,
        exposure: 0.0,
        ibl_update_interval_frames: 8,
        ibl_sun_angle_threshold_rad: DEFAULT_IBL_SUN_ANGLE,
    };

    /// A clear summer sky at solar noon.
    pub fn noon() -> Self {
        Self::at_time(12.0, SOLSTICE_DAY)
    }

    /// A clear equinox sky with the sun just above the western horizon.
    pub fn sunset() -> Self {
        Self::at_time(17.92, SOLSTICE_DAY - YEAR_DAYS * 0.25)
    }

    /// A dark summer sky with a nearly full moon.
    pub fn midnight() -> Self {
        Self::at_time(0.0, SOLSTICE_DAY)
    }

    fn at_time(time_of_day_hours: f32, day_of_year: f32) -> Self {
        let mut sky = Self::CLEAR;
        DayNightCycle3d {
            time_of_day_hours,
            day_of_year,
            ..Default::default()
        }
        .apply_to_sky(&mut sky);
        sky
    }

    /// Samples diffuse atmospheric radiance on the sunward horizon and at the zenith.
    /// These scene-linear HDR values describe the broad sky before the camera's
    /// [`EnvironmentSettings3d::intensity`] is applied.
    pub fn sample_horizon_zenith(&self) -> (Vec3, Vec3) {
        AtmosphereParams::from(self).sample_horizon_zenith()
    }
}

/// Solar and lunar controller for a camera. Each camera drives its own sky and fog.
/// The enabled, visible camera with the lowest entity index drives shared scene lights.
#[derive(Clone, Copy, Debug, PartialEq, Component)]
#[require(DayNightClock)]
pub struct DayNightCycle3d {
    /// Local solar time in hours, wrapping at 24.
    pub time_of_day_hours: f32,
    /// Real-time seconds per simulated day. Nonpositive values disable automatic advancement.
    pub day_length_seconds: f32,
    pub paused: bool,
    pub latitude_deg: f32,
    pub axial_tilt_deg: f32,
    pub day_of_year: f32,
    /// Age of the moon in days, wrapping at 29.53059.
    pub lunar_day: f32,
    pub drive_fog: bool,
    pub drive_ambient: bool,
}

impl Default for DayNightCycle3d {
    fn default() -> Self {
        Self {
            time_of_day_hours: 10.5,
            day_length_seconds: 120.0,
            paused: false,
            latitude_deg: 35.0,
            axial_tilt_deg: 23.44,
            day_of_year: SOLSTICE_DAY,
            lunar_day: 14.5,
            drive_fog: true,
            drive_ambient: true,
        }
    }
}

/// Marks a directional light driven by the sun's ground-level illumination.
#[derive(Clone, Copy, Debug, Default, Component)]
#[require(DirectionalLight)]
pub struct DayNightSunLight;

/// Marks a directional light driven by the moon's ground-level illumination.
#[derive(Clone, Copy, Debug, Default, Component)]
#[require(DirectionalLight)]
pub struct DayNightMoonLight;

/// Local solar and lunar directions, light settings, and sky-derived fog and ambient settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DayNightSample {
    pub sun_direction: Vec3,
    pub moon_direction: Vec3,
    pub moon_phase: f32,
    pub sun_elevation_rad: f32,
    pub sun_color: Color,
    pub sun_intensity: f32,
    pub moon_color: Color,
    pub moon_intensity: f32,
    pub ambient_color: Color,
    pub ambient_intensity: f32,
    pub horizon_fog_color: Color,
    /// Twilight visibility multiplier for the authored star intensity.
    pub star_visibility: f32,
}

impl DayNightCycle3d {
    /// Evaluates the local sky on a `+Y` up, `+X` east, `-Z` north coordinate system.
    /// The lunar orbit follows the ecliptic and assumes a uniform synodic month.
    /// Lighting is evaluated with default clear-sky parameters.
    pub fn evaluate(&self) -> DayNightSample {
        let mut sky = AtmosphericSky3d::CLEAR;
        self.apply_to_sky(&mut sky);
        AtmosphereParams::from(&sky).day_night_sample(1.0)
    }

    /// Updates directions, moon phase, and the local celestial frame from the orbital settings.
    pub fn apply_to_sky(&self, sky: &mut AtmosphericSky3d) {
        let defaults = Self::default();
        let hours = wrapped(
            f64::from(finite(self.time_of_day_hours, defaults.time_of_day_hours)),
            24.0,
        );
        let latitude = finite(self.latitude_deg, defaults.latitude_deg)
            .clamp(-90.0, 90.0)
            .to_radians();
        let tilt = finite(self.axial_tilt_deg, defaults.axial_tilt_deg)
            .clamp(-90.0, 90.0)
            .to_radians();
        let day = wrapped(
            f64::from(finite(self.day_of_year, defaults.day_of_year)),
            YEAR_DAYS,
        );
        let age = wrapped(
            f64::from(finite(self.lunar_day, defaults.lunar_day)),
            LUNAR_MONTH_DAYS,
        );
        let phase = age / LUNAR_MONTH_DAYS;
        let longitude = FRAC_PI_2 + (day - SOLSTICE_DAY) * (TAU / YEAR_DAYS);
        let hour_angle = (hours - 12.0) * (TAU / 24.0);
        let elongation = phase * TAU;
        let (sin_lat, cos_lat) = latitude.sin_cos();
        let (sin_tilt, cos_tilt) = tilt.sin_cos();
        let equatorial = |longitude: f32| {
            let (sin_lon, cos_lon) = longitude.sin_cos();
            let y = cos_tilt * sin_lon;
            let z = sin_tilt * sin_lon;
            let right_ascension = y.atan2(cos_lon);
            let declination = z.atan2(cos_lon.hypot(y));
            (right_ascension, declination)
        };
        let direction = |declination: f32, angle: f32| {
            let (sin_dec, cos_dec) = declination.sin_cos();
            let (sin_hour, cos_hour) = angle.sin_cos();
            Vec3::new(
                -cos_dec * sin_hour,
                sin_lat * sin_dec + cos_lat * cos_dec * cos_hour,
                sin_lat * cos_dec * cos_hour - cos_lat * sin_dec,
            )
            .normalize()
        };
        let (sun_ra, sun_dec) = equatorial(longitude);
        let (moon_ra, moon_dec) = equatorial(longitude + elongation);
        sky.sun_direction = direction(sun_dec, hour_angle);
        sky.moon_direction = direction(moon_dec, hour_angle + sun_ra - moon_ra);
        sky.moon_phase = phase;
        sky.sidereal_angle_rad = wrapped(f64::from(hour_angle) + f64::from(sun_ra), TAU);
        sky.observer_latitude_rad = latitude;
    }
}

// Keep the fractional remainder separate from the publicly editable f32 clock.
#[derive(Component, Default, PartialEq)]
pub(crate) struct DayNightClock {
    hours: f64,
    published_hours: f32,
}

pub(crate) fn advance_day_night(
    time: Res<VirtualTime>,
    mut clocks: Query<(&mut DayNightCycle3d, &mut DayNightClock), With<Camera3d>>,
) {
    for (mut cycle, mut clock) in &mut clocks {
        let mut hours = if !cycle.is_added() && cycle.time_of_day_hours == clock.published_hours {
            clock.hours
        } else {
            f64::from(finite(
                cycle.time_of_day_hours,
                DayNightCycle3d::default().time_of_day_hours,
            ))
        };
        if !cycle.paused && cycle.day_length_seconds.is_finite() && cycle.day_length_seconds > 0.0 {
            hours += time.delta.as_secs_f64() * 24.0 / f64::from(cycle.day_length_seconds);
        }
        let hours = hours.rem_euclid(24.0);
        let published_hours = wrap_rounded(hours, 24.0);
        clock.set_if_neq(DayNightClock {
            hours,
            published_hours,
        });
        if cycle.time_of_day_hours != published_hours {
            cycle.time_of_day_hours = published_hours;
        }
    }
}

type CycleCamera<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static DayNightCycle3d,
        &'static Camera3d,
        &'static InheritedVisibility,
        Option<&'static mut AtmosphericSky3d>,
        Option<&'static mut Fog3d>,
        Option<&'static EnvironmentSettings3d>,
    ),
>;

type CelestialLights<'w, 's> = Query<
    'w,
    's,
    (
        &'static mut DirectionalLight,
        &'static mut Transform3d,
        Option<&'static ChildOf>,
        Has<DayNightSunLight>,
    ),
    Or<(With<DayNightSunLight>, With<DayNightMoonLight>)>,
>;

pub(crate) fn update_day_night(
    mut cameras: CycleCamera,
    mut lights: CelestialLights,
    mut ambient: Query<&mut AmbientLight>,
    transforms: Query<&GlobalTransform3d>,
) {
    let mut scene_cycle = None;
    for (entity, cycle, camera, visibility, sky, fog, environment) in &mut cameras {
        let mut snapshot = sky.as_deref().copied().unwrap_or(AtmosphericSky3d::CLEAR);
        cycle.apply_to_sky(&mut snapshot);
        if let Some(mut sky) = sky {
            sky.set_if_neq(snapshot);
        }
        let atmosphere = AtmosphereParams::from(&snapshot);
        let scale = environment_intensity(environment.copied().unwrap_or_default());
        let sample = atmosphere.day_night_sample(scale);
        if cycle.drive_fog
            && let Some(mut fog) = fog
        {
            let updated = Fog3d {
                color: sample.horizon_fog_color,
                ..*fog
            };
            fog.set_if_neq(updated);
        }
        if camera.enabled
            && visibility.get()
            && scene_cycle.is_none_or(|(key, _, _)| entity.index() < key)
        {
            scene_cycle = Some((entity.index(), sample, cycle.drive_ambient));
        }
    }
    let Some((_, sample, drive_ambient)) = scene_cycle else {
        return;
    };
    if drive_ambient {
        for mut light in &mut ambient {
            light.set_if_neq(AmbientLight {
                color: sample.ambient_color,
                intensity: sample.ambient_intensity,
            });
        }
    }
    for (mut light, mut transform, parent, sun) in &mut lights {
        let (direction, color, intensity) = if sun {
            (sample.sun_direction, sample.sun_color, sample.sun_intensity)
        } else {
            (
                sample.moon_direction,
                sample.moon_color,
                sample.moon_intensity,
            )
        };
        let updated = DirectionalLight {
            color,
            intensity,
            ..*light
        };
        light.set_if_neq(updated);
        let inverse_parent = parent
            .and_then(|parent| transforms.get(parent.parent()).ok())
            .map(|pose| pose.affine().inverse())
            .filter(|inverse| inverse.is_finite());
        let (position, toward_origin) = inverse_parent.map_or((direction, -direction), |inverse| {
            (
                inverse.transform_point3(direction),
                inverse.transform_vector3(-direction),
            )
        });
        let up = if unit(toward_origin, Vec3::Y).y.abs() > 0.999 {
            Vec3::Z
        } else {
            Vec3::Y
        };
        if let Some(pose) = Transform3d::looking_to(position, toward_origin, up) {
            transform.set_if_neq(pose);
        }
    }
}

// This second spatial pass publishes the local celestial light edits before view extraction.
pub(crate) fn propagate_celestial_lights(spatial: SpatialPropagation3d) {
    propagate_spatial_3d(spatial);
}

/// Matches `AtmosphereParams` in `pbr/atmosphere.wesl`.
#[repr(C, align(16))]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct AtmosphereParams {
    pub(crate) sun: [f32; 4],
    sun_light: [f32; 4],
    pub(crate) moon: [f32; 4],
    moon_light: [f32; 4],
    rayleigh_mie: [f32; 4],
    ozone_anisotropy: [f32; 4],
    ground_turbidity: [f32; 4],
    pub(crate) appearance: [f32; 4],
    pub(crate) celestial_frame: [f32; 4],
    pub(crate) sky_layers: [f32; 4],
}

impl From<&AtmosphericSky3d> for AtmosphereParams {
    fn from(sky: &AtmosphericSky3d) -> Self {
        let clear = AtmosphericSky3d::CLEAR;
        let scalar = |value, default, max| finite(value, default).clamp(0.0, max);
        let vector = |value: Vec3, default: Vec3, max| {
            let a = value.to_array();
            let b = default.to_array();
            Vec3::from_array(std::array::from_fn(|i| scalar(a[i], b[i], max)))
        };
        let radius = |value, default| finite(value, default).clamp(0.0001, 0.25);
        let sidereal = wrapped(
            f64::from(finite(sky.sidereal_angle_rad, clear.sidereal_angle_rad)),
            TAU,
        );
        let latitude = finite(sky.observer_latitude_rad, clear.observer_latitude_rad)
            .clamp(-FRAC_PI_2, FRAC_PI_2);
        let (sin_sidereal, cos_sidereal) = sidereal.sin_cos();
        let (sin_latitude, cos_latitude) = latitude.sin_cos();
        let cirrus_phase =
            |offset| (f64::from(finite(offset, 0.0)) / CIRRUS_TILE_METRES).rem_euclid(1.0) as f32;
        Self {
            sun: unit(sky.sun_direction, clear.sun_direction)
                .extend(radius(sky.sun_angular_radius, clear.sun_angular_radius))
                .to_array(),
            sun_light: vector(rgb_vec(sky.sun_color), rgb_vec(clear.sun_color), 16.0)
                .extend(scalar(sky.sun_intensity, clear.sun_intensity, 512.0))
                .to_array(),
            moon: unit(sky.moon_direction, clear.moon_direction)
                .extend(radius(sky.moon_angular_radius, clear.moon_angular_radius))
                .to_array(),
            moon_light: vector(rgb_vec(sky.moon_color), rgb_vec(clear.moon_color), 16.0)
                .extend(scalar(sky.moon_intensity, clear.moon_intensity, 512.0))
                .to_array(),
            rayleigh_mie: vector(sky.rayleigh_scattering, clear.rayleigh_scattering, 4.0)
                .extend(scalar(sky.mie_scattering, clear.mie_scattering, 4.0))
                .to_array(),
            ozone_anisotropy: vector(sky.ozone_absorption, clear.ozone_absorption, 4.0)
                .extend(finite(sky.mie_anisotropy, clear.mie_anisotropy).clamp(-0.95, 0.95))
                .to_array(),
            ground_turbidity: vector(
                rgb_vec(sky.ground_albedo),
                rgb_vec(clear.ground_albedo),
                1.0,
            )
            .extend(scalar(sky.turbidity, clear.turbidity, 16.0))
            .to_array(),
            appearance: [
                scalar(sky.moon_phase, clear.moon_phase, 1.0),
                scalar(sky.horizon_haze, clear.horizon_haze, 4.0),
                scalar(sky.star_intensity, clear.star_intensity, 8.0),
                finite(sky.exposure, clear.exposure).clamp(-16.0, 16.0),
            ],
            celestial_frame: [cos_sidereal, sin_sidereal, cos_latitude, sin_latitude],
            sky_layers: [
                scalar(sky.milky_way_intensity, clear.milky_way_intensity, 8.0),
                scalar(sky.cirrus_coverage, clear.cirrus_coverage, 1.0),
                cirrus_phase(sky.cirrus_wind_offset.x),
                cirrus_phase(sky.cirrus_wind_offset.y),
            ],
        }
    }
}

impl AtmosphereParams {
    fn day_night_sample(self, environment_intensity: f32) -> DayNightSample {
        let sun = Vec3::from_slice(&self.sun);
        let moon = Vec3::from_slice(&self.moon);
        let moon_phase = self.appearance[0];
        let (horizon, zenith) = self.sample_horizon_zenith();
        let horizon = scale_atmosphere_radiance(horizon, environment_intensity);
        let zenith = scale_atmosphere_radiance(zenith, environment_intensity);
        let ambient = zenith.lerp(horizon, 0.2);
        let peak = ambient.max_element();
        let extinction = Scattering::new(self);
        let sunlight = extinction.transmittance(air_mass(sun.y));
        let moonlight = extinction.transmittance(air_mass(moon.y));
        DayNightSample {
            sun_direction: sun,
            moon_direction: moon,
            moon_phase,
            sun_elevation_rad: sun.y.clamp(-1.0, 1.0).asin(),
            sun_color: rgb(Vec3::from_slice(&self.sun_light) * sunlight),
            sun_intensity: self.sun_light[3] * smoothstep(-0.008, 0.035, sun.y),
            moon_color: rgb(Vec3::from_slice(&self.moon_light) * moonlight),
            moon_intensity: self.moon_light[3]
                * moon_illuminated(moon_phase)
                * smoothstep(-0.008, 0.05, moon.y),
            ambient_color: rgb(ambient / peak.max(1e-6)),
            ambient_intensity: peak * 0.35,
            horizon_fog_color: rgb(horizon),
            // Same twilight multiplier as atmosphere_night in WESL.
            star_visibility: 1.0 - smoothstep(-0.23, -0.035, sun.y),
        }
    }

    pub(crate) fn sample_horizon_zenith(self) -> (Vec3, Vec3) {
        (self.sample_horizon(), self.sample_diffuse(Vec3::Y))
    }

    fn sample_horizon(self) -> Vec3 {
        let direction = Vec3::new(self.sun[0], 0.0, self.sun[2]).normalize_or(Vec3::X);
        self.sample_diffuse(direction)
    }

    // Keep this broad-sky evaluation in step with `atmosphere_diffuse` in the WESL module.
    fn sample_diffuse(self, ray: Vec3) -> Vec3 {
        let scatter = Scattering::new(self);
        let column = air_mass(ray.y);
        let tau = scatter.depth(column);
        let integral = Vec3::from_array(tau.to_array().map(|depth| {
            if depth > 0.001 {
                (1.0 - (-depth).exp()) / depth
            } else {
                1.0 - 0.5 * depth
            }
        }));
        let rayleigh = scatter.rayleigh * column.x;
        let mie = scatter.mie * column.y;
        let g = self.ozone_anisotropy[3];
        let from_body = |body: [f32; 4], light: [f32; 4], visibility: f32| {
            let cosine = ray.dot(Vec3::from_slice(&body)).clamp(-1.0, 1.0);
            let phase_r = 3.0 * (1.0 + cosine * cosine) / (16.0 * PI);
            let distance = (1.0 + g * g - 2.0 * g * cosine).max(0.0025);
            let phase_m = 3.0 * (1.0 - g * g) * (1.0 + cosine * cosine)
                / (8.0 * PI * (2.0 + g * g) * distance * distance.sqrt());
            let illumination =
                scatter.transmittance(air_mass(body[1]) * Vec3::new(0.55, 0.30, 0.70));
            (rayleigh * phase_r + Vec3::splat(mie * phase_m))
                * illumination
                * Vec3::from_slice(&light)
                * (light[3] * visibility)
        };
        let sun = from_body(
            self.sun,
            self.sun_light,
            smoothstep(-0.22, 0.0, self.sun[1]),
        );
        let moon = from_body(
            self.moon,
            self.moon_light,
            moon_illuminated(self.appearance[0]) * smoothstep(-0.055, 0.025, self.moon[1]),
        );
        let radiance = (sun + moon) * integral + Vec3::new(0.00009, 0.00016, 0.00035);
        (radiance * self.appearance[3].exp2()).min(Vec3::splat(MAX_RADIANCE))
    }
}

struct Scattering {
    rayleigh: Vec3,
    mie: f32,
    ozone: Vec3,
}

impl Scattering {
    fn new(params: AtmosphereParams) -> Self {
        Self {
            rayleigh: Vec3::from_slice(&params.rayleigh_mie),
            mie: params.rayleigh_mie[3] * params.ground_turbidity[3] * (1.0 + params.appearance[1]),
            ozone: Vec3::from_slice(&params.ozone_anisotropy),
        }
    }

    fn depth(&self, column: Vec3) -> Vec3 {
        self.rayleigh * column.x + Vec3::splat(self.mie * column.y) + self.ozone * column.z
    }

    fn transmittance(&self, column: Vec3) -> Vec3 {
        Vec3::from_array(self.depth(column).to_array().map(|value| (-value).exp()))
    }
}

// Effective spherical air columns for the molecular, aerosol, and ozone layers.
fn air_mass(up: f32) -> Vec3 {
    let y = up.clamp(0.0, 1.0);
    Vec3::from_array(
        [0.006_f32, 0.0015, 0.02]
            .map(|curvature| ((1.0 + curvature).sqrt() + 1.0) / ((y * y + curvature).sqrt() + y)),
    )
}

fn moon_illuminated(phase: f32) -> f32 {
    0.5 * (1.0 - (TAU * phase).cos())
}

fn rgb(color: Vec3) -> Color {
    Color::rgb(color.x, color.y, color.z)
}

fn rgb_vec(color: Color) -> Vec3 {
    Vec3::new(color.r, color.g, color.b)
}

fn smoothstep(lo: f32, hi: f32, value: f32) -> f32 {
    let t = ((value - lo) / (hi - lo)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn finite(value: f32, fallback: f32) -> f32 {
    if value.is_finite() { value } else { fallback }
}

fn wrapped(value: f64, period: f32) -> f32 {
    wrap_rounded(value.rem_euclid(f64::from(period)), period)
}

fn wrap_rounded(value: f64, period: f32) -> f32 {
    let value = value as f32;
    if value < period { value } else { 0.0 }
}

pub(crate) fn environment_intensity(settings: EnvironmentSettings3d) -> f32 {
    finite(settings.intensity, 1.0).max(0.0)
}

pub(crate) fn scale_atmosphere_radiance(radiance: Vec3, intensity: f32) -> Vec3 {
    (radiance * intensity.min(MAX_RADIANCE)).min(Vec3::splat(MAX_RADIANCE))
}

fn unit(direction: Vec3, fallback: Vec3) -> Vec3 {
    direction
        .as_dvec3()
        .try_normalize()
        .map_or(fallback, |direction| direction.as_vec3())
}

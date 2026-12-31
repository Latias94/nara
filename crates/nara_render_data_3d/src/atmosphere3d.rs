//! Shared atmospheric settings and CPU evaluation.
use nara_render_data::RenderLayers;

use crate::{EnvironmentSettings3d, VolumetricClouds3d};
use bytemuck::{Pod, Zeroable};
use nara_asset::{AssetSlot, image::ImageAsset};
use nara_core::{Color, LinearRgb, Vec2, Vec3};
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, Schema};
use nara_scene::{components::DirectionalLight, spatial::Transform};
use std::f32::consts::{FRAC_PI_2, PI, TAU};
const YEAR_DAYS: f32 = 365.2422;
const SOLSTICE_DAY: f32 = 172.0;
const LUNAR_MONTH_DAYS: f32 = 29.53059;
// The GPU evaluates the cirrus pattern in this periodic world-space domain.
const CIRRUS_TILE_METRES: f64 = 262_144.0;
pub const DEFAULT_IBL_SUN_ANGLE: f32 = 0.025;
pub const MAX_RADIANCE: f32 = nara_core::MAX_HALF_FLOAT;

/// Marks a directional light driven by the sun's world-space illumination.
#[derive(Clone, Copy, Debug, Default, Component)]
#[require(DirectionalLight)]
pub struct DayNightSunLight;

/// Marks a directional light driven by the moon's world-space illumination.
#[derive(Clone, Copy, Debug, Default, Component)]
#[require(DirectionalLight)]
pub struct DayNightMoonLight;

/// World-space weather tile. Import the image as linear RGBA data.
/// R controls coverage, G controls cloud type/height, B controls moisture, and A darkens rain.
/// The resident, visible map with the lowest entity index is used.
#[derive(Clone, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.CloudWeatherMap3d",
    version = 1,
    group = "World",
    default,
    authoring_initial,
    validate = Self::validate
)]
pub struct CloudWeatherMap3d {
    pub image: Option<AssetSlot<ImageAsset>>,
    /// Repeat period along world X and Z, in meters.
    pub world_extent: Vec2,
    /// World XZ position of the tile's UV origin, in meters.
    pub world_origin: Vec2,
    #[schema(range(min_inclusive = 0.0, max_inclusive = 1.0))]
    pub blend: f32,
}

impl Default for CloudWeatherMap3d {
    fn default() -> Self {
        Self {
            image: None,
            world_extent: Vec2::splat(8_000.0),
            world_origin: Vec2::ZERO,
            blend: 1.0,
        }
    }
}

impl CloudWeatherMap3d {
    fn validate(&self) -> Result<(), ComponentCodecError> {
        crate::validation::require(
            "world_origin",
            self.world_origin.is_finite(),
            "a finite origin",
        )?;
        if !self.world_extent.is_finite() || self.world_extent.min_element() < 0.01 {
            return Err(ComponentCodecError::invalid_field(
                "world_extent",
                "finite periods of at least 0.01 m",
            ));
        }
        Ok(())
    }
}

/// An upright cloud sculpted around the transform's world translation.
/// Radii are world-space half-extents in meters. The transform positions the cloud.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.HeroCloudVolume3d",
    version = 1,
    group = "World",
    default,
    authoring_initial,
    validate = Self::validate
)]
#[require(Transform)]
pub struct HeroCloudVolume3d {
    pub enabled: bool,
    pub radii: Vec3,
    #[schema(range(min_inclusive = 0.0, max_inclusive = 4.0))]
    pub density: f32,
    #[schema(range(min_inclusive = 0.0, max_inclusive = 1.0))]
    pub billow_strength: f32,
    #[schema(range(min_inclusive = 0.0, max_inclusive = 1.0))]
    pub anvil_flatten: f32,
    #[schema(range(min_inclusive = 0.0, max_inclusive = 2.0))]
    pub silver_lining_boost: f32,
    pub render_layers: RenderLayers,
}

impl Default for HeroCloudVolume3d {
    fn default() -> Self {
        Self {
            enabled: true,
            radii: Vec3::new(650.0, 900.0, 550.0),
            density: 1.2,
            billow_strength: 0.8,
            anvil_flatten: 0.45,
            silver_lining_boost: 1.0,
            render_layers: RenderLayers::DEFAULT,
        }
    }
}

/// Broad directional radiance from an art-directed cloud in the environment bake.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CloudIblLobe3d {
    /// Unit world direction XYZ and angular radius in radians.
    pub direction_angular_radius: [f32; 4],
    /// Linear RGB radiance weights and blend weight in A.
    pub radiance_weight: [f32; 4],
}

/// Low-frequency cloud lighting supplied to the atmospheric environment bake.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CloudIblSummary3d {
    pub coverage: f32,
    /// Cloud deck midpoint above sea level as a fraction of 12 km.
    pub altitude_ratio: f32,
    pub sunlit_tint: LinearRgb,
    pub shadow_tint: LinearRgb,
    pub intensity: f32,
    pub hero_lobes: [CloudIblLobe3d; 4],
}

impl Default for CloudIblSummary3d {
    fn default() -> Self {
        Self::CLEAR
    }
}

impl CloudIblSummary3d {
    pub const CLEAR: Self = Self {
        coverage: 0.0,
        altitude_ratio: 0.0,
        sunlit_tint: LinearRgb::WHITE,
        shadow_tint: LinearRgb::new(0.40, 0.49, 0.64),
        intensity: 1.0,
        hero_lobes: [CloudIblLobe3d {
            direction_angular_radius: [0.0; 4],
            radiance_weight: [0.0; 4],
        }; 4],
    };

    /// Reuses the authored cloud deck's coverage, height, density and ambient tint.
    pub fn from_clouds(clouds: VolumetricClouds3d) -> Self {
        let clouds = clouds.sanitized();
        Self {
            coverage: if clouds.enabled {
                clouds.coverage * (1.0 - (-180.0 * clouds.density).exp())
            } else {
                0.0
            },
            altitude_ratio: ((clouds.base_altitude + 0.5 * clouds.layer_thickness) / 12_000.0)
                .clamp(0.0, 1.0),
            shadow_tint: LinearRgb::from(clouds.ambient_tint) * 0.55,
            ..Self::CLEAR
        }
    }
}

impl HeroCloudVolume3d {
    fn validate(&self) -> Result<(), ComponentCodecError> {
        if !self.radii.is_finite() || self.radii.min_element() <= 0.0 {
            return Err(ComponentCodecError::invalid_field(
                "radii",
                "finite positive radii",
            ));
        }
        Ok(())
    }

    /// Projects this volume into a soft IBL lobe from a representative observer position.
    pub fn ibl_lobe(self, observer_to_center: Vec3) -> CloudIblLobe3d {
        let Some(direction) = observer_to_center.try_normalize() else {
            return CloudIblLobe3d::default();
        };
        if !self.enabled || !self.radii.is_finite() || self.radii.min_element() <= 0.0 {
            return CloudIblLobe3d::default();
        }
        let radius = self.radii.max_element().atan2(observer_to_center.length());
        let boost = 1.0 + 0.25 * finite(self.silver_lining_boost, 0.0).clamp(0.0, 2.0);
        CloudIblLobe3d {
            direction_angular_radius: direction.extend(radius).to_array(),
            radiance_weight: [
                boost,
                boost,
                boost,
                finite(self.density, 0.0).clamp(0.0, 1.0),
            ],
        }
    }
}

/// Scene-linear, sea-level atmosphere. Attach it to a camera for a per-view sky or pair it with
/// [`DayNightCycle3d`] on a standalone scene entity to supply a shared sky.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.AtmosphericSky3d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
pub struct AtmosphericSky3d {
    /// World-space direction toward the sun, opposite to the local `-Z` emission axis of a
    /// [`DirectionalLight`].
    pub sun_direction: Vec3,
    /// Solar illuminance scale above the atmosphere.
    pub sun_intensity: f32,
    pub sun_color: Color,
    pub sun_angular_radius: f32,
    /// World-space direction toward the moon.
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
    /// Runtime cloud contribution to baked environment lighting.
    #[schema(skip)]
    pub cloud_ibl: CloudIblSummary3d,
}

impl Default for AtmosphericSky3d {
    fn default() -> Self {
        Self::NOON
    }
}

impl AtmosphericSky3d {
    pub const CLEAR: Self = Self {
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
        cloud_ibl: CloudIblSummary3d::CLEAR,
    };

    /// A clear summer sky at solar noon.
    ///
    /// Stored as exact `f32` literals rather than runtime libm transcendentals so
    /// `AtmosphericSky3d::type_schema().postcard_schema_hash()` stays bit-identical across
    /// optimization levels (e.g. `sinf`/`cosf` vs `___sincosf_stret`) and target platforms.
    pub const NOON: Self = Self {
        sun_direction: Vec3::new(0.0, 0.9797154, 0.200394),
        moon_direction: Vec3::new(0.056416504, -0.978155, -0.20007484),
        moon_phase: 0.49101627,
        sidereal_angle_rad: FRAC_PI_2,
        observer_latitude_rad: 35.0_f32.to_radians(),
        ..Self::CLEAR
    };

    /// A clear summer sky at solar noon.
    pub const fn noon() -> Self {
        Self::NOON
    }

    /// A clear equinox sky with the sun just above the western horizon.
    pub fn sunset() -> Self {
        Self::at_time(17.92, SOLSTICE_DAY - YEAR_DAYS * 0.25)
    }

    /// A dark summer sky with a nearly full moon.
    pub fn midnight() -> Self {
        Self::at_time(0.0, SOLSTICE_DAY)
    }

    /// Creates the default sky with its sun direction along the light's local `+Z` axis.
    /// Pass a world-space pose for a parented directional light.
    #[must_use]
    pub fn from_directional_light_transform(transform: &Transform) -> Self {
        Self {
            sun_direction: transform.back(),
            ..Self::default()
        }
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

/// Solar and lunar controller for a camera or a standalone scene entity.
/// A camera cycle updates its sky and fog. The first visible standalone cycle by entity index
/// supplies the shared sky and drives scene lighting. In its absence the first enabled, visible
/// camera cycle drives scene lighting. Celestial directions point toward each body.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.DayNightCycle3d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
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
#[derive(Clone, Copy, Debug, Component, Default, PartialEq)]
pub struct DayNightClock {
    hours: f64,
    published_hours: f32,
}

#[cfg(feature = "runtime")]
impl nara_app::FixedCheckpoint for DayNightClock {
    const KEY: &'static str = "nara.DayNightClock";
    fn encode(&self, _: &nara_ecs::World, _: nara_ecs::Entity, out: &mut nara_app::FixedBytes<'_>) {
        out.f64(self.hours);
        out.f32(self.published_hours);
    }
    fn same_fixed_state(&self, saved: &Self) -> bool {
        (self.hours + 0.0).to_bits() == (saved.hours + 0.0).to_bits()
            && (self.published_hours + 0.0).to_bits() == (saved.published_hours + 0.0).to_bits()
    }
    fn capture_related(
        world: &nara_ecs::World,
        owners: &[nara_ecs::Entity],
    ) -> nara_app::FixedRestore {
        let saved: Vec<(nara_ecs::Entity, f32)> = owners
            .iter()
            .filter_map(|&entity| {
                let hours = world
                    .get::<DayNightCycle3d>(entity)
                    .map(|cycle| cycle.time_of_day_hours)
                    .or_else(|| world.get::<Self>(entity).map(|clock| clock.published_hours))?;
                Some((entity, hours))
            })
            .collect();
        Box::new(move |world| {
            for &(entity, hours) in &saved {
                if let Some(mut cycle) = world.get_mut::<DayNightCycle3d>(entity) {
                    cycle.time_of_day_hours = hours;
                }
            }
        })
    }
}

impl DayNightClock {
    /// Advances the high-precision internal clock and returns `(next_clock, published_hours)`.
    #[must_use]
    pub fn step(&self, cycle: &DayNightCycle3d, delta_seconds: f64, is_added: bool) -> (Self, f32) {
        let mut hours = if !is_added
            && self.hours.is_finite()
            && cycle.time_of_day_hours == self.published_hours
        {
            self.hours
        } else {
            f64::from(finite(
                cycle.time_of_day_hours,
                DayNightCycle3d::default().time_of_day_hours,
            ))
        };
        if !cycle.paused
            && delta_seconds.is_finite()
            && cycle.day_length_seconds.is_finite()
            && cycle.day_length_seconds > 0.0
        {
            let next = hours + delta_seconds * 24.0 / f64::from(cycle.day_length_seconds);
            if next.is_finite() {
                hours = next;
            }
        }
        let hours = hours.rem_euclid(24.0);
        let published_hours = wrap_rounded(hours, 24.0);
        (
            Self {
                hours,
                published_hours,
            },
            published_hours,
        )
    }
}

/// Matches `AtmosphereParams` in `pbr/atmosphere.wesl`.
#[repr(C, align(16))]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct AtmosphereParams {
    pub sun: [f32; 4],
    sun_light: [f32; 4],
    pub moon: [f32; 4],
    moon_light: [f32; 4],
    rayleigh_mie: [f32; 4],
    ozone_anisotropy: [f32; 4],
    ground_turbidity: [f32; 4],
    pub appearance: [f32; 4],
    pub celestial_frame: [f32; 4],
    pub sky_layers: [f32; 4],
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

const _: () = assert!(size_of::<AtmosphereParams>() == 160);

impl AtmosphereParams {
    pub fn day_night_sample(self, environment_intensity: f32) -> DayNightSample {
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

    pub fn sample_horizon_zenith(self) -> (Vec3, Vec3) {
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
        scale_atmosphere_radiance(radiance, self.appearance[3].exp2())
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

use crate::sanitize::finite_or as finite;

fn wrapped(value: f64, period: f32) -> f32 {
    wrap_rounded(value.rem_euclid(f64::from(period)), period)
}

fn wrap_rounded(value: f64, period: f32) -> f32 {
    let value = value as f32;
    if value < period { value } else { 0.0 }
}

pub fn environment_intensity(settings: EnvironmentSettings3d) -> f32 {
    finite(settings.intensity, 1.0).max(0.0)
}

pub fn scale_atmosphere_radiance(radiance: Vec3, intensity: f32) -> Vec3 {
    (crate::sanitize::finite_rgb(radiance)
        * crate::sanitize::clamp_finite(intensity, 0.0, MAX_RADIANCE))
    .min(Vec3::splat(MAX_RADIANCE))
}

pub fn unit(direction: Vec3, fallback: Vec3) -> Vec3 {
    direction
        .as_dvec3()
        .try_normalize()
        .map_or(fallback, |direction| direction.as_vec3())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_reflect::Schema;

    #[test]
    fn default_noon_sky_is_const_exact_and_matches_orbital_evaluation() {
        let noon = AtmosphericSky3d::default();
        assert_eq!(noon, AtmosphericSky3d::NOON);
        assert_eq!(noon, AtmosphericSky3d::noon());
        assert_eq!(
            noon.sun_direction.x.to_bits(),
            0,
            "sun_direction.x must be +0.0, not -0.0"
        );
        assert!((noon.sun_direction.length() - 1.0).abs() < 1e-6);
        assert!((noon.moon_direction.length() - 1.0).abs() < 1e-6);

        let evaluated = AtmosphericSky3d::at_time(12.0, SOLSTICE_DAY);
        assert!(
            noon.sun_direction
                .abs_diff_eq(evaluated.sun_direction, 1e-5),
            "sun_direction mismatch: {:?} vs {:?}",
            noon.sun_direction,
            evaluated.sun_direction
        );
        assert!(
            noon.moon_direction
                .abs_diff_eq(evaluated.moon_direction, 1e-5),
            "moon_direction mismatch: {:?} vs {:?}",
            noon.moon_direction,
            evaluated.moon_direction
        );
        assert!((noon.moon_phase - evaluated.moon_phase).abs() < 1e-6);
        assert!((noon.sidereal_angle_rad - evaluated.sidereal_angle_rad).abs() < 1e-6);
        assert!((noon.observer_latitude_rad - evaluated.observer_latitude_rad).abs() < 1e-6);

        // Pin the schema hash so debug/release optimization levels and target libm
        // implementations can never silently diverge cooked scene / save hashes.
        let hash = AtmosphericSky3d::type_schema()
            .unwrap()
            .postcard_schema_hash()
            .to_string();
        assert_eq!(
            hash, "d5480b9f6e6a7464471dfe57171889541cc5040083861481e9888d89c0e529da",
            "AtmosphericSky3d postcard_schema_hash must stay bit-exact across builds and targets"
        );
    }

    #[cfg(feature = "runtime")]
    #[test]
    fn day_night_clock_checkpoint_restores_cycle_hours_atomically() {
        use nara_app::App;

        let mut app = App::new();
        app.register_fixed_checkpoint::<DayNightClock>().unwrap();
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((
                DayNightCycle3d {
                    time_of_day_hours: 6.0,
                    day_length_seconds: 24.0,
                    ..Default::default()
                },
                DayNightClock::default(),
            ))
            .id();
        let step = |world: &mut nara_ecs::World, dt: f64, added: bool| {
            let cycle = *world.get::<DayNightCycle3d>(entity).unwrap();
            let clock = *world.get::<DayNightClock>(entity).unwrap();
            let (next, published) = clock.step(&cycle, dt, added);
            *world.get_mut::<DayNightClock>(entity).unwrap() = next;
            world
                .get_mut::<DayNightCycle3d>(entity)
                .unwrap()
                .time_of_day_hours = published;
            published
        };
        let t1 = step(app.world_mut().unwrap(), 1.0, true);
        let checkpoint = app.capture_fixed_timeline().unwrap();
        let t2 = step(app.world_mut().unwrap(), 3.0, false);
        assert_ne!(t1, t2);
        app.restore_fixed_timeline(&checkpoint).unwrap();
        assert_eq!(
            app.world()
                .get::<DayNightCycle3d>(entity)
                .unwrap()
                .time_of_day_hours,
            t1
        );
        let replayed = step(app.world_mut().unwrap(), 3.0, false);
        assert_eq!(replayed, t2);
    }
}

#[test]
fn invalid_delta_does_not_poison_the_next_day() {
    let cycle = DayNightCycle3d {
        paused: false,
        time_of_day_hours: 6.0,
        day_length_seconds: 24.0,
        ..Default::default()
    };
    for delta in [f64::NAN, f64::INFINITY, f64::MAX] {
        let (clock, hour) = DayNightClock::default().step(&cycle, delta, true);
        assert_eq!(hour, 6.0);
        assert_eq!(clock.step(&cycle, 1.0, false).1, 7.0);
    }
    assert_eq!(scale_atmosphere_radiance(Vec3::ONE, f32::NAN), Vec3::ZERO);
    assert_eq!(
        scale_atmosphere_radiance(Vec3::new(f32::NAN, -1.0, 2.0), 2.0),
        Vec3::Z * 4.0
    );
}

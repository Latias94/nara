use bytemuck::{Pod, Zeroable};

use nara_scene::{EnvironmentFrame3d, WindPhase3d, WorldWind3d};

/// Common uniform block for 2D and 3D shaders. It can be embedded in a view uniform to
/// share a binding with the view data on devices with limited binding budgets.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct GlobalShaderParams {
    /// Direction in world XZ, speed, and gust strength.
    pub wind: [f32; 4],
    /// Integrated gust phase in turns, noise tile size, virtual seconds, and turbulence.
    pub wind_motion: [f32; 4],
    /// Periodic UV at the view origin, reciprocal noise tile size, and current gust strength.
    pub wind_tile: [f32; 4],
    pub climate_weights: [f32; 4],
    /// Cyclic phase, temperature in Celsius, moisture, and precipitation.
    pub environment_scalars: [f32; 4],
    /// Snow, wetness, litter, and frost.
    pub surface_targets: [f32; 4],
}

impl GlobalShaderParams {
    /// Packs a constant-wind sample. Use [`Self::from_environment`] when wind rates vary.
    #[must_use]
    pub fn new(wind: WorldWind3d, seconds: f32, origin: [f64; 3]) -> Self {
        Self::from_environment(
            &EnvironmentFrame3d {
                wind,
                wind_phase: WindPhase3d::at_time(&wind, f64::from(seconds)),
                ..EnvironmentFrame3d::default()
            },
            origin,
        )
    }

    #[must_use]
    pub fn from_environment(environment: &EnvironmentFrame3d, [x, _, z]: [f64; 3]) -> Self {
        let environment = environment.sanitized();
        let wind = environment.wind;
        let phase = environment.wind_phase;
        let uv = phase.tile_uv([x, z].into(), wind.noise_scale);
        let seconds = phase
            .virtual_seconds()
            .clamp(f64::from(f32::MIN), f64::from(f32::MAX)) as f32;
        let targets = environment.surface_targets;
        Self {
            wind: [
                wind.direction.x,
                wind.direction.y,
                wind.speed,
                wind.gust_strength,
            ],
            wind_motion: [
                phase.gust_phase() as f32,
                wind.noise_scale,
                seconds,
                wind.turbulence,
            ],
            wind_tile: [
                uv.x,
                uv.y,
                wind.noise_scale.recip(),
                wind.gust_strength * phase.gust_cosine(),
            ],
            climate_weights: environment.climate_weights,
            environment_scalars: [
                environment.cyclic_phase,
                environment.temperature_c,
                environment.moisture,
                environment.precipitation,
            ],
            surface_targets: [targets.snow, targets.wetness, targets.litter, targets.frost],
        }
    }
}

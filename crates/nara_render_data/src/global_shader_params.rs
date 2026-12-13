use bytemuck::{Pod, Zeroable};

use nara_scene::WorldWind3d;

/// Common uniform block for 2D and 3D shaders. It can be embedded in a view uniform to
/// share a binding with the view data on devices with limited binding budgets.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct GlobalShaderParams {
    /// Direction in world XZ, speed, and gust strength.
    pub wind: [f32; 4],
    /// Gust frequency, noise tile size, virtual seconds, and turbulence.
    pub wind_motion: [f32; 4],
    /// Periodic UV at the view origin, reciprocal noise tile size, and current gust strength.
    pub wind_tile: [f32; 4],
}

impl GlobalShaderParams {
    pub fn new(wind: WorldWind3d, seconds: f32, [x, _, z]: [f64; 3]) -> Self {
        let wind = wind.sanitized();
        let seconds = if seconds.is_finite() { seconds } else { 0.0 };
        let wide_seconds = f64::from(seconds);
        let advection = wind.direction.as_dvec2() * (f64::from(wind.speed) * wide_seconds);
        let tile = f64::from(wind.noise_scale);
        let phase = (wide_seconds * f64::from(wind.gust_frequency)).rem_euclid(1.0) as f32
            * std::f32::consts::TAU;
        Self {
            wind: [
                wind.direction.x,
                wind.direction.y,
                wind.speed,
                wind.gust_strength,
            ],
            wind_motion: [
                wind.gust_frequency,
                wind.noise_scale,
                seconds,
                wind.turbulence,
            ],
            wind_tile: [
                ((x - advection.x) / tile).rem_euclid(1.0) as f32,
                ((z - advection.y) / tile).rem_euclid(1.0) as f32,
                wind.noise_scale.recip(),
                wind.gust_strength * phase.cos(),
            ],
        }
    }
}

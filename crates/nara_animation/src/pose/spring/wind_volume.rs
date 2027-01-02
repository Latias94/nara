use nara_core::{Vec2, Vec3};
use nara_ecs::Component;
use nara_scene::WorldWind3d;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LocalWindKind {
    DirectionalGust {
        direction: Vec3,
        strength: f32,
    },
    /// Positive swirl follows the right-hand rule around +Y.
    UpdraftVortex {
        updraft_speed: f32,
        swirl_speed: f32,
    },
    RadialBurst {
        strength: f32,
    },
}

/// A sphere in rebased world coordinates. OriginExempt subtrees have their own domain.
/// With max_height, the field instead extends
/// from position.y up to position.y + height with independent radial and vertical fades.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
pub struct LocalWindVolume3d {
    pub kind: LocalWindKind,
    pub position: Vec3,
    pub radius: f32,
    pub max_height: Option<f32>,
    /// Hertz. Zero produces a steady field.
    pub turbulence_frequency: f32,
    pub enabled: bool,
}

impl LocalWindVolume3d {
    #[must_use]
    pub fn new(kind: LocalWindKind, position: Vec3, radius: f32) -> Self {
        Self {
            kind,
            position,
            radius,
            max_height: None,
            turbulence_frequency: 0.0,
            enabled: true,
        }
    }

    fn sample(&self, pos: [f64; 3], time: f64) -> Vec3 {
        if !self.enabled
            || !self.radius.is_finite()
            || self.radius <= 0.0
            || !self.position.is_finite()
            || !self.turbulence_frequency.is_finite()
            || self.turbulence_frequency < 0.0
        {
            return Vec3::ZERO;
        }
        // Subtract before narrowing to preserve small offsets after origin rebasing.
        let offset = Vec3::from_array(std::array::from_fn(|i| {
            (pos[i] - f64::from(self.position[i])) as f32
        }));
        if !offset.is_finite() {
            return Vec3::ZERO;
        }
        let horizontal = Vec3::new(offset.x, 0.0, offset.z);
        let fade = |x: f32| (1.0 - x).powi(2) * (1.0 + 2.0 * x);
        let (distance, vertical) = match self.max_height {
            Some(h) if h.is_finite() && h > 0.0 && (0.0..h).contains(&offset.y) => {
                (horizontal.length(), fade(offset.y / h))
            }
            Some(_) => return Vec3::ZERO,
            None => (offset.length(), 1.0),
        };
        if distance >= self.radius {
            return Vec3::ZERO;
        }
        let velocity = match self.kind {
            LocalWindKind::DirectionalGust {
                direction,
                strength,
            } => direction.normalize_or_zero() * strength,
            LocalWindKind::RadialBurst { strength } => offset.normalize_or_zero() * strength,
            LocalWindKind::UpdraftVortex {
                updraft_speed,
                swirl_speed,
            } => {
                // A solid-body core avoids a discontinuity in tangential velocity on axis.
                let tangent =
                    Vec3::Y.cross(horizontal) / horizontal.length().max(self.radius * 0.25);
                Vec3::Y * updraft_speed + tangent * swirl_speed
            }
        };
        if !velocity.is_finite() {
            return Vec3::ZERO;
        }
        let t = distance / self.radius;
        let modulation = if self.turbulence_frequency == 0.0 {
            1.0
        } else {
            let cycles = (time * f64::from(self.turbulence_frequency)).rem_euclid(1.0) as f32;
            1.0 + 0.2 * ((cycles - t) * std::f32::consts::TAU).sin()
        };
        velocity.clamp(Vec3::splat(-1e4), Vec3::splat(1e4)) * (fade(t) * vertical * modulation)
    }
}

/// Adds fields in slice order. The standalone sampler assumes a common origin for
/// the global field, local volumes and sample point.
#[must_use]
pub fn sample_combined_wind(
    global: Option<&WorldWind3d>,
    volumes: &[LocalWindVolume3d],
    pos: Vec3,
    time: f32,
) -> Vec3 {
    let position = pos.as_dvec3().to_array();
    sample_precise(global, volumes, position, position, f64::from(time))
}

pub(super) fn sample_precise<'a>(
    global: Option<&WorldWind3d>,
    volumes: impl IntoIterator<Item = &'a LocalWindVolume3d>,
    position: [f64; 3],
    absolute_position: [f64; 3],
    time: f64,
) -> Vec3 {
    if !time.is_finite() || !position.into_iter().all(f64::is_finite) {
        return Vec3::ZERO;
    }
    let mut total = global.map_or(Vec3::ZERO, |w| {
        sample_world_wind(*w, absolute_position, time)
    });
    if !total.is_finite() {
        total = Vec3::ZERO;
    }
    for volume in volumes {
        total += volume.sample(position, time);
    }
    total.clamp(Vec3::splat(-1e5), Vec3::splat(1e5))
}

/// Samples Nara's `WorldWind3d` at exact f64 world coordinates with periodic spatial phase
/// wrapping so springs at `1_000_000_000.0` match springs near the origin.
fn sample_world_wind(wind: WorldWind3d, abs_pos: [f64; 3], time: f64) -> Vec3 {
    let dir2 = wind.direction.try_normalize().unwrap_or(Vec2::X);
    let dir = Vec3::new(dir2.x, 0.0, dir2.y);
    let side = Vec3::new(-dir2.y, 0.0, dir2.x);
    let base_speed = wind.speed.max(0.0);

    let scale = f64::from(wind.noise_scale.max(1e-3));
    let phase_x = ((abs_pos[0] / scale).rem_euclid(1.0) * std::f64::consts::TAU) as f32;
    let phase_z = ((abs_pos[2] / scale).rem_euclid(1.0) * std::f64::consts::TAU) as f32;
    let spatial = (phase_x + phase_z * 1.37).sin();

    let gust_freq = f64::from(wind.gust_frequency.max(0.0));
    let gust_phase = ((time * gust_freq).rem_euclid(1.0) * std::f64::consts::TAU) as f32;
    let gust = wind.gust_strength * (0.5 + 0.5 * (gust_phase + spatial).sin());

    let turb = wind.turbulence * (phase_x * 1.7 - phase_z * 2.1 + (time as f32) * 2.3).cos();
    let speed = (base_speed * (1.0 + gust)).max(0.0);
    dir * speed + side * (speed * turb)
}

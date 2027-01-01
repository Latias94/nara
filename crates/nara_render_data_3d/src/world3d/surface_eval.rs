use super::{GRAVITY, OceanSpectrumConfig, Water3d, ocean::ocean_peak};
use crate::sanitize::finite_or as finite;
use nara_core::{Affine3A, Vec2, Vec3};
use nara_scene::WorldWind3d;
use std::f32::consts::{PI, TAU};

const SURFACE_TENSION: f32 = 7.4e-5; // Surface tension divided by seawater density.
/// World-space geometry and material-point velocity of the sampled water surface.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaterSurfaceSample {
    pub height: f32,
    pub normal: Vec3,
    pub velocity: Vec3,
}

const WAVE_SPEEDS: [f64; 3] = [1.0, 1.37, 1.79];

pub fn horizontal(v: Vec3) -> Vec2 {
    Vec2::new(v.x, v.z)
}

pub(super) fn xz_vector(v: Vec2) -> Vec3 {
    Vec3::new(v.x, 0.0, v.y)
}

pub fn wave_speed(water: &Water3d) -> f32 {
    finite(water.wave_speed, 1.0).clamp(-1024.0, 1024.0)
}

pub fn ocean_time(speed: f32, seconds: f64) -> f32 {
    let phase = f64::from(speed) * seconds;
    if phase.is_finite() {
        (phase % 1_000_000.0) as f32
    } else {
        0.0
    }
}

pub struct Gerstner {
    pub phase: [f32; 3],
    speed: f32,
    pub amplitude: f32,
    pub frequency: f32,
}

impl Gerstner {
    pub fn new(water: &Water3d, seconds: f64) -> Self {
        let speed = wave_speed(water);
        let phase = f64::from(speed) * if seconds.is_finite() { seconds } else { 0.0 };
        let phase = if phase.is_finite() { phase } else { 0.0 };
        let max_freq = if water.infinite_ocean {
            1024.0
        } else {
            (1.0e5 / water.size.max_element().max(1.0)).min(1024.0)
        };
        Self {
            phase: WAVE_SPEEDS.map(|octave| {
                let value = phase * octave;
                if value.is_finite() {
                    value.rem_euclid(std::f64::consts::TAU) as f32
                } else {
                    0.0
                }
            }),
            speed,
            amplitude: finite(water.wave_amplitude, 0.1).clamp(0.0, 1024.0),
            frequency: finite(water.wave_frequency, 1.2).clamp(0.0, max_freq),
        }
    }

    pub fn evaluate(&self, xz: Vec2) -> (Vec3, Vec3, Vec3, Vec3) {
        let (offset, dx, dz, velocity) = self.displacement(xz.as_dvec2().to_array());
        (xz_vector(xz) + offset, dx, dz, velocity)
    }

    fn displacement(&self, xz: [f64; 2]) -> (Vec3, Vec3, Vec3, Vec3) {
        let mut position = Vec3::ZERO;
        let (mut dx, mut dz, mut velocity) = (Vec3::X, Vec3::Z, Vec3::ZERO);
        // Mirrors gerstner() in water.wesl. Derivatives are in the undisplaced lattice.
        for (i, direction) in [
            Vec2::new(0.8, 0.6),
            Vec2::new(-0.6, 0.8),
            Vec2::new(0.28, -0.96),
        ]
        .into_iter()
        .enumerate()
        {
            let k = self.frequency * [1.0, 1.91, 3.23][i];
            let a = self.amplitude * [0.55, 0.29, 0.16][i];
            let horizontal = (a * 0.50).min(0.24 / k.max(0.0001));
            let phase =
                f64::from(k) * direction.as_dvec2().dot(xz.into()) - f64::from(self.phase[i]);
            let (sin, cos) = (phase.rem_euclid(std::f64::consts::TAU) as f32).sin_cos();
            position += Vec3::new(
                direction.x * horizontal * cos,
                a * sin,
                direction.y * horizontal * cos,
            );
            let derivative = Vec3::new(
                -direction.x * horizontal * sin,
                a * cos,
                -direction.y * horizontal * sin,
            );
            dx += derivative * (k * direction.x);
            dz += derivative * (k * direction.y);
            velocity -= derivative * (self.speed * WAVE_SPEEDS[i] as f32);
        }
        (position, dx, dz, velocity)
    }
}

#[derive(Clone, Debug)]
struct SwellMode {
    wave_vector: Vec2,
    angle: f32,
    amplitude: f32,
    omega: f32,
    cell: (i32, i32),
}

#[derive(Clone, Debug)]
struct Swell {
    modes: Vec<SwellMode>,
    choppiness: f32,
    patch: f32,
}

impl Swell {
    // Reconstruct the most energetic GPU swell modes analytically. Sample both the lowest
    // frequency lattice around DC and a window around the JONSWAP peak so large patches
    // (e.g. patch_size = 4096) never miss the dominant swell energy.
    fn new(config: OceanSpectrumConfig) -> Self {
        const RADIUS: i32 = 6;
        const MAX_MODES: usize = 64;
        let config = config.sanitized();
        let [patch, _, cutoff, _] = config.bands()[0];
        let spacing = TAU / patch;
        let (peak, alpha) = ocean_peak(config.wind_speed, spacing);
        let mut modes = Vec::new();
        if config.wind_speed > 0.0 && config.amplitude_scale > 0.0 {
            let n = config.resolution as i32;
            let half = n / 2;
            let k_peak = (peak * peak / GRAVITY).min(cutoff * 0.95);
            let peak_cell = (config.wind_direction * (k_peak / spacing)).round();
            let centers = [
                (0i32, 0i32),
                (
                    (peak_cell.x as i32).clamp(-(half - 1), half - 1),
                    (peak_cell.y as i32).clamp(-(half - 1), half - 1),
                ),
            ];
            for (window, (cx, cz)) in centers.into_iter().enumerate() {
                for dz in -RADIUS..=RADIUS {
                    for dx in -RADIUS..=RADIUS {
                        let x = cx + dx;
                        let z = cz + dz;
                        // The first square already covered the overlap with the peak window.
                        if x.abs() >= half
                            || z.abs() >= half
                            || (window == 1 && x.abs() <= RADIUS && z.abs() <= RADIUS)
                        {
                            continue;
                        }
                        let wave_vector = Vec2::new(x as f32, z as f32) * spacing;
                        let k = wave_vector.length();
                        if k == 0.0 || k >= cutoff {
                            continue;
                        }
                        let omega = (GRAVITY * k + SURFACE_TENSION * k.powi(3)).sqrt();
                        let density = swell_density(
                            config.wind_direction.dot(wave_vector / k),
                            k,
                            omega,
                            peak,
                            alpha,
                        );
                        if density <= 0.0 {
                            continue;
                        }
                        let index = (z.rem_euclid(n) * n + x.rem_euclid(n)) as u32;
                        let seed = index ^ ocean_hash(config.seed); // Cascade 0 has no seed offset.
                        let angle = random_open(seed ^ 0x68bc21eb) * TAU;
                        let gaussian = (-2.0 * random_open(seed ^ 0x02e5be93).ln()).sqrt();
                        // Each traveling wave appears twice in the Hermitian IFFT.
                        let amplitude =
                            density.sqrt() * spacing * gaussian * config.amplitude_scale;
                        modes.push(SwellMode {
                            wave_vector,
                            angle,
                            amplitude,
                            omega,
                            cell: (x, z),
                        });
                    }
                }
            }
            modes.sort_unstable_by(|a, b| {
                b.amplitude
                    .abs()
                    .total_cmp(&a.amplitude.abs())
                    .then(a.cell.cmp(&b.cell))
            });
            modes.truncate(MAX_MODES);
        }
        Self {
            modes,
            choppiness: config.choppiness,
            patch,
        }
    }

    fn evaluate(&self, xz: [f64; 2], time: f32, speed: f32) -> (Vec3, Vec3, Vec3, Vec3) {
        let phase_position = xz.map(|v| v.rem_euclid(f64::from(self.patch)));
        let mut displacement = Vec3::ZERO;
        let (mut dx, mut dz, mut velocity) = (Vec3::X, Vec3::Z, Vec3::ZERO);
        for mode in &self.modes {
            let direction = xz_vector(mode.wave_vector.normalize()) * self.choppiness;
            let (sin, cos) = ((mode.wave_vector.as_dvec2().dot(phase_position.into())
                + f64::from(mode.angle)
                - f64::from(mode.omega) * f64::from(time))
            .rem_euclid(std::f64::consts::TAU) as f32)
                .sin_cos();
            displacement += (Vec3::Y * cos - direction * sin) * mode.amplitude;
            let derivative = (-Vec3::Y * sin - direction * cos) * mode.amplitude;
            dx += derivative * mode.wave_vector.x;
            dz += derivative * mode.wave_vector.y;
            velocity -= derivative * (mode.omega * speed);
        }
        (displacement, dx, dz, velocity)
    }
}

fn swell_density(alignment: f32, k: f32, omega: f32, peak: f32, alpha: f32) -> f32 {
    let ratio = omega / peak;
    let sigma = if ratio <= 1.0 { 0.07 } else { 0.09 };
    let peak_shape = (-0.5 * ((ratio - 1.0) / sigma).powi(2)).exp();
    let jonswap = alpha * GRAVITY.powi(2) / omega.powi(5)
        * (-1.25 / ratio.powi(4)).exp()
        * 3.3_f32.powf(peak_shape);
    let beta = if ratio < 0.95 {
        2.61 * ratio.max(0.56).powf(1.3)
    } else if ratio < 1.6 {
        2.28 * ratio.powf(-1.3)
    } else {
        10.0_f32.powf(-0.4 + 0.8393 * ratio.powf(-1.134))
    };
    let theta = alignment.clamp(-1.0, 1.0).acos();
    let spread = beta / (2.0 * (beta * PI).tanh() * (beta * theta).cosh().powi(2));
    let dispersion_derivative = (GRAVITY + 3.0 * SURFACE_TENSION * k * k) / (2.0 * omega);
    jonswap * spread * dispersion_derivative / k
}

fn ocean_hash(value: u32) -> u32 {
    let mut hash = (value ^ (value >> 16)).wrapping_mul(0x7feb352d);
    hash = (hash ^ (hash >> 15)).wrapping_mul(0x846ca68b);
    hash ^ (hash >> 16)
}

fn random_open(value: u32) -> f32 {
    ((ocean_hash(value) >> 9) as f32 + 0.5) / 8_388_608.0
}

impl Water3d {
    /// Samples a water body placed at the origin, with its base plane at Y=0.
    /// For a placed body, use [`Self::sample_transformed_surface`] or
    /// [`Self::sample_transformed_surface_with_wind`]. FFT water reconstructs the dominant swell
    /// modes using the authored seed and wind for deterministic buoyancy.
    pub fn sample_surface(&self, world_xz: Vec2, time_seconds: f32) -> WaterSurfaceSample {
        self.sample_transformed_surface(Affine3A::IDENTITY, world_xz, f64::from(time_seconds))
            .unwrap_or(WaterSurfaceSample {
                height: 0.0,
                normal: Vec3::Y,
                velocity: Vec3::ZERO,
            })
    }

    /// Samples a placed body at horizontal world coordinates using the component's authored wind.
    /// Returns `None` when the surface cannot be projected along world Y, or the solver cannot
    /// find a local solution.
    pub fn sample_transformed_surface(
        &self,
        transform: Affine3A,
        world_xz: Vec2,
        seconds: f64,
    ) -> Option<WaterSurfaceSample> {
        self.evaluate_surface(transform, world_xz, seconds, None)
            .map(|(_, sample)| sample)
    }

    /// Samples a placed body at horizontal world coordinates, applying [`WorldWind3d`] when
    /// `use_world_wind` is enabled so CPU buoyancy matches the rendered ocean spectrum.
    pub fn sample_transformed_surface_with_wind(
        &self,
        transform: Affine3A,
        world_xz: Vec2,
        seconds: f64,
        wind: Option<WorldWind3d>,
    ) -> Option<WaterSurfaceSample> {
        self.evaluate_surface(transform, world_xz, seconds, wind)
            .map(|(_, sample)| sample)
    }

    pub fn evaluate_surface(
        &self,
        transform: Affine3A,
        world_xz: Vec2,
        seconds: f64,
        wind: Option<WorldWind3d>,
    ) -> Option<(Vec2, WaterSurfaceSample)> {
        self.prepare_surface(transform, wind)?
            .evaluate(world_xz, seconds)
    }

    /// Prepare the static spectrum once for all probes sharing this placement and wind.
    pub fn prepare_surface(
        &self,
        transform: Affine3A,
        wind: Option<WorldWind3d>,
    ) -> Option<WaterSurfaceEvaluator> {
        let determinant = transform.matrix3.determinant();
        if !transform.is_finite() || !determinant.is_finite() || determinant.abs() <= 1e-7 {
            return None;
        }
        Some(WaterSurfaceEvaluator {
            water: *self,
            transform,
            swell: self.effective_spectrum(transform, wind).map(Swell::new),
        })
    }
}

/// A reusable water surface. Static modes are independent of probe position and time.
#[derive(Clone, Debug)]
pub struct WaterSurfaceEvaluator {
    water: Water3d,
    transform: Affine3A,
    swell: Option<Swell>,
}

impl WaterSurfaceEvaluator {
    pub fn evaluate(&self, world_xz: Vec2, seconds: f64) -> Option<(Vec2, WaterSurfaceSample)> {
        let transform = self.transform;
        if !world_xz.is_finite() || !seconds.is_finite() {
            return None;
        }
        let x = transform.transform_vector3(Vec3::X);
        let z = transform.transform_vector3(Vec3::Z);
        let y = transform.transform_vector3(Vec3::Y);
        let linear = transform.matrix3.as_dmat3();
        let translation = transform.translation.as_dvec3();
        let solve = |x: Vec3, z: Vec3, rhs: [f64; 2]| {
            let x = horizontal(x).as_dvec2();
            let z = horizontal(z).as_dvec2();
            let det = x.perp_dot(z);
            if !det.is_finite() || det.abs() <= 1e-7 {
                return None;
            }
            let mut result = Vec2::ZERO.as_dvec2();
            result.x = rhs[0] * z.y - rhs[1] * z.x;
            result.y = x.x * rhs[1] - x.y * rhs[0];
            Some(result / det)
        };
        let anchor = solve(
            x,
            z,
            [
                f64::from(world_xz.x) - translation.x,
                f64::from(world_xz.y) - translation.z,
            ],
        )?;
        let base_y = translation.y + linear.x_axis.y * anchor.x + linear.z_axis.y * anchor.y;
        let mut delta = Vec2::ZERO.as_dvec2();
        let gerstner = Gerstner::new(&self.water, seconds);
        let swell = &self.swell;
        let time = ocean_time(gerstner.speed, seconds);
        // Solve for the small correction to the plane hit. Adding the full translation
        // back before measuring the residual would quantize it after a rebase.
        for _ in 0..16 {
            let xz = anchor + delta;
            let (displacement, dx, dz, velocity) = match swell {
                Some(swell) => swell.evaluate(xz.to_array(), time, gerstner.speed),
                None if gerstner.amplitude == 0. => (Vec3::ZERO, Vec3::X, Vec3::Z, Vec3::ZERO),
                None => gerstner.displacement(xz.to_array()),
            };
            let mut local = displacement.as_dvec3();
            local.x += delta.x;
            local.z += delta.y;
            let residual = linear * local;
            let height = (base_y + residual.y) as f32;
            let dx = transform.transform_vector3(dx);
            let dz = transform.transform_vector3(dz);
            if !residual.is_finite() || !height.is_finite() || !xz.as_vec2().is_finite() {
                return None;
            }
            if residual.x.abs().max(residual.z.abs()) <= 1e-5 {
                let normal = dz.cross(dx).normalize_or(Vec3::Y);
                let world_velocity = transform.transform_vector3(velocity);
                if !world_velocity.is_finite() {
                    return None;
                }
                return Some((
                    // The buoyancy query uses this coordinate for its finite footprint check.
                    if self.water.infinite_ocean {
                        Vec2::ZERO
                    } else {
                        xz.as_vec2()
                    },
                    WaterSurfaceSample {
                        height,
                        normal: if normal.dot(y) < 0.0 { -normal } else { normal },
                        velocity: world_velocity,
                    },
                ));
            }
            delta += solve(dx, dz, [-residual.x, -residual.z])?;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::super::WaterWaveModel;
    use super::*;
    #[test]
    fn prepared_swell_is_ordered_and_reusable_across_probes_and_times() {
        let water = Water3d::default()
            .with_wave_model(WaterWaveModel::FftSpectrum(OceanSpectrumConfig::default()));
        let evaluator = water.prepare_surface(Affine3A::IDENTITY, None).unwrap();
        let modes = &evaluator.swell.as_ref().unwrap().modes;
        assert_eq!(modes.len(), 64);
        assert!(
            evaluator
                .evaluate(Vec2::new(302.0 * 0.1 - 2.0, 48.0 * 0.1 - 12.0), 12.5)
                .is_some()
        );
        assert!(
            modes
                .windows(2)
                .all(|pair| pair[0].amplitude > pair[1].amplitude
                    || (pair[0].amplitude == pair[1].amplitude && pair[0].cell < pair[1].cell))
        );
        for i in 0..1000 {
            let xz = Vec2::new(i as f32 * 0.01, 1.0);
            let t = i as f64 * 0.1;
            let result = evaluator.evaluate(xz, t);
            if i % 100 == 0 {
                assert!(result.is_some());
                assert_eq!(
                    result,
                    water.evaluate_surface(Affine3A::IDENTITY, xz, t, None)
                );
            }
        }
    }

    #[test]
    fn rebased_ocean_inverts_fractional_probes_without_losing_wave_detail() {
        for wave_model in [
            WaterWaveModel::Gerstner,
            WaterWaveModel::FftSpectrum(Default::default()),
        ] {
            let water = Water3d {
                infinite_ocean: true,
                wave_model,
                ..Default::default()
            };
            let baseline = water.prepare_surface(Affine3A::IDENTITY, None).unwrap();
            for offset in [8192., 131072., 1048576.] {
                let shifted = water
                    .prepare_surface(Affine3A::from_translation(-Vec3::X * offset), None)
                    .unwrap();
                for i in 0..1000 {
                    // Eighths remain representable even at the largest absolute coordinate.
                    let local = Vec2::new(i as f32 * 0.125, i as f32 * -0.037);
                    let expected = baseline.evaluate(local + Vec2::X * offset, 12.5).unwrap().1;
                    let actual = shifted.evaluate(local, 12.5).unwrap().1;
                    assert!((expected.height - actual.height).abs() < 1e-4);
                    assert!(expected.normal.distance(actual.normal) < 1e-4);
                }
            }
        }
    }
}

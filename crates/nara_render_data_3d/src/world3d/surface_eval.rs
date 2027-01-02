use super::{
    GRAVITY, OceanSpectrumConfig, Water3d,
    ocean::{finite_depth_coth, tma_attenuation},
};
use crate::sanitize::finite_or as finite;
use nara_core::{Affine3A, Vec2, Vec3};
use nara_scene::WorldWind3d;
use std::f32::consts::{PI, TAU};

const SURFACE_TENSION: f32 = 7.4e-5; // Surface tension divided by seawater density.

/// World-space geometry, material-point velocity, and breaking-crest foam of the sampled water surface.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaterSurfaceSample {
    pub height: f32,
    pub normal: Vec3,
    pub velocity: Vec3,
    pub foam: f32,
}

/// Controls which spectral cascades are evaluated by [`WaterSurfaceEvaluator`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WaterSurfaceEvalOptions {
    /// Include FFT cascade 1 (mid-frequency chop) alongside cascade 0 (primary swell).
    pub include_cascade_1: bool,
}

const WAVE_SPEEDS: [f64; 3] = [1.0, 1.37, 1.79];
const CASCADE_SEED_STRIDE: u32 = 0x9e37_79b9;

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

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let span = edge1 - edge0;
    if !span.is_finite() || span.abs() <= 1.0e-12 {
        return if x >= edge1 { 1.0 } else { 0.0 };
    }
    let t = ((x - edge0) / span).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn crest_coverage(jacobian: f32, threshold: f32) -> f32 {
    1.0 - smoothstep(threshold - 0.17, (threshold + 0.28).min(0.995), jacobian)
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
    chop: f32,
    cell: (i32, i32),
}

#[derive(Clone, Debug)]
struct SwellCascade {
    modes: Vec<SwellMode>,
    patch: f32,
}

#[derive(Clone, Debug)]
struct Swell {
    cascades: Vec<SwellCascade>,
    foam_threshold: f32,
    foam_strength: f32,
}

impl Swell {
    // Reconstruct the most energetic GPU swell modes analytically. Cascade 0 samples the DC
    // lattice plus windows around the finite-depth JONSWAP/TMA peak and remote crossing swell;
    // optional cascade 1 samples the energetic inner ring of its disjoint wave-number band with
    // the exact GPU seed.
    fn new(config: OceanSpectrumConfig, options: WaterSurfaceEvalOptions) -> Self {
        let config = config.sanitized();
        let bands = config.bands();
        let (peak, alpha) = config.peak_and_alpha();
        let mut cascades = Vec::with_capacity(if options.include_cascade_1 { 2 } else { 1 });
        cascades.push(Self::build_cascade(config, 0, bands[0], peak, alpha, 64));
        if options.include_cascade_1 {
            cascades.push(Self::build_cascade(config, 1, bands[1], peak, alpha, 32));
        }
        Self {
            cascades,
            foam_threshold: config.foam_threshold,
            foam_strength: config.foam_strength,
        }
    }

    fn build_cascade(
        config: OceanSpectrumConfig,
        cascade_index: u32,
        band: [f32; 4],
        peak: f32,
        alpha: f32,
        max_modes: usize,
    ) -> SwellCascade {
        const RADIUS: i32 = 8;
        let [patch, k_min, k_max, _] = band;
        let spacing = TAU / patch;
        let has_wind = config.wind_speed > 0.0;
        let has_swell = config.swell_strength > 0.0;
        let mut modes = Vec::new();
        if (has_wind || has_swell) && config.amplitude_scale > 0.0 {
            let n = config.resolution as i32;
            let half = n / 2;
            let seed_base =
                ocean_hash(config.seed ^ cascade_index.wrapping_mul(CASCADE_SEED_STRIDE));
            let k_swell_exact = TAU / config.swell_wavelength;

            let mut visit_cell = |x: i32, z: i32| {
                if x.abs() >= half || z.abs() >= half {
                    return;
                }
                let wave_vector = Vec2::new(x as f32, z as f32) * spacing;
                let k = wave_vector.length();
                if k == 0.0 || k < k_min || k >= k_max {
                    return;
                }
                let kd = (k * config.water_depth).min(20.0);
                let th = kd.tanh();
                let sech2 = if k * config.water_depth >= 20.0 {
                    0.0
                } else {
                    (1.0 - th * th).max(0.0)
                };
                let disp = GRAVITY * k + SURFACE_TENSION * k.powi(3);
                let omega = (disp * th).sqrt();
                let tma = tma_attenuation(omega, config.water_depth);
                let mut density = 0.0;
                if has_wind {
                    let domega_dk = ((GRAVITY + 3.0 * SURFACE_TENSION * k * k) * th
                        + disp * config.water_depth * sech2)
                        / (2.0 * omega).max(1e-6);
                    let spread = directional_spread(
                        omega / peak,
                        config.wind_direction.dot(wave_vector / k),
                    );
                    density += jonswap_density(k, omega, peak, alpha, domega_dk) * tma * spread;
                    density += elfouhaily_density(config.wind_speed, k, omega, spread);
                }
                if has_swell {
                    density += crossing_swell_density(
                        config.swell_direction.dot(wave_vector / k),
                        k,
                        k_swell_exact,
                        config.swell_strength,
                        tma,
                    );
                }
                if density <= 0.0 {
                    return;
                }
                let index = (z.rem_euclid(n) * n + x.rem_euclid(n)) as u32;
                let seed = index ^ seed_base;
                let angle = random_open(seed ^ 0x68bc21eb) * TAU;
                let gaussian = (-2.0 * random_open(seed ^ 0x02e5be93).ln()).sqrt();
                // Each traveling wave appears twice in the Hermitian IFFT.
                let amplitude = density.sqrt() * spacing * gaussian * config.amplitude_scale;
                modes.push(SwellMode {
                    wave_vector,
                    angle,
                    amplitude,
                    omega,
                    chop: config.choppiness * finite_depth_coth(kd),
                    cell: (x, z),
                });
            };

            let mut centers = Vec::with_capacity(3);
            if cascade_index == 0 {
                centers.push((0i32, 0i32));
                if has_wind {
                    let k_peak = solve_finite_depth_k(peak, config.water_depth, k_max * 0.95);
                    let peak_cell = (config.wind_direction * (k_peak / spacing)).round();
                    centers.push((
                        (peak_cell.x as i32).clamp(-(half - 1), half - 1),
                        (peak_cell.y as i32).clamp(-(half - 1), half - 1),
                    ));
                }
                if has_swell {
                    let k_swell = k_swell_exact.min(k_max * 0.95);
                    let swell_cell = (config.swell_direction * (k_swell / spacing)).round();
                    centers.push((
                        (swell_cell.x as i32).clamp(-(half - 1), half - 1),
                        (swell_cell.y as i32).clamp(-(half - 1), half - 1),
                    ));
                }
            } else {
                if has_wind {
                    let k_target = solve_finite_depth_k(peak, config.water_depth, k_max * 0.95)
                        .clamp(k_min * 1.05, k_max * 0.95);
                    let target_cell = (config.wind_direction * (k_target / spacing)).round();
                    centers.push((
                        (target_cell.x as i32).clamp(-(half - 1), half - 1),
                        (target_cell.y as i32).clamp(-(half - 1), half - 1),
                    ));
                }
                if has_swell {
                    let k_target = k_swell_exact.clamp(k_min * 1.05, k_max * 0.95);
                    let target_cell = (config.swell_direction * (k_target / spacing)).round();
                    centers.push((
                        (target_cell.x as i32).clamp(-(half - 1), half - 1),
                        (target_cell.y as i32).clamp(-(half - 1), half - 1),
                    ));
                }
            }
            for (window, &(cx, cz)) in centers.iter().enumerate() {
                for dz in -RADIUS..=RADIUS {
                    for dx in -RADIUS..=RADIUS {
                        let x = cx + dx;
                        let z = cz + dz;
                        if centers[..window]
                            .iter()
                            .any(|&(px, pz)| (x - px).abs() <= RADIUS && (z - pz).abs() <= RADIUS)
                        {
                            continue;
                        }
                        visit_cell(x, z);
                    }
                }
            }

            modes.sort_unstable_by(|a, b| {
                b.amplitude
                    .abs()
                    .total_cmp(&a.amplitude.abs())
                    .then(a.cell.cmp(&b.cell))
            });
            modes.truncate(max_modes);
        }
        SwellCascade { modes, patch }
    }

    /// Evaluates combined displacement, combined geometric derivatives `(dx, dz)` for surface
    /// inversion and normal, material velocity, and GPU-identical additive cascade foam Jacobian
    /// (`1 + sum_c (J_c - 1)`, matching `fft_ocean.wesl` / `water.wesl`).
    fn evaluate(&self, xz: [f64; 2], time: f32, speed: f32) -> (Vec3, Vec3, Vec3, Vec3, f32) {
        let mut displacement = Vec3::ZERO;
        let (mut dx, mut dz, mut velocity) = (Vec3::X, Vec3::Z, Vec3::ZERO);
        let mut foam_jacobian = 1.0_f32;
        for cascade in &self.cascades {
            let phase_position = xz.map(|v| v.rem_euclid(f64::from(cascade.patch)));
            let (mut c_dx, mut c_dz) = (Vec3::X, Vec3::Z);
            for mode in &cascade.modes {
                let direction = xz_vector(mode.wave_vector.normalize()) * mode.chop;
                let (sin, cos) = ((mode.wave_vector.as_dvec2().dot(phase_position.into())
                    + f64::from(mode.angle)
                    - f64::from(mode.omega) * f64::from(time))
                .rem_euclid(std::f64::consts::TAU) as f32)
                    .sin_cos();
                displacement += (Vec3::Y * cos - direction * sin) * mode.amplitude;
                let derivative = (-Vec3::Y * sin - direction * cos) * mode.amplitude;
                c_dx += derivative * mode.wave_vector.x;
                c_dz += derivative * mode.wave_vector.y;
                velocity -= derivative * (mode.omega * speed);
            }
            dx += c_dx - Vec3::X;
            dz += c_dz - Vec3::Z;
            let j_c = c_dx.x * c_dz.z - c_dx.z * c_dz.x;
            foam_jacobian += j_c - 1.0;
        }
        (displacement, dx, dz, velocity, foam_jacobian)
    }
}

fn solve_finite_depth_k(target_omega: f32, water_depth: f32, max_k: f32) -> f32 {
    let target_sq = target_omega * target_omega;
    let disp_sq = |k: f32| {
        let kd = (k * water_depth).min(20.0);
        (GRAVITY * k + SURFACE_TENSION * k.powi(3)) * kd.tanh()
    };
    if disp_sq(max_k) <= target_sq {
        return max_k;
    }
    let mut lo = 0.0_f32;
    let mut hi = max_k;
    for _ in 0..32 {
        let mid = 0.5 * (lo + hi);
        if disp_sq(mid) < target_sq {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    0.5 * (lo + hi)
}

fn directional_spread(ratio: f32, alignment: f32) -> f32 {
    let beta = if ratio < 0.95 {
        2.61 * ratio.max(0.56).powf(1.3)
    } else if ratio < 1.6 {
        2.28 * ratio.powf(-1.3)
    } else {
        10.0_f32.powf(-0.4 + 0.8393 * ratio.powf(-1.134))
    };
    let theta = alignment.clamp(-1.0, 1.0).acos();
    beta / (2.0 * (beta * PI).tanh() * (beta * theta).cosh().powi(2))
}

fn jonswap_density(k: f32, omega: f32, peak: f32, alpha: f32, dispersion_derivative: f32) -> f32 {
    let ratio = omega / peak;
    let sigma = if ratio <= 1.0 { 0.07 } else { 0.09 };
    let peak_shape = (-0.5 * ((ratio - 1.0) / sigma).powi(2)).exp();
    let jonswap = alpha * GRAVITY.powi(2) / omega.powi(5)
        * (-1.25 / ratio.powi(4)).exp()
        * 3.3_f32.powf(peak_shape);
    jonswap * dispersion_derivative / k
}

fn elfouhaily_density(wind_speed: f32, k: f32, omega: f32, spread: f32) -> f32 {
    const C_M: f32 = 0.23;
    const K_M: f32 = 364.0;
    let u_star = 0.036 * wind_speed;
    let ln_ratio = (u_star.max(1e-4) / C_M).ln();
    let alpha_m = (0.01
        * if u_star < C_M {
            1.0 + ln_ratio
        } else {
            1.0 + 3.0 * ln_ratio
        })
    .max(0.001);
    let c_phase = omega / k.max(1e-5);
    let k_rel = k / K_M - 1.0;
    let b_h = 0.5 * alpha_m * (C_M / c_phase.max(1e-4)) * (-0.25 * k_rel * k_rel).exp();
    let short_fade = smoothstep(0.0, 2.0, wind_speed) * smoothstep(1.5, 6.0, k);
    let k4 = k * k * k * k;
    b_h * spread * short_fade / k4.max(1e-6)
}

fn crossing_swell_density(alignment: f32, k: f32, k_swell: f32, strength: f32, tma: f32) -> f32 {
    let dk_rel = (k - k_swell) / (0.22 * k_swell).max(1e-4);
    let radial = (-0.5 * dk_rel * dk_rel).exp();
    let angular = alignment.max(0.0).powf(14.0);
    let target_var = (0.30 * strength).powi(2) * tma;
    target_var * radial * angular / (0.364 * k_swell * k_swell).max(1e-6)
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
                foam: 0.0,
            })
    }

    /// Samples a placed body at horizontal world coordinates using the component's authored wind.
    /// Returns `None` when the surface cannot be projected along world Y, or the input is invalid.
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
        self.prepare_surface_with_options(transform, wind, WaterSurfaceEvalOptions::default())
    }

    /// Prepare the static spectrum with explicit cascade evaluation options.
    pub fn prepare_surface_with_options(
        &self,
        transform: Affine3A,
        wind: Option<WorldWind3d>,
        options: WaterSurfaceEvalOptions,
    ) -> Option<WaterSurfaceEvaluator> {
        let determinant = transform.matrix3.determinant();
        if !transform.is_finite() || !determinant.is_finite() || determinant.abs() <= 1e-7 {
            return None;
        }
        Some(WaterSurfaceEvaluator {
            water: *self,
            transform,
            swell: self
                .effective_spectrum(transform, wind)
                .map(|config| Swell::new(config, options)),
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

struct EvalCandidate {
    err_sq: f64,
    r: [f64; 2],
    dx: Vec3,
    dz: Vec3,
    out_xz: Vec2,
    sample: WaterSurfaceSample,
}

impl WaterSurfaceEvaluator {
    pub fn evaluate(&self, world_xz: Vec2, seconds: f64) -> Option<(Vec2, WaterSurfaceSample)> {
        self.evaluate_inner(world_xz, seconds)
            .map(|(xz, sample, _, _)| (xz, sample))
    }

    fn evaluate_inner(
        &self,
        world_xz: Vec2,
        seconds: f64,
    ) -> Option<(Vec2, WaterSurfaceSample, bool, f64)> {
        const NEWTON_DET_NORM_MIN: f64 = 0.15;
        const MAX_ITERATIONS: usize = 24;
        const MAX_BACKTRACK: usize = 10;
        const CONVERGE_TOL: f64 = 1e-5;
        const RESTART_ERR_SQ_THRESHOLD: f64 = 1e-4;

        let transform = self.transform;
        if !world_xz.is_finite() || !seconds.is_finite() {
            return None;
        }
        let x = transform.transform_vector3(Vec3::X);
        let z = transform.transform_vector3(Vec3::Z);
        let y = transform.transform_vector3(Vec3::Y);
        let linear = transform.matrix3.as_dmat3();
        let translation = transform.translation.as_dvec3();
        let base_c0 = horizontal(x).as_dvec2();
        let base_c1 = horizontal(z).as_dvec2();
        let base_det = base_c0.perp_dot(base_c1);
        if !base_det.is_finite() || base_det.abs() <= 1e-7 {
            return None;
        }
        let dvec2 = |vx: f64, vy: f64| Vec2::ZERO.as_dvec2().with_x(vx).with_y(vy);
        let solve_2x2 = |c0: [f64; 2], c1: [f64; 2], det: f64, rhs: [f64; 2]| {
            dvec2(
                (rhs[0] * c1[1] - rhs[1] * c1[0]) / det,
                (c0[0] * rhs[1] - c0[1] * rhs[0]) / det,
            )
        };
        let anchor = solve_2x2(
            base_c0.to_array(),
            base_c1.to_array(),
            base_det,
            [
                f64::from(world_xz.x) - translation.x,
                f64::from(world_xz.y) - translation.z,
            ],
        );
        if !anchor.is_finite() {
            return None;
        }
        let base_y = translation.y + linear.x_axis.y * anchor.x + linear.z_axis.y * anchor.y;
        let gerstner = Gerstner::new(&self.water, seconds);
        let swell = &self.swell;
        let time = ocean_time(gerstner.speed, seconds);
        let base_lambda = (0.05 * base_det.abs()).max(1.0e-8);

        let eval_at = |delta: [f64; 2]| -> Option<EvalCandidate> {
            let xz = anchor + dvec2(delta[0], delta[1]);
            let (displacement, dx_local, dz_local, velocity, foam_jacobian) = match swell {
                Some(swell) => swell.evaluate(xz.to_array(), time, gerstner.speed),
                None if gerstner.amplitude == 0. => (Vec3::ZERO, Vec3::X, Vec3::Z, Vec3::ZERO, 1.0),
                None => {
                    let (disp, dx_l, dz_l, vel) = gerstner.displacement(xz.to_array());
                    (disp, dx_l, dz_l, vel, 1.0)
                }
            };
            let mut local = displacement.as_dvec3();
            local.x += delta[0];
            local.z += delta[1];
            let residual = linear * local;
            let height = (base_y + residual.y) as f32;
            let dx = transform.transform_vector3(dx_local);
            let dz = transform.transform_vector3(dz_local);
            let world_velocity = transform.transform_vector3(velocity);
            if !residual.is_finite()
                || !height.is_finite()
                || !xz.as_vec2().is_finite()
                || !world_velocity.is_finite()
            {
                return None;
            }
            let normal = dz.cross(dx).normalize_or(Vec3::Y);
            // Only FFT oceans emit crest foam on GPU (`water.wesl` keeps Gerstner crest foam 0).
            let foam = match swell {
                Some(swell) => (crest_coverage(foam_jacobian, swell.foam_threshold)
                    * swell.foam_strength)
                    .clamp(0.0, 1.0),
                None => 0.0,
            };
            // The buoyancy query uses this coordinate for its finite footprint check.
            let out_xz = if self.water.infinite_ocean {
                Vec2::ZERO
            } else {
                xz.as_vec2()
            };
            let sample = WaterSurfaceSample {
                height,
                normal: if normal.dot(y) < 0.0 { -normal } else { normal },
                velocity: world_velocity,
                foam,
            };
            let r = [residual.x, residual.z];
            let err_sq = r[0] * r[0] + r[1] * r[1];
            Some(EvalCandidate {
                err_sq,
                r,
                dx,
                dz,
                out_xz,
                sample,
            })
        };

        let initial = eval_at([0.0, 0.0])?;
        let initial_r = initial.r;

        let run_from = |start_delta: [f64; 2],
                        start_candidate: EvalCandidate|
         -> (bool, bool, f64, Vec2, WaterSurfaceSample) {
            let mut delta = start_delta;
            let mut cur = start_candidate;
            let mut best_err_sq = cur.err_sq;
            let mut best_out_xz = cur.out_xz;
            let mut best_sample = cur.sample;
            let mut used_fallback = false;
            let mut lm_lambda = base_lambda;

            // Solve for the small correction to the plane hit. Adding the full translation
            // back before measuring the residual would quantize it after a rebase.
            for _ in 0..MAX_ITERATIONS {
                if cur.r[0].abs().max(cur.r[1].abs()) <= CONVERGE_TOL {
                    return (true, used_fallback, best_err_sq, best_out_xz, best_sample);
                }

                let c0 = horizontal(cur.dx).as_dvec2();
                let c1 = horizontal(cur.dz).as_dvec2();
                let det = c0.perp_dot(c1);
                let det_norm = det / base_det;
                let r_vec = dvec2(cur.r[0], cur.r[1]);

                let (step, is_newton) = if det_norm.is_finite() && det_norm > NEWTON_DET_NORM_MIN {
                    (
                        solve_2x2(c0.to_array(), c1.to_array(), det, [-cur.r[0], -cur.r[1]]),
                        true,
                    )
                } else {
                    // Folded or near-singular crest: 2x2 Levenberg-Marquardt damped step
                    // `(J^T J + lambda I) step = -J^T r` (strictly positive-definite descent)
                    // paired with backtracking line search below.
                    used_fallback = true;
                    let grad = dvec2(c0.dot(r_vec), c1.dot(r_vec));
                    let grad_sq = grad.length_squared();
                    if !grad_sq.is_finite() || grad_sq <= 1.0e-24 {
                        break;
                    }
                    let a = c0.length_squared() + lm_lambda;
                    let b = c0.dot(c1);
                    let d = c1.length_squared() + lm_lambda;
                    let h_det = a * d - b * b;
                    if !h_det.is_finite() || h_det <= 1.0e-24 {
                        break;
                    }
                    let lm_step = dvec2(
                        (-grad.x * d + grad.y * b) / h_det,
                        (grad.x * b - grad.y * a) / h_det,
                    );
                    (lm_step, false)
                };

                if !step.is_finite() {
                    break;
                }

                // Backtracking line search: accept the first finite candidate that strictly
                // decreases the horizontal residual. Full Newton steps accept on trial 0.
                let mut scale = 1.0_f64;
                let mut accepted = false;
                for backtrack in 0..=MAX_BACKTRACK {
                    let trial_delta = [delta[0] + step.x * scale, delta[1] + step.y * scale];
                    if let Some(trial) = eval_at(trial_delta)
                        && trial.err_sq < cur.err_sq
                    {
                        delta = trial_delta;
                        cur = trial;
                        if cur.err_sq < best_err_sq {
                            best_err_sq = cur.err_sq;
                            best_out_xz = cur.out_xz;
                            best_sample = cur.sample;
                        }
                        if !is_newton {
                            lm_lambda = if backtrack == 0 {
                                (lm_lambda * 0.5).max(base_lambda)
                            } else {
                                (lm_lambda * 4.0).min(base_lambda * 1.0e6)
                            };
                        }
                        accepted = true;
                        break;
                    }
                    scale *= 0.5;
                }
                if !accepted {
                    if !is_newton && lm_lambda < base_lambda * 1.0e6 {
                        // Rotate the LM step closer to steepest descent before declaring stagnation.
                        lm_lambda = (lm_lambda * 16.0).min(base_lambda * 1.0e6);
                        continue;
                    }
                    // Local stagnation on a folded wave crease: stop cleanly and keep best state.
                    break;
                }
            }
            (
                cur.r[0].abs().max(cur.r[1].abs()) <= CONVERGE_TOL,
                used_fallback,
                best_err_sq,
                best_out_xz,
                best_sample,
            )
        };

        let (converged, mut used_fallback, mut best_err_sq, mut best_out_xz, mut best_sample) =
            run_from([0.0, 0.0], initial);

        if !converged && best_err_sq > RESTART_ERR_SQ_THRESHOLD {
            // A folded crest can trap local descent at a `det = 0` crease (local minimum of
            // `||r||^2` with `J^T r = 0`). Try deterministic inverse-displacement (Picard)
            // restarts first, then quarter-wavelength cardinal jumps if still trapped inside a
            // wide fold pocket, always keeping the lowest-residual candidate.
            used_fallback = true;
            let mut try_seed = |seed: [f64; 2]| -> bool {
                if let Some(seed_candidate) = eval_at(seed) {
                    let (seed_conv, _, err_sq, out_xz, sample) = run_from(seed, seed_candidate);
                    if err_sq < best_err_sq {
                        best_err_sq = err_sq;
                        best_out_xz = out_xz;
                        best_sample = sample;
                    }
                    return seed_conv || best_err_sq <= RESTART_ERR_SQ_THRESHOLD;
                }
                false
            };

            let mut escaped = false;
            let picard = solve_2x2(
                base_c0.to_array(),
                base_c1.to_array(),
                base_det,
                [-initial_r[0], -initial_r[1]],
            );
            if picard.is_finite() {
                for seed in [
                    [picard.x, picard.y],
                    [picard.x * 0.5, picard.y * 0.5],
                    [-picard.x, -picard.y],
                ] {
                    if try_seed(seed) {
                        escaped = true;
                        break;
                    }
                }
            }
            if !escaped {
                // Evaluate a deterministic 6x6 coarse lattice spanning one wavelength/patch around
                // the anchor (since `u + D(u)` is degree-1 surjective, at least one physical basin
                // lies within the periodic image of the patch), wrap each FFT sample to its nearest
                // periodic branch, and polish the four lowest-residual coarse basins.
                let span = match swell {
                    Some(swell) => f64::from(swell.cascades[0].patch),
                    None => std::f64::consts::TAU / f64::from(gerstner.frequency.max(1.0e-3)),
                };
                if span.is_finite() && span > 0.0 {
                    const COARSE_N: usize = 8;
                    // Rank physical forward sheets (`det_norm > NEWTON_DET_NORM_MIN`) by their
                    // linearized Newton distance `||J^-1 r||^2`: a steep trough 3 m from the true
                    // root can have a large `||r||` yet tiny `||J^-1 r||`, whereas a flat fold
                    // crease has small `||r||` with no nearby root.
                    let mut top_physical = [(f64::INFINITY, [0.0_f64; 2]); 6];
                    let mut top_residual = [(f64::INFINITY, [0.0_f64; 2]); 2];
                    for iz in 0..COARSE_N {
                        let oz = ((iz as f64 + 0.5) / COARSE_N as f64 - 0.5) * span;
                        for ix in 0..COARSE_N {
                            let ox = ((ix as f64 + 0.5) / COARSE_N as f64 - 0.5) * span;
                            let mut seed = [ox, oz];
                            let Some(mut cand) = eval_at(seed) else {
                                continue;
                            };
                            if swell.is_some() {
                                let local_r = solve_2x2(
                                    base_c0.to_array(),
                                    base_c1.to_array(),
                                    base_det,
                                    cand.r,
                                );
                                let kx = (-local_r.x / span).round();
                                let kz = (-local_r.y / span).round();
                                if (kx != 0.0 || kz != 0.0) && kx.is_finite() && kz.is_finite() {
                                    let wrapped = [seed[0] + kx * span, seed[1] + kz * span];
                                    if let Some(wrapped_cand) = eval_at(wrapped)
                                        && wrapped_cand.err_sq < cand.err_sq
                                    {
                                        seed = wrapped;
                                        cand = wrapped_cand;
                                    }
                                }
                            }
                            let c0 = horizontal(cand.dx).as_dvec2();
                            let c1 = horizontal(cand.dz).as_dvec2();
                            let det = c0.perp_dot(c1);
                            let det_norm = det / base_det;
                            if det_norm.is_finite() && det_norm > NEWTON_DET_NORM_MIN {
                                let nstep = solve_2x2(c0.to_array(), c1.to_array(), det, cand.r);
                                let dist_sq = nstep.length_squared();
                                if dist_sq.is_finite() && dist_sq < top_physical[5].0 {
                                    top_physical[5] = (dist_sq, seed);
                                    for idx in (1..6).rev() {
                                        if top_physical[idx].0 < top_physical[idx - 1].0 {
                                            top_physical.swap(idx, idx - 1);
                                        }
                                    }
                                }
                            }
                            if cand.err_sq < top_residual[1].0 {
                                top_residual[1] = (cand.err_sq, seed);
                                if top_residual[1].0 < top_residual[0].0 {
                                    top_residual.swap(0, 1);
                                }
                            }
                        }
                    }
                    let mut done = false;
                    for (score, seed) in top_physical {
                        if score.is_finite() && try_seed(seed) {
                            done = true;
                            break;
                        }
                    }
                    if !done {
                        for (score, seed) in top_residual {
                            if score.is_finite() && try_seed(seed) {
                                done = true;
                                break;
                            }
                        }
                    }
                    if !done {
                        // Second-level local refinement for narrow folded troughs (< span / COARSE_N).
                        let half_cell = span / COARSE_N as f64;
                        let centers = [top_residual[0], top_physical[0]];
                        'refine: for (score, center) in centers {
                            if !score.is_finite() {
                                continue;
                            }
                            for iz in -2..=2 {
                                for ix in -2..=2 {
                                    if ix == 0 && iz == 0 {
                                        continue;
                                    }
                                    let seed = [
                                        center[0] + (ix as f64 * 0.5) * half_cell,
                                        center[1] + (iz as f64 * 0.5) * half_cell,
                                    ];
                                    if try_seed(seed) {
                                        break 'refine;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        Some((best_out_xz, best_sample, used_fallback, best_err_sq.sqrt()))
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
        let swell = evaluator.swell.as_ref().unwrap();
        assert_eq!(swell.cascades.len(), 1);
        let modes = &swell.cascades[0].modes;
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

    #[test]
    fn extreme_storm_folded_crests_backtrack_to_tight_residuals_and_always_converge() {
        let storm_config = OceanSpectrumConfig {
            resolution: 128,
            patch_size: 48.0,
            wind_speed: 35.0,
            choppiness: 3.8,
            amplitude_scale: 2.5,
            foam_threshold: 0.45,
            foam_strength: 1.0,
            seed: 42,
            ..Default::default()
        };
        let water = Water3d {
            infinite_ocean: true,
            use_world_wind: false,
            wave_model: WaterWaveModel::FftSpectrum(storm_config),
            ..Default::default()
        };
        let evaluator = water.prepare_surface(Affine3A::IDENTITY, None).unwrap();

        // Explicit audit counterexample: folded crest at t=7.25, xz=(40.5, 0.0) where initial
        // det_norm < 0 and a naive un-backtracked steepest-descent step increases residual from
        // ~3.08 m to ~4.82 m. Backtracking line search must strictly reduce residual to < 0.05 m.
        let (_, sample_fold, used_fallback, residual) = evaluator
            .evaluate_inner(Vec2::new(40.5, 0.0), 7.25)
            .expect("folded crest must converge");
        assert!(used_fallback, "xz=(40.5, 0.0) must trigger fallback");
        assert!(
            residual < 0.05,
            "backtracking line search must achieve tight horizontal residual on folded crest: residual={residual}"
        );
        assert!(sample_fold.height.is_finite() && sample_fold.normal.is_normalized());

        let mut total = 0usize;
        let mut fallback_hits = 0usize;
        let mut foam_hits = 0usize;
        let mut max_residual = 0.0_f64;
        let mut worst_xz = Vec2::ZERO;
        let mut over_quarter = 0usize;
        for iz in 0..32 {
            for ix in 0..32 {
                let xz = Vec2::new(ix as f32 * 1.5, iz as f32 * 1.5);
                let (_, sample, fallback, err) = evaluator
                    .evaluate_inner(xz, 7.25)
                    .expect("extreme folded storm crest must never return None");
                assert!(sample.height.is_finite());
                assert!(sample.normal.is_normalized() && sample.normal.y >= 0.0);
                assert!(sample.velocity.is_finite());
                assert!((0.0..=1.0).contains(&sample.foam));
                total += 1;
                if fallback {
                    fallback_hits += 1;
                }
                if sample.foam > 0.05 {
                    foam_hits += 1;
                }
                if err >= 0.25 {
                    over_quarter += 1;
                }
                if err > max_residual {
                    max_residual = err;
                    worst_xz = xz;
                }
            }
        }
        assert_eq!(total, 1024);
        assert!(fallback_hits > 0);
        assert!(foam_hits > 0);
        assert!(
            max_residual < 0.25,
            "storm grid worst residual must stay tight after backtracking: max_residual={max_residual} at {worst_xz:?} ({over_quarter}/1024 >= 0.25)"
        );
    }

    #[test]
    fn include_cascade_1_adds_disjoint_mid_band_energy_with_independent_patch_wrapping() {
        let config = OceanSpectrumConfig {
            resolution: 128,
            patch_size: 64.0,
            wind_speed: 14.0,
            choppiness: 1.2,
            amplitude_scale: 1.0,
            seed: 19,
            ..Default::default()
        };
        let water = Water3d {
            infinite_ocean: true,
            use_world_wind: false,
            wave_model: WaterWaveModel::FftSpectrum(config),
            ..Default::default()
        };
        let c0_only = water
            .prepare_surface_with_options(
                Affine3A::IDENTITY,
                None,
                WaterSurfaceEvalOptions {
                    include_cascade_1: false,
                },
            )
            .unwrap();
        let c0_c1 = water
            .prepare_surface_with_options(
                Affine3A::IDENTITY,
                None,
                WaterSurfaceEvalOptions {
                    include_cascade_1: true,
                },
            )
            .unwrap();

        let swell_c0_c1 = c0_c1.swell.as_ref().unwrap();
        assert_eq!(swell_c0_c1.cascades.len(), 2);
        assert!(!swell_c0_c1.cascades[1].modes.is_empty());
        let bands = config.bands();
        assert_eq!(swell_c0_c1.cascades[1].patch, bands[1][0]);
        for mode in &swell_c0_c1.cascades[1].modes {
            let k = mode.wave_vector.length();
            assert!(
                k >= bands[1][1] && k < bands[1][2],
                "cascade 1 mode wavenumber {k} must stay in [{}, {})",
                bands[1][1],
                bands[1][2]
            );
        }

        let mut max_height_delta = 0.0_f32;
        let mut max_patch_delta = 0.0_f32;
        for i in 0..32 {
            let xz = Vec2::new(i as f32 * 0.63, i as f32 * -0.41);
            let a = c0_only.evaluate(xz, 3.5).unwrap().1;
            let b = c0_c1.evaluate(xz, 3.5).unwrap().1;
            let b_shifted = c0_c1
                .evaluate(xz + Vec2::X * config.patch_size, 3.5)
                .unwrap()
                .1;
            max_height_delta = max_height_delta.max((a.height - b.height).abs());
            max_patch_delta = max_patch_delta.max((b.height - b_shifted.height).abs());
        }
        assert!(max_height_delta > 1.0e-4);
        assert!(max_patch_delta > 1.0e-4);
    }

    #[test]
    fn two_cascade_foam_jacobian_uses_gpu_additive_rule_not_combined_cross_product() {
        // Synthetic 2-cascade swell where cascade 0 compresses X by 30% (J_0 = 0.7)
        // and cascade 1 compresses Z by 30% (J_1 = 0.7) at xz = (0, 0), t = 0:
        //   combined derivative Jacobian = 0.7 * 0.7 = 0.49
        //   GPU additive cascade Jacobian = 1.0 + (0.7 - 1.0) + (0.7 - 1.0) = 0.40
        let swell = Swell {
            cascades: vec![
                SwellCascade {
                    modes: vec![SwellMode {
                        wave_vector: Vec2::new(1.0, 0.0),
                        angle: 0.0,
                        amplitude: 0.3,
                        omega: 1.0,
                        chop: 1.0,
                        cell: (1, 0),
                    }],
                    patch: 64.0,
                },
                SwellCascade {
                    modes: vec![SwellMode {
                        wave_vector: Vec2::new(0.0, 1.0),
                        angle: 0.0,
                        amplitude: 0.3,
                        omega: 1.0,
                        chop: 1.0,
                        cell: (0, 1),
                    }],
                    patch: 17.28,
                },
            ],
            foam_threshold: 0.45,
            foam_strength: 1.0,
        };
        let (_, dx, dz, _, foam_jacobian) = swell.evaluate([0.0, 0.0], 0.0, 1.0);
        let combined_det = dx.x * dz.z - dx.z * dz.x;
        assert!(
            (combined_det - 0.49).abs() < 1.0e-5,
            "combined_det={combined_det}"
        );
        assert!(
            (foam_jacobian - 0.40).abs() < 1.0e-5,
            "GPU additive foam Jacobian must be 0.40 (not 0.49): {foam_jacobian}"
        );
    }

    #[test]
    fn calm_and_gerstner_surfaces_emit_zero_crest_foam() {
        let calm = Water3d {
            wave_model: WaterWaveModel::Gerstner,
            wave_amplitude: 0.0,
            ..Default::default()
        };
        assert_eq!(calm.sample_surface(Vec2::new(1.2, -3.4), 2.5).foam, 0.0);

        let steep_gerstner = Water3d {
            wave_model: WaterWaveModel::Gerstner,
            wave_amplitude: 1.2,
            wave_frequency: 2.0,
            ..Default::default()
        };
        for i in 0..32 {
            let s = steep_gerstner.sample_surface(Vec2::new(i as f32 * 0.37, i as f32 * 0.21), 1.7);
            assert_eq!(
                s.foam, 0.0,
                "Gerstner surface must keep crest foam at 0.0 matching GPU water.wesl"
            );
        }
    }

    #[test]
    fn shallow_large_patch_captures_finite_depth_peak_modes() {
        let config = OceanSpectrumConfig {
            resolution: 128,
            patch_size: 512.0,
            water_depth: 1.0,
            wind_speed: 10.0,
            wind_direction: Vec2::X,
            fetch_km: 100.0,
            ..Default::default()
        }
        .sanitized();
        let swell = Swell::new(config, WaterSurfaceEvalOptions::default());
        let [patch, _, cutoff, _] = config.bands()[0];
        let spacing = TAU / patch;
        let (peak, alpha) = config.peak_and_alpha();
        let n = config.resolution as i32;
        let half = n / 2;
        // Brute-force scan of all Cascade 0 bins to find the exact top 64 modes.
        let mut all_amps = Vec::new();
        for z in -(half - 1)..half {
            for x in -(half - 1)..half {
                let wv = Vec2::new(x as f32, z as f32) * spacing;
                let k = wv.length();
                if k == 0.0 || k >= cutoff {
                    continue;
                }
                let kd = (k * config.water_depth).min(20.0);
                let th = kd.tanh();
                let sech2 = if k * config.water_depth >= 20.0 {
                    0.0
                } else {
                    (1.0 - th * th).max(0.0)
                };
                let disp = GRAVITY * k + SURFACE_TENSION * k.powi(3);
                let omega = (disp * th).sqrt();
                let tma = tma_attenuation(omega, config.water_depth);
                let domega_dk = ((GRAVITY + 3.0 * SURFACE_TENSION * k * k) * th
                    + disp * config.water_depth * sech2)
                    / (2.0 * omega).max(1e-6);
                let spread = directional_spread(omega / peak, config.wind_direction.dot(wv / k));
                let density = jonswap_density(k, omega, peak, alpha, domega_dk) * tma * spread
                    + elfouhaily_density(config.wind_speed, k, omega, spread);
                if density <= 0.0 {
                    continue;
                }
                let index = (z.rem_euclid(n) * n + x.rem_euclid(n)) as u32;
                let seed = index ^ ocean_hash(config.seed);
                let gaussian = (-2.0 * random_open(seed ^ 0x02e5be93).ln()).sqrt();
                let amp = density.sqrt() * spacing * gaussian * config.amplitude_scale;
                all_amps.push((amp, (x, z)));
            }
        }
        all_amps.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        all_amps.truncate(64);
        let full_rms = (all_amps.iter().map(|(a, _)| a * a).sum::<f32>() * 0.5).sqrt();
        let cpu_rms = (swell.cascades[0]
            .modes
            .iter()
            .map(|m| m.amplitude * m.amplitude)
            .sum::<f32>()
            * 0.5)
            .sqrt();
        assert!(
            full_rms > 0.05 && cpu_rms > full_rms * 0.95,
            "shallow finite-depth peak missed: cpu_rms={cpu_rms} full_rms={full_rms}"
        );
    }

    #[test]
    fn cpu_cascade0_includes_elfouhaily_short_wave_tail_for_k_gt_1_5() {
        let config = OceanSpectrumConfig {
            resolution: 64,
            patch_size: 2.0,
            wind_speed: 1.0,
            wind_direction: Vec2::X,
            ..Default::default()
        }
        .sanitized();
        let swell = Swell::new(config, WaterSurfaceEvalOptions::default());
        let [patch, _, _, _] = config.bands()[0];
        let spacing = TAU / patch;
        let (peak, alpha) = config.peak_and_alpha();
        let n = config.resolution as i32;
        assert!(!swell.cascades[0].modes.is_empty());
        let mut checked_high_k = 0usize;
        for mode in &swell.cascades[0].modes {
            let k = mode.wave_vector.length();
            if k <= 1.5 {
                continue;
            }
            let kd = (k * config.water_depth).min(20.0);
            let th = kd.tanh();
            let sech2 = if k * config.water_depth >= 20.0 {
                0.0
            } else {
                (1.0 - th * th).max(0.0)
            };
            let disp = GRAVITY * k + SURFACE_TENSION * k.powi(3);
            let omega = (disp * th).sqrt();
            let tma = tma_attenuation(omega, config.water_depth);
            let domega_dk = ((GRAVITY + 3.0 * SURFACE_TENSION * k * k) * th
                + disp * config.water_depth * sech2)
                / (2.0 * omega).max(1e-6);
            let spread = directional_spread(
                omega / peak,
                config.wind_direction.dot(mode.wave_vector / k),
            );
            let jonswap = jonswap_density(k, omega, peak, alpha, domega_dk) * tma * spread;
            let tail = elfouhaily_density(config.wind_speed, k, omega, spread);
            let index = (mode.cell.1.rem_euclid(n) * n + mode.cell.0.rem_euclid(n)) as u32;
            let seed = index ^ ocean_hash(config.seed);
            let gaussian = (-2.0 * random_open(seed ^ 0x02e5be93).ln()).sqrt();
            let expected = (jonswap + tail).sqrt() * spacing * gaussian * config.amplitude_scale;
            assert!(
                (mode.amplitude - expected).abs() < 1e-6,
                "k={k}: mode={} expected={expected} (tail={tail})",
                mode.amplitude
            );
            if tail > jonswap * 0.05 {
                checked_high_k += 1;
            }
        }
        assert!(
            checked_high_k > 0,
            "expected high-k Elfouhaily-dominated bins in Cascade 0"
        );
    }
}

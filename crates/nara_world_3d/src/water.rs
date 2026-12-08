use std::{
    collections::{HashMap, VecDeque},
    f32::consts::{PI, TAU},
    ops::Range,
    sync::Weak,
};

use crate::shader::builtin::{FFT_OCEAN_3D, WATER_3D};
use bytemuck::{Pod, Zeroable};
use nara_asset::Handle;
use nara_core::{Affine3A, Color, Mat3, Mat4, Vec2, Vec3};
use nara_ecs::{Component, Entity, Resource, World, bevy_ecs::world::WorldId};
use nara_render_3d::{
    GpuParticleEmitter3d, GpuParticleSpawnShape3d, RenderFeature3d, RenderFeature3dPrepare,
    RenderFeature3dView, WorldWind3d,
};
use nara_render_core::{
    Extent2d, ExtractedView, RenderFramePacket, RenderFrameSourceGeneration, RenderImage2d,
    RenderTarget, RenderViewId,
    gpu::{GpuContext, GpuWorkStatus, PooledTextureDescriptor, WgpuImageOutput, WgpuRenderError},
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{GlobalTransform3d, Transform3d};

use crate::gpu::{
    GpuInitialization, SurfaceExtraction, SurfacePipeline, ViewUniform, WorldLighting,
    buffer_layout, compute_pipeline, copy_uniform, finite, grid_cell, hdr_storage_image,
    immutable_buffer, padded_mat3, rgb, sampler_entry, sampler_layout, shader_module,
    texture_entry, texture_layout, uniform_buffer, uniform_entry, water_elapsed,
};
use crate::interactors::{GpuWorldInteractor3d, WorldInteractorGpuBuffer, WorldInteractorState3d};

const CASCADE_COUNT: u32 = 3;
const CASCADE_RATIOS: [f32; CASCADE_COUNT as usize] = [1.0, 0.27, 0.073];
const GRAVITY: f32 = 9.81;
const SURFACE_TENSION: f32 = 7.4e-5; // Surface tension divided by seawater density.

/// Directional JONSWAP spectrum on three repeating square patches in water-local space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OceanSpectrumConfig {
    /// Number of frequency samples per axis (64, 128, or 256).
    pub resolution: u32,
    /// Side length in water-local units of the largest (swell) patch.
    pub patch_size: f32,
    pub wind_speed: f32,
    pub wind_direction: Vec2,
    pub choppiness: f32,
    pub amplitude_scale: f32,
    pub foam_threshold: f32,
    pub foam_strength: f32,
    pub caustic_strength: f32,
    pub seed: u32,
}

impl Default for OceanSpectrumConfig {
    fn default() -> Self {
        Self {
            resolution: 128,
            patch_size: 64.0,
            wind_speed: 10.0,
            wind_direction: Vec2::new(0.85, 0.52).normalize(),
            choppiness: 1.15,
            amplitude_scale: 1.0,
            foam_threshold: 0.35,
            foam_strength: 0.85,
            caustic_strength: 0.25,
            seed: 0,
        }
    }
}

impl OceanSpectrumConfig {
    /// Rounds to the nearest supported grid and bounds optical and wave parameters for the GPU.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let defaults = Self::default();
        let largest = self.wind_direction.abs().max_element();
        let wind_direction = if self.wind_direction.is_finite() && largest > 0.0 {
            (self.wind_direction / largest).normalize()
        } else {
            defaults.wind_direction
        };
        Self {
            resolution: match self.resolution {
                0..=95 => 64,
                96..=191 => 128,
                _ => 256,
            },
            patch_size: finite(self.patch_size, defaults.patch_size).clamp(1.0, 16_384.0),
            wind_speed: finite(self.wind_speed, defaults.wind_speed).clamp(0.0, 80.0),
            wind_direction,
            choppiness: finite(self.choppiness, defaults.choppiness).clamp(0.0, 4.0),
            amplitude_scale: finite(self.amplitude_scale, defaults.amplitude_scale).clamp(0.0, 8.0),
            foam_threshold: finite(self.foam_threshold, defaults.foam_threshold).clamp(0.0, 1.0),
            foam_strength: finite(self.foam_strength, defaults.foam_strength).clamp(0.0, 1.0),
            caustic_strength: finite(self.caustic_strength, defaults.caustic_strength)
                .clamp(0.0, 1.0),
            seed: self.seed,
        }
    }

    /// Each cascade's patch size and half-open radial angular wavenumber range, swell first.
    #[must_use]
    pub fn cascade_bands(self) -> [(f32, Range<f32>); CASCADE_COUNT as usize] {
        self.sanitized()
            .bands()
            .map(|[patch, min, max, _]| (patch, min..max))
    }

    fn bands(self) -> [[f32; 4]; CASCADE_COUNT as usize] {
        let mut min = 0.0;
        CASCADE_RATIOS.map(|ratio| {
            let patch = self.patch_size * ratio;
            // Use the circular band inside each grid's Nyquist square, with room for filtering.
            let max = 0.8 * PI * self.resolution as f32 / patch;
            let band = [patch, min, max, 0.0];
            min = max;
            band
        })
    }

    fn with_world_wind(mut self, wind: WorldWind3d, local_from_world: Affine3A) -> Self {
        self.wind_speed = finite(wind.speed, self.wind_speed);
        let direction = horizontal(local_from_world.transform_vector3(xz_vector(wind.direction)));
        if direction.is_finite() && direction != Vec2::ZERO {
            self.wind_direction = direction;
        }
        self.sanitized()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum WaterWaveModel {
    #[default]
    Gerstner,
    FftSpectrum(OceanSpectrumConfig),
}

/// A local XZ water surface, optionally rendered as a camera-centered ocean.
#[derive(Clone, Copy, Debug, PartialEq, Component)]
#[require(Transform3d)]
pub struct Water3d {
    /// Undisplaced size of the finite surface.
    pub size: Vec2,
    pub subdivisions: u32,
    /// Extend the surface with a camera-centered clipmap.
    pub infinite_ocean: bool,
    /// Use the view's mean global wind for the FFT spectrum and foam drift.
    /// CPU surface queries use the authored spectrum wind.
    pub use_world_wind: bool,
    pub shallow_color: Color,
    pub deep_color: Color,
    /// Linear tint of sunlight transmitted through wave crests.
    pub subsurface_color: Color,
    /// Per-channel Beer-Lambert extinction in inverse world units.
    pub absorption: Vec3,
    pub foam_color: Color,
    /// Maximum perpendicular distance from the water surface that receives contact foam.
    pub foam_depth: f32,
    /// Exponential decay rate of crest and wake foam, in inverse seconds.
    pub foam_decay_rate: f32,
    pub wave_model: WaterWaveModel,
    pub wave_amplitude: f32,
    /// Base wave number in radians per local unit.
    pub wave_frequency: f32,
    /// Gerstner base phase velocity in radians per virtual second, or FFT time multiplier.
    pub wave_speed: f32,
    /// Maximum distortion scale relative to the viewport dimensions.
    pub refraction_strength: f32,
    pub fresnel_f0: f32,
    pub roughness: f32,
    /// A mirrored camera's submitted output, published via [`WaterPlanarReflections`].
    /// Use a dedicated target that fills its texture with the reflected view.
    pub planar_reflection: Option<Handle<RenderImage2d>>,
    /// Mirrors the reflection UV horizontally (`1 - u`), matching standard right-handed
    /// mirrored reflection cameras. Set `false` if the reflection target is pre-flipped.
    pub planar_reflection_flip_x: bool,
    pub render_layers: RenderLayers,
}

impl Default for Water3d {
    fn default() -> Self {
        Self {
            size: Vec2::splat(20.0),
            subdivisions: 32,
            infinite_ocean: false,
            use_world_wind: false,
            shallow_color: Color::rgb(0.06, 0.45, 0.38),
            deep_color: Color::rgb(0.008, 0.055, 0.10),
            subsurface_color: Color::rgb(0.025, 0.72, 0.43),
            absorption: Vec3::new(0.8, 0.30, 0.14),
            foam_color: Color::rgb(0.82, 0.95, 0.94),
            foam_depth: 0.35,
            foam_decay_rate: 0.85,
            wave_model: WaterWaveModel::Gerstner,
            wave_amplitude: 0.10,
            wave_frequency: 1.2,
            wave_speed: 1.0,
            refraction_strength: 0.025,
            fresnel_f0: 0.02,
            roughness: 0.16,
            planar_reflection: None,
            planar_reflection_flip_x: true,
            render_layers: RenderLayers::DEFAULT,
        }
    }
}

/// World-space geometry and material-point velocity of the sampled water surface.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WaterSurfaceSample {
    pub height: f32,
    pub normal: Vec3,
    pub velocity: Vec3,
}

const WAVE_SPEEDS: [f64; 3] = [1.0, 1.37, 1.79];

fn horizontal(v: Vec3) -> Vec2 {
    Vec2::new(v.x, v.z)
}

fn xz_vector(v: Vec2) -> Vec3 {
    Vec3::new(v.x, 0.0, v.y)
}

fn wave_speed(water: &Water3d) -> f32 {
    finite(water.wave_speed, 1.0).clamp(-1024.0, 1024.0)
}

fn ocean_time(speed: f32, seconds: f64) -> f32 {
    let phase = f64::from(speed) * seconds;
    if phase.is_finite() {
        (phase % 1_000_000.0) as f32
    } else {
        0.0
    }
}

struct Gerstner {
    phase: [f32; 3],
    speed: f32,
    amplitude: f32,
    frequency: f32,
}

impl Gerstner {
    fn new(water: &Water3d, seconds: f64) -> Self {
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

    fn evaluate(&self, xz: Vec2) -> (Vec3, Vec3, Vec3, Vec3) {
        let mut position = Vec3::new(xz.x, 0.0, xz.y);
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
            let (sin, cos) = (k * direction.dot(xz) - self.phase[i]).sin_cos();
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

struct SwellMode {
    wave_vector: Vec2,
    angle: f32,
    amplitude: f32,
    angular_speed: f32,
}

struct Swell {
    modes: Vec<SwellMode>,
    choppiness: f32,
    patch: f32,
}

impl Swell {
    // Reconstruct the most energetic GPU swell modes analytically. Sample both the lowest
    // frequency lattice around DC and a window around the JONSWAP peak so large patches
    // (e.g. patch_size = 4096) never miss the dominant swell energy.
    fn new(config: OceanSpectrumConfig, speed: f32, seconds: f64) -> Self {
        const RADIUS: i32 = 6;
        const MAX_MODES: usize = 64;
        let config = config.sanitized();
        let [patch, _, cutoff, _] = config.bands()[0];
        let spacing = TAU / patch;
        let (peak, alpha) = ocean_peak(config.wind_speed, spacing);
        let time = ocean_time(speed, seconds);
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
            let mut visited = std::collections::HashSet::new();
            for (cx, cz) in centers {
                for dz in -RADIUS..=RADIUS {
                    for dx in -RADIUS..=RADIUS {
                        let x = cx + dx;
                        let z = cz + dz;
                        if x.abs() >= half || z.abs() >= half || !visited.insert((x, z)) {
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
                        let angle = random_open(seed ^ 0x68bc21eb) * TAU - omega * time;
                        let gaussian = (-2.0 * random_open(seed ^ 0x02e5be93).ln()).sqrt();
                        // Each traveling wave appears twice in the Hermitian IFFT.
                        let amplitude =
                            density.sqrt() * spacing * gaussian * config.amplitude_scale;
                        modes.push(SwellMode {
                            wave_vector,
                            angle,
                            amplitude,
                            angular_speed: omega * speed,
                        });
                    }
                }
            }
            if modes.len() > MAX_MODES {
                modes.select_nth_unstable_by(MAX_MODES, |a, b| {
                    b.amplitude.abs().total_cmp(&a.amplitude.abs())
                });
                modes.truncate(MAX_MODES);
            }
        }
        Self {
            modes,
            choppiness: config.choppiness,
            patch,
        }
    }

    fn evaluate(&self, xz: Vec2) -> (Vec3, Vec3, Vec3, Vec3) {
        let phase_position = xz % self.patch;
        let mut position = xz_vector(xz);
        let (mut dx, mut dz, mut velocity) = (Vec3::X, Vec3::Z, Vec3::ZERO);
        for mode in &self.modes {
            let direction = xz_vector(mode.wave_vector.normalize()) * self.choppiness;
            let (sin, cos) = (mode.wave_vector.dot(phase_position) + mode.angle).sin_cos();
            position += (Vec3::Y * cos - direction * sin) * mode.amplitude;
            let derivative = (-Vec3::Y * sin - direction * cos) * mode.amplitude;
            dx += derivative * mode.wave_vector.x;
            dz += derivative * mode.wave_vector.y;
            velocity -= derivative * mode.angular_speed;
        }
        (position, dx, dz, velocity)
    }
}

fn ocean_peak(wind: f32, dk: f32) -> (f32, f32) {
    let wind = wind.max(0.05);
    let peak = (0.877 * GRAVITY / wind).max((1.5 * GRAVITY * dk).sqrt());
    let alpha = 0.076 * (peak * wind / (22.0 * GRAVITY)).powf(0.66);
    (peak, alpha)
}

// Matches the swell layer of fft_ocean.wesl, including the capillary dispersion correction.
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
    fn has_surface(&self) -> bool {
        self.infinite_ocean || (self.size.is_finite() && self.size.min_element() > 0.0)
    }

    /// Creates a short-lived foam spray emitter. Use it on the water body or place it near
    /// the player or vessel for a large ocean. Synchronize it before the particle spawn system.
    pub fn default_spray_emitter(&self) -> GpuParticleEmitter3d {
        let mut emitter = GpuParticleEmitter3d {
            max_particles: 4_096,
            lifetime_range: [0.35, 1.1],
            gravity: -Vec3::Y * GRAVITY,
            drag: 0.75,
            wind_influence: 0.06,
            start_size: 0.22,
            end_size: 0.09,
            start_color: Color::rgba(0.85, 0.97, 0.95, 0.8),
            end_color: Color::rgba(0.75, 0.92, 0.91, 0.0),
            depth_collision: true,
            restitution: 0.08,
            soft_depth: 0.12,
            ..Default::default()
        };
        self.sync_spray_emitter(
            &GlobalTransform3d::IDENTITY,
            &WorldWind3d::default(),
            &WorldInteractorState3d::default(),
            &mut emitter,
        );
        emitter
    }

    /// Updates an emitter above this water from the sea state, wind and nearby moving hulls.
    /// `transform` is the emitter's anchor on the mean plane. Returns the estimated local
    /// crest height so the caller can place the emitter's center in the spray layer.
    /// Call once per simulation update to queue bursts from the current hull velocities.
    pub fn sync_spray_emitter(
        &self,
        transform: &GlobalTransform3d,
        wind: &WorldWind3d,
        interactors: &WorldInteractorState3d,
        emitter: &mut GpuParticleEmitter3d,
    ) -> f32 {
        let air_speed = finite(wind.speed, 0.0).clamp(0.0, 80.0);
        let (crest, breaking) = match self.wave_model {
            WaterWaveModel::Gerstner => {
                let waves = Gerstner::new(self, 0.0);
                let steepness = waves.amplitude * waves.frequency;
                (waves.amplitude, (steepness - 0.22).clamp(0.0, 2.0))
            }
            WaterWaveModel::FftSpectrum(config) => {
                let config = config.sanitized();
                let speed = if self.use_world_wind {
                    air_speed
                } else {
                    config.wind_speed
                };
                let (peak, alpha) = ocean_peak(speed, TAU / config.patch_size);
                let crest = if speed > 0.0 {
                    (alpha * 0.35).sqrt() * GRAVITY * config.amplitude_scale / peak.powi(2)
                } else {
                    0.0
                };
                let steepness = crest * peak.powi(2) / GRAVITY * config.choppiness;
                (crest, (steepness * 7.0).min(2.0) * config.foam_strength)
            }
        };
        let crest = crest.min(4.0);
        let region = if self.infinite_ocean {
            Vec2::splat(12.0)
        } else {
            self.size.map(|size| finite(size, 0.0).clamp(0.0, 24.0)) * 0.5
        };
        let rotation = transform.rotation();
        let wake = interactors
            .rows()
            .iter()
            .map(|row| {
                let position = Vec3::from_slice(&row.position_radius);
                let relative = rotation.inverse() * (position - transform.translation());
                let speed =
                    horizontal(rotation.inverse() * Vec3::from_slice(&row.velocity_strength))
                        .length()
                        .min(30.0);
                let radius = (row.position_radius[3] + row.params[0] + row.axis_half_height[3])
                    .clamp(0.25, 32.0);
                let reaches_surface = relative.y.abs() <= radius + crest;
                let within_region = horizontal(relative).abs().cmple(region + radius).all();
                if reaches_surface && within_region {
                    row.params[1].min(4.0) * ((speed - 0.2) / 7.0).clamp(0.0, 1.0)
                } else {
                    0.0
                }
            })
            .sum::<f32>()
            .min(4.0);
        let direction = wind
            .direction
            .try_normalize()
            .unwrap_or_else(|| WorldWind3d::default().direction);
        let drift = rotation.inverse() * xz_vector(direction * (0.18 * air_speed));
        emitter.initial_velocity = drift + Vec3::Y * (1.0 + crest + 0.45 * wake);
        emitter.velocity_spread = Vec3::new(0.65, 0.8, 0.65) * (1.0 + crest);
        emitter.spawn_rate = (65.0 * breaking + 120.0 * wake) * (1.0 + air_speed / 35.0);
        emitter.spawn_shape = GpuParticleSpawnShape3d::Box {
            half_extents: Vec3::new(region.x, (0.35 * crest).max(0.035), region.y),
        };
        crest
    }

    /// Resolves the effective FFT ocean spectrum for this surface, incorporating [`WorldWind3d`]
    /// when `use_world_wind` is enabled and `wind` is supplied.
    pub fn effective_spectrum(
        &self,
        transform: Affine3A,
        wind: Option<WorldWind3d>,
    ) -> Option<OceanSpectrumConfig> {
        match self.wave_model {
            WaterWaveModel::Gerstner => None,
            WaterWaveModel::FftSpectrum(config) => {
                let config = config.sanitized();
                Some(match wind {
                    Some(wind) if self.use_world_wind => {
                        let local_from_world = transform.inverse();
                        if local_from_world.is_finite() {
                            config.with_world_wind(wind, local_from_world)
                        } else {
                            config
                        }
                    }
                    _ => config,
                })
            }
        }
    }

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

    pub(crate) fn evaluate_surface(
        &self,
        transform: Affine3A,
        world_xz: Vec2,
        seconds: f64,
        wind: Option<WorldWind3d>,
    ) -> Option<(Vec2, WaterSurfaceSample)> {
        if !transform.is_finite() || !world_xz.is_finite() || !seconds.is_finite() {
            return None;
        }
        // Match render extraction: reject singular full-affine transforms (including flattened Y scale).
        let det3 = transform.matrix3.determinant();
        if !det3.is_finite() || det3.abs() <= 1e-7 {
            return None;
        }
        let x = transform.transform_vector3(Vec3::X);
        let z = transform.transform_vector3(Vec3::Z);
        let y = transform.transform_vector3(Vec3::Y);
        let solve = |x: Vec2, z: Vec2, rhs: Vec2| {
            let det = x.perp_dot(z);
            if !det.is_finite() || det.abs() <= 1e-7 {
                return None;
            }
            Some(Vec2::new(rhs.perp_dot(z), x.perp_dot(rhs)) / det)
        };
        let mut xz = solve(
            horizontal(x),
            horizontal(z),
            world_xz - horizontal(transform.translation.into()),
        )?;
        let gerstner = Gerstner::new(self, seconds);
        let swell = self
            .effective_spectrum(transform, wind)
            .map(|config| Swell::new(config, wave_speed(self), seconds));
        // Reverse horizontal wave displacement so a hull probe samples at its own world XZ.
        for _ in 0..16 {
            let (position, dx, dz, velocity) = swell
                .as_ref()
                .map_or_else(|| gerstner.evaluate(xz), |swell| swell.evaluate(xz));
            let position = transform.transform_point3(position);
            let dx = transform.transform_vector3(dx);
            let dz = transform.transform_vector3(dz);
            let error = world_xz - horizontal(position);
            if !error.is_finite() || !position.is_finite() {
                break;
            }
            if error.abs().max_element() <= (world_xz.abs().max_element() * 2e-7).max(1e-5) {
                let normal = dz.cross(dx).normalize_or(Vec3::Y);
                let world_velocity = transform.transform_vector3(velocity);
                if !world_velocity.is_finite() || !position.y.is_finite() {
                    return None;
                }
                return Some((
                    // The buoyancy query uses this coordinate for its finite footprint check.
                    if self.infinite_ocean { Vec2::ZERO } else { xz },
                    WaterSurfaceSample {
                        height: position.y,
                        normal: if normal.dot(y) < 0.0 { -normal } else { normal },
                        velocity: world_velocity,
                    },
                ));
            }
            xz += solve(horizontal(dx), horizontal(dz), error)?;
        }
        None
    }
}

#[derive(Clone)]
struct PlanarReflection {
    device: wgpu::Device,
    output: WgpuImageOutput,
}

/// Leases for planar reflection targets rendered by a mirrored camera on the same renderer.
/// Publish its submitted output before rendering the water destination. When a target is missing
/// or its device is retired, the feature uses procedural sky reflection.
#[derive(Default, Resource)]
pub struct WaterPlanarReflections(HashMap<Handle<RenderImage2d>, PlanarReflection>);

impl WaterPlanarReflections {
    pub fn publish(
        &mut self,
        image: Handle<RenderImage2d>,
        output: WgpuImageOutput,
        gpu: &GpuContext,
    ) -> Result<(), WgpuRenderError> {
        if output
            .producer()
            .is_none_or(|producer| producer.ticket().epoch != gpu.epoch())
            || !reflection_is_live(&output)
        {
            return Err(WgpuRenderError::StaleSubmission);
        }
        self.0.insert(
            image,
            PlanarReflection {
                device: gpu.device().clone(),
                output,
            },
        );
        Ok(())
    }

    pub fn remove(&mut self, image: Handle<RenderImage2d>) -> Option<WgpuImageOutput> {
        self.0.remove(&image).map(|reflection| reflection.output)
    }
}

fn reflection_is_live(output: &WgpuImageOutput) -> bool {
    output.native_view().is_some()
        && output.producer().is_some_and(|producer| {
            matches!(
                producer.status(),
                GpuWorkStatus::Pending | GpuWorkStatus::Complete
            )
        })
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct WaterUniform {
    view: ViewUniform,
    inv_view_proj: [[f32; 4]; 4],
    world_from_local: [[f32; 4]; 4],
    normal_from_local: [[f32; 4]; 3],
    world_normal_to_view: [[f32; 4]; 3],
    viewport: [f32; 4],
    scene_bounds: [f32; 4],
    attachment: [f32; 4],
    geometry: [f32; 4],
    phase: [f32; 4],
    shallow: [f32; 4],
    deep: [f32; 4],
    absorption: [f32; 4],
    foam: [f32; 4],
    optical: [f32; 4],
    subsurface: [f32; 4],
    ocean: [f32; 4],
    wave: [f32; 4],
    clipmap: [f32; 4],
    foam_region: [f32; 4],
    control: [u32; 4],
}

const CLIPMAP_RINGS: u32 = 10;
const CLIPMAP_DIAMETER: f32 = 16.0;
const FOAM_LABEL: &str = "nara.world3d.water.foam";
const FOAM_SIZE: u32 = 256;
const FOAM_REACH: f32 = 128.0;
const OCEAN_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const ARRAY_VIEW: wgpu::TextureViewDimension = wgpu::TextureViewDimension::D2Array;
const FILTERED: wgpu::TextureSampleType = wgpu::TextureSampleType::Float { filterable: true };
const OCEAN_TEXTURE_USAGE: wgpu::TextureUsages =
    wgpu::TextureUsages::STORAGE_BINDING.union(wgpu::TextureUsages::TEXTURE_BINDING);

fn ocean_array(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    label: &str,
    resolution: u32,
    usage: wgpu::TextureUsages,
) -> wgpu::TextureView {
    gpu.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: resolution,
            height: resolution,
            depth_or_array_layers: CASCADE_COUNT,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: OCEAN_FORMAT,
        usage: usage | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    })
    .create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(ARRAY_VIEW),
        ..Default::default()
    })
}

fn array_storage_layout(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::WriteOnly,
            format: OCEAN_FORMAT,
            view_dimension: ARRAY_VIEW,
        },
        count: None,
    }
}

fn storage_layout(binding: u32, visibility: wgpu::ShaderStages) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        visibility,
        ..buffer_layout(
            binding,
            wgpu::BufferBindingType::Storage { read_only: true },
        )
    }
}

fn storage_entry(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct GridKey {
    resolution: u32,
    clipmap: bool,
}

impl GridKey {
    fn new(water: Water3d) -> Self {
        Self {
            resolution: if water.infinite_ocean {
                crate::clipmap::ring_resolution(water.subdivisions)
            } else {
                water.subdivisions.clamp(2, 256)
            },
            clipmap: water.infinite_ocean,
        }
    }
}

struct WaterGrid {
    indices: wgpu::Buffer,
    count: u32,
    ring_start: u32,
}

impl WaterGrid {
    fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        key: GridKey,
    ) -> Result<Self, WgpuRenderError> {
        let n = key.resolution;
        let hole = n / 4..n * 3 / 4;
        let mut indices = Vec::with_capacity((6 * n * n) as usize);
        if key.clipmap {
            for z in hole.clone() {
                for x in hole.clone() {
                    indices.extend(grid_cell(x, z, n + 1));
                }
            }
        }
        let ring_start = indices.len() as u32;
        for z in 0..n {
            for x in 0..n {
                if !key.clipmap || !(hole.contains(&x) && hole.contains(&z)) {
                    indices.extend(grid_cell(x, z, n + 1));
                }
            }
        }
        Ok(Self {
            indices: immutable_buffer(
                gpu,
                "nara_water3d_indices",
                wgpu::BufferUsages::INDEX,
                bytemuck::cast_slice(&indices),
            )?,
            count: indices.len() as u32,
            ring_start,
        })
    }
}

struct WaterGpu {
    pipeline: SurfacePipeline,
    lighting: WorldLighting,
    uniform: Option<wgpu::Buffer>,
    bindings: VecDeque<WaterBindings>,
    sampler: wgpu::Sampler,
    ocean_sampler: wgpu::Sampler,
    flat_ocean: wgpu::TextureView,
    grids: HashMap<GridKey, WaterGrid>,
    ocean_compute: Option<OceanCompute>,
    oceans: HashMap<Entity, OceanMaps>,
    recycled_ocean: Option<RecycledOcean>,
    foam: FoamCompute,
    foam_frames: Vec<FoamFrame>,
    interactors: WorldInteractorGpuBuffer,
}

impl WaterGpu {
    fn new(gpu: &mut RenderFeature3dPrepare<'_, '_>) -> Self {
        let device = gpu.device();
        let fragment = wgpu::ShaderStages::FRAGMENT;
        let both = wgpu::ShaderStages::VERTEX_FRAGMENT;
        let texture =
            |binding, stage, ty| texture_layout(binding, stage, ty, wgpu::TextureViewDimension::D2);
        let lighting = WorldLighting::new(device);
        let pipeline = SurfacePipeline::new(
            device,
            "nara_water3d",
            WATER_3D,
            &[
                wgpu::BindGroupLayoutEntry {
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: wgpu::BufferSize::new(size_of::<WaterUniform>() as u64),
                    },
                    ..buffer_layout(0, wgpu::BufferBindingType::Uniform)
                },
                texture(
                    1,
                    fragment,
                    wgpu::TextureSampleType::Float { filterable: false },
                ),
                texture(2, fragment, wgpu::TextureSampleType::Depth),
                texture(3, fragment, FILTERED),
                sampler_layout(4, fragment, wgpu::SamplerBindingType::Filtering),
                texture_layout(5, both, FILTERED, ARRAY_VIEW),
                texture_layout(6, fragment, FILTERED, ARRAY_VIEW),
                sampler_layout(7, both, wgpu::SamplerBindingType::Filtering),
                texture_layout(8, fragment, FILTERED, ARRAY_VIEW),
                storage_layout(9, both),
            ],
            &lighting.layout,
        );
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nara_water3d_clamp"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let ocean_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nara_ocean_repeat"),
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            pipeline,
            lighting,
            uniform: None,
            bindings: VecDeque::new(),
            sampler,
            ocean_sampler,
            flat_ocean: hdr_storage_image(
                gpu,
                "nara_water3d_fallback",
                Extent2d {
                    width: 1,
                    height: 1,
                },
                wgpu::TextureUsages::empty(),
            )
            .texture()
            .create_view(&wgpu::TextureViewDescriptor {
                dimension: Some(ARRAY_VIEW),
                ..Default::default()
            }),
            grids: HashMap::new(),
            ocean_compute: None,
            oceans: HashMap::new(),
            recycled_ocean: None,
            foam: FoamCompute::new(gpu),
            foam_frames: Vec::new(),
            interactors: WorldInteractorGpuBuffer::new(gpu.gpu_context()),
        }
    }

    fn retain_oceans(&mut self, world: &World, frame: &RenderFramePacket) {
        let uses_fft = |entity| {
            world
                .get::<Water3d>(entity)
                .is_some_and(|water| matches!(water.wave_model, WaterWaveModel::FftSpectrum(_)))
        };
        let frame = (frame.source_generation(), frame.frame_index());
        self.recycled_ocean = self.recycled_ocean.take().filter(|slot| {
            world.get::<Water3d>(slot.entity).is_some()
                && (slot.frame == frame || uses_fft(slot.entity))
        });
        let mut obsolete = self.oceans.extract_if(|entity, _| !uses_fft(*entity));
        if let Some(first) = obsolete.next() {
            self.bindings.clear();
            self.recycled_ocean = std::iter::once(first)
                .chain(obsolete)
                .filter(|(entity, _)| world.get::<Water3d>(*entity).is_some())
                .min_by_key(|(entity, _)| *entity)
                .map(|(entity, mut maps)| {
                    maps.spectrum = None;
                    maps.initialization = GpuInitialization::default();
                    RecycledOcean {
                        entity,
                        maps,
                        frame,
                    }
                });
        }
        for maps in self.oceans.values_mut() {
            maps.updated = false;
        }
    }

    fn grid(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        key: GridKey,
    ) -> Result<&WaterGrid, WgpuRenderError> {
        use std::collections::hash_map::Entry;
        Ok(match self.grids.entry(key) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(WaterGrid::new(gpu, key)?),
        })
    }

    fn ocean(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        entity: Entity,
        config: OceanSpectrumConfig,
        time: f32,
    ) -> Result<&OceanMaps, WgpuRenderError> {
        let compute = self
            .ocean_compute
            .get_or_insert_with(|| OceanCompute::new(gpu.device()));
        if self
            .oceans
            .get(&entity)
            .is_some_and(|maps| maps.resolution != config.resolution)
        {
            self.oceans.remove(&entity);
            self.bindings.clear();
        }
        let maps = self.oceans.entry(entity).or_insert_with(|| {
            if self
                .recycled_ocean
                .as_ref()
                .is_some_and(|slot| slot.entity == entity)
                && let Some(RecycledOcean { mut maps, .. }) = self.recycled_ocean.take()
                && maps.resolution == config.resolution
            {
                maps.updated = false;
                return maps;
            }
            OceanMaps::new(gpu, compute, config.resolution)
        });
        if !maps.updated {
            maps.update(gpu, compute, config, time)?;
            maps.updated = true;
        }
        Ok(maps)
    }

    fn foam_targets(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        view: RenderViewId,
        pending: &mut [PendingWater],
        history_reset: bool,
    ) -> Result<FoamTargets, WgpuRenderError> {
        let extent = Extent2d {
            width: FOAM_SIZE,
            height: FOAM_SIZE,
        };
        let mut descriptor = PooledTextureDescriptor::target(extent, OCEAN_FORMAT);
        descriptor.size.depth_or_array_layers = u32::try_from(pending.len())
            .map_err(|_| WgpuRenderError::Capacity("water foam layers"))?;
        descriptor.view_dimension = Some(ARRAY_VIEW);
        descriptor.usage = OCEAN_TEXTURE_USAGE | wgpu::TextureUsages::COPY_SRC;
        let pair = match gpu.acquire_persistent_texture(view, FOAM_LABEL, descriptor, history_reset)
        {
            Ok(pair) => pair,
            Err(WgpuRenderError::TargetsBusy) => {
                return Ok(FoamTargets {
                    current: self.flat_ocean.clone(),
                    previous: self.flat_ocean.clone(),
                    current_residency: Weak::new(),
                    previous_residency: None,
                    writable: false,
                });
            }
            Err(error) => return Err(error),
        };
        let targets = FoamTargets {
            current: pair.current.clone(),
            previous: pair
                .prev
                .cloned()
                .unwrap_or_else(|| self.flat_ocean.clone()),
            current_residency: pair.current_residency,
            previous_residency: pair.prev_residency,
            writable: true,
        };
        self.foam_frames
            .retain(|frame| frame.residency.strong_count() != 0);
        if pair.history_valid
            && let Some(previous) = &targets.previous_residency
            && let Some(frame) = self
                .foam_frames
                .iter()
                .find(|frame| frame.residency.ptr_eq(previous))
        {
            for draw in pending.iter_mut() {
                if let Some((index, tile)) = frame.tiles.iter().enumerate().find(|(_, tile)| {
                    tile.entity == draw.entity
                        && tile.world_from_local == draw.foam.world_from_local
                }) {
                    draw.foam.previous_region = tile.region;
                    draw.foam.layers[1] = index as u32 + 1;
                    // Reset crest foam channel if switching between Gerstner and FFT while keeping wake trail.
                    let is_fft = (draw.foam.layers[2] & 1) != 0;
                    if is_fft && tile.is_fft {
                        draw.foam.layers[2] |= 2;
                    }
                }
            }
        }
        let frame = if let Some(index) = self
            .foam_frames
            .iter()
            .position(|frame| frame.residency.ptr_eq(&targets.current_residency))
        {
            &mut self.foam_frames[index]
        } else {
            self.foam_frames.push(FoamFrame {
                residency: targets.current_residency.clone(),
                tiles: Vec::new(),
            });
            self.foam_frames.last_mut().expect("current foam frame")
        };
        // Associate coordinates with the writable lease. A rejected encoder never publishes
        // that lease as previous, so a retry cannot read this frame's uncommitted region.
        frame.tiles.clear();
        frame.tiles.extend(pending.iter().map(|draw| FoamTile {
            entity: draw.entity,
            world_from_local: draw.foam.world_from_local,
            region: draw.foam.region,
            is_fft: (draw.foam.layers[2] & 1) != 0,
        }));
        Ok(targets)
    }
}

const OCEAN_LABEL: &str = "nara_ocean_spectrum";

struct RecycledOcean {
    entity: Entity,
    maps: OceanMaps,
    frame: (RenderFrameSourceGeneration, u64),
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct OceanUniform {
    resolution: u32,
    seed: u32,
    seconds: f32,
    choppiness: f32,
    wind_direction: [f32; 2],
    wind_speed: f32,
    amplitude_scale: f32,
    foam_threshold: f32,
    padding: [f32; 3],
    bands: [[f32; 4]; CASCADE_COUNT as usize],
}

struct OceanCompute {
    layout: wgpu::BindGroupLayout,
    init: wgpu::ComputePipeline,
    update: [wgpu::ComputePipeline; 4],
}

impl OceanCompute {
    fn new(device: &wgpu::Device) -> Self {
        let buffer = |binding, ty| wgpu::BindGroupLayoutEntry {
            visibility: wgpu::ShaderStages::COMPUTE,
            ..buffer_layout(binding, ty)
        };
        let storage = wgpu::BufferBindingType::Storage { read_only: false };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(OCEAN_LABEL),
            entries: &[
                buffer(0, wgpu::BufferBindingType::Uniform),
                buffer(1, storage),
                buffer(2, storage),
                array_storage_layout(3),
                array_storage_layout(4),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(OCEAN_LABEL),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let shader = shader_module(device, OCEAN_LABEL, FFT_OCEAN_3D);
        let pipeline = |entry| compute_pipeline(device, &shader, Some(&pipeline_layout), entry);
        Self {
            layout,
            init: pipeline("init_h0"),
            update: [
                "evolve_spectrum",
                "ifft_rows",
                "ifft_cols",
                "pack_ocean_maps",
            ]
            .map(pipeline),
        }
    }
}

struct OceanMaps {
    resolution: u32,
    displacement: wgpu::TextureView,
    normal: wgpu::TextureView,
    uniform: wgpu::Buffer,
    bindings: wgpu::BindGroup,
    spectrum: Option<(u32, f32, f32, Vec2)>,
    initialization: GpuInitialization,
    updated: bool,
}

impl OceanMaps {
    fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        compute: &OceanCompute,
        resolution: u32,
    ) -> Self {
        let displacement = ocean_array(
            gpu,
            "nara_ocean_displacement",
            resolution,
            OCEAN_TEXTURE_USAGE,
        );
        let normal = ocean_array(gpu, "nara_ocean_normal", resolution, OCEAN_TEXTURE_USAGE);
        let uniform = uniform_buffer::<OceanUniform>(gpu, OCEAN_LABEL);
        let mut storage = |label, stride| {
            gpu.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size: u64::from(CASCADE_COUNT * resolution * resolution) * stride,
                usage: wgpu::BufferUsages::STORAGE,
                mapped_at_creation: false,
            })
        };
        let spectrum = storage("nara_ocean_h0", 16);
        let coefficients = storage("nara_ocean_coefficients", 32);
        let bindings = gpu.device().create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(OCEAN_LABEL),
            layout: &compute.layout,
            entries: &[
                uniform_entry::<OceanUniform>(&uniform, 0),
                storage_entry(1, &spectrum),
                storage_entry(2, &coefficients),
                texture_entry(3, &displacement),
                texture_entry(4, &normal),
            ],
        });
        Self {
            resolution,
            displacement,
            normal,
            uniform,
            bindings,
            spectrum: None,
            initialization: GpuInitialization::default(),
            updated: false,
        }
    }

    fn update(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        compute: &OceanCompute,
        config: OceanSpectrumConfig,
        seconds: f32,
    ) -> Result<(), WgpuRenderError> {
        let uniform = OceanUniform {
            resolution: config.resolution,
            seed: config.seed,
            seconds,
            choppiness: config.choppiness,
            wind_direction: config.wind_direction.to_array(),
            wind_speed: config.wind_speed,
            amplitude_scale: config.amplitude_scale,
            foam_threshold: config.foam_threshold,
            padding: [0.0; 3],
            bands: config.bands(),
        };
        copy_uniform(gpu, OCEAN_LABEL, &self.uniform, &uniform)?;
        let spectrum = (
            config.seed,
            config.patch_size,
            config.wind_speed,
            config.wind_direction,
        );
        if self.spectrum != Some(spectrum) {
            self.spectrum = Some(spectrum);
            self.initialization = GpuInitialization::default();
        }
        let tiles = self.resolution.div_ceil(8);
        self.initialization.run(gpu, |gpu| {
            let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("nara_ocean_init"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&compute.init);
            pass.set_bind_group(0, &self.bindings, &[]);
            pass.dispatch_workgroups(tiles, tiles, CASCADE_COUNT);
        });
        let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some(OCEAN_LABEL),
            timestamp_writes: None,
        });
        for (pipeline, (x, y)) in compute.update.iter().zip([
            (tiles, tiles),
            (self.resolution, 1),
            (self.resolution, 1),
            (tiles, tiles),
        ]) {
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, &self.bindings, &[]);
            pass.dispatch_workgroups(x, y, CASCADE_COUNT);
        }
        Ok(())
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct FoamUniform {
    world_from_local: [[f32; 4]; 4],
    up: [f32; 4],
    region: [f32; 4],
    previous_region: [f32; 4],
    patch_inv: [f32; 4],
    drift_time: [f32; 4],
    layers: [u32; 4],
}

struct FoamCompute {
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::ComputePipeline,
    uniform: wgpu::Buffer,
}

impl FoamCompute {
    fn new(gpu: &mut RenderFeature3dPrepare<'_, '_>) -> Self {
        let device = gpu.device();
        let compute = wgpu::ShaderStages::COMPUTE;
        let image = |binding| texture_layout(binding, compute, FILTERED, ARRAY_VIEW);
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(FOAM_LABEL),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    visibility: compute,
                    ..buffer_layout(5, wgpu::BufferBindingType::Uniform)
                },
                image(6),
                array_storage_layout(7),
                image(8),
                image(9),
                sampler_layout(10, compute, wgpu::SamplerBindingType::Filtering),
                storage_layout(11, compute),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(FOAM_LABEL),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let shader = shader_module(device, FOAM_LABEL, FFT_OCEAN_3D);
        Self {
            layout,
            pipeline: compute_pipeline(device, &shader, Some(&pipeline_layout), "update_foam"),
            uniform: uniform_buffer::<FoamUniform>(gpu, FOAM_LABEL),
        }
    }

    fn update(
        &self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        bindings: &wgpu::BindGroup,
        uniform: &FoamUniform,
    ) -> Result<(), WgpuRenderError> {
        copy_uniform(gpu, FOAM_LABEL, &self.uniform, uniform)?;
        let mut pass = gpu.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some(FOAM_LABEL),
            timestamp_writes: None,
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, bindings, &[]);
        pass.dispatch_workgroups(FOAM_SIZE / 8, FOAM_SIZE / 8, 1);
        Ok(())
    }
}

struct FoamTargets {
    current: wgpu::TextureView,
    previous: wgpu::TextureView,
    current_residency: Weak<()>,
    previous_residency: Option<Weak<()>>,
    writable: bool,
}

struct FoamTile {
    entity: Entity,
    world_from_local: [[f32; 4]; 4],
    region: [f32; 4],
    is_fft: bool,
}

struct FoamFrame {
    residency: Weak<()>,
    tiles: Vec<FoamTile>,
}

fn foam_region(water: Water3d, eye: Vec2) -> [f32; 4] {
    let (extent, center) = if water.infinite_ocean {
        (Vec2::splat(FOAM_REACH), eye)
    } else {
        let extent = water.size.clamp(Vec2::splat(0.01), Vec2::splat(FOAM_REACH));
        let limit = ((water.size - extent) * 0.5).max(Vec2::ZERO);
        (extent, eye.clamp(-limit, limit))
    };
    let step = extent / FOAM_SIZE as f32;
    let origin = (center / step).floor() * step - extent * 0.5;
    [origin.x, origin.y, extent.x.recip(), extent.y.recip()]
}

struct WaterBindings {
    // Color, depth, reflection, displacement, normal, current foam and previous foam.
    textures: [wgpu::TextureView; 7],
    residency: [Option<Weak<()>>; 4],
    group: wgpu::BindGroup,
    foam: wgpu::BindGroup,
}

impl WaterBindings {
    fn new(
        device: &wgpu::Device,
        state: &WaterGpu,
        uniforms: &wgpu::Buffer,
        textures: [wgpu::TextureView; 7],
        residency: [Option<Weak<()>>; 4],
    ) -> Self {
        let [
            color,
            depth,
            reflection,
            displacement,
            normal,
            foam,
            previous,
        ] = &textures;
        let entries = [
            uniform_entry::<WaterUniform>(uniforms, 0),
            texture_entry(1, color),
            texture_entry(2, depth),
            texture_entry(3, reflection),
            sampler_entry(4, &state.sampler),
            texture_entry(5, displacement),
            texture_entry(6, normal),
            sampler_entry(7, &state.ocean_sampler),
            texture_entry(8, foam),
            storage_entry(9, state.interactors.buffer()),
        ];
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nara_water3d"),
            layout: &state.pipeline.bindings,
            entries: &entries,
        });
        let compute = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(FOAM_LABEL),
            layout: &state.foam.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 5,
                    ..uniform_entry::<FoamUniform>(&state.foam.uniform, 0)
                },
                texture_entry(6, previous),
                texture_entry(7, foam),
                texture_entry(8, displacement),
                texture_entry(9, normal),
                sampler_entry(10, &state.ocean_sampler),
                storage_entry(11, state.interactors.buffer()),
            ],
        });
        Self {
            textures,
            residency,
            group,
            foam: compute,
        }
    }

    fn matches(
        &self,
        textures: &[wgpu::TextureView; 7],
        residency: &[Option<Weak<()>>; 4],
    ) -> bool {
        self.textures == *textures
            && self
                .residency
                .iter()
                .zip(residency)
                .all(|(a, b)| match (a, b) {
                    (Some(a), Some(b)) => a.ptr_eq(b),
                    (None, None) => true,
                    _ => false,
                })
    }
}

struct WaterDraw {
    entity: Entity,
    foam: wgpu::TextureView,
    foam_layer: u32,
    bindings: wgpu::BindGroup,
    index: wgpu::Buffer,
    count: u32,
    ring_start: u32,
    ring_count: u32,
    uniform_offset: u32,
}

struct PendingWater {
    entity: Entity,
    grid: GridKey,
    uniform: WaterUniform,
    foam: FoamUniform,
    reflection: Option<wgpu::TextureView>,
    spectrum: Option<OceanSpectrumConfig>,
    time: f32,
}

/// Composites water with the opaque scene's color and single-sample reverse-Z depth snapshots.
#[derive(Default)]
pub struct WaterFeature3d {
    extraction: SurfaceExtraction<Water3d>,
    reflections: HashMap<Handle<RenderImage2d>, PlanarReflection>,
    elapsed: f64,
    interactors: Vec<GpuWorldInteractor3d>,
    interactors_uploaded: bool,
    gpu: Option<WaterGpu>,
    world_id: Option<WorldId>,
    pipeline: Option<wgpu::RenderPipeline>,
    lighting: Option<wgpu::BindGroup>,
    bytes: Vec<u8>,
    pending: Vec<PendingWater>,
    draws: Vec<WaterDraw>,
}

impl WaterFeature3d {
    /// Current prepared FFT displacement and normal/Jacobian views for an entity.
    /// Layers are ordered swell, mid waves, capillary. XYZ is water-local displacement or
    /// an upward local normal. Alpha is instantaneous whitecap coverage or the Jacobian.
    pub fn ocean_maps(&self, entity: Entity) -> Option<(&wgpu::TextureView, &wgpu::TextureView)> {
        let maps = self.gpu.as_ref()?.oceans.get(&entity)?;
        maps.updated.then_some((&maps.displacement, &maps.normal))
    }

    /// Foam prepared for the active view, with one layer per visible water surface.
    /// Use during `prepare` or `record` to encode a copy into the same submission.
    /// Red is crest history and green is wake history.
    pub fn foam_history(&self, entity: Entity) -> Option<(&wgpu::TextureView, u32)> {
        self.draws
            .iter()
            .find(|draw| draw.entity == entity)
            .map(|draw| (&draw.foam, draw.foam_layer))
    }
}

impl RenderFeature3d for WaterFeature3d {
    fn shared_texture_inputs(&self) -> &'static [&'static str] {
        &[nara_render_3d::CLOUD_SHADOW_LABEL]
    }

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.extraction
            .view_layers
            .get(&view.id)
            .is_some_and(|mask| {
                self.extraction.surfaces.iter().any(|surface| {
                    let water = surface.component;
                    mask.intersects(water.render_layers) && water.has_surface()
                })
            })
    }

    fn needs_shadow_cascades(&self) -> bool {
        true
    }

    fn needs_scene_color(&self) -> bool {
        true
    }
    fn needs_opaque_depth(&self) -> bool {
        true
    }

    fn extract(&mut self, world: &World, frame: &RenderFramePacket) {
        self.extraction.capture(world, frame);
        self.elapsed = water_elapsed(world, frame);
        self.draws.clear();
        self.interactors.clear();
        if let Some(interactors) = world.get_resource::<WorldInteractorState3d>() {
            self.interactors.extend_from_slice(interactors.rows());
        }
        self.interactors_uploaded = false;
        if let Some(gpu) = &mut self.gpu {
            if self.world_id == Some(world.id()) {
                gpu.retain_oceans(world, frame);
            } else {
                gpu.bindings.clear();
                gpu.oceans.clear();
                gpu.recycled_ocean = None;
                gpu.foam_frames.clear();
            }
        }
        self.world_id = Some(world.id());
        self.reflections.clear();
        if let Some(reflections) = world.get_resource::<WaterPlanarReflections>() {
            for surface in &self.extraction.surfaces {
                if let Some(handle) = surface.component.planar_reflection
                    && RenderTarget::Image(handle) != frame.logical_target()
                    && RenderTarget::Image(handle) != frame.target().logical_id()
                    && let Some(reflection) = reflections.0.get(&handle)
                    && reflection_is_live(&reflection.output)
                {
                    self.reflections
                        .entry(handle)
                        .or_insert_with(|| reflection.clone());
                }
            }
        }
    }

    fn prepare(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.pipeline = None;
        self.draws.clear();
        self.lighting = None;
        self.pending.clear();
        let Some(&mask) = self.extraction.view_layers.get(&view.view.id) else {
            return Ok(());
        };
        let view_uniform = ViewUniform::new(view);
        let world_normal_to_view = padded_mat3(view_normal_matrix(view));
        let vp = view.viewport;
        let viewport = [
            vp.physical_x as f32,
            vp.physical_y as f32,
            vp.physical_width as f32,
            vp.physical_height as f32,
        ];
        let width = view.attachment_extent.width as f32;
        let height = view.attachment_extent.height as f32;
        let seconds = (f64::from(view.temporal.time_seconds) % 2048.0) as f32;
        let delta = view.temporal.delta_seconds.clamp(0.0, 3_600.0);
        let interactor_count = self.interactors.len() as u32;
        for surface in &self.extraction.surfaces {
            let water = surface.component;
            if !mask.intersects(water.render_layers) || !water.has_surface() {
                continue;
            }
            let reflection = water
                .planar_reflection
                .and_then(|handle| self.reflections.get(&handle))
                .filter(|reflection| &reflection.device == gpu.device())
                .and_then(|reflection| reflection.output.native_view().cloned());
            let grid = GridKey::new(water);
            let time = ocean_time(wave_speed(&water), self.elapsed);
            let waves = Gerstner::new(&water, self.elapsed);
            let reflection_mode = if reflection.is_some() {
                if water.planar_reflection_flip_x {
                    -1.0
                } else {
                    1.0
                }
            } else {
                0.0
            };
            let spectrum = match water.wave_model {
                WaterWaveModel::Gerstner => None,
                WaterWaveModel::FftSpectrum(config) => {
                    let config = config.sanitized();
                    Some(if water.use_world_wind {
                        config.with_world_wind(view.wind.params, surface.local_from_world)
                    } else {
                        config
                    })
                }
            };
            let patches = spectrum.map_or(Vec3::ZERO, |config| {
                Vec3::from_array(config.bands().map(|[patch, _, _, _]| patch.recip()))
            });
            let drift = if let Some(config) = spectrum {
                config.wind_direction * config.wind_speed
            } else if water.use_world_wind {
                let wind = OceanSpectrumConfig::default()
                    .with_world_wind(view.wind.params, surface.local_from_world);
                wind.wind_direction * wind.wind_speed
            } else {
                Vec2::ZERO
            } * 0.035;
            let eye = horizontal(
                surface
                    .local_from_world
                    .transform_point3(view.camera_position),
            );
            let eye = eye.map(|coordinate| finite(coordinate, 0.0));
            let step = CLIPMAP_DIAMETER / grid.resolution as f32;
            let reach = CLIPMAP_DIAMETER * 0.5 * (1 << (CLIPMAP_RINGS - 1)) as f32;
            let world_from_local = Mat4::from(surface.world_from_local).to_cols_array_2d();
            let normal_from_local = Mat3::from(surface.local_from_world.matrix3).transpose();
            let region = foam_region(water, eye);
            let threshold = spectrum.map_or(0.0, |config| config.foam_threshold);
            let fft = u32::from(spectrum.is_some());
            let layer = self.pending.len() as u32;
            let size = if grid.clipmap {
                Vec2::splat(CLIPMAP_DIAMETER)
            } else {
                water.size
            };
            let uniform = WaterUniform {
                view: view_uniform,
                inv_view_proj: view.inv_view_proj.to_cols_array_2d(),
                world_from_local,
                normal_from_local: padded_mat3(normal_from_local),
                world_normal_to_view,
                viewport,
                scene_bounds: view.scene_color_bounds.to_array(),
                attachment: [width, height, width.recip(), height.recip()],
                geometry: [size.x, size.y, grid.resolution as f32, waves.amplitude],
                phase: [
                    waves.phase[0],
                    waves.phase[1],
                    waves.phase[2],
                    waves.frequency,
                ],
                shallow: rgb(water.shallow_color).extend(0.0).to_array(),
                deep: rgb(water.deep_color).extend(0.0).to_array(),
                absorption: water
                    .absorption
                    .map(|value| finite(value, 0.0).max(0.0))
                    .extend(0.0)
                    .to_array(),
                foam: rgb(water.foam_color)
                    .extend(finite(water.foam_depth, 0.35).max(0.0))
                    .to_array(),
                optical: [
                    finite(water.refraction_strength, 0.025).clamp(0.0, 1.0),
                    finite(water.fresnel_f0, 0.02).clamp(0.0, 1.0),
                    finite(water.roughness, 0.16).clamp(0.045, 1.0),
                    reflection_mode,
                ],
                subsurface: rgb(water.subsurface_color).extend(0.0).to_array(),
                ocean: patches
                    .extend(spectrum.map_or(0.0, |config| config.foam_strength))
                    .to_array(),
                wave: [
                    threshold,
                    seconds,
                    spectrum.map_or(0.0, |config| config.caustic_strength),
                    spectrum.map_or(0.0, |config| config.resolution as f32),
                ],
                clipmap: [eye.x, eye.y, step, reach],
                foam_region: region,
                control: [
                    fft,
                    layer,
                    interactor_count,
                    if grid.clipmap { CLIPMAP_RINGS } else { 0 },
                ],
            };
            let foam = FoamUniform {
                world_from_local,
                up: normal_from_local
                    .y_axis
                    .normalize_or(Vec3::Y)
                    .extend(threshold)
                    .to_array(),
                region,
                previous_region: [0.0; 4],
                patch_inv: patches
                    .extend(finite(water.foam_decay_rate, 0.85).clamp(0.0, 32.0))
                    .to_array(),
                drift_time: [drift.x, drift.y, delta, seconds],
                layers: [layer, 0, fft, interactor_count],
            };
            self.pending.push(PendingWater {
                entity: surface.entity,
                grid,
                uniform,
                foam,
                reflection,
                spectrum,
                time,
            });
        }
        if self.pending.is_empty() {
            return Ok(());
        }
        let (Some(color), Some(depth)) = (view.opaque_scene_color, view.opaque_depth) else {
            return Err(WgpuRenderError::InvalidTarget(
                "Water3d requires opaque color and depth snapshots",
            ));
        };
        let state = self.gpu.get_or_insert_with(|| WaterGpu::new(gpu));
        if !self.interactors_uploaded && !self.interactors.is_empty() {
            let rows = bytemuck::cast_slice(&self.interactors);
            let upload =
                gpu.upload_buffer("nara_water_interactors", wgpu::BufferUsages::COPY_SRC, rows)?;
            gpu.encoder().copy_buffer_to_buffer(
                &upload,
                0,
                state.interactors.buffer(),
                0,
                rows.len() as u64,
            );
            self.interactors_uploaded = true;
        }
        let targets = state.foam_targets(
            gpu,
            view.view.id,
            &mut self.pending,
            view.temporal.history_reset,
        )?;
        let stride = size_of::<WaterUniform>()
            .next_multiple_of(gpu.device().limits().min_uniform_buffer_offset_alignment as usize);
        let size = stride
            .checked_mul(self.pending.len())
            .and_then(|bytes| u32::try_from(bytes).ok())
            .ok_or(WgpuRenderError::Capacity("water uniforms"))?;
        if u64::from(size) > gpu.device().limits().max_buffer_size {
            return Err(WgpuRenderError::Capacity("water uniforms"));
        }
        if state
            .uniform
            .as_ref()
            .is_none_or(|buffer| buffer.size() < u64::from(size))
        {
            state.uniform = Some(gpu.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_water3d_uniforms"),
                size: u64::from(size),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
            state.bindings.clear();
        }
        let uniforms = state.uniform.as_ref().unwrap().clone();
        self.bytes.clear();
        self.bytes.resize(size as usize, 0);
        for (index, draw) in self.pending.iter().enumerate() {
            self.bytes[index * stride..index * stride + size_of::<WaterUniform>()]
                .copy_from_slice(bytemuck::bytes_of(&draw.uniform));
        }
        let source = gpu.upload_buffer(
            "nara_water3d_upload",
            wgpu::BufferUsages::COPY_SRC,
            &self.bytes,
        )?;
        gpu.encoder()
            .copy_buffer_to_buffer(&source, 0, &uniforms, 0, u64::from(size));
        self.lighting = Some(state.lighting.prepare(gpu, view)?);
        state.bindings.retain(|entry| {
            entry
                .residency
                .iter()
                .flatten()
                .all(|token| token.strong_count() != 0)
        });
        self.pipeline = Some(
            state
                .pipeline
                .pipeline(gpu.device(), "nara_water3d", view.into()),
        );
        for (ordinal, draw) in self.pending.drain(..).enumerate() {
            let grid = state.grid(gpu, draw.grid)?;
            let index = grid.indices.clone();
            let count = grid.count;
            let ring_start = grid.ring_start;
            let (displacement, normal) = if let Some(config) = draw.spectrum {
                let maps = state.ocean(gpu, draw.entity, config, draw.time)?;
                (maps.displacement.clone(), maps.normal.clone())
            } else {
                (state.flat_ocean.clone(), state.flat_ocean.clone())
            };
            let textures = [
                color.clone(),
                depth.clone(),
                draw.reflection.unwrap_or_else(|| color.clone()),
                displacement,
                normal,
                targets.current.clone(),
                targets.previous.clone(),
            ];
            let residency = [
                view.opaque_scene_color_residency.clone(),
                view.opaque_depth_residency.clone(),
                targets.writable.then(|| targets.current_residency.clone()),
                targets.previous_residency.clone(),
            ];
            let binding = state
                .bindings
                .iter()
                .position(|entry| entry.matches(&textures, &residency))
                .and_then(|index| state.bindings.remove(index))
                .unwrap_or_else(|| {
                    WaterBindings::new(gpu.device(), state, &uniforms, textures, residency)
                });
            if targets.writable {
                state.foam.update(gpu, &binding.foam, &draw.foam)?;
            }
            let bindings = binding.group.clone();
            if state.bindings.len() == 256 {
                state.bindings.pop_front();
            }
            state.bindings.push_back(binding);
            self.draws.push(WaterDraw {
                entity: draw.entity,
                foam: targets.current.clone(),
                foam_layer: draw.foam.layers[0],
                bindings,
                index,
                count,
                ring_start,
                ring_count: draw.uniform.control[3],
                uniform_offset: (ordinal * stride) as u32,
            });
        }
        Ok(())
    }

    fn record(
        &mut self,
        _: &RenderFeature3dView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        if let Some(pipeline) = &self.pipeline {
            pass.set_pipeline(pipeline);
            if let Some(lighting) = &self.lighting {
                pass.set_bind_group(1, lighting, &[]);
            }
            for draw in &self.draws {
                pass.set_bind_group(0, &draw.bindings, &[draw.uniform_offset]);
                pass.set_index_buffer(draw.index.slice(..), wgpu::IndexFormat::Uint32);
                pass.draw_indexed(0..draw.count, 0, 0..1);
                if draw.ring_count > 1 {
                    pass.draw_indexed(draw.ring_start..draw.count, 0, 1..draw.ring_count);
                }
            }
        }
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.pipeline = None;
        self.draws.clear();
        self.pending.clear();
        self.reflections.clear();
        self.gpu = None;
        self.lighting = None;
    }
}

fn view_normal_matrix(view: &RenderFeature3dView<'_>) -> Mat3 {
    if let Some(matrix) = view
        .view
        .mapping_3d()
        .and_then(|mapping| mapping.world_to_view_normal_matrix())
    {
        return matrix;
    }
    let near = view.inv_view_proj.project_point3(Vec3::Z);
    let right = (view.inv_view_proj.project_point3(Vec3::X + Vec3::Z) - near).normalize_or(Vec3::X);
    let up = (view.inv_view_proj.project_point3(Vec3::Y + Vec3::Z) - near).normalize_or(Vec3::Y);
    Mat3::from_cols(right, up, right.cross(up)).transpose()
}

#[cfg(test)]
mod sampling_tests {
    use super::*;

    #[test]
    fn sample_recovers_displaced_coordinates_height_normal_and_velocity() {
        let water = Water3d {
            wave_amplitude: 0.3,
            ..Default::default()
        };
        let t = 0.75;
        let xz = Vec2::new(1.3, -0.75);
        let waves = Gerstner::new(&water, t);
        let (point, dx, dz, _) = waves.evaluate(xz);
        let transform = Affine3A::from_translation(Vec3::new(4.0, 3.0, -2.0));
        let world = transform.transform_point3(point);
        let sample = water
            .sample_transformed_surface(transform, Vec2::new(world.x, world.z), t)
            .unwrap();
        assert!((sample.height - world.y).abs() < 1e-5);
        assert!(sample.normal.abs_diff_eq(dz.cross(dx).normalize(), 1e-5));
        let before = Gerstner::new(&water, t - 0.001).evaluate(xz).0;
        let after = Gerstner::new(&water, t + 0.001).evaluate(xz).0;
        assert!(sample.velocity.abs_diff_eq((after - before) / 0.002, 1e-4));
    }

    #[test]
    fn sample_rejects_singular_flattened_transform_and_keeps_extreme_time_finite() {
        let water = Water3d {
            wave_amplitude: 0.3,
            ..Default::default()
        };
        let flattened = Affine3A::from_scale(Vec3::new(1.0, 0.0, 1.0));
        assert!(
            water
                .sample_transformed_surface(flattened, Vec2::ZERO, 1.0)
                .is_none()
        );
        let extreme = water.sample_surface(Vec2::new(2.0, -1.0), f32::MAX);
        assert!(extreme.height.is_finite());
        assert!(extreme.normal.is_finite());
        assert!(extreme.velocity.is_finite());
    }

    #[test]
    fn water_clock_tracks_fixed_time_across_discard_excess_hitches() {
        use std::time::Duration;
        let mut app = nara_app::App::new();
        // Default DiscardExcess drops backlog beyond max_steps_per_frame during a 250ms hitch.
        app.update_with_delta(Duration::from_millis(250)).unwrap();
        let world = app.world();
        let real = *world.resource::<nara_app::RealTime>();
        let fixed = *world.resource::<nara_app::FixedTime>();
        let render = *world.resource::<nara_app::RenderTime>();
        let virtual_time = *world.resource::<nara_app::VirtualTime>();
        let settings = *world.resource::<nara_app::RuntimeTimeSettings>();
        assert!(
            virtual_time.elapsed > fixed.elapsed() + Duration::from_millis(100),
            "expected DiscardExcess hitch gap between virtual and fixed clocks"
        );
        let expected = fixed.elapsed().as_secs_f64() + render.remainder().as_secs_f64();
        let captured =
            nara_render_core::CapturedRenderTime::new(real, virtual_time, render, settings);
        let actual_captured = crate::gpu::water_elapsed_from_time(world, Some(captured));
        let actual_world = crate::gpu::water_elapsed_from_time(world, None);
        assert!(
            (actual_captured - expected).abs() < 1e-9,
            "{actual_captured} vs {expected}"
        );
        assert!(
            (actual_world - expected).abs() < 1e-9,
            "{actual_world} vs {expected}"
        );
    }
}

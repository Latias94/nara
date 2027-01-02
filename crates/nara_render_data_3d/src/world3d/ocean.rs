use super::{GRAVITY, horizontal, surface_eval::xz_vector};
use crate::sanitize::finite_or as finite;
use nara_core::{Affine3A, Vec2};
use nara_reflect::SchemaValue;
use nara_scene::WorldWind3d;
use std::{
    f32::consts::{PI, TAU},
    ops::Range,
};

pub const CASCADE_COUNT: u32 = 3;
const CASCADE_RATIOS: [f32; CASCADE_COUNT as usize] = [1.0, 0.27, 0.073];

/// Directional JONSWAP/TMA spectrum on three repeating square patches in water-local space.
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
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
    /// Wind fetch distance in kilometers governing JONSWAP peak frequency and energy.
    #[schema(default = 100.0)]
    pub fetch_km: f32,
    /// Water depth in local meters governing TMA finite-depth attenuation and dispersion.
    #[schema(default = 1000.0)]
    pub water_depth: f32,
    /// Amplitude multiplier of the secondary remote crossing swell in Cascade 0.
    #[schema(default = 0.0)]
    pub swell_strength: f32,
    /// Unit propagation direction of the secondary crossing swell in water-local XZ.
    #[schema(default = OceanSpectrumConfig::DEFAULT_SWELL_DIRECTION)]
    pub swell_direction: Vec2,
    /// Dominant wavelength in local meters of the secondary crossing swell.
    #[schema(default = 36.0)]
    pub swell_wavelength: f32,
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
            fetch_km: 100.0,
            water_depth: 1000.0,
            swell_strength: 0.0,
            swell_direction: Self::DEFAULT_SWELL_DIRECTION,
            swell_wavelength: 36.0,
        }
    }
}

fn sanitize_direction(dir: Vec2, fallback: Vec2) -> Vec2 {
    let largest = dir.abs().max_element();
    if dir.is_finite() && largest > 0.0 {
        (dir / largest).normalize()
    } else {
        fallback
    }
}

impl OceanSpectrumConfig {
    /// Default unit cross-wind direction for secondary remote swell.
    pub const DEFAULT_SWELL_DIRECTION: Vec2 = Vec2::new(-0.6, 0.8);

    /// Rounds to the nearest supported grid and bounds optical and wave parameters for the GPU.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let defaults = Self::default();
        Self {
            resolution: match self.resolution {
                0..=95 => 64,
                96..=191 => 128,
                _ => 256,
            },
            patch_size: finite(self.patch_size, defaults.patch_size).clamp(1.0, 16_384.0),
            wind_speed: finite(self.wind_speed, defaults.wind_speed).clamp(0.0, 80.0),
            wind_direction: sanitize_direction(self.wind_direction, defaults.wind_direction),
            choppiness: finite(self.choppiness, defaults.choppiness).clamp(0.0, 4.0),
            amplitude_scale: finite(self.amplitude_scale, defaults.amplitude_scale).clamp(0.0, 8.0),
            foam_threshold: finite(self.foam_threshold, defaults.foam_threshold).clamp(0.0, 1.0),
            foam_strength: finite(self.foam_strength, defaults.foam_strength).clamp(0.0, 1.0),
            caustic_strength: finite(self.caustic_strength, defaults.caustic_strength)
                .clamp(0.0, 1.0),
            seed: self.seed,
            fetch_km: finite(self.fetch_km, defaults.fetch_km).clamp(0.1, 2_000.0),
            water_depth: finite(self.water_depth, defaults.water_depth).clamp(0.25, 10_000.0),
            swell_strength: finite(self.swell_strength, defaults.swell_strength).clamp(0.0, 2.0),
            swell_direction: sanitize_direction(self.swell_direction, defaults.swell_direction),
            swell_wavelength: finite(self.swell_wavelength, defaults.swell_wavelength)
                .clamp(2.0, 4_096.0),
        }
    }

    /// JONSWAP peak angular frequency (rad/s) and Phillips alpha for this spectrum's wind, fetch,
    /// and swell patch resolution.
    #[must_use]
    pub fn peak_and_alpha(self) -> (f32, f32) {
        let config = self.sanitized();
        ocean_peak(
            config.wind_speed,
            config.fetch_km * 1000.0,
            TAU / config.patch_size,
        )
    }

    /// Representative crest height in local meters combining wind-sea and remote swell energy.
    #[must_use]
    pub fn estimated_crest_height(self) -> f32 {
        let config = self.sanitized();
        let wind_crest = if config.wind_speed > 0.0 {
            let (peak, alpha) = config.peak_and_alpha();
            (alpha * 0.35).sqrt() * GRAVITY * config.amplitude_scale / peak.powi(2)
        } else {
            0.0
        };
        wind_crest + 0.45 * config.swell_strength * config.amplitude_scale
    }

    /// Conservative upper bound on positive surface crest elevation combining wind-sea and
    /// remote crossing swell (4-sigma envelope on the crossing swell RMS).
    #[must_use]
    pub fn max_crest_bound(self) -> f32 {
        let config = self.sanitized();
        let wind_crest = if config.wind_speed > 0.0 {
            let (peak, alpha) = config.peak_and_alpha();
            (alpha * 0.35).sqrt() * GRAVITY * config.amplitude_scale / peak.powi(2)
        } else {
            0.0
        };
        let swell_bound = 1.2 * config.swell_strength * config.amplitude_scale;
        (wind_crest + swell_bound).min(8.0)
    }

    /// Each cascade's patch size and half-open radial angular wavenumber range, swell first.
    #[must_use]
    pub fn cascade_bands(self) -> [(f32, Range<f32>); CASCADE_COUNT as usize] {
        self.sanitized()
            .bands()
            .map(|[patch, min, max, _]| (patch, min..max))
    }

    pub fn bands(self) -> [[f32; 4]; CASCADE_COUNT as usize] {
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

    pub fn with_world_wind(mut self, wind: WorldWind3d, local_from_world: Affine3A) -> Self {
        self.wind_speed = finite(wind.speed, self.wind_speed);
        let direction = horizontal(local_from_world.transform_vector3(xz_vector(wind.direction)));
        if direction.is_finite() && direction != Vec2::ZERO {
            self.wind_direction = direction;
        }
        self.sanitized()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Default, SchemaValue)]
pub enum WaterWaveModel {
    #[default]
    #[schema(discriminant = 0)]
    Gerstner,
    #[schema(discriminant = 1)]
    FftSpectrum(OceanSpectrumConfig),
}

pub(super) fn ocean_peak(wind: f32, fetch_m: f32, dk: f32) -> (f32, f32) {
    let wind = wind.max(0.05);
    let fetch_m = fetch_m.max(100.0);
    let fetch_peak = 22.0 * (GRAVITY * GRAVITY / (wind * fetch_m)).powf(1.0 / 3.0);
    let peak = (0.877 * GRAVITY / wind)
        .max(fetch_peak)
        .max((1.5 * GRAVITY * dk).sqrt());
    let alpha = 0.076 * (peak * wind / (22.0 * GRAVITY)).powf(0.66);
    (peak, alpha)
}

pub(super) fn tma_attenuation(omega: f32, water_depth: f32) -> f32 {
    let omega_h = omega * (water_depth / GRAVITY).sqrt();
    if omega_h <= 1.0 {
        0.5 * omega_h * omega_h
    } else if omega_h < 2.0 {
        let d = 2.0 - omega_h;
        1.0 - 0.5 * d * d
    } else {
        1.0
    }
}

pub(super) fn finite_depth_coth(kd: f32) -> f32 {
    (1.0 / kd.min(20.0).tanh().max(0.1)).min(2.5)
}

// Matches the swell layer of fft_ocean.wesl, including finite-depth TMA and capillary dispersion.

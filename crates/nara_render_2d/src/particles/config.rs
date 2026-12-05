use std::{collections::TryReserveError, ops::RangeInclusive};

use nara_asset::Handle;
use nara_core::{Color, Vec2};
use nara_render_core::image::ImageAsset;

use crate::{material::AlphaMode2d, sprite::TextureRegion};

/// Particle birth positions in the emitter's local space.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub enum EmissionShape2d {
    #[default]
    Point,
    /// Samples uniformly over the disc or its perimeter.
    Circle { radius: f32, edge_only: bool },
    /// Samples uniformly within a centered rectangle.
    Box { half_extents: Vec2 },
}

/// Selects the clock that advances an emitter.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ParticleClock2d {
    /// The deterministic gameplay step, including headless fixed-step runs.
    #[default]
    Fixed,
    /// The scaled and pausable frame clock, for frame-rate VFX.
    Virtual,
}

/// Settings for [`ParticleEmitter2d`](super::ParticleEmitter2d). Ranges are sampled at birth.
#[derive(Debug, Clone, PartialEq)]
pub struct ParticleEmitterConfig {
    /// Hard limit on live particles. The emitter reserves this many slots.
    pub max_particles: usize,
    /// Continuous emission in particles per second.
    pub rate: f32,
    /// One-shot count queued when the emitter is constructed.
    pub burst: usize,
    /// Positive lifetime in seconds.
    pub lifetime_range: RangeInclusive<f32>,
    /// Nonnegative initial speed in emitter units per second.
    pub speed_range: RangeInclusive<f32>,
    /// Counterclockwise launch angle in radians from the emitter's positive X axis.
    pub angle_range: RangeInclusive<f32>,
    pub shape: EmissionShape2d,
    /// Counterclockwise quad orientation at birth, in radians.
    pub initial_rotation_range: RangeInclusive<f32>,
    /// Counterclockwise quad rotation in radians per second.
    pub angular_velocity_range: RangeInclusive<f32>,
    /// Acceleration in simulation-space units per second squared.
    pub gravity: Vec2,
    /// Start and end side lengths of a square quad, interpolated over its life.
    pub size_over_life: [f32; 2],
    /// Start and end linear RGBA colors with straight alpha, interpolated over its life.
    pub color_over_life: [Color; 2],
    /// Optional size curve. Stops have strictly increasing positions in `0.0..=1.0`.
    /// Before the first stop and after the last stop the nearest value is held.
    pub size_stops: Option<Vec<(f32, f32)>>,
    /// Optional linear RGBA curve with the same stop convention as `size_stops`.
    pub color_stops: Option<Vec<(f32, Color)>>,
    /// Optional image. An omitted texture draws a solid-color quad.
    pub texture: Option<Handle<ImageAsset>>,
    /// Normalized UV region for atlas-backed quads. `None` uses the whole image.
    pub texture_region: Option<TextureRegion>,
    pub alpha_mode: AlphaMode2d,
    /// Local particles follow the emitter's current transform. World particles inherit the
    /// emitter's transform at birth and then move independently in world space.
    pub local_space: bool,
    /// Initial state of this emitter's independent random stream.
    pub seed: u64,
    /// Draw layer, combined with the particle's world Z as on a sprite.
    pub layer: i32,
    /// Explicit sort group within a draw layer.
    pub sort_key: i32,
    pub clock: ParticleClock2d,
}

impl Default for ParticleEmitterConfig {
    fn default() -> Self {
        Self {
            max_particles: 128,
            rate: 0.0,
            burst: 0,
            lifetime_range: 0.5..=0.5,
            speed_range: 0.0..=0.0,
            angle_range: 0.0..=std::f32::consts::TAU,
            shape: EmissionShape2d::Point,
            initial_rotation_range: 0.0..=0.0,
            angular_velocity_range: 0.0..=0.0,
            gravity: Vec2::ZERO,
            size_over_life: [1.0, 1.0],
            color_over_life: [Color::WHITE, Color::rgba(1.0, 1.0, 1.0, 0.0)],
            size_stops: None,
            color_stops: None,
            texture: None,
            texture_region: None,
            alpha_mode: AlphaMode2d::Blend,
            local_space: false,
            seed: 0,
            layer: 0,
            sort_key: 0,
            clock: ParticleClock2d::Fixed,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ParticleEmitterError {
    #[error("particle capacity must be positive")]
    ZeroCapacity,
    #[error("particle rate must be finite and nonnegative")]
    InvalidRate,
    #[error("particle lifetime bounds must be finite, positive and ordered")]
    InvalidLifetimeRange,
    #[error("particle speed bounds must be finite, nonnegative and ordered")]
    InvalidSpeedRange,
    #[error("particle angle bounds must be finite and ordered")]
    InvalidAngleRange,
    #[error("particle shape dimensions must be finite and nonnegative")]
    InvalidEmissionShape,
    #[error("particle initial rotation bounds must be finite and ordered")]
    InvalidRotationRange,
    #[error("particle angular velocity bounds must be finite and ordered")]
    InvalidAngularVelocityRange,
    #[error("particle gravity must be finite")]
    InvalidGravity,
    #[error("particle sizes must be finite and nonnegative")]
    InvalidSize,
    #[error("particle colors must be finite with alpha in 0..=1")]
    InvalidColor,
    #[error("particle curve needs at least one stop with strictly increasing positions in 0..=1")]
    InvalidCurveStops,
    #[error("particle texture region must be a nonempty rectangle inside the image UV range")]
    InvalidTextureRegion,
    #[error("could not allocate a pool of {capacity} particles")]
    PoolAllocation {
        capacity: usize,
        #[source]
        source: TryReserveError,
    },
}

impl ParticleEmitterConfig {
    pub(super) fn validate(&self) -> Result<(), ParticleEmitterError> {
        use ParticleEmitterError::*;

        if self.max_particles == 0 {
            return Err(ZeroCapacity);
        }
        validate_rate(self.rate)?;
        if !finite_ordered_range(&self.lifetime_range) || *self.lifetime_range.start() <= 0.0 {
            return Err(InvalidLifetimeRange);
        }
        if !finite_ordered_range(&self.speed_range) || *self.speed_range.start() < 0.0 {
            return Err(InvalidSpeedRange);
        }
        if !finite_ordered_range(&self.angle_range) {
            return Err(InvalidAngleRange);
        }
        let valid_shape = match self.shape {
            EmissionShape2d::Point => true,
            EmissionShape2d::Circle { radius, .. } => nonnegative(radius),
            EmissionShape2d::Box { half_extents } => {
                half_extents.to_array().into_iter().all(nonnegative)
            }
        };
        if !valid_shape {
            return Err(InvalidEmissionShape);
        }
        if !finite_ordered_range(&self.initial_rotation_range) {
            return Err(InvalidRotationRange);
        }
        if !finite_ordered_range(&self.angular_velocity_range) {
            return Err(InvalidAngularVelocityRange);
        }
        validate_gravity(self.gravity)?;
        validate_sizes(self.size_over_life)?;
        validate_colors(self.color_over_life)?;
        if let Some(stops) = &self.size_stops {
            validate_stops(stops)?;
            validate_sizes(stops.iter().map(|&(_, size)| size))?;
        }
        if let Some(stops) = &self.color_stops {
            validate_stops(stops)?;
            validate_colors(stops.iter().map(|&(_, color)| color))?;
        }
        validate_texture_region(self.texture_region)
    }
}

fn nonnegative(value: f32) -> bool {
    value.is_finite() && value >= 0.0
}

fn finite_ordered_range(range: &RangeInclusive<f32>) -> bool {
    range.start().is_finite() && range.end().is_finite() && range.start() <= range.end()
}

fn validate_stops<T>(stops: &[(f32, T)]) -> Result<(), ParticleEmitterError> {
    if stops.is_empty()
        || stops.iter().any(|(t, _)| !(0.0..=1.0).contains(t))
        || stops.windows(2).any(|pair| pair[0].0 >= pair[1].0)
    {
        return Err(ParticleEmitterError::InvalidCurveStops);
    }
    Ok(())
}

pub(super) fn validate_rate(rate: f32) -> Result<(), ParticleEmitterError> {
    nonnegative(rate)
        .then_some(())
        .ok_or(ParticleEmitterError::InvalidRate)
}

pub(super) fn validate_gravity(gravity: Vec2) -> Result<(), ParticleEmitterError> {
    gravity
        .is_finite()
        .then_some(())
        .ok_or(ParticleEmitterError::InvalidGravity)
}

pub(super) fn validate_sizes(
    sizes: impl IntoIterator<Item = f32>,
) -> Result<(), ParticleEmitterError> {
    sizes
        .into_iter()
        .all(nonnegative)
        .then_some(())
        .ok_or(ParticleEmitterError::InvalidSize)
}

pub(super) fn validate_colors(
    colors: impl IntoIterator<Item = Color>,
) -> Result<(), ParticleEmitterError> {
    let valid = colors.into_iter().all(|Color { r, g, b, a }| {
        [r, g, b].into_iter().all(f32::is_finite) && (0.0..=1.0).contains(&a)
    });
    valid
        .then_some(())
        .ok_or(ParticleEmitterError::InvalidColor)
}

pub(super) fn validate_texture_region(
    region: Option<TextureRegion>,
) -> Result<(), ParticleEmitterError> {
    region
        .is_none_or(TextureRegion::is_valid_uv)
        .then_some(())
        .ok_or(ParticleEmitterError::InvalidTextureRegion)
}

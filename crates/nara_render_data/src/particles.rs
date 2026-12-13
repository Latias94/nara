use std::{collections::TryReserveError, ops::RangeInclusive};

use nara_asset::AssetProductRef;
use nara_core::{Color, Vec2};
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, Schema, SchemaValue};
use nara_scene::spatial::Transform2d;

use crate::{AlphaMode, TextureRegion};

/// The authored settings of a particle emitter. Live particles are kept separately.
#[derive(Debug, Default, Clone, PartialEq, Component, Schema)]
#[schema(
    id = "nara.ParticleEmitter2d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
#[require(Transform2d)]
pub struct ParticleEmitter2d {
    pub config: ParticleEmitterConfig,
}

impl ParticleEmitter2d {
    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        self.config
            .validate()
            .map_err(|error| ComponentCodecError::Message(error.to_string()))
    }

    pub fn new(config: ParticleEmitterConfig) -> Result<Self, ParticleEmitterError> {
        config.validate()?;
        Ok(Self { config })
    }

    #[must_use]
    pub const fn config(&self) -> &ParticleEmitterConfig {
        &self.config
    }

    #[must_use]
    pub const fn rate(&self) -> f32 {
        self.config.rate
    }

    pub fn set_rate(&mut self, rate: f32) -> Result<(), ParticleEmitterError> {
        validate_rate(rate)?;
        self.config.rate = rate;
        Ok(())
    }

    pub fn set_gravity(&mut self, gravity: Vec2) -> Result<(), ParticleEmitterError> {
        validate_gravity(gravity)?;
        self.config.gravity = gravity;
        Ok(())
    }

    pub fn set_color_over_life(&mut self, colors: [Color; 2]) -> Result<(), ParticleEmitterError> {
        validate_colors(colors)?;
        self.config.color_over_life = colors.into();
        Ok(())
    }

    pub fn set_size_over_life(&mut self, sizes: [f32; 2]) -> Result<(), ParticleEmitterError> {
        validate_sizes(sizes)?;
        self.config.size_over_life = sizes.into();
        Ok(())
    }

    pub fn set_texture_region(
        &mut self,
        region: Option<TextureRegion>,
    ) -> Result<(), ParticleEmitterError> {
        validate_texture_region(region)?;
        self.config.texture_region = region;
        Ok(())
    }

    pub fn set_layer(&mut self, layer: i32) {
        self.config.layer = layer;
    }

    pub fn set_sort_key(&mut self, sort_key: i32) {
        self.config.sort_key = sort_key;
    }

    pub fn set_alpha_mode(&mut self, alpha_mode: AlphaMode) {
        self.config.alpha_mode = alpha_mode;
    }
}

/// Particle birth positions in the emitter's local space.
#[derive(Debug, Default, Clone, Copy, PartialEq, SchemaValue)]
pub enum EmissionShape2d {
    #[default]
    #[schema(discriminant = 0)]
    Point,
    /// Samples uniformly over the disc or its perimeter.
    #[schema(discriminant = 1)]
    Circle { radius: f32, edge_only: bool },
    /// Samples uniformly within a centered rectangle.
    #[schema(discriminant = 2)]
    Box { half_extents: Vec2 },
}

/// Selects the clock that advances an emitter.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, SchemaValue)]
pub enum ParticleClock2d {
    /// The deterministic gameplay step, including headless fixed-step runs.
    #[default]
    #[schema(discriminant = 0)]
    Fixed,
    /// The scaled and pausable frame clock, for frame-rate VFX.
    #[schema(discriminant = 1)]
    Virtual,
}

#[derive(Debug, Clone, Copy, PartialEq, SchemaValue)]
pub struct ParticleRange2d {
    pub min: f32,
    pub max: f32,
}

impl From<RangeInclusive<f32>> for ParticleRange2d {
    fn from(range: RangeInclusive<f32>) -> Self {
        let (min, max) = range.into_inner();
        Self { min, max }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, SchemaValue)]
pub struct ParticleSizeRamp2d {
    pub start: f32,
    pub end: f32,
}

impl From<[f32; 2]> for ParticleSizeRamp2d {
    fn from([start, end]: [f32; 2]) -> Self {
        Self { start, end }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, SchemaValue)]
pub struct ParticleColorRamp2d {
    pub start: Color,
    pub end: Color,
}

impl From<[Color; 2]> for ParticleColorRamp2d {
    fn from([start, end]: [Color; 2]) -> Self {
        Self { start, end }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, SchemaValue)]
pub struct ParticleSizeStop2d {
    pub position: f32,
    pub size: f32,
}

impl From<(f32, f32)> for ParticleSizeStop2d {
    fn from((position, size): (f32, f32)) -> Self {
        Self { position, size }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, SchemaValue)]
pub struct ParticleColorStop2d {
    pub position: f32,
    pub color: Color,
}

impl From<(f32, Color)> for ParticleColorStop2d {
    fn from((position, color): (f32, Color)) -> Self {
        Self { position, color }
    }
}

pub const MAX_PARTICLES_PER_EMITTER_2D: u32 = 65_536;

/// Settings for [`ParticleEmitter2d`]. Ranges are sampled at birth.
#[derive(Debug, Clone, PartialEq, SchemaValue)]
pub struct ParticleEmitterConfig {
    /// Hard limit on live particles.
    #[schema(range(min_inclusive = 1, max_inclusive = 65536))]
    pub max_particles: u32,
    /// Continuous emission in particles per second.
    pub rate: f32,
    /// One-shot count queued when the emitter is constructed.
    pub burst: u32,
    /// Positive lifetime in seconds.
    pub lifetime_range: ParticleRange2d,
    /// Nonnegative initial speed in emitter units per second.
    pub speed_range: ParticleRange2d,
    /// Counterclockwise launch angle in radians from the emitter's positive X axis.
    pub angle_range: ParticleRange2d,
    pub shape: EmissionShape2d,
    /// Counterclockwise quad orientation at birth, in radians.
    pub initial_rotation_range: ParticleRange2d,
    /// Counterclockwise quad rotation in radians per second.
    pub angular_velocity_range: ParticleRange2d,
    /// Acceleration in simulation-space units per second squared.
    pub gravity: Vec2,
    /// Start and end side lengths of a square quad, interpolated over its life.
    pub size_over_life: ParticleSizeRamp2d,
    /// Start and end linear RGBA colors with straight alpha, interpolated over its life.
    pub color_over_life: ParticleColorRamp2d,
    /// Optional size curve. Stops have strictly increasing positions in `0.0..=1.0`.
    /// Before the first stop and after the last stop the nearest value is held.
    pub size_stops: Option<Vec<ParticleSizeStop2d>>,
    /// Optional linear RGBA curve with the same stop convention as `size_stops`.
    pub color_stops: Option<Vec<ParticleColorStop2d>>,
    /// Optional image. An omitted texture draws a solid-color quad.
    pub texture: Option<AssetProductRef>,
    /// Normalized UV region for atlas-backed quads. `None` uses the whole image.
    pub texture_region: Option<TextureRegion>,
    pub alpha_mode: AlphaMode,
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
            lifetime_range: (0.5..=0.5).into(),
            speed_range: (0.0..=0.0).into(),
            angle_range: (0.0..=std::f32::consts::TAU).into(),
            shape: EmissionShape2d::Point,
            initial_rotation_range: (0.0..=0.0).into(),
            angular_velocity_range: (0.0..=0.0).into(),
            gravity: Vec2::ZERO,
            size_over_life: [1.0, 1.0].into(),
            color_over_life: [Color::WHITE, Color::rgba(1.0, 1.0, 1.0, 0.0)].into(),
            size_stops: None,
            color_stops: None,
            texture: None,
            texture_region: None,
            alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Straight),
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
    #[error("particle capacity exceeds {MAX_PARTICLES_PER_EMITTER_2D}")]
    CapacityLimit,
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
    pub fn validate(&self) -> Result<(), ParticleEmitterError> {
        use ParticleEmitterError::*;

        if self.max_particles == 0 {
            return Err(ZeroCapacity);
        }
        if self.max_particles > MAX_PARTICLES_PER_EMITTER_2D {
            return Err(CapacityLimit);
        }
        validate_rate(self.rate)?;
        if !finite_ordered_range(self.lifetime_range) || self.lifetime_range.min <= 0.0 {
            return Err(InvalidLifetimeRange);
        }
        if !finite_ordered_range(self.speed_range) || self.speed_range.min < 0.0 {
            return Err(InvalidSpeedRange);
        }
        if !finite_ordered_range(self.angle_range) {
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
        if !finite_ordered_range(self.initial_rotation_range) {
            return Err(InvalidRotationRange);
        }
        if !finite_ordered_range(self.angular_velocity_range) {
            return Err(InvalidAngularVelocityRange);
        }
        validate_gravity(self.gravity)?;
        validate_sizes([self.size_over_life.start, self.size_over_life.end])?;
        validate_colors([self.color_over_life.start, self.color_over_life.end])?;
        if let Some(stops) = &self.size_stops {
            validate_stops(stops.iter().map(|stop| stop.position))?;
            validate_sizes(stops.iter().map(|stop| stop.size))?;
        }
        if let Some(stops) = &self.color_stops {
            validate_stops(stops.iter().map(|stop| stop.position))?;
            validate_colors(stops.iter().map(|stop| stop.color))?;
        }
        validate_texture_region(self.texture_region)
    }
}

fn nonnegative(value: f32) -> bool {
    value.is_finite() && value >= 0.0
}

fn finite_ordered_range(range: ParticleRange2d) -> bool {
    range.min.is_finite() && range.max.is_finite() && range.min <= range.max
}

fn validate_stops(mut stops: impl Iterator<Item = f32>) -> Result<(), ParticleEmitterError> {
    let Some(mut previous) = stops.next().filter(|value| (0.0..=1.0).contains(value)) else {
        return Err(ParticleEmitterError::InvalidCurveStops);
    };
    for position in stops {
        if !(previous < position && position <= 1.0) {
            return Err(ParticleEmitterError::InvalidCurveStops);
        }
        previous = position;
    }
    Ok(())
}

fn validate_rate(rate: f32) -> Result<(), ParticleEmitterError> {
    nonnegative(rate)
        .then_some(())
        .ok_or(ParticleEmitterError::InvalidRate)
}

fn validate_gravity(gravity: Vec2) -> Result<(), ParticleEmitterError> {
    gravity
        .is_finite()
        .then_some(())
        .ok_or(ParticleEmitterError::InvalidGravity)
}

fn validate_sizes(sizes: impl IntoIterator<Item = f32>) -> Result<(), ParticleEmitterError> {
    sizes
        .into_iter()
        .all(nonnegative)
        .then_some(())
        .ok_or(ParticleEmitterError::InvalidSize)
}

fn validate_colors(colors: impl IntoIterator<Item = Color>) -> Result<(), ParticleEmitterError> {
    let valid = colors.into_iter().all(|Color { r, g, b, a }| {
        [r, g, b].into_iter().all(f32::is_finite) && (0.0..=1.0).contains(&a)
    });
    valid
        .then_some(())
        .ok_or(ParticleEmitterError::InvalidColor)
}

fn validate_texture_region(region: Option<TextureRegion>) -> Result<(), ParticleEmitterError> {
    region
        .is_none_or(TextureRegion::is_valid_uv)
        .then_some(())
        .ok_or(ParticleEmitterError::InvalidTextureRegion)
}

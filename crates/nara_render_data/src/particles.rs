use std::{collections::TryReserveError, ops::RangeInclusive};

use nara_asset::AssetProductRef;
use nara_core::{Color, Vec2, Vec3};
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, Schema, SchemaValue};
use nara_scene::spatial::Transform;

use crate::{AlphaMode, TextureRegion};

/// Shared upper bound for an individual GPU particle pool in either dimension.
#[doc(hidden)]
pub const MAX_GPU_POOL_SIZE: u32 = 131_072;

/// Births admitted this step. Excess whole births expire at the capacity limit.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct EmissionBatch {
    pub spawn_count: u32,
    pub elapsed_secs: f32,
    pub dt: f32,
}

/// Per-stream clock. Keep fractional particles in nanoseconds for exact fixed-step rates.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EmissionState {
    credit_ns: f64,
    elapsed: f64,
    bursts: u64,
}

impl EmissionState {
    const NANOS: f64 = 1_000_000_000.0;

    pub fn advance(&mut self, dt: f32, rate_per_sec: f32, max_spawn: u32) -> EmissionBatch {
        // Recover integral nanoseconds when the conversion preserves the input. For example,
        // 100 steps of 0.01f32 must not fall just short of the first one-second birth.
        if let Ok(delta) = std::time::Duration::try_from_secs_f32(dt)
            && delta.as_secs_f32() == dt
        {
            return self.advance_duration(delta, rate_per_sec, max_spawn);
        }
        self.advance_seconds(f64::from(dt), rate_per_sec, max_spawn)
    }

    /// Preserve sub-frame birth times for simulations with a double-precision clock.
    pub fn advance_seconds(&mut self, dt: f64, rate: f32, max_spawn: u32) -> EmissionBatch {
        let dt = if dt.is_finite() {
            dt.clamp(0.0, f64::from(f32::MAX))
        } else {
            0.0
        };
        self.accumulate(dt, dt * Self::NANOS, rate, max_spawn)
    }

    pub fn advance_duration(
        &mut self,
        delta: std::time::Duration,
        rate: f32,
        max_spawn: u32,
    ) -> EmissionBatch {
        self.accumulate(
            delta.as_secs_f64(),
            delta.as_nanos() as f64,
            rate,
            max_spawn,
        )
    }

    fn accumulate(&mut self, dt: f64, nanos: f64, rate: f32, max_spawn: u32) -> EmissionBatch {
        self.elapsed = (self.elapsed + dt).min(f64::from(f32::MAX));
        if rate.is_finite() && rate > 0.0 {
            self.credit_ns += nanos * f64::from(rate);
        }
        let spawn_count = (self.credit_ns / Self::NANOS) as u32;
        self.credit_ns %= Self::NANOS;
        EmissionBatch {
            spawn_count: spawn_count.min(max_spawn),
            elapsed_secs: self.elapsed as f32,
            dt: dt as f32,
        }
    }

    pub fn fractional_credit(&self) -> f64 {
        self.credit_ns / Self::NANOS
    }

    pub fn clear_credit(&mut self) {
        self.credit_ns = 0.0;
    }

    pub fn burst_index(&self) -> u64 {
        self.bursts
    }

    pub fn emit_burst(&mut self, count: u32, max_spawn: u32) -> u32 {
        self.bursts = self.bursts.saturating_add(1);
        count.min(max_spawn)
    }

    /// Exposes the deterministic emission state for fixed-step checkpoints.
    #[must_use]
    pub const fn fixed_state_fields(&self) -> (f64, f64, u64) {
        (self.credit_ns, self.elapsed, self.bursts)
    }

    #[doc(hidden)]
    pub fn advance_gpu(
        &mut self,
        dt: f64,
        rate: f32,
        capacity: u32,
        initial: u32,
        extra: u32,
    ) -> EmissionBatch {
        if capacity == 0 {
            return self.advance_seconds(0.0, 0.0, 0);
        }
        let mut batch = self.advance_seconds(dt, rate, capacity);
        if batch.dt > 0.0 {
            let count = if self.bursts == 0 {
                initial.saturating_add(extra)
            } else {
                extra
            };
            if self.bursts == 0 || count > 0 {
                batch.spawn_count += self.emit_burst(count, capacity - batch.spawn_count);
            }
        }
        batch
    }
}

/// Linear interpolation of a lifetime value, with a normalized segment fraction.
pub trait RampLerp: Copy + Default {
    fn ramp_lerp(self, end: Self, t: f64) -> Self;
}

impl RampLerp for f32 {
    fn ramp_lerp(self, end: Self, t: f64) -> Self {
        ((1.0 - t) * f64::from(self) + t * f64::from(end)) as f32
    }
}

impl<const N: usize> RampLerp for [f32; N]
where
    Self: Default,
{
    fn ramp_lerp(self, end: Self, t: f64) -> Self {
        std::array::from_fn(|i| self[i].ramp_lerp(end[i], t))
    }
}

impl RampLerp for Vec2 {
    fn ramp_lerp(self, end: Self, t: f64) -> Self {
        Self::from_array(self.to_array().ramp_lerp(end.to_array(), t))
    }
}

impl RampLerp for Vec3 {
    fn ramp_lerp(self, end: Self, t: f64) -> Self {
        Self::from_array(self.to_array().ramp_lerp(end.to_array(), t))
    }
}

impl RampLerp for Color {
    fn ramp_lerp(self, end: Self, t: f64) -> Self {
        Self::rgba(
            self.r.ramp_lerp(end.r, t),
            self.g.ramp_lerp(end.g, t),
            self.b.ramp_lerp(end.b, t),
            self.a.ramp_lerp(end.a, t),
        )
    }
}

fn normalized(t: f32) -> f32 {
    if t.is_nan() || t <= 0.0 {
        0.0
    } else {
        t.min(1.0)
    }
}

/// Piecewise linear lifetime values. Empty ramps sample the value type's default.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(
    feature = "serde",
    serde(transparent, bound(deserialize = "T: serde::Deserialize<'de>"))
)]
pub struct LifetimeRamp<T>(
    #[cfg_attr(feature = "serde", serde(deserialize_with = "deserialize_stops"))] Box<[(f32, T)]>,
);

#[cfg(feature = "serde")]
fn deserialize_stops<'de, T, D>(deserializer: D) -> Result<Box<[(f32, T)]>, D::Error>
where
    T: serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    let stops: Vec<(f32, T)> = serde::Deserialize::deserialize(deserializer)?;
    Ok(LifetimeRamp::from(stops).0)
}

impl<T> From<Vec<(f32, T)>> for LifetimeRamp<T> {
    fn from(mut stops: Vec<(f32, T)>) -> Self {
        for (t, _) in &mut stops {
            *t = normalized(*t);
        }
        // Normalization can collapse stops. Sampling uses the first equal stop.
        stops.sort_by(|a, b| a.0.total_cmp(&b.0));
        Self(stops.into_boxed_slice())
    }
}

impl<T> LifetimeRamp<T> {
    pub fn constant(value: T) -> Self {
        Self(Box::new([(0.0, value)]))
    }

    pub fn linear(start: T, end: T) -> Self {
        Self(Box::new([(0.0, start), (1.0, end)]))
    }

    pub fn from_stops(stops: impl IntoIterator<Item = (f32, T)>) -> Self {
        Self::from(stops.into_iter().collect::<Vec<_>>())
    }
}

impl<T: RampLerp> LifetimeRamp<T> {
    pub fn sample(&self, t: f32) -> T {
        Self::sample_sorted(&self.0, [T::default(); 2], t, |stop| *stop)
    }

    /// Samples already validated, ordered component stops without allocating a new ramp.
    /// The first equal stop wins at a repeated position. Empty slices use the linear endpoints.
    pub fn sample_sorted<S>(
        stops: &[S],
        [start, end]: [T; 2],
        t: f32,
        read: impl Fn(&S) -> (f32, T),
    ) -> T {
        let t = normalized(t);
        if stops.is_empty() {
            return start.ramp_lerp(end, f64::from(t));
        }
        let next = stops.partition_point(|stop| read(stop).0 < t);
        if next == 0 {
            return read(&stops[0]).1;
        }
        let (t0, a) = read(&stops[next - 1]);
        let Some((t1, b)) = stops.get(next).map(read) else {
            return a;
        };
        let t0 = f64::from(t0);
        a.ramp_lerp(b, (f64::from(t) - t0) / (f64::from(t1) - t0))
    }
}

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
#[require(Transform)]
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

#[cfg(feature = "runtime")]
impl ParticleEmitter2d {
    // Keep presentation settings (including the authored image) live across rollback.
    fn copy_simulation_from(&mut self, saved: &Self) {
        let src = &saved.config;
        let dst = &mut self.config;
        dst.clock = src.clock;
        dst.max_particles = src.max_particles;
        dst.rate = src.rate;
        dst.burst = src.burst;
        dst.lifetime_range = src.lifetime_range;
        dst.speed_range = src.speed_range;
        dst.angle_range = src.angle_range;
        dst.shape = src.shape;
        dst.initial_rotation_range = src.initial_rotation_range;
        dst.angular_velocity_range = src.angular_velocity_range;
        dst.gravity = src.gravity;
        dst.local_space = src.local_space;
        dst.seed = src.seed;
    }

    fn fixed_state_fields(&self) -> ParticleEmitterConfig {
        let mut fields = Self::default();
        fields.copy_simulation_from(self);
        fields.config
    }

    fn encode_fixed_state(&self, out: &mut nara_app::FixedBytes<'_>) {
        let c = self.fixed_state_fields();
        out.flag(c.clock == ParticleClock2d::Fixed);
        out.u64(c.max_particles.into());
        out.f32(c.rate);
        out.u64(c.burst.into());
        for range in [
            c.lifetime_range,
            c.speed_range,
            c.angle_range,
            c.initial_rotation_range,
            c.angular_velocity_range,
        ] {
            out.floats([range.min, range.max]);
        }
        match c.shape {
            EmissionShape2d::Point => out.tag(0),
            EmissionShape2d::Circle { radius, edge_only } => {
                out.tag(1);
                out.f32(radius);
                out.flag(edge_only);
            }
            EmissionShape2d::Box { half_extents } => {
                out.tag(2);
                out.floats(half_extents.to_array());
            }
        }
        out.floats(c.gravity.to_array());
        out.flag(c.local_space);
        out.u64(c.seed);
    }
}

#[cfg(feature = "runtime")]
impl nara_app::FixedCheckpoint for ParticleEmitter2d {
    const KEY: &'static str = "nara.particles.2d.emitter";

    fn fixed(&self) -> bool {
        self.config.clock == ParticleClock2d::Fixed
    }

    fn same_fixed_state(&self, saved: &Self) -> bool {
        self.fixed_state_fields() == saved.fixed_state_fields()
    }

    fn restore(&mut self, saved: &Self) {
        self.copy_simulation_from(saved);
    }

    fn encode(&self, _: &nara_ecs::World, _: nara_ecs::Entity, out: &mut nara_app::FixedBytes<'_>) {
        self.encode_fixed_state(out);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_steps_repeat_and_excess_births_expire() {
        let run = || {
            let mut state = EmissionState::default();
            (0..4096)
                .map(|_| state.advance(1.0 / 128.0, 2.5, 4))
                .collect::<Vec<_>>()
        };
        let batches = run();
        assert_eq!(batches, run());
        assert_eq!(batches.iter().map(|b| b.spawn_count).sum::<u32>(), 80);
        let mut state = EmissionState::default();
        let births: u32 = (0..100)
            .map(|_| state.advance(0.01, 1.0, 1).spawn_count)
            .sum();
        assert_eq!(births, 1);
        assert_eq!(state.advance(1.0, 99.5, 3).spawn_count, 3);
        assert_eq!(state.advance(0.5, 1.0, 3).spawn_count, 1);
        assert_eq!(state.emit_burst(u32::MAX, 5), 5);
        assert_eq!(state.burst_index(), 1);
    }

    #[test]
    fn invalid_inputs_and_extreme_times_leave_finite_credit() {
        let mut state = EmissionState::default();
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -1.0] {
            assert_eq!(state.advance(bad, 10.0, 5).dt, 0.0);
            assert_eq!(state.advance(1.0, bad, 5).spawn_count, 0);
        }
        for _ in 0..2 {
            let batch = state.advance(f32::MAX, f32::MAX, 7);
            assert_eq!(batch.spawn_count, 7);
            assert!(batch.elapsed_secs.is_finite());
            assert!((0.0..1.0).contains(&state.fractional_credit()));
        }
    }

    #[test]
    fn normalized_stops_hold_endpoints_and_preserve_ties() {
        assert_eq!(LifetimeRamp::<f32>::from_stops([]).sample(0.5), 0.0);
        assert_eq!(LifetimeRamp::constant(2.0_f32).sample(f32::NAN), 2.0);
        let stops = [(2.0, 8.0_f32), (0.5, 4.0), (-1.0, 0.0), (0.5, 6.0)];
        let ramp = LifetimeRamp::from_stops(stops);
        assert_eq!(ramp.sample(-1.0), 0.0);
        assert_eq!(ramp.sample(0.25), 2.0);
        assert_eq!(ramp.sample(0.5), 4.0);
        assert_eq!(ramp.sample(0.75), 7.0);
        assert_eq!(ramp.sample(1.5), 8.0);
    }

    #[test]
    fn vectors_and_linear_rgba_interpolate_componentwise() {
        let channels = LifetimeRamp::linear([0.0_f32; 4], [1.0; 4]);
        assert_eq!(channels.sample(0.75), [0.75; 4]);
        let size = LifetimeRamp::linear(Vec2::ZERO, Vec2::ONE);
        assert_eq!(size.sample(0.25), Vec2::splat(0.25));
        let offset = LifetimeRamp::linear(Vec3::X, Vec3::Z);
        assert_eq!(offset.sample(0.5), Vec3::new(0.5, 0.0, 0.5));
        let tint = LifetimeRamp::linear(Color::TRANSPARENT, Color::WHITE);
        assert_eq!(tint.sample(0.5), Color::rgba(0.5, 0.5, 0.5, 0.5));
    }
}

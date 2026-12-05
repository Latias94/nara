//! Fixed- or virtual-clock 2D particles with an emitter-owned pool and sprite-ready quads.

use std::{mem, ops::RangeInclusive, time::Duration};

use nara_app::{
    App, CoreStage, FixedTime, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId, VirtualTime,
};
use nara_asset::Handle;
use nara_core::{Affine2, Color, Vec2};
use nara_ecs::schedule::{IntoScheduleConfigs, SystemSet};
use nara_ecs::{Component, Query, Res};
use nara_render_core::image::ImageAsset;
use nara_scene::spatial::{GlobalTransform2d, SPATIAL_PLUGIN_ID, SpatialSet, Transform2d};

use crate::{material::AlphaMode2d, sprite::TextureRegion};

mod config;

pub use config::{EmissionShape2d, ParticleClock2d, ParticleEmitterConfig, ParticleEmitterError};
use config::{
    validate_colors, validate_gravity, validate_rate, validate_sizes, validate_texture_region,
};

/// A sprite-ready particle quad. The world axes are half-extents of the quad.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ParticleRenderInstance {
    pub world_center: Vec2,
    pub world_x_axis: Vec2,
    pub world_y_axis: Vec2,
    pub world_z: f32,
    pub color: Color,
    pub texture: Option<Handle<ImageAsset>>,
    pub texture_region: Option<TextureRegion>,
    pub alpha_mode: AlphaMode2d,
    pub layer: i32,
    pub sort_key: i32,
}

/// Fixed-capacity particle simulation advanced by [`ParticlePlugin`].
///
/// Each selected clock step ages existing particles and frees expired slots before spawning.
/// New particles start at age zero at the published emitter transform. Whole emissions beyond
/// capacity are dropped. Identical seeds and fixed-step inputs produce the same sequence on the
/// same target. Removing or despawning the emitter drops its entire pool.
#[derive(Debug, Component)]
#[require(Transform2d)]
pub struct ParticleEmitter2d {
    config: ParticleEmitterConfig,
    particles: Vec<Particle>,
    pending_burst: usize,
    rate_remainder: f64,
    random_state: u64,
    paused: bool,
}

impl ParticleEmitter2d {
    /// Creates the pool and queues the configured initial burst for the first clock step.
    ///
    /// Returns an error if the configuration is invalid or the pool cannot be reserved.
    pub fn new(config: ParticleEmitterConfig) -> Result<Self, ParticleEmitterError> {
        config.validate()?;
        let mut particles = Vec::new();
        reserve_pool(&mut particles, config.max_particles)?;
        Ok(Self {
            pending_burst: config.burst.min(config.max_particles),
            random_state: config.seed,
            config,
            particles,
            rate_remainder: 0.0,
            paused: false,
        })
    }

    #[must_use]
    pub const fn config(&self) -> &ParticleEmitterConfig {
        &self.config
    }

    #[must_use]
    pub const fn rate(&self) -> f32 {
        self.config.rate
    }

    /// Sets a finite, nonnegative rate in particles per second. Fractional emission credit is
    /// preserved, including when the rate is set to zero.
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

    /// Updates the two-stop color fallback used when `color_stops` is `None`.
    pub fn set_color_over_life(&mut self, colors: [Color; 2]) -> Result<(), ParticleEmitterError> {
        validate_colors(colors)?;
        self.config.color_over_life = colors;
        Ok(())
    }

    /// Updates the two-stop size fallback used when `size_stops` is `None`.
    pub fn set_size_over_life(&mut self, sizes: [f32; 2]) -> Result<(), ParticleEmitterError> {
        validate_sizes(sizes)?;
        self.config.size_over_life = sizes;
        Ok(())
    }

    pub fn set_texture(&mut self, texture: Option<Handle<ImageAsset>>) {
        self.config.texture = texture;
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

    pub fn set_alpha_mode(&mut self, alpha_mode: AlphaMode2d) {
        self.config.alpha_mode = alpha_mode;
    }

    /// Replaces the settings after successful validation and reservation. Existing particles
    /// retain their birth state, with the oldest retained when capacity shrinks. A new seed
    /// restarts the random stream. Use [`Self::burst`] to queue one-shot emission at runtime.
    pub fn apply_config(
        &mut self,
        config: ParticleEmitterConfig,
    ) -> Result<(), ParticleEmitterError> {
        config.validate()?;
        reserve_pool(&mut self.particles, config.max_particles)?;
        self.particles.truncate(config.max_particles);
        self.pending_burst = self.pending_burst.min(config.max_particles);
        if config.seed != self.config.seed {
            self.random_state = config.seed;
        }
        self.config = config;
        Ok(())
    }

    /// Freezes particle ages, motion, and emission until [`Self::resume`].
    pub fn pause(&mut self) {
        self.paused = true;
    }

    pub fn resume(&mut self) {
        self.paused = false;
    }

    #[must_use]
    pub const fn is_paused(&self) -> bool {
        self.paused
    }

    /// Removes live particles, queued bursts, and fractional emission credit.
    pub fn clear(&mut self) {
        self.particles.clear();
        self.pending_burst = 0;
        self.rate_remainder = 0.0;
    }

    /// Queues a burst for the next active clock step. Calls combine up to the pool limit.
    pub fn burst(&mut self, count: usize) {
        self.pending_burst = self
            .pending_burst
            .saturating_add(count)
            .min(self.capacity());
    }

    /// Queues a burst for the next active clock step.
    pub fn emit(&mut self, count: usize) {
        self.burst(count);
    }

    #[must_use]
    pub const fn particle_count(&self) -> usize {
        self.particles.len()
    }

    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.config.max_particles
    }

    /// Iterates live sprite-ready quads in birth order without allocating.
    pub fn render_instances<'a>(
        &'a self,
        global: &'a GlobalTransform2d,
    ) -> impl ExactSizeIterator<Item = ParticleRenderInstance> + 'a {
        self.particles.iter().map(move |particle| {
            let (center, transform) = match &particle.spawn_transform {
                Some(spawn) => (particle.position, spawn),
                None => (global.transform_point(particle.position), global),
            };
            let progress = f64::from(particle.age.as_secs_f32() / particle.lifetime);
            let half_size = sample_curve(
                self.config.size_stops.as_deref(),
                self.config.size_over_life,
                progress,
                lerp,
            ) * 0.5;
            let rotation = f64::from(particle.rotation)
                + f64::from(particle.angular_velocity) * particle.age.as_secs_f64();
            let basis = transform.affine().matrix2;
            let (world_x_axis, world_y_axis) = if rotation == 0.0 {
                (basis.x_axis, basis.y_axis)
            } else {
                let (sin, cos) = rotation.sin_cos();
                (
                    basis * Vec2::new(cos as f32, sin as f32),
                    basis * Vec2::new(-sin as f32, cos as f32),
                )
            };

            ParticleRenderInstance {
                world_center: center,
                world_x_axis: world_x_axis * half_size,
                world_y_axis: world_y_axis * half_size,
                world_z: transform.z(),
                color: sample_curve(
                    self.config.color_stops.as_deref(),
                    self.config.color_over_life,
                    progress,
                    lerp_color,
                ),
                texture: self.config.texture,
                texture_region: self.config.texture_region,
                alpha_mode: self.config.alpha_mode,
                layer: self.config.layer,
                sort_key: self.config.sort_key,
            }
        })
    }

    fn advance(&mut self, delta: Duration, global: &GlobalTransform2d) {
        let seconds = delta.as_secs_f32();
        let velocity_change = self.config.gravity * seconds;
        self.particles.retain_mut(|particle| {
            particle.age = particle.age.saturating_add(delta);
            if particle.age.as_secs_f32() >= particle.lifetime {
                return false;
            }
            particle.position += (particle.velocity + velocity_change * 0.5) * seconds;
            particle.velocity += velocity_change;
            true
        });

        // Accumulate in particle-nanoseconds to preserve whole emissions at common fixed rates.
        const NANOS_PER_SECOND: f64 = 1_000_000_000.0;
        let credit = self.rate_remainder + f64::from(self.config.rate) * delta.as_nanos() as f64;
        self.rate_remainder = credit % NANOS_PER_SECOND;
        let rate_count = (credit / NANOS_PER_SECOND) as usize;
        let requested = mem::take(&mut self.pending_burst).saturating_add(rate_count);
        let count = requested.min(self.capacity() - self.particle_count());
        let spawn_transform = (!self.config.local_space).then_some(*global);
        let affine = spawn_transform.map_or(Affine2::IDENTITY, |transform| transform.affine());

        for _ in 0..count {
            let random = &mut self.random_state;
            let lifetime = sample(&self.config.lifetime_range, random);
            let speed = sample(&self.config.speed_range, random);
            let angle = sample(&self.config.angle_range, random);
            let (sin, cos) = angle.sin_cos();
            let position = emission_position(self.config.shape, random);
            self.particles.push(Particle {
                position: affine.transform_point2(position),
                velocity: affine.transform_vector2(Vec2::new(cos, sin) * speed),
                spawn_transform,
                age: Duration::ZERO,
                lifetime,
                rotation: sample_rotation(&self.config.initial_rotation_range, random),
                angular_velocity: sample_rotation(&self.config.angular_velocity_range, random),
            });
        }
    }
}

#[derive(Debug)]
struct Particle {
    position: Vec2,
    velocity: Vec2,
    spawn_transform: Option<GlobalTransform2d>,
    age: Duration,
    lifetime: f32,
    rotation: f32,
    angular_velocity: f32,
}

fn reserve_pool(
    particles: &mut Vec<Particle>,
    capacity: usize,
) -> Result<(), ParticleEmitterError> {
    particles
        .try_reserve_exact(capacity.saturating_sub(particles.len()))
        .map_err(|source| ParticleEmitterError::PoolAllocation { capacity, source })
}

fn lerp(start: f32, end: f32, progress: f64) -> f32 {
    ((1.0 - progress) * f64::from(start) + progress * f64::from(end)) as f32
}

fn lerp_color(start: Color, end: Color, progress: f64) -> Color {
    Color::rgba(
        lerp(start.r, end.r, progress),
        lerp(start.g, end.g, progress),
        lerp(start.b, end.b, progress),
        lerp(start.a, end.a, progress),
    )
}

fn sample_curve<T: Copy>(
    stops: Option<&[(f32, T)]>,
    [start, end]: [T; 2],
    progress: f64,
    lerp: fn(T, T, f64) -> T,
) -> T {
    let Some(stops) = stops else {
        return lerp(start, end, progress);
    };
    let next = stops.partition_point(|(t, _)| f64::from(*t) < progress);
    if next == 0 {
        return stops[0].1;
    }
    let (t0, start) = stops[next - 1];
    let Some(&(t1, end)) = stops.get(next) else {
        return start;
    };
    let t0 = f64::from(t0);
    lerp(start, end, (progress - t0) / (f64::from(t1) - t0))
}

fn emission_position(shape: EmissionShape2d, state: &mut u64) -> Vec2 {
    match shape {
        EmissionShape2d::Point => Vec2::ZERO,
        EmissionShape2d::Circle { radius, edge_only } => {
            let angle = sample(&(0.0..=std::f32::consts::TAU), state);
            let distance = if edge_only {
                radius
            } else {
                radius * (fraction(state) as f32).sqrt()
            };
            Vec2::from_angle(angle) * distance
        }
        EmissionShape2d::Box { half_extents } => {
            Vec2::new(sample(&(-1.0..=1.0), state), sample(&(-1.0..=1.0), state)) * half_extents
        }
    }
}

fn sample_rotation(range: &RangeInclusive<f32>, state: &mut u64) -> f32 {
    // Constant rotations leave the fixed-step random stream unchanged.
    if range.start() == range.end() {
        *range.start()
    } else {
        sample(range, state)
    }
}

fn sample(range: &RangeInclusive<f32>, state: &mut u64) -> f32 {
    lerp(*range.start(), *range.end(), fraction(state))
}

fn fraction(state: &mut u64) -> f64 {
    // SplitMix64 has a full-period stream, including for seed zero. Use 24 bits for the fraction.
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut bits = *state;
    bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    bits ^= bits >> 31;
    (bits >> 40) as f64 / 16_777_216.0
}

/// Updates particles after the selected clock's spatial propagation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct ParticleUpdateSet;

/// Installs fixed-step and virtual-clock particle simulation. Requires `SpatialPlugin`.
#[derive(Debug, Default, Clone, Copy)]
pub struct ParticlePlugin;

pub const PARTICLE_PLUGIN_ID: PluginId = PluginId::new("nara.particles");
const PARTICLE_PLUGIN_DECLARATION: PluginDeclaration =
    PluginDeclaration::new(PARTICLE_PLUGIN_ID, PluginCategory::Runtime)
        .requires_plugins(&[SPATIAL_PLUGIN_ID]);

impl Plugin for ParticlePlugin {
    fn declaration() -> &'static PluginDeclaration {
        &PARTICLE_PLUGIN_DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.configure_sets(
            CoreStage::FixedUpdate,
            ParticleUpdateSet
                .in_set(FixedUpdateSet::Finalize)
                .after(SpatialSet::AfterFixed),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            advance_fixed.in_set(ParticleUpdateSet),
        )?
        .configure_sets(
            CoreStage::PostUpdate,
            ParticleUpdateSet.after(SpatialSet::PostUpdate),
        )?
        .add_systems(
            CoreStage::PostUpdate,
            advance_virtual.in_set(ParticleUpdateSet),
        )?;
        Ok(())
    }
}

fn advance_fixed(
    time: Res<FixedTime>,
    mut emitters: Query<(&mut ParticleEmitter2d, &GlobalTransform2d)>,
) {
    advance_emitters(&mut emitters, ParticleClock2d::Fixed, time.delta());
}

fn advance_virtual(
    time: Res<VirtualTime>,
    mut emitters: Query<(&mut ParticleEmitter2d, &GlobalTransform2d)>,
) {
    advance_emitters(&mut emitters, ParticleClock2d::Virtual, time.delta);
}

fn advance_emitters(
    emitters: &mut Query<(&mut ParticleEmitter2d, &GlobalTransform2d)>,
    clock: ParticleClock2d,
    delta: Duration,
) {
    if delta.is_zero() {
        return;
    }
    for (mut emitter, global) in emitters {
        if emitter.config.clock == clock && !emitter.is_paused() {
            emitter.advance(delta, global);
        }
    }
}

//! Fixed- or virtual-clock 2D particles with an emitter-owned pool and sprite-ready quads.

use std::{mem, time::Duration};

use nara_app::{
    App, CoreStage, FixedTime, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId, VirtualTime,
};
use nara_asset::{AssetServer, AssetStates, Assets, Handle};
use nara_core::{Affine2, Color, Vec2};
use nara_ecs::schedule::{IntoScheduleConfigs, SystemSet};
use nara_ecs::{
    Commands, Component, DetectChanges, Entity, Query, Ref, Res, ResMut, SystemParam, With, Without,
};
use nara_render_core::image::ImageAsset;
use nara_scene::spatial::{GlobalTransform2d, SPATIAL_PLUGIN_ID, SpatialSet};

use crate::{material::AlphaMode2d, sprite::TextureRegion};

pub use nara_render_data::{
    EmissionShape2d, ParticleClock2d, ParticleColorRamp2d, ParticleColorStop2d, ParticleEmitter2d,
    ParticleEmitterConfig, ParticleEmitterError, ParticleRange2d, ParticleSizeRamp2d,
    ParticleSizeStop2d,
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

/// Live pool, independent RNG and playback controls of a [`ParticleEmitter2d`].
#[derive(Debug, Default, Component)]
#[component(clone_behavior = Ignore)]
pub struct ParticleEmitterState2d {
    particles: Vec<Particle>,
    pending_burst: usize,
    rate_remainder: f64,
    random: Option<(u64, u64)>,
    paused: bool,
    skip_initial_burst: bool,
    valid: bool,
    texture: Option<Handle<ImageAsset>>,
    resolved_texture: Option<Handle<ImageAsset>>,
}

impl ParticleEmitterState2d {
    /// Sets a live image override for a code-first emitter.
    pub fn set_texture(&mut self, texture: Option<Handle<ImageAsset>>) {
        self.texture = texture;
    }

    /// Replaces the settings after successful validation and reservation. Existing particles
    /// retain their birth state, with the oldest retained when capacity shrinks. A new seed
    /// restarts the random stream. Use [`Self::burst`] to queue one-shot emission at runtime.
    pub fn apply_config(
        &mut self,
        emitter: &mut ParticleEmitter2d,
        config: ParticleEmitterConfig,
    ) -> Result<(), ParticleEmitterError> {
        self.prepare(&config)?;
        emitter.config = config;
        Ok(())
    }

    fn prepare(&mut self, config: &ParticleEmitterConfig) -> Result<(), ParticleEmitterError> {
        config.validate()?;
        let capacity = config.max_particles as usize;
        reserve_pool(&mut self.particles, capacity)?;
        self.particles.truncate(capacity);
        if self.random.is_none() && !self.skip_initial_burst {
            self.pending_burst = self.pending_burst.saturating_add(config.burst as usize);
        }
        self.pending_burst = self.pending_burst.min(capacity);
        if self
            .random
            .as_ref()
            .is_none_or(|(seed, _)| *seed != config.seed)
        {
            self.random = Some((config.seed, config.seed));
        }
        self.valid = true;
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
        self.skip_initial_burst = true;
    }

    /// Queues a burst for the next active clock step. Calls combine up to the pool limit.
    pub fn burst(&mut self, count: usize) {
        self.pending_burst = self.pending_burst.saturating_add(count);
    }

    /// Queues a burst for the next active clock step.
    pub fn emit(&mut self, count: usize) {
        self.burst(count);
    }

    #[must_use]
    pub const fn particle_count(&self) -> usize {
        self.particles.len()
    }

    /// Iterates live sprite-ready quads in birth order without allocating.
    pub fn render_instances<'a>(
        &'a self,
        emitter: &'a ParticleEmitter2d,
        global: &'a GlobalTransform2d,
    ) -> impl ExactSizeIterator<Item = ParticleRenderInstance> + 'a {
        let config = &emitter.config;
        self.particles
            .iter()
            .take(if self.valid { self.particles.len() } else { 0 })
            .map(move |particle| {
                let (center, transform) = match &particle.spawn_transform {
                    Some(spawn) => (particle.position, spawn),
                    None => (global.transform_point(particle.position), global),
                };
                let progress = f64::from(particle.age.as_secs_f32() / particle.lifetime);
                let half_size = sample_curve(
                    config.size_stops.as_deref(),
                    [config.size_over_life.start, config.size_over_life.end],
                    progress,
                    |stop| (stop.position, stop.size),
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
                        config.color_stops.as_deref(),
                        [config.color_over_life.start, config.color_over_life.end],
                        progress,
                        |stop| (stop.position, stop.color),
                        lerp_color,
                    ),
                    texture: self.texture.or(self.resolved_texture),
                    texture_region: config.texture_region,
                    alpha_mode: config.alpha_mode,
                    layer: config.layer,
                    sort_key: config.sort_key,
                }
            })
    }

    fn advance(
        &mut self,
        config: &ParticleEmitterConfig,
        delta: Duration,
        global: &GlobalTransform2d,
    ) {
        let Some((_, random)) = &mut self.random else {
            return;
        };
        let seconds = delta.as_secs_f32();
        let velocity_change = config.gravity * seconds;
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
        let credit = self.rate_remainder + f64::from(config.rate) * delta.as_nanos() as f64;
        self.rate_remainder = credit % NANOS_PER_SECOND;
        let rate_count = (credit / NANOS_PER_SECOND) as usize;
        let requested = mem::take(&mut self.pending_burst).saturating_add(rate_count);
        let count =
            requested.min((config.max_particles as usize).saturating_sub(self.particles.len()));
        let spawn_transform = (!config.local_space).then_some(*global);
        let affine = spawn_transform.map_or(Affine2::IDENTITY, |transform| transform.affine());

        for _ in 0..count {
            let lifetime = sample(config.lifetime_range, random);
            let speed = sample(config.speed_range, random);
            let angle = sample(config.angle_range, random);
            let (sin, cos) = angle.sin_cos();
            let position = emission_position(config.shape, random);
            self.particles.push(Particle {
                position: affine.transform_point2(position),
                velocity: affine.transform_vector2(Vec2::new(cos, sin) * speed),
                spawn_transform,
                age: Duration::ZERO,
                lifetime,
                rotation: sample_rotation(config.initial_rotation_range, random),
                angular_velocity: sample_rotation(config.angular_velocity_range, random),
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

fn sample_curve<T: Copy, S>(
    stops: Option<&[S]>,
    [start, end]: [T; 2],
    progress: f64,
    stop_value: impl Fn(&S) -> (f32, T),
    lerp: fn(T, T, f64) -> T,
) -> T {
    let Some(stops) = stops.filter(|stops| !stops.is_empty()) else {
        return lerp(start, end, progress);
    };
    let next = stops.partition_point(|stop| f64::from(stop_value(stop).0) < progress);
    if next == 0 {
        return stop_value(&stops[0]).1;
    }
    let (t0, start) = stop_value(&stops[next - 1]);
    let Some((t1, end)) = stops.get(next).map(stop_value) else {
        return start;
    };
    let t0 = f64::from(t0);
    lerp(start, end, (progress - t0) / (f64::from(t1) - t0))
}

fn emission_position(shape: EmissionShape2d, random: &mut u64) -> Vec2 {
    match shape {
        EmissionShape2d::Point => Vec2::ZERO,
        EmissionShape2d::Circle { radius, edge_only } => {
            let angle = sample((0.0..=std::f32::consts::TAU).into(), random);
            let distance = if edge_only {
                radius
            } else {
                radius * (fraction(random) as f32).sqrt()
            };
            Vec2::from_angle(angle) * distance
        }
        EmissionShape2d::Box { half_extents } => {
            Vec2::new(
                sample((-1.0..=1.0).into(), random),
                sample((-1.0..=1.0).into(), random),
            ) * half_extents
        }
    }
}

fn sample_rotation(range: ParticleRange2d, random: &mut u64) -> f32 {
    // Constant rotations leave the fixed-step random stream unchanged.
    if range.min == range.max {
        range.min
    } else {
        sample(range, random)
    }
}

fn sample(range: ParticleRange2d, random: &mut u64) -> f32 {
    lerp(range.min, range.max, fraction(random))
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
        nara_render_data::register_render_data_schemas(app).map_err(|error| {
            PluginError::SetupFailed {
                plugin: PARTICLE_PLUGIN_ID,
                message: error.to_string(),
            }
        })?;
        crate::register_resetting_state::<ParticleEmitter2d, ParticleEmitterState2d>(
            app,
            PARTICLE_PLUGIN_ID,
        )?;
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

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        nara_render_data::register_render_data_schemas(app).map_err(|error| {
            PluginError::SetupFailed {
                plugin: PARTICLE_PLUGIN_ID,
                message: error.to_string(),
            }
        })
    }
}

fn advance_fixed(time: Res<FixedTime>, mut emitters: Emitters) {
    emitters.advance(ParticleClock2d::Fixed, time.delta());
}

fn advance_virtual(time: Res<VirtualTime>, mut emitters: Emitters) {
    emitters.advance(ParticleClock2d::Virtual, time.delta);
}

type EmitterItem = (
    Entity,
    Ref<'static, ParticleEmitter2d>,
    &'static GlobalTransform2d,
    Option<&'static mut ParticleEmitterState2d>,
);

#[derive(SystemParam)]
struct Emitters<'w, 's> {
    commands: Commands<'w, 's>,
    server: Option<ResMut<'w, AssetServer>>,
    images: Option<Res<'w, Assets<ImageAsset>>>,
    asset_states: Option<Res<'w, AssetStates>>,
    emitters: Query<'w, 's, EmitterItem>,
    orphans: Query<'w, 's, Entity, (With<ParticleEmitterState2d>, Without<ParticleEmitter2d>)>,
}

impl Emitters<'_, '_> {
    fn advance(&mut self, clock: ParticleClock2d, delta: Duration) {
        for entity in &self.orphans {
            self.commands
                .entity(entity)
                .try_remove::<ParticleEmitterState2d>();
        }
        for (entity, emitter, global, state) in &mut self.emitters {
            let config = &emitter.config;
            if config.clock != clock {
                continue;
            }
            let mut fallback = ParticleEmitterState2d::default();
            let mut state = state;
            let live = state.as_deref_mut().unwrap_or(&mut fallback);
            if emitter.is_changed() || live.random.is_none() {
                live.valid = live.prepare(config).is_ok();
            }
            live.resolved_texture = config.texture.and_then(|reference| {
                let server = self.server.as_deref_mut()?;
                server
                    .get_or_load_product(
                        reference,
                        self.images.as_deref(),
                        self.asset_states.as_deref(),
                    )
                    .ok()
            });
            if live.valid && !live.paused && !delta.is_zero() {
                live.advance(config, delta, global);
            }
            if state.is_none() {
                self.commands.entity(entity).try_insert(fallback);
            }
        }
    }
}

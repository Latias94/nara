//! Fixed- or virtual-clock 2D particles with an emitter-owned pool and sprite-ready quads.

use std::{collections::HashSet, mem, time::Duration};

use nara_app::{
    App, CoreStage, FixedBytes, FixedCheckpoint, FixedTime, Plugin, PluginCategory,
    PluginDeclaration, PluginError, PluginId, VirtualTime,
};
use nara_asset::{
    AssetLoadSet, AssetServer, AssetStates, Assets, Handle, LoadState, RuntimeAssetSource,
};
use nara_core::{Affine2, Color, Vec2};
use nara_ecs::schedule::{IntoScheduleConfigs, SystemSet};
use nara_ecs::{
    Commands, Component, DetectChanges, Entity, Local, Query, Ref, Res, ResMut, SystemParam, With,
    Without, World,
};
use nara_render_core::image::ImageAsset;
use nara_render_data::{EmissionState, LifetimeRamp, RampLerp};
use nara_scene::spatial::{
    GlobalTransform, OriginRebaseHandlerSet, SPATIAL_PLUGIN_ID, SpatialConsumerSet,
    SpatialFixedSet, SpatialRoots, WorldOriginRebase, WorldOriginRebaseEvent,
    WorldOriginRebasePoses3d,
};

use crate::{
    camera::parallax::{ParallaxScene, ParallaxScratch},
    material::AlphaMode,
    sprite::TextureRegion,
};

mod preview;
pub use preview::{
    Particle2dLimits, Particle2dPreview, Particle2dPreviewBudgetReport, Particle2dTier,
    evaluate_particle2d_budget,
};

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
    pub color: Color,
    pub texture: Option<Handle<ImageAsset>>,
    pub texture_region: Option<TextureRegion>,
    pub alpha_mode: AlphaMode,
    pub layer: i32,
    pub sort_key: i32,
    parallax_anchor: Option<ParallaxAnchor2d>,
}

impl ParticleRenderInstance {
    /// Returns the world-space birth anchor, including an identity anchor outside parallax layers.
    /// Local-space particles return `None` and use the emitter's current parallax placement.
    #[must_use]
    pub const fn parallax_anchor(&self) -> Option<ParallaxAnchor2d> {
        self.parallax_anchor
    }
}

pub use crate::camera::parallax::ParallaxAnchor2d;

#[derive(SystemParam)]
pub(crate) struct ParallaxHistory<'w, 's> {
    scene: ParallaxScene<'w, 's>,
    scratch: Local<'s, ParallaxScratch>,
}

impl ParallaxHistory<'_, '_> {
    pub(crate) fn capture(&mut self, entity: Entity) -> ParallaxAnchor2d {
        self.scene
            .anchor(entity, &mut self.scratch)
            .unwrap_or_default()
    }
}

/// Live pool, independent RNG and playback controls of a [`ParticleEmitter2d`].
#[derive(Debug, Clone, Default, Component)]
#[component(clone_behavior = Ignore)]
pub struct ParticleEmitterState2d {
    particles: Vec<Particle>,
    pending_burst: usize,
    emission: EmissionState,
    random: Option<(u64, u64)>,
    paused: bool,
    skip_initial_burst: bool,
    valid: bool,
    texture: Option<Handle<ImageAsset>>,
    resolved_texture: Option<Handle<ImageAsset>>,
}

impl FixedCheckpoint for ParticleEmitterState2d {
    const KEY: &'static str = "nara.particles.2d";
    fn fixed_in_world(&self, world: &World, owner: Entity) -> bool {
        world
            .get::<ParticleEmitter2d>(owner)
            .is_some_and(|e| e.config.clock == ParticleClock2d::Fixed)
    }
    fn same_fixed_state(&self, saved: &Self) -> bool {
        self.pending_burst == saved.pending_burst
            && self.emission.fixed_state_fields() == saved.emission.fixed_state_fields()
            && self.random == saved.random
            && self.paused == saved.paused
            && self.skip_initial_burst == saved.skip_initial_burst
            && self.valid == saved.valid
            && self.particles == saved.particles
    }
    fn restore(&mut self, saved: &Self) {
        let textures = (self.texture, self.resolved_texture);
        self.clone_from(saved);
        (self.texture, self.resolved_texture) = textures;
    }
    fn restore_missing(&self) -> Option<Self> {
        let mut state = Self::default();
        state.restore(self);
        Some(state)
    }
    fn encode(&self, _: &World, _: Entity, out: &mut FixedBytes<'_>) {
        let (credit, elapsed, bursts) = self.emission.fixed_state_fields();
        out.f64(credit);
        out.f64(elapsed);
        out.u64(bursts);
        out.len_prefix(self.pending_burst);
        out.flag(self.paused);
        out.flag(self.skip_initial_burst);
        out.flag(self.valid);
        out.option(self.random, |out, (seed, state)| {
            out.u64(seed);
            out.u64(state);
        });
        out.len_prefix(self.particles.len());
        for p in &self.particles {
            out.floats(p.position.to_array());
            out.floats(p.velocity.to_array());
            out.duration(p.age);
            out.floats([p.lifetime, p.rotation, p.angular_velocity]);
            out.option(p.birth, |out, birth| {
                out.floats(birth.transform.to_cols_array());
                birth.parallax_anchor.encode(out);
            });
        }
    }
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
        self.emission = EmissionState::default();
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
        global: &'a GlobalTransform,
    ) -> impl ExactSizeIterator<Item = ParticleRenderInstance> + 'a {
        let affine = crate::projected_affine(global);
        let config = &emitter.config;
        let particles = if self.valid {
            self.particles.as_slice()
        } else {
            &[]
        };
        let remaining = if affine.is_some() {
            particles.len()
        } else {
            particles.iter().filter(|p| p.birth.is_some()).count()
        };
        let inner = particles.iter().filter_map(move |particle| {
            let (center, transform) = match particle.birth {
                Some(birth) => (particle.position, birth.transform),
                None => {
                    let transform = affine?;
                    (transform.transform_point2(particle.position), transform)
                }
            };
            let progress = particle.age.as_secs_f32() / particle.lifetime;
            let half_size = LifetimeRamp::sample_sorted(
                config.size_stops.as_deref().unwrap_or_default(),
                [config.size_over_life.start, config.size_over_life.end],
                progress,
                |stop| (stop.position, stop.size),
            ) * 0.5;
            let rotation = f64::from(particle.rotation)
                + f64::from(particle.angular_velocity) * particle.age.as_secs_f64();
            let basis = transform.matrix2;
            let (world_x_axis, world_y_axis) = if rotation == 0.0 {
                (basis.x_axis, basis.y_axis)
            } else {
                let (sin, cos) = rotation.sin_cos();
                (
                    basis * Vec2::new(cos as f32, sin as f32),
                    basis * Vec2::new(-sin as f32, cos as f32),
                )
            };

            Some(ParticleRenderInstance {
                world_center: center,
                world_x_axis: world_x_axis * half_size,
                world_y_axis: world_y_axis * half_size,
                color: LifetimeRamp::sample_sorted(
                    config.color_stops.as_deref().unwrap_or_default(),
                    [config.color_over_life.start, config.color_over_life.end],
                    progress,
                    |stop| (stop.position, stop.color),
                ),
                texture: self.texture.or(self.resolved_texture),
                texture_region: config.texture_region,
                alpha_mode: config.alpha_mode,
                layer: config.layer,
                sort_key: config.sort_key,
                parallax_anchor: particle.birth.map(|birth| birth.parallax_anchor),
            })
        });
        RenderInstances { remaining, inner }
    }

    fn advance(
        &mut self,
        config: &ParticleEmitterConfig,
        delta: Duration,
        global: &GlobalTransform,
        capture_anchor: impl FnOnce() -> ParallaxAnchor2d,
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

        let Some(world_from_local) = crate::projected_affine(global) else {
            return;
        };
        let free = config
            .max_particles
            .saturating_sub(self.particles.len() as u32);
        let pending = u32::try_from(mem::take(&mut self.pending_burst)).unwrap_or(u32::MAX);
        let burst = if pending > 0 {
            self.emission.emit_burst(pending, free)
        } else {
            0
        };
        let batch = self
            .emission
            .advance_duration(delta, config.rate, free - burst);
        let count = burst + batch.spawn_count;
        if count == 0 {
            return;
        }
        let birth = (!config.local_space).then(|| ParticleBirth {
            transform: world_from_local,
            parallax_anchor: capture_anchor(),
        });
        let affine = birth.map_or(Affine2::IDENTITY, |birth| birth.transform);

        for _ in 0..count {
            let lifetime = sample(config.lifetime_range, random);
            let speed = sample(config.speed_range, random);
            let angle = sample(config.angle_range, random);
            let (sin, cos) = angle.sin_cos();
            let position = emission_position(config.shape, random);
            self.particles.push(Particle {
                position: affine.transform_point2(position),
                velocity: affine.transform_vector2(Vec2::new(cos, sin) * speed),
                birth,
                age: Duration::ZERO,
                lifetime,
                rotation: sample_rotation(config.initial_rotation_range, random),
                angular_velocity: sample_rotation(config.angular_velocity_range, random),
            });
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ParticleBirth {
    transform: Affine2,
    parallax_anchor: ParallaxAnchor2d,
}

struct RenderInstances<I> {
    remaining: usize,
    inner: I,
}

impl<I: Iterator> Iterator for RenderInstances<I> {
    type Item = I::Item;

    fn next(&mut self) -> Option<Self::Item> {
        let item = self.inner.next()?;
        self.remaining -= 1;
        Some(item)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl<I: Iterator> ExactSizeIterator for RenderInstances<I> {}

#[derive(Debug, Clone, PartialEq)]
struct Particle {
    position: Vec2,
    velocity: Vec2,
    birth: Option<ParticleBirth>,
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
    range.min.ramp_lerp(range.max, fraction(random))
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
        .with_rollback_compatibility(nara_app::RollbackCompatibility::Checkpointable)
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
        app.register_fixed_checkpoint::<ParticleEmitter2d>()?;
        app.register_fixed_checkpoint::<ParticleEmitterState2d>()?;
        app.configure_sets(
            CoreStage::FixedUpdate,
            ParticleUpdateSet.in_set(SpatialFixedSet::Particles),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            advance_fixed.in_set(ParticleUpdateSet),
        )?
        .configure_sets(
            CoreStage::PostUpdate,
            ParticleUpdateSet.in_set(SpatialConsumerSet::VirtualParticles),
        )?
        .add_systems(
            CoreStage::PostUpdate,
            advance_virtual.in_set(ParticleUpdateSet),
        )?
        .add_systems(
            WorldOriginRebase,
            rebase_particles.in_set(OriginRebaseHandlerSet::Particles2d),
        )?
        .add_systems(
            CoreStage::TaskUpdate,
            retry_deferred_particle_images.before(AssetLoadSet::Publish),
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

pub(crate) fn rebase_particles(
    event: Res<WorldOriginRebaseEvent>,
    poses: Res<WorldOriginRebasePoses3d>,
    mut roots: SpatialRoots,
    mut emitters: Query<(Entity, &mut ParticleEmitterState2d)>,
) {
    for (entity, mut state) in &mut emitters {
        let shift = rebase_displacement(&poses, entity, event.delta);
        let camera_delta = history_camera_delta(&mut roots, entity, &event);
        if shift == [0.0; 2] && camera_delta == Vec2::ZERO {
            continue;
        }
        for particle in &mut state.particles {
            if let Some(birth) = &mut particle.birth {
                particle.position = poses
                    .translate_position(entity, particle.position.extend(0.0), -event.delta)
                    .truncate();
                birth.parallax_anchor.rebase(shift, camera_delta);
            }
        }
    }
}

pub(crate) fn history_camera_delta(
    roots: &mut SpatialRoots,
    entity: Entity,
    event: &WorldOriginRebaseEvent,
) -> Vec2 {
    if roots.is_exempt(entity) {
        Vec2::ZERO
    } else {
        event.delta.truncate()
    }
}

pub(crate) fn rebase_displacement(
    poses: &WorldOriginRebasePoses3d,
    entity: Entity,
    delta: nara_core::Vec3,
) -> [f64; 2] {
    let coarse = poses.translate_position(entity, nara_core::Vec3::ZERO, -delta);
    if !coarse.is_finite() {
        return [0.0; 2];
    }
    let residual = poses.translate_position(entity, -coarse, -delta);
    (coarse.truncate().as_dvec2() + residual.truncate().as_dvec2()).to_array()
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
    &'static GlobalTransform,
    Option<&'static mut ParticleEmitterState2d>,
);

#[derive(SystemParam)]
struct Emitters<'w, 's> {
    commands: Commands<'w, 's>,
    server: Option<ResMut<'w, AssetServer>>,
    images: Option<Res<'w, Assets<ImageAsset>>>,
    asset_states: Option<Res<'w, AssetStates>>,
    parallax: ParallaxHistory<'w, 's>,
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
                live.advance(config, delta, global, || self.parallax.capture(entity));
            }
            if state.is_none() {
                self.commands.entity(entity).try_insert(fallback);
            }
        }
    }
}

fn retry_deferred_particle_images(
    server: Option<ResMut<AssetServer>>,
    source: Option<Res<RuntimeAssetSource>>,
    states: Option<Res<AssetStates>>,
    images: Option<Res<Assets<ImageAsset>>>,
    emitters: Query<&ParticleEmitter2d>,
    mut checked: Local<HashSet<Handle<ImageAsset>>>,
) {
    let (Some(mut server), Some(source), Some(states), Some(images)) =
        (server, source, states, images)
    else {
        return;
    };
    checked.clear();
    for emitter in &emitters {
        let Some(reference) = emitter.config.texture else {
            continue;
        };
        let Some(handle) = server.get_product_handle::<ImageAsset>(reference) else {
            continue;
        };
        if let Some(LoadState::NotResident { reference: missing }) =
            states.state(handle.id()).map(|state| state.load_state())
            && crate::published_asset(&images, Some(&states), handle).is_none()
            && checked.insert(handle)
            && source.backend().is_resident(*missing, None)
        {
            // The typed queue reuses the reserved slot. The resident probe never starts a fetch.
            let _ = server.load_product::<ImageAsset>(reference);
        }
    }
}

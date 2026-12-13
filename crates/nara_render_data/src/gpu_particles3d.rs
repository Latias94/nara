use crate::{
    GpuParticleDimension, GpuParticlePlayback, gpu_particle_playback::sync_attached_emitters,
};
use nara_core::{Color, Vec2, Vec3};
use nara_ecs::{
    Component, Entity,
    bevy_ecs::{lifecycle::HookContext, world::DeferredWorld},
};
use nara_reflect::{Schema, SchemaValue};
use nara_scene::spatial::Transform3d;
#[cfg(feature = "runtime")]
use {
    nara_app::VirtualTime,
    nara_ecs::{Query, Res},
    std::sync::{Arc, Weak},
};
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, SchemaValue)]
pub enum VfxBlendMode {
    /// Premultiplied alpha compositing.
    #[default]
    #[schema(discriminant = 0)]
    Alpha,
    /// Adds alpha-weighted RGB and composites alpha coverage.
    #[schema(discriminant = 1)]
    Additive,
}
pub const MAX_GPU_PARTICLES_PER_EMITTER: u32 = 131_072;

#[derive(Clone, Copy, Debug, Default, PartialEq, SchemaValue)]
pub enum GpuParticleSpawnShape3d {
    #[default]
    #[schema(discriminant = 0)]
    Point,
    #[schema(discriminant = 1)]
    Box { half_extents: Vec3 },
    #[schema(discriminant = 2)]
    Sphere { radius: f32 },
    /// An annulus in the emitter's local XZ plane, sampled uniformly by area.
    #[schema(discriminant = 3)]
    Ring {
        inner_radius: f32,
        outer_radius: f32,
    },
}

/// World-space GPU particle simulation. The emitter's affine transform places spawn positions;
/// its orientation rotates initial velocities. Gravity is world-space.
#[derive(Clone, Copy, Debug, Component, Schema)]
#[schema(
    id = "nara.GpuParticleEmitter3d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
#[require(Transform3d, GpuParticleSpawnClock, GpuParticlePlayback)]
#[component(on_add = sync_attached_emitters, on_remove = detach_playback)]
pub struct GpuParticleEmitter3d {
    pub max_particles: u32,
    pub spawn_rate: f32,
    /// Number emitted at the beginning of each playback stream.
    pub initial_burst: u32,
    /// After the initial burst, only explicit burst requests emit new particles.
    pub one_shot: bool,
    pub lifetime_range: Vec2,
    pub spawn_shape: GpuParticleSpawnShape3d,
    pub initial_velocity: Vec3,
    pub velocity_spread: Vec3,
    pub gravity: Vec3,
    pub drag: f32,
    /// Scale of the procedural wind gust acceleration.
    pub wind_influence: f32,
    pub start_size: f32,
    pub end_size: f32,
    pub start_color: Color,
    pub end_color: Color,
    pub blend: VfxBlendMode,
    /// The camera whose opaque depth drives collisions. An unavailable camera disables collisions.
    #[schema(skip)]
    pub collision_camera: Option<Entity>,
    pub restitution: f32,
    /// Tangential velocity lost on collision, in `0..=1`.
    pub collision_friction: f32,
    /// Fade distance in world units at intersections with opaque surfaces.
    pub soft_depth: f32,
}

fn detach_playback(world: DeferredWorld<'_>, context: HookContext) {
    GpuParticleDimension::ThreeD.detach(world, context.entity);
}

impl Default for GpuParticleEmitter3d {
    fn default() -> Self {
        Self {
            max_particles: 16_384,
            spawn_rate: 1000.0,
            initial_burst: 0,
            one_shot: false,
            lifetime_range: Vec2::new(1.0, 2.0),
            spawn_shape: GpuParticleSpawnShape3d::Point,
            initial_velocity: Vec3::Y,
            velocity_spread: Vec3::splat(0.5),
            gravity: -Vec3::Y * 2.0,
            drag: 0.1,
            wind_influence: 0.0,
            start_size: 0.08,
            end_size: 0.02,
            start_color: Color::WHITE,
            end_color: Color::rgba(1.0, 1.0, 1.0, 0.0),
            blend: VfxBlendMode::Alpha,
            collision_camera: None,
            restitution: 0.35,
            collision_friction: 0.2,
            soft_depth: 0.1,
        }
    }
}

impl GpuParticleEmitter3d {
    pub fn capacity(self) -> u32 {
        self.max_particles.min(MAX_GPU_PARTICLES_PER_EMITTER)
    }
}

#[derive(Clone, Default, Component)]
#[component(clone_behavior = Ignore)]
pub struct GpuParticleSpawnClock {
    #[cfg(feature = "runtime")]
    identity: Weak<()>,
    #[cfg(feature = "runtime")]
    remainder: f64,
    #[cfg(feature = "runtime")]
    started: bool,
    pub total: u32,
    pub current: u32,
    pub elapsed_seconds: f64,
    pub delta_seconds: f32,
}

#[cfg(feature = "runtime")]
pub fn advance(
    time: Res<VirtualTime>,
    mut emitters: Query<(
        &GpuParticleEmitter3d,
        &mut GpuParticlePlayback,
        &mut GpuParticleSpawnClock,
    )>,
) {
    for (emitter, mut playback, mut clock) in &mut emitters {
        let generation = playback.generation(GpuParticleDimension::ThreeD);
        if clock.identity.as_ptr() != Arc::as_ptr(generation) {
            *clock = GpuParticleSpawnClock {
                identity: Arc::downgrade(generation),
                ..Default::default()
            };
        }
        clock.current = 0;
        clock.delta_seconds = 0.0;
        let capacity = emitter.capacity();
        if !playback.is_playing() || capacity == 0 || time.delta.is_zero() {
            continue;
        }
        let delta = time.delta.as_secs_f64();
        clock.elapsed_seconds += delta;
        clock.delta_seconds = delta as f32;
        let rate = if emitter.one_shot || !emitter.spawn_rate.is_finite() {
            0.0
        } else {
            emitter
                .spawn_rate
                .clamp(0.0, MAX_GPU_PARTICLES_PER_EMITTER as f32 * 1024.0)
        };
        let emissions = delta * f64::from(rate) + clock.remainder;
        clock.remainder = emissions.fract();
        let initial = if clock.started {
            0
        } else {
            emitter.initial_burst
        };
        clock.started = true;
        clock.current = (emissions.floor() as u32)
            .saturating_add(initial)
            .saturating_add(playback.take_burst(GpuParticleDimension::ThreeD))
            .min(capacity);
        clock.total = clock.total.wrapping_add(clock.current);
    }
}

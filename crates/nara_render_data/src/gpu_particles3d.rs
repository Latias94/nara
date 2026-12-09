use nara_core::{Color, Vec2, Vec3};
use nara_ecs::Component;
use nara_reflect::{Schema, SchemaValue};
use nara_scene::spatial::Transform3d;
#[cfg(feature = "runtime")]
use {
    nara_app::VirtualTime,
    nara_ecs::{Query, Res},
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
#[require(Transform3d, GpuParticleSpawnClock)]
pub struct GpuParticleEmitter3d {
    pub max_particles: u32,
    pub spawn_rate: f32,
    pub burst_queue: u32,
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
    /// Collide with surfaces visible to the first rendered camera that sees this emitter.
    pub depth_collision: bool,
    pub restitution: f32,
    /// Tangential velocity lost on collision, in `0..=1`.
    pub collision_friction: f32,
    /// Fade distance in world units at intersections with opaque surfaces.
    pub soft_depth: f32,
    pub enabled: bool,
}

impl Default for GpuParticleEmitter3d {
    fn default() -> Self {
        Self {
            max_particles: 16_384,
            spawn_rate: 1000.0,
            burst_queue: 0,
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
            depth_collision: false,
            restitution: 0.35,
            collision_friction: 0.2,
            soft_depth: 0.1,
            enabled: true,
        }
    }
}

impl GpuParticleEmitter3d {
    pub fn burst(&mut self, count: u32) {
        self.burst_queue = self
            .burst_queue
            .saturating_add(count)
            .min(MAX_GPU_PARTICLES_PER_EMITTER);
    }

    pub fn capacity(self) -> u32 {
        self.max_particles.min(MAX_GPU_PARTICLES_PER_EMITTER)
    }
}

#[derive(Clone, Copy, Default, Component)]
pub struct GpuParticleSpawnClock {
    #[cfg(feature = "runtime")]
    remainder: f64,
    pub total: u32,
    pub current: u32,
}

#[cfg(feature = "runtime")]
pub fn advance(
    time: Res<VirtualTime>,
    mut emitters: Query<(&mut GpuParticleEmitter3d, &mut GpuParticleSpawnClock)>,
) {
    for (mut emitter, mut clock) in &mut emitters {
        if !emitter.enabled {
            clock.current = 0;
            continue;
        }
        let capacity = emitter.capacity();
        let rate = f64::from(
            (if emitter.spawn_rate.is_finite() {
                emitter.spawn_rate.max(0.0)
            } else {
                0.0
            })
            .min(MAX_GPU_PARTICLES_PER_EMITTER as f32 * 1024.0),
        );
        let emissions = time.delta.as_secs_f64() * rate + clock.remainder;
        clock.remainder = emissions.fract();
        let burst = if emitter.burst_queue > 0 {
            std::mem::take(&mut emitter.burst_queue)
        } else {
            0
        };
        clock.current = (emissions.floor() as u32)
            .saturating_add(burst)
            .min(capacity);
        clock.total = clock.total.wrapping_add(clock.current);
    }
}

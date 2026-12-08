use nara_app::VirtualTime;
use nara_core::{Color, Vec3};
use nara_ecs::{Component, Query, Res};
use nara_scene::spatial::Transform3d;

use super::VfxBlendMode;

pub const MAX_GPU_PARTICLES_PER_EMITTER: u32 = 131_072;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum GpuParticleSpawnShape3d {
    #[default]
    Point,
    Box {
        half_extents: Vec3,
    },
    Sphere {
        radius: f32,
    },
    /// An annulus in the emitter's local XZ plane, sampled uniformly by area.
    Ring {
        inner_radius: f32,
        outer_radius: f32,
    },
}

/// World-space GPU particle simulation. The emitter's affine transform places spawn positions;
/// its orientation rotates initial velocities. Gravity is world-space.
#[derive(Clone, Copy, Debug, Component)]
#[require(Transform3d, GpuParticleSpawnClock)]
pub struct GpuParticleEmitter3d {
    pub max_particles: u32,
    pub spawn_rate: f32,
    pub burst_queue: u32,
    pub lifetime_range: [f32; 2],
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
            lifetime_range: [1.0, 2.0],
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

    pub(crate) fn capacity(self) -> u32 {
        self.max_particles.min(MAX_GPU_PARTICLES_PER_EMITTER)
    }
}

#[derive(Clone, Copy, Default, Component)]
pub(crate) struct GpuParticleSpawnClock {
    remainder: f64,
    pub(crate) total: u32,
    pub(crate) current: u32,
}

pub(super) fn advance(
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
            super::nonnegative(emitter.spawn_rate)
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

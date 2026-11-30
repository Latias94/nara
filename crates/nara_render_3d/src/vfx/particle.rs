use std::sync::Arc;

use nara_asset::{AssetProductRef, model::MeshAsset};
use nara_core::{Affine3A, Color, Vec3};
use nara_ecs::Component;
use nara_scene::spatial::Transform3d;

use super::{LifetimeCurve, nonnegative};

pub const MAX_PARTICLES_PER_EMITTER: usize = 4096;

/// Geometry shared by every live particle in an emitter.
#[derive(Clone, Debug, Default)]
pub enum ParticleShape3d {
    #[default]
    CameraFacing,
    /// A screen-facing quad whose long axis follows the projected world velocity.
    VelocityStretched {
        /// The time used to convert projected speed to extra length in world units.
        stretch_seconds: f32,
    },
    /// An immutable, unlit mesh drawn in its bind pose, using UV0 and linear vertex color.
    Mesh(Arc<MeshAsset>),
}

/// Continuous emission, world-space motion, and appearance of a particle effect.
#[derive(Clone, Debug)]
pub struct ParticleSettings3d {
    pub shape: ParticleShape3d,
    /// Continuous particles per virtual second. Zero leaves emission to explicit bursts.
    pub rate: f32,
    /// Lifetime assigned to new particles, in virtual seconds.
    pub lifetime: f32,
    /// Initial velocity in emitter-local units per second.
    pub velocity: Vec3,
    /// Independent half-ranges of the initial local velocity on each axis.
    pub velocity_spread: Vec3,
    /// World-space acceleration in units per second squared.
    pub gravity: Vec3,
    /// Linear drag coefficient in inverse seconds.
    pub drag: f32,
    /// Full quad width and height in world units, or the uniform scale of a mesh particle.
    pub size: LifetimeCurve<f32>,
    /// Linear tint and opacity over normalized particle age.
    pub color: LifetimeCurve<Color>,
    /// Optional resident image product. The renderer uses white while it is unavailable.
    pub texture: Option<AssetProductRef>,
    /// Intersection fade distance in world units. Zero uses a hard depth test.
    pub soft_depth: f32,
    /// The live particle limit, clamped to [`MAX_PARTICLES_PER_EMITTER`].
    pub max_particles: usize,
    /// Seed for initial velocity variation.
    pub seed: u64,
}

impl Default for ParticleSettings3d {
    fn default() -> Self {
        Self {
            shape: ParticleShape3d::CameraFacing,
            rate: 12.0,
            lifetime: 1.0,
            velocity: Vec3::Y,
            velocity_spread: Vec3::splat(0.5),
            gravity: Vec3::ZERO,
            drag: 0.0,
            size: LifetimeCurve::constant(0.2),
            color: LifetimeCurve::linear(Color::WHITE, Color::rgba(1.0, 1.0, 1.0, 0.0)),
            texture: None,
            soft_depth: 0.0,
            max_particles: 256,
            seed: 0,
        }
    }
}

/// Simulates an emitter after 3D transform propagation using the App's virtual frame clock.
/// Existing particles keep their world positions while new particles follow the emitter.
#[derive(Debug, Default, Component)]
#[require(Transform3d)]
pub struct ParticleEmitter3d {
    pub settings: ParticleSettings3d,
    particles: Vec<Particle>,
    previous_origin: Option<Vec3>,
    credit: f64,
    pending: usize,
    sequence: u64,
}

impl ParticleEmitter3d {
    #[must_use]
    pub fn new(settings: ParticleSettings3d) -> Self {
        Self {
            settings,
            ..Self::default()
        }
    }

    /// Queues particles for the next update at the current emitter pose.
    /// Requests beyond the available live capacity expire on that update.
    pub fn burst(&mut self, count: usize) {
        self.pending = self
            .pending
            .saturating_add(count)
            .min(MAX_PARTICLES_PER_EMITTER);
    }

    #[must_use]
    pub fn live_count(&self) -> usize {
        self.particles.len()
    }

    pub(super) fn particles(&self) -> &[Particle] {
        &self.particles
    }

    pub(super) fn advance(&mut self, transform: Affine3A, delta: f64) {
        let origin = transform.translation.into();
        let previous = std::mem::replace(
            &mut self.previous_origin,
            transform.is_finite().then_some(origin),
        );
        let settings = &self.settings;
        let limit = settings.max_particles.min(MAX_PARTICLES_PER_EMITTER);
        let gravity = if settings.gravity.is_finite() {
            settings.gravity
        } else {
            Vec3::ZERO
        };
        let drag = f64::from(nonnegative(settings.drag));
        let motion = Motion::new(delta, gravity, drag);
        self.particles
            .retain_mut(|particle| particle.advance(delta, motion));
        self.particles.truncate(limit);

        let rate = f64::from(nonnegative(settings.rate));
        let credit = self.credit + rate * delta;
        self.credit = if rate > 0.0 { credit.fract() } else { 0.0 };
        let burst = std::mem::take(&mut self.pending).min(limit - self.particles.len());
        let lifetime = f64::from(nonnegative(settings.lifetime));
        if self.previous_origin.is_none() || lifetime == 0.0 || !settings.velocity.is_finite() {
            return;
        }

        let continuous = (credit.floor() as usize).min(limit - self.particles.len() - burst);
        let spread = settings
            .velocity_spread
            .to_array()
            .map(|value| nonnegative(value.abs()));
        for index in (0..continuous).rev() {
            let age = ((index as f64 + self.credit) / rate).min(delta);
            if age >= lifetime {
                continue;
            }
            let position = previous.map_or(origin, |previous| {
                origin
                    .as_dvec3()
                    .lerp(previous.as_dvec3(), age / delta)
                    .as_vec3()
            });
            let mut particle = spawn(
                settings,
                transform,
                position,
                spread,
                lifetime,
                &mut self.sequence,
            );
            if particle.advance(age, Motion::new(age, gravity, drag)) {
                self.particles.push(particle);
            }
        }
        for _ in 0..burst {
            let particle = spawn(
                settings,
                transform,
                origin,
                spread,
                lifetime,
                &mut self.sequence,
            );
            if particle.velocity.is_finite() {
                self.particles.push(particle);
            }
        }
    }
}

#[derive(Debug)]
pub(super) struct Particle {
    pub(super) position: Vec3,
    pub(super) velocity: Vec3,
    age: f64,
    lifetime: f64,
}

impl Particle {
    pub(super) fn normalized_age(&self) -> f32 {
        (self.age / self.lifetime) as f32
    }

    fn advance(&mut self, delta: f64, motion: Motion) -> bool {
        self.age += delta;
        if self.age >= self.lifetime {
            return false;
        }
        self.position += self.velocity * motion.travel + motion.gravity_travel;
        self.velocity = self.velocity * motion.retention + motion.gravity_velocity;
        self.position.is_finite() && self.velocity.is_finite()
    }
}

#[derive(Clone, Copy)]
struct Motion {
    travel: f32,
    retention: f32,
    gravity_travel: Vec3,
    gravity_velocity: Vec3,
}

impl Motion {
    fn new(delta: f64, gravity: Vec3, drag: f64) -> Self {
        let scaled = delta * drag;
        let retention = (-scaled).exp();
        // Closed-form integration of dv/dt = gravity - drag * v. Use the series near zero
        // to preserve the acceleration term when travel almost equals delta.
        let (travel, acceleration_travel) = if scaled < 1e-3 {
            let correction = scaled * scaled;
            (
                delta * (1.0 - scaled / 2.0 + correction / 6.0),
                delta * delta * (0.5 - scaled / 6.0 + correction / 24.0),
            )
        } else {
            let travel = -(-scaled).exp_m1() / drag;
            (travel, (delta - travel) / drag)
        };
        Self {
            travel: travel as f32,
            retention: retention as f32,
            gravity_travel: (gravity.as_dvec3() * acceleration_travel).as_vec3(),
            gravity_velocity: (gravity.as_dvec3() * travel).as_vec3(),
        }
    }
}

fn spawn(
    settings: &ParticleSettings3d,
    transform: Affine3A,
    position: Vec3,
    spread: [f32; 3],
    lifetime: f64,
    sequence: &mut u64,
) -> Particle {
    let variation = spread.map(|spread| signed_sample(settings.seed, sequence) * spread);
    let velocity = transform.transform_vector3(settings.velocity + Vec3::from_array(variation));
    Particle {
        position,
        velocity,
        age: 0.0,
        lifetime,
    }
}

fn signed_sample(seed: u64, sequence: &mut u64) -> f32 {
    // SplitMix64 gives independent, repeatable samples without a per-emitter heap allocation.
    *sequence = sequence.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut bits = seed.wrapping_add(*sequence);
    bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    bits ^= bits >> 31;
    (bits >> 40) as f32 / 8_388_608.0 - 1.0
}

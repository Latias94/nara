use std::{
    f32::consts::{FRAC_PI_2, PI},
    sync::Arc,
};

use nara_asset::{AssetSlot, image::ImageAsset, model::MeshAsset};
use nara_core::{Affine3A, Color, Quat, Vec3};
use nara_ecs::Component;
use nara_render_data::EmissionState;
use nara_scene::spatial::Transform;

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

/// The emitter-local region that supplies particle birth positions.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum EmissionShape3d {
    #[default]
    Point,
    Sphere {
        radius: f32,
        /// Samples the surface when true and the full volume when false.
        surface_only: bool,
    },
    /// Emits from a disc in the XZ plane, tilting initial velocities away from local `+Y`.
    Cone {
        /// Half-angle in radians at the edge of the disc, clamped to `[0, π/2]`.
        angle: f32,
        /// Radius of the emission disc. Zero emits from its center with the same angular spread.
        radius: f32,
    },
    /// Samples the volume of an axis-aligned box centered on the emitter.
    Box { half_extents: Vec3 },
}

impl EmissionShape3d {
    fn sample(self, velocity: Vec3, seed: u64, sequence: &mut u64) -> (Vec3, Vec3) {
        let mut sample = || signed_sample(seed, sequence);
        match self {
            Self::Point => (Vec3::ZERO, velocity),
            Self::Sphere {
                radius,
                surface_only,
            } => {
                let y = sample();
                let xz = radial_direction(sample()) * (1.0 - y * y).sqrt();
                let depth = if surface_only {
                    1.0
                } else {
                    (0.5 * sample() + 0.5).cbrt()
                };
                let offset = (xz + Vec3::Y * y) * (nonnegative(radius) * depth);
                (offset, velocity)
            }
            Self::Cone { angle, radius } => {
                let radial = radial_direction(sample());
                let fraction = (0.5 * sample() + 0.5).sqrt();
                let tilt = nonnegative(angle).min(FRAC_PI_2) * fraction;
                let rotation = Quat::from_axis_angle(Vec3::Y.cross(radial), tilt);
                let offset = radial * (nonnegative(radius) * fraction);
                (offset, rotation * velocity)
            }
            Self::Box { half_extents } => {
                let extent = Vec3::from_array(half_extents.to_array().map(nonnegative));
                let offset = Vec3::new(sample(), sample(), sample()) * extent;
                (offset, velocity)
            }
        }
    }
}

fn radial_direction(sample: f32) -> Vec3 {
    let (sin, cos) = (sample * PI).sin_cos();
    Vec3::new(cos, 0.0, sin)
}

/// Continuous emission, motion, and appearance of a particle effect.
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
    /// Acceleration in units per second squared, in the particle's simulation space.
    pub gravity: Vec3,
    /// Linear drag coefficient in inverse seconds.
    pub drag: f32,
    /// Full quad width and height in world units, or the uniform scale of a mesh particle.
    pub size: LifetimeCurve<f32>,
    /// Linear tint and opacity over normalized particle age.
    pub color: LifetimeCurve<Color>,
    /// Optional resident image product. The renderer uses white while it is unavailable.
    pub texture: Option<AssetSlot<ImageAsset>>,
    /// Intersection fade distance in world units. Zero uses a hard depth test.
    pub soft_depth: f32,
    /// The live particle limit, clamped to [`MAX_PARTICLES_PER_EMITTER`].
    pub max_particles: usize,
    /// Seed for birth positions and initial velocity variation.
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
/// Particles simulate in world space by default. Mesh particles inherit the emitter orientation
/// at birth and keep it as they travel.
#[derive(Debug, Default, Component)]
#[require(Transform)]
pub struct ParticleEmitter3d {
    pub settings: ParticleSettings3d,
    pub emission_shape: EmissionShape3d,
    /// New particles simulate relative to the emitter and follow its pose. Existing particles
    /// retain the simulation space they were born in. Particle sizes remain in world units.
    pub local_space: bool,
    /// `(columns, rows)` of the texture sheet. Frames play once over each particle's lifetime,
    /// from left to right, then top to bottom. A zero dimension uses the full texture.
    pub flipbook: Option<(u32, u32)>,
    particles: Vec<Particle>,
    previous_origin: Option<[f64; 3]>,
    emission: EmissionState,
    pending: usize,
    sequence: u64,
    paused: bool,
}

impl ParticleEmitter3d {
    #[must_use]
    pub fn new(settings: ParticleSettings3d) -> Self {
        Self {
            settings,
            ..Self::default()
        }
    }

    /// Queues particles for the next unpaused update at the current emitter pose.
    /// Requests beyond the available live capacity expire on that update.
    pub fn burst(&mut self, count: usize) {
        self.pending = self
            .pending
            .saturating_add(count)
            .min(MAX_PARTICLES_PER_EMITTER);
    }

    /// Freezes particle motion, aging, and emission. Local particles still follow the emitter.
    pub fn pause(&mut self) {
        self.paused = true;
        self.previous_origin = None;
    }

    /// Resumes simulation, including any queued bursts.
    pub fn resume(&mut self) {
        self.paused = false;
    }

    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Removes live particles and drops queued bursts and fractional emission credit.
    pub fn clear(&mut self) {
        self.particles.clear();
        self.previous_origin = None;
        self.emission = EmissionState::default();
        self.pending = 0;
    }

    /// Returns the number of live particles, excluding queued births.
    #[must_use]
    pub fn particle_count(&self) -> usize {
        self.particles.len()
    }

    #[must_use]
    pub fn live_count(&self) -> usize {
        self.particle_count()
    }

    #[cfg(any(feature = "wgpu", test))]
    pub(super) fn particles(&self) -> &[Particle] {
        &self.particles
    }

    pub(super) fn translate_origin(&mut self, delta: [f64; 3]) {
        if let Some(position) = &mut self.previous_origin {
            add_offset(position, delta);
        }
        for particle in &mut self.particles {
            if matches!(particle.space, ParticleSpace::World(..)) {
                add_offset(&mut particle.position, delta);
            }
        }
    }

    pub(super) fn advance(&mut self, transform: Affine3A, delta: f64) {
        if self.paused {
            return;
        }
        let origin = Vec3::from(transform.translation).as_dvec3().to_array();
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

        let rate = nonnegative(settings.rate);
        if rate == 0.0 {
            self.emission.clear_credit();
        }
        let free = (limit - self.particles.len()) as u32;
        let pending = std::mem::take(&mut self.pending) as u32;
        let burst = if pending > 0 {
            self.emission.emit_burst(pending, free)
        } else {
            0
        };
        let batch = self.emission.advance_seconds(delta, rate, free - burst);
        let lifetime = f64::from(nonnegative(settings.lifetime));
        if self.previous_origin.is_none() || lifetime == 0.0 || !settings.velocity.is_finite() {
            return;
        }

        let continuous = batch.spawn_count;
        if continuous == 0 && burst == 0 {
            return;
        }
        let spread = settings
            .velocity_spread
            .to_array()
            .map(|value| nonnegative(value.abs()));
        let space = if self.local_space {
            ParticleSpace::Local
        } else {
            ParticleSpace::World(
                #[cfg(any(feature = "wgpu", test))]
                emitter_orientation(transform),
            )
        };
        let shape = self.emission_shape;
        let seed = settings.seed;
        let sequence = &mut self.sequence;
        let mut spawn = |mut position| {
            let variation = spread.map(|spread| signed_sample(seed, sequence) * spread);
            let velocity = settings.velocity + Vec3::from_array(variation);
            let (offset, velocity) = shape.sample(velocity, seed, sequence);
            let (position, velocity) = match space {
                ParticleSpace::Local => (offset.as_dvec3().to_array(), velocity),
                ParticleSpace::World(..) => {
                    add_offset(
                        &mut position,
                        transform
                            .transform_vector3(offset)
                            .to_array()
                            .map(f64::from),
                    );
                    (position, transform.transform_vector3(velocity))
                }
            };
            Particle {
                position,
                velocity,
                space,
                age: 0.0,
                lifetime,
            }
        };
        let credit = self.emission.fractional_credit();
        for index in (0..continuous).rev() {
            let age = ((f64::from(index) + credit) / f64::from(rate)).min(delta);
            if age >= lifetime {
                continue;
            }
            let position = previous.map_or(origin, |previous| {
                std::array::from_fn(|axis| {
                    origin[axis] + (previous[axis] - origin[axis]) * (age / delta)
                })
            });
            let mut particle = spawn(position);
            if particle.advance(age, Motion::new(age, gravity, drag)) {
                self.particles.push(particle);
            }
        }
        for _ in 0..burst {
            let particle = spawn(origin);
            if particle.is_finite() {
                self.particles.push(particle);
            }
        }
    }
}

fn add_offset(position: &mut [f64; 3], offset: [f64; 3]) {
    for (position, offset) in position.iter_mut().zip(offset) {
        *position += offset;
    }
}

#[derive(Clone, Copy, Debug)]
enum ParticleSpace {
    World(#[cfg(any(feature = "wgpu", test))] Quat),
    Local,
}

#[derive(Debug)]
pub(super) struct Particle {
    pub(super) position: [f64; 3],
    pub(super) velocity: Vec3,
    space: ParticleSpace,
    age: f64,
    lifetime: f64,
}

impl Particle {
    #[cfg(any(feature = "wgpu", test))]
    pub(super) fn normalized_age(&self) -> f32 {
        (self.age / self.lifetime) as f32
    }

    #[cfg(any(feature = "wgpu", test))]
    pub(super) fn world_pose(
        &self,
        local_frame: Option<(Affine3A, Quat)>,
    ) -> Option<([f64; 3], Vec3, Quat)> {
        let (center, velocity, orientation) = match self.space {
            ParticleSpace::World(orientation) => (self.position, self.velocity, orientation),
            ParticleSpace::Local => {
                let (transform, orientation) = local_frame?;
                let [local_x, local_y, local_z] = self.position;
                let offset = Vec3::from(transform.matrix3.x_axis).as_dvec3() * local_x
                    + Vec3::from(transform.matrix3.y_axis).as_dvec3() * local_y
                    + Vec3::from(transform.matrix3.z_axis).as_dvec3() * local_z;
                let center = Vec3::from(transform.translation).as_dvec3() + offset;
                (
                    center.to_array(),
                    transform.transform_vector3(self.velocity),
                    orientation,
                )
            }
        };
        (center.into_iter().all(f64::is_finite) && velocity.is_finite()).then_some((
            center,
            velocity,
            orientation,
        ))
    }

    fn advance(&mut self, delta: f64, motion: Motion) -> bool {
        self.age += delta;
        if self.age >= self.lifetime {
            return false;
        }
        for (axis, position) in self.position.iter_mut().enumerate() {
            *position +=
                f64::from(self.velocity[axis]) * motion.travel + motion.gravity_travel[axis];
        }
        self.velocity = self.velocity * motion.retention + motion.gravity_velocity;
        self.is_finite()
    }

    fn is_finite(&self) -> bool {
        self.position.into_iter().all(f64::is_finite) && self.velocity.is_finite()
    }
}

#[derive(Clone, Copy)]
struct Motion {
    travel: f64,
    retention: f32,
    gravity_travel: [f64; 3],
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
            travel,
            retention: retention as f32,
            gravity_travel: (gravity.as_dvec3() * acceleration_travel).to_array(),
            gravity_velocity: (gravity.as_dvec3() * travel).as_vec3(),
        }
    }
}

#[cfg(any(feature = "wgpu", test))]
pub(super) fn emitter_orientation(transform: Affine3A) -> Quat {
    nara_core::try_decompose_affine_trs(transform)
        .map(|(_, rotation, _)| rotation)
        .or_else(|| {
            // Preserve the emitter's forward and up directions when ancestors introduce shear.
            Transform::from_looking_to(
                Vec3::ZERO,
                -Vec3::from(transform.matrix3.z_axis),
                transform.matrix3.y_axis.into(),
            )
            .map(|pose| pose.rotation)
        })
        .unwrap_or(Quat::IDENTITY)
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

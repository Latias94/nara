use nara_animation::timeline::{TimelineCameraCutEvent, TimelineTarget};
use nara_app::{FixedMessage, SimClock};
use nara_ecs::{
    Entity, Local, Query, Res, SystemParam,
    bevy_ecs::message::{MessageCursor, Messages},
};
use nara_scene::{Name, SceneMember};

/// Reads timeline cuts when the application has installed their message resource.
#[derive(SystemParam)]
pub struct CameraCutReader<'w, 's> {
    messages: Option<Res<'w, Messages<TimelineCameraCutEvent>>>,
    cursor: Local<'s, MessageCursor<TimelineCameraCutEvent>>,
    fixed_messages: Option<Res<'w, Messages<FixedMessage<TimelineCameraCutEvent>>>>,
    fixed_cursor: Local<'s, MessageCursor<FixedMessage<TimelineCameraCutEvent>>>,
    members: Query<'w, 's, &'static SceneMember>,
}

impl CameraCutReader<'_, '_> {
    pub fn discard<const FIXED: bool>(&mut self) {
        if FIXED {
            if let Some(messages) = &self.fixed_messages {
                self.fixed_cursor.clear(messages);
            }
        } else if let Some(messages) = &self.messages {
            self.cursor.clear(messages);
        }
    }

    pub fn for_each<const FIXED: bool>(&mut self, mut handle: impl FnMut(CameraCut<'_>)) {
        let members = &self.members;
        let mut accept = |event: &TimelineCameraCutEvent| {
            handle(CameraCut {
                event,
                member: members.get(event.entity).ok(),
            });
        };
        if FIXED {
            if let Some(messages) = &self.fixed_messages {
                for event in self.fixed_cursor.read(messages) {
                    accept(&event.0);
                }
            }
        } else if let Some(messages) = &self.messages {
            for event in self
                .cursor
                .read(messages)
                .filter(|event| event.clock != SimClock::Fixed)
            {
                accept(event);
            }
        }
    }
}

pub struct CameraCut<'a> {
    event: &'a TimelineCameraCutEvent,
    member: Option<&'a SceneMember>,
}

impl CameraCut<'_> {
    pub fn matches(
        &self,
        entity: Entity,
        name: Option<&Name>,
        member: Option<&SceneMember>,
    ) -> bool {
        if let Some(resolved) = self.event.camera {
            return resolved == entity;
        }
        match &self.event.marker.camera {
            TimelineTarget::SelfEntity => self.event.entity == entity,
            TimelineTarget::Named(target) => {
                self.member.is_none_or(|scene| Some(scene) == member)
                    && name.is_some_and(|name| name.as_str() == target)
            }
            TimelineTarget::EntityUuid(_) => false,
        }
    }

    pub const fn duration(&self) -> f32 {
        self.event.marker.blend_secs
    }
}

/// Live impulse amplitude shared by the 2D and 3D shake components.
#[derive(Debug, Default)]
pub struct CameraTrauma {
    initial: Option<f32>,
    value: f32,
    suppress_first_initial: bool,
}

impl CameraTrauma {
    pub const fn get(&self) -> f32 {
        self.value
    }

    pub fn set(&mut self, value: f32) {
        self.value = if value.is_nan() {
            0.0
        } else {
            value.clamp(0.0, 1.0)
        };
    }

    pub fn add(&mut self, impulse: f32) {
        if impulse.is_finite() && impulse > 0.0 {
            self.set(self.value + impulse);
        }
    }

    pub fn clear(&mut self, initial: f32) {
        self.initial = Some(finite_nonnegative(initial).min(1.0));
        self.suppress_first_initial = false;
        self.value = 0.0;
    }

    /// Clears live trauma and suppresses any not-yet-admitted initial impulse.
    #[cfg(feature = "3d")]
    pub fn reset(&mut self) {
        self.value = 0.0;
        if self.initial.is_none() {
            self.suppress_first_initial = true;
        }
    }

    /// Returns squared trauma for this frame and then consumes the elapsed decay.
    pub fn advance(&mut self, initial: f32, decay: f32, delta: f32) -> f32 {
        let initial = finite_nonnegative(initial).min(1.0);
        if self.initial.is_none() && self.suppress_first_initial {
            self.initial = Some(initial);
            self.suppress_first_initial = false;
        } else if self.initial.replace(initial) != Some(initial) {
            self.add(initial);
        }
        let strength = self.value * self.value;
        self.set(self.value - finite_nonnegative(decay) * finite_nonnegative(delta));
        strength
    }
}

pub fn finite_nonnegative(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

/// Deterministic value noise with smooth joins at integer lattice coordinates.
#[derive(Debug, Clone, Copy)]
pub struct CameraShakeNoise(pub u32);

impl CameraShakeNoise {
    #[cfg(feature = "2d")]
    pub fn sample_1d(self, phase: f64) -> f32 {
        let (x, weight) = lattice(phase);
        self.line(x, 0, weight) as f32
    }

    #[cfg(feature = "3d")]
    pub fn sample_3d(self, phase: [f64; 3]) -> f32 {
        let [(x, x_weight), (y, y_weight), (z, z_weight)] = phase.map(lattice);
        let plane = |z: u32| {
            let row = |y: u32| {
                let salt = y.wrapping_mul(0x9e37_79b9) ^ z.wrapping_mul(0x85eb_ca6b);
                self.line(x, salt, x_weight)
            };
            row(y) * (1.0 - y_weight) + row(y.wrapping_add(1)) * y_weight
        };
        (plane(z) * (1.0 - z_weight) + plane(z.wrapping_add(1)) * z_weight) as f32
    }

    fn line(self, x: u32, salt: u32, weight: f64) -> f64 {
        let value = |x| {
            let mut bits: u32 = x ^ salt ^ self.0;
            bits = (bits ^ (bits >> 16)).wrapping_mul(0x7feb_352d);
            bits = (bits ^ (bits >> 15)).wrapping_mul(0x846c_a68b);
            f64::from(bits ^ (bits >> 16)) * (2.0 / f64::from(u32::MAX)) - 1.0
        };
        value(x) * (1.0 - weight) + value(x.wrapping_add(1)) * weight
    }
}

fn lattice(phase: f64) -> (u32, f64) {
    let phase = if phase.is_finite() { phase } else { 0.0 };
    let phase = phase.rem_euclid(4_294_967_296.0);
    let t = phase.fract();
    // Quintic interpolation keeps the first and second derivatives continuous.
    (
        phase.floor() as u32,
        t * t * t * (t * (t * 6.0 - 15.0) + 10.0),
    )
}

#[cfg(all(test, feature = "3d"))]
mod tests {
    #[test]
    fn seeded_3d_noise_is_bounded_and_smooth_at_lattice_boundaries() {
        let noise = super::CameraShakeNoise(42);
        let point = [1.0, 2.0, 3.0];
        let sample = noise.sample_3d(point);
        assert!((-1.0..=1.0).contains(&sample));
        assert_ne!(sample, super::CameraShakeNoise(43).sample_3d(point));
        for axis in 0..3 {
            let mut near = point;
            for step in [-0.001, 0.001] {
                near[axis] = point[axis] + step;
                assert!((noise.sample_3d(near) - sample).abs() < 1e-6);
            }
            near[axis] = point[axis] + 0.5;
            assert_ne!(noise.sample_3d(near), sample);
        }
    }
}

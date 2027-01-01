use std::borrow::Cow;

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
    time: Res<'w, nara_app::FixedTime>,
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

    pub fn for_each<'a, const FIXED: bool>(&'a mut self, mut handle: impl FnMut(CameraCut<'a>)) {
        let members = &self.members;
        let mut accept = |event: &'a TimelineCameraCutEvent| {
            if let Some(cut) = CameraCut::from_event(
                event,
                members.get(event.entity).ok().copied(),
                FIXED.then(|| self.time.tick()),
            ) {
                handle(cut);
            }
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

#[derive(Clone, Debug, PartialEq)]
pub struct CameraCut<'a> {
    target: CameraCutTarget<'a>,
    duration: f32,
    pub(crate) tick: Option<u64>,
    pub(crate) occurrence: Option<nara_animation::timeline::TimelineOccurrence>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CameraCutTarget<'a> {
    Entity(Entity),
    Named(Cow<'a, str>, Option<SceneMember>),
}

impl CameraCut<'_> {
    pub(crate) fn from_event(
        event: &TimelineCameraCutEvent,
        member: Option<SceneMember>,
        tick: Option<u64>,
    ) -> Option<CameraCut<'_>> {
        let target = if let Some(entity) = event.camera {
            CameraCutTarget::Entity(entity)
        } else {
            match &event.marker.camera {
                TimelineTarget::SelfEntity => CameraCutTarget::Entity(event.entity),
                TimelineTarget::Named(name) => {
                    CameraCutTarget::Named(Cow::Borrowed(name.as_str()), member)
                }
                TimelineTarget::EntityUuid(_) => return None,
            }
        };
        Some(CameraCut {
            target,
            duration: event.marker.blend_secs,
            tick,
            occurrence: None,
        })
    }

    pub(crate) fn into_owned(self) -> CameraCut<'static> {
        CameraCut {
            target: match self.target {
                CameraCutTarget::Entity(entity) => CameraCutTarget::Entity(entity),
                CameraCutTarget::Named(name, member) => {
                    CameraCutTarget::Named(Cow::Owned(name.into_owned()), member)
                }
            },
            duration: self.duration,
            tick: self.tick,
            occurrence: self.occurrence,
        }
    }

    pub(crate) fn same_target(&self, other: &Self) -> bool {
        self.target == other.target
    }

    pub fn matches(
        &self,
        entity: Entity,
        name: Option<&Name>,
        member: Option<&SceneMember>,
    ) -> bool {
        match &self.target {
            CameraCutTarget::Entity(resolved) => *resolved == entity,
            CameraCutTarget::Named(target, scene) => {
                scene.as_ref().is_none_or(|scene| Some(scene) == member)
                    && name.is_some_and(|name| name.as_str() == target.as_ref())
            }
        }
    }

    pub const fn duration(&self) -> f32 {
        self.duration
    }
}

/// Live impulse amplitude shared by both noise samplers.
#[derive(Debug, Default)]
pub struct CameraTrauma {
    initial: Option<f32>,
    value: f32,
    suppress_first_initial: bool,
    sampled_frame: Option<u64>,
    frame_strength: Option<f32>,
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
        self.frame_strength = None;
    }

    pub fn add(&mut self, impulse: f32) {
        if impulse.is_finite() && impulse > 0.0 {
            self.set(self.value + impulse);
        }
    }

    pub fn clear(&mut self, initial: f32) {
        self.initial = Some(finite_nonnegative(initial).min(1.0));
        self.suppress_first_initial = false;
        self.set(0.0);
    }

    /// Clears live trauma and suppresses any not-yet-admitted initial impulse.
    pub fn reset(&mut self) {
        self.set(0.0);
        if self.initial.is_none() {
            self.suppress_first_initial = true;
        }
    }

    /// Returns squared trauma for this frame and then consumes the elapsed decay.
    pub fn advance(&mut self, initial: f32, decay: f32, delta: f32, frame: u64) -> f32 {
        let repeated = self.sampled_frame.replace(frame) == Some(frame);
        let initial = finite_nonnegative(initial).min(1.0);
        if self.initial.is_none() && self.suppress_first_initial {
            self.initial = Some(initial);
            self.suppress_first_initial = false;
        } else if self.initial.replace(initial) != Some(initial) {
            self.add(initial);
        }
        if repeated && let Some(strength) = self.frame_strength {
            return strength;
        }
        let strength = self.value * self.value;
        let delta = if repeated {
            0.0
        } else {
            finite_nonnegative(delta)
        };
        self.set(self.value - finite_nonnegative(decay) * delta);
        self.frame_strength = Some(strength);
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
    pub fn sample_1d(self, phase: f64) -> f32 {
        let (x, weight) = lattice(phase);
        self.line(x, 0, weight) as f32
    }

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
    let cell = phase.floor();
    let t = phase - cell;
    // Quintic interpolation keeps the first and second derivatives continuous.
    (
        (cell % 4_294_967_296.0) as i64 as u32,
        t * t * t * (t * (t * 6.0 - 15.0) + 10.0),
    )
}

#[cfg(test)]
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

#[test]
fn negative_epsilon_joins_the_zero_lattice_point() {
    let noise = CameraShakeNoise(17);
    assert_eq!(noise.sample_1d(-1e-17), noise.sample_1d(0.));
    assert_eq!(noise.sample_1d(-0.25), noise.sample_1d(4_294_967_295.75));
}

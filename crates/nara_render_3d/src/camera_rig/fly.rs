use std::f32::consts::TAU;

use nara_core::{Vec2, Vec3};
use nara_ecs::Component;
use nara_input::{InputFrame, InputSeatId, InputWindowId};
use nara_scene::spatial::Transform3d;

use super::{clamp_pitch, input::RoutedInput, view_rotation};

/// An explicit fly-camera sample independent of windowing, ECS schedules, and UI frameworks.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FlyCameraCommand3d {
    /// Axis strengths in `[-1, 1]`. Positive values move right, world up, and camera forward.
    pub movement: Vec3,
    /// Angular displacement in radians, positive left and up.
    pub look_delta: Vec2,
    pub boost: bool,
}

/// A camera with WASD flight, Q/E descent/ascent, right-button mouse look, and Shift boost.
#[derive(Component, Debug)]
#[require(Transform3d)]
pub struct FlyCamera3d {
    /// `None` disables stock input, for example when an editor drives [`Self::apply`] directly.
    pub input_seat: Option<InputSeatId>,
    /// Unboosted scene units per second.
    pub speed: f32,
    pub boost_multiplier: f32,
    /// Radians per logical pointer pixel.
    pub look_sensitivity: f32,
    /// Maximum up/down look angle in radians, kept short of the poles.
    pub pitch_limit: f32,
    input: RoutedInput,
}

impl Default for FlyCamera3d {
    fn default() -> Self {
        Self {
            input_seat: Some(InputSeatId::PRIMARY),
            speed: 6.0,
            boost_multiplier: 3.0,
            look_sensitivity: 0.003,
            pitch_limit: 89.0_f32.to_radians(),
            input: RoutedInput::default(),
        }
    }
}

impl FlyCamera3d {
    /// Applies look and then movement to a world-space pose, preserving its scale.
    /// Look is already a displacement and is not multiplied by `delta_seconds`.
    pub fn apply(&self, pose: &mut Transform3d, command: FlyCameraCommand3d, delta_seconds: f32) {
        if !delta_seconds.is_finite() || delta_seconds < 0.0 {
            return;
        }
        let mut rotation = pose.orientation();
        if command.look_delta.is_finite()
            && command.look_delta != Vec2::ZERO
            && self.pitch_limit.is_finite()
        {
            let forward = rotation * Vec3::NEG_Z;
            let horizontal = forward.x.hypot(forward.z);
            let yaw = if horizontal > 1e-5 {
                (-forward.x).atan2(-forward.z)
            } else {
                let right = rotation * Vec3::X;
                (-right.z).atan2(right.x)
            };
            let pitch = clamp_pitch(
                forward.y.atan2(horizontal) + command.look_delta.y,
                self.pitch_limit,
            );
            let yaw = (yaw + command.look_delta.x % TAU) % TAU;
            let next = view_rotation(yaw, pitch);
            if next.is_finite() {
                rotation = next;
                pose.rotation = rotation;
            }
        }
        if command.movement.is_finite() {
            let axes = command.movement.clamp(Vec3::NEG_ONE, Vec3::ONE);
            let direction = (rotation * Vec3::new(axes.x, 0.0, -axes.z) + Vec3::Y * axes.y)
                .clamp_length_max(1.0);
            let boost = if command.boost {
                self.boost_multiplier.max(1.0)
            } else {
                1.0
            };
            let distance = self.speed.max(0.0) * delta_seconds * boost;
            let translation = pose.translation + direction * distance;
            if translation.is_finite() {
                pose.translation = translation;
            }
        }
    }

    pub(super) fn command(
        &mut self,
        window: Option<InputWindowId>,
        frame: &InputFrame,
    ) -> FlyCameraCommand3d {
        let controls = self.input.sample(frame, window, self.input_seat);
        FlyCameraCommand3d {
            movement: controls.movement,
            look_delta: -controls.look * self.look_sensitivity,
            boost: controls.boost,
        }
    }
}

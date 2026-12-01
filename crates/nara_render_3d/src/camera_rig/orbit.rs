use std::f32::consts::TAU;

use nara_core::Vec3;
use nara_ecs::{Component, Entity};
use nara_input::{InputFrame, InputSeatId, InputWindowId};
use nara_scene::spatial::Transform3d;

use super::{
    clamp_pitch, damping_weight,
    input::{RigControls, RoutedInput},
    view_rotation,
};

/// A target-following camera with right-button orbit, middle-button pan, and wheel zoom.
#[derive(Component, Debug)]
#[require(Transform3d)]
pub struct OrbitCamera3d {
    /// `None` disables stock controls without disabling target follow.
    pub input_seat: Option<InputSeatId>,
    /// If unset, the rig orbits [`Self::focus`] in world space. A missing target holds the pose.
    pub target: Option<Entity>,
    /// World-space focal point, or world-space offset from the followed target. Pan edits this.
    pub focus: Vec3,
    /// Radians around world `+Y`. Zero places the camera on the focus's `+Z` side.
    pub yaw: f32,
    /// Elevation from the focus in radians. Positive places the camera above it.
    pub pitch: f32,
    pub pitch_limit: f32,
    /// Desired distance in scene units, before zoom damping.
    pub distance: f32,
    pub min_distance: f32,
    pub max_distance: f32,
    /// Exponential zoom response in inverse seconds. Zero snaps to the desired distance.
    pub zoom_damping: f32,
    /// Radians per logical pointer pixel.
    pub orbit_sensitivity: f32,
    /// Pan distance per logical pointer pixel as a fraction of the current orbit distance.
    pub pan_sensitivity: f32,
    /// Logarithmic distance change per wheel line (40 logical pixels).
    pub zoom_sensitivity: f32,
    current_distance: Option<f32>,
    input: RoutedInput,
}

impl Default for OrbitCamera3d {
    fn default() -> Self {
        Self {
            input_seat: Some(InputSeatId::PRIMARY),
            target: None,
            focus: Vec3::ZERO,
            yaw: 0.0,
            pitch: 0.0,
            pitch_limit: 89.0_f32.to_radians(),
            distance: 6.0,
            min_distance: 0.5,
            max_distance: 100.0,
            zoom_damping: 12.0,
            orbit_sensitivity: 0.005,
            pan_sensitivity: 0.0025,
            zoom_sensitivity: 0.12,
            current_distance: None,
            input: RoutedInput::default(),
        }
    }
}

impl OrbitCamera3d {
    pub(super) fn controls(
        &mut self,
        window: Option<InputWindowId>,
        frame: &InputFrame,
    ) -> RigControls {
        self.input.sample(frame, window, self.input_seat)
    }

    pub(super) fn advance(
        &mut self,
        pose: &mut Transform3d,
        origin: Vec3,
        controls: RigControls,
        seconds: f32,
    ) {
        let min = self.min_distance;
        let max = self.max_distance;
        if !(min.is_finite()
            && max.is_finite()
            && 0.0 < min
            && min <= max
            && self.distance.is_finite()
            && self.yaw.is_finite()
            && self.pitch.is_finite()
            && self.pitch_limit.is_finite()
            && self.zoom_damping.is_finite())
        {
            return;
        }
        let prior_goal = self.distance.clamp(min, max);
        let zoom = -controls.wheel * self.zoom_sensitivity;
        let goal = if zoom.is_finite() {
            (prior_goal * zoom.exp()).clamp(min, max)
        } else {
            prior_goal
        };
        let current = self.current_distance.unwrap_or(prior_goal).clamp(min, max);
        let distance = current + (goal - current) * damping_weight(self.zoom_damping, seconds);
        let look = controls.look * self.orbit_sensitivity;
        let yaw = if look.x.is_finite() {
            self.yaw + look.x
        } else {
            self.yaw
        };
        let pitch = if look.y.is_finite() {
            self.pitch + look.y
        } else {
            self.pitch
        };
        let yaw = yaw % TAU;
        let pitch = clamp_pitch(pitch, self.pitch_limit);
        let rotation = view_rotation(yaw, -pitch);
        let pan = rotation
            * Vec3::new(-controls.pan.x, controls.pan.y, 0.0)
            * (self.pan_sensitivity * distance);
        let focus = if pan.is_finite() {
            self.focus + pan
        } else {
            self.focus
        };
        let translation = origin + focus + rotation * (Vec3::Z * distance);
        if translation.is_finite() {
            self.distance = goal;
            self.current_distance = Some(distance);
            self.yaw = yaw;
            self.pitch = pitch;
            self.focus = focus;
            pose.translation = translation;
            pose.rotation = rotation;
        }
    }
}

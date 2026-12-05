use std::f32::consts::{PI, TAU};

use nara_core::Vec3;
use nara_ecs::{Component, Entity};
use nara_input::{InputFrame, InputSeatId, InputWindowId};
use nara_scene::spatial::Transform3d;
use nara_window::{CursorGrabMode, WindowId};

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
    /// Exponential orbit rotation response in inverse seconds. Zero snaps immediately.
    pub orbit_damping: f32,
    /// Exponential focus pan response in inverse seconds. Zero snaps immediately.
    pub pan_damping: f32,
    /// Radians per pointer delta unit (raw mouse counts when available, otherwise logical pixels).
    pub orbit_sensitivity: f32,
    /// Pan distance per pointer delta unit as a fraction of the current orbit distance.
    pub pan_sensitivity: f32,
    /// Logarithmic distance change per wheel line (40 logical pixels).
    pub zoom_sensitivity: f32,
    /// Optional OS cursor lock while orbiting or panning with right/middle mouse buttons.
    pub grab_cursor_on_drag: bool,
    current_distance: Option<f32>,
    current_yaw: Option<f32>,
    current_pitch: Option<f32>,
    current_focus: Option<Vec3>,
    saved_cursor: Option<(WindowId, bool, CursorGrabMode)>,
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
            orbit_damping: 0.0,
            pan_damping: 0.0,
            orbit_sensitivity: 0.005,
            pan_sensitivity: 0.0025,
            zoom_sensitivity: 0.12,
            grab_cursor_on_drag: false,
            current_distance: None,
            current_yaw: None,
            current_pitch: None,
            current_focus: None,
            saved_cursor: None,
            input: RoutedInput::default(),
        }
    }
}

impl OrbitCamera3d {
    #[must_use]
    pub fn with_target(mut self, target: Option<Entity>) -> Self {
        self.target = target;
        self
    }

    #[must_use]
    pub fn with_focus(mut self, focus: Vec3) -> Self {
        self.focus = focus;
        self
    }

    #[must_use]
    pub fn with_distance(mut self, distance: f32) -> Self {
        self.distance = distance;
        self
    }

    #[must_use]
    pub fn with_angles(mut self, yaw: f32, pitch: f32) -> Self {
        self.yaw = yaw;
        self.pitch = pitch;
        self
    }

    #[must_use]
    pub fn with_zoom_damping(mut self, damping: f32) -> Self {
        self.zoom_damping = damping;
        self
    }

    #[must_use]
    pub fn with_orbit_damping(mut self, damping: f32) -> Self {
        self.orbit_damping = damping;
        self
    }

    #[must_use]
    pub fn with_pan_damping(mut self, damping: f32) -> Self {
        self.pan_damping = damping;
        self
    }

    #[must_use]
    pub fn with_grab_cursor_on_drag(mut self, grab: bool) -> Self {
        self.grab_cursor_on_drag = grab;
        self
    }

    /// Snaps damped state to the current desired `focus`, `yaw`, `pitch`, and `distance`.
    pub fn reset_damping(&mut self) {
        self.current_distance = None;
        self.current_yaw = None;
        self.current_pitch = None;
        self.current_focus = None;
    }

    pub(super) fn controls(
        &mut self,
        window: Option<InputWindowId>,
        frame: &InputFrame,
    ) -> RigControls {
        self.input.sample(frame, window, self.input_seat)
    }

    pub(super) fn wants_cursor_grab(&self) -> bool {
        self.grab_cursor_on_drag && self.input.is_dragging()
    }

    pub(super) fn saved_cursor(&self) -> Option<(WindowId, bool, CursorGrabMode)> {
        self.saved_cursor
    }

    pub(super) fn set_saved_cursor(&mut self, saved: Option<(WindowId, bool, CursorGrabMode)>) {
        self.saved_cursor = saved;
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
            && self.zoom_damping.is_finite()
            && self.orbit_damping.is_finite()
            && self.pan_damping.is_finite())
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
        let target_yaw = if look.x.is_finite() {
            (self.yaw + look.x) % TAU
        } else {
            self.yaw % TAU
        };
        let target_pitch = clamp_pitch(
            if look.y.is_finite() {
                self.pitch + look.y
            } else {
                self.pitch
            },
            self.pitch_limit,
        );
        let orbit_weight = damping_weight(self.orbit_damping, seconds);
        let prev_yaw = self.current_yaw.unwrap_or(target_yaw);
        let prev_pitch = self.current_pitch.unwrap_or(target_pitch);
        let yaw_diff = (target_yaw - prev_yaw + PI).rem_euclid(TAU) - PI;
        let yaw = (prev_yaw + yaw_diff * orbit_weight) % TAU;
        let pitch = clamp_pitch(
            prev_pitch + (target_pitch - prev_pitch) * orbit_weight,
            self.pitch_limit,
        );

        let rotation = view_rotation(yaw, -pitch);
        let pan = rotation
            * Vec3::new(-controls.pan.x, controls.pan.y, 0.0)
            * (self.pan_sensitivity * distance);
        let target_focus = if pan.is_finite() {
            self.focus + pan
        } else {
            self.focus
        };
        let prev_focus = self.current_focus.unwrap_or(target_focus);
        let focus = prev_focus.lerp(target_focus, damping_weight(self.pan_damping, seconds));

        let translation = origin + focus + rotation * (Vec3::Z * distance);
        if translation.is_finite() {
            self.distance = goal;
            self.current_distance = Some(distance);
            self.yaw = target_yaw;
            self.pitch = target_pitch;
            self.current_yaw = Some(yaw);
            self.current_pitch = Some(pitch);
            self.focus = target_focus;
            self.current_focus = Some(focus);
            pose.translation = translation;
            pose.rotation = rotation;
        }
    }
}

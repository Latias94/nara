use std::f32::consts::{PI, TAU};

use nara_core::{Quat, Vec3};
use nara_ecs::Component;
use nara_input::{InputFrame, InputSeatId, InputWindowId};
use nara_render_data::OrbitCamera3d;

use super::{
    clamp_pitch, damping_weight,
    input::{RigControls, RoutedInput},
    view_rotation,
};

/// Input and smoothed pose for an [`OrbitCamera3d`].
#[derive(Component, Debug, Default)]
#[component(clone_behavior = Ignore)]
pub struct OrbitCameraState3d {
    authored: Option<OrbitPose>,
    desired: OrbitPose,
    current: Option<OrbitPose>,
    input: RoutedInput,
}

#[derive(Debug, Default, Clone, Copy)]
struct OrbitPose {
    distance: f32,
    yaw: f32,
    pitch: f32,
    focus: Vec3,
}

pub(super) struct OrbitShot {
    pub pivot: Vec3,
    pub offset: Vec3,
    pub rotation: Quat,
}

/// Code-first builders for orbit controls.
pub trait OrbitCamera3dExt {
    #[must_use]
    fn with_input_seat(self, seat: Option<InputSeatId>) -> Self;

    #[must_use]
    fn with_distance_range(self, min: f32, max: f32) -> Self;
}

impl OrbitCamera3dExt for OrbitCamera3d {
    fn with_input_seat(mut self, seat: Option<InputSeatId>) -> Self {
        self.input_seat = seat.map(InputSeatId::get);
        self
    }

    fn with_distance_range(mut self, min: f32, max: f32) -> Self {
        self.min_distance = min;
        self.max_distance = max;
        self
    }
}

impl OrbitCameraState3d {
    /// Snaps damped state to the current desired `focus`, `yaw`, `pitch`, and `distance`.
    pub fn reset_damping(&mut self) {
        self.current = None;
    }

    pub(super) fn rebase(&mut self, delta: Vec3) {
        if let Some(authored) = &mut self.authored {
            authored.focus -= delta;
        }
        self.desired.focus -= delta;
        if let Some(current) = &mut self.current {
            current.focus -= delta;
        }
    }

    pub(super) fn controls(
        &mut self,
        window: Option<InputWindowId>,
        frame: &InputFrame,
        seat: Option<u32>,
    ) -> RigControls {
        self.input.sample(frame, window, seat.map(InputSeatId::new))
    }

    pub(super) fn wants_cursor_grab(&self) -> bool {
        self.input.is_dragging()
    }

    pub(super) fn advance(
        &mut self,
        settings: &OrbitCamera3d,
        origin: Vec3,
        controls: RigControls,
        seconds: f32,
    ) -> Option<OrbitShot> {
        let min = settings.min_distance;
        let max = settings.max_distance;
        if !(min.is_finite()
            && max.is_finite()
            && 0.0 < min
            && min <= max
            && settings.distance.is_finite()
            && settings.yaw.is_finite()
            && settings.pitch.is_finite()
            && settings.focus.is_finite()
            && settings.pitch_limit.is_finite()
            && settings.zoom_damping.is_finite()
            && settings.orbit_damping.is_finite()
            && settings.pan_damping.is_finite())
        {
            return None;
        }
        let authored = OrbitPose {
            distance: settings.distance,
            yaw: settings.yaw,
            pitch: settings.pitch,
            focus: settings.focus,
        };
        let previous = self.authored.replace(authored);
        if previous.is_none_or(|last| last.distance != authored.distance) {
            self.desired.distance = authored.distance;
        }
        if previous.is_none_or(|last| last.yaw != authored.yaw) {
            self.desired.yaw = authored.yaw;
        }
        if previous.is_none_or(|last| last.pitch != authored.pitch) {
            self.desired.pitch = authored.pitch;
        }
        if previous.is_none_or(|last| last.focus != authored.focus) {
            self.desired.focus = authored.focus;
        }
        let prior_goal = self.desired.distance.clamp(min, max);
        let zoom = -controls.wheel * settings.zoom_sensitivity;
        let goal = if zoom.is_finite() {
            (prior_goal * zoom.exp()).clamp(min, max)
        } else {
            prior_goal
        };
        let current = self
            .current
            .map_or(prior_goal, |pose| pose.distance)
            .clamp(min, max);
        let distance = current + (goal - current) * damping_weight(settings.zoom_damping, seconds);

        let look = controls.look * settings.orbit_sensitivity;
        let target_yaw = if look.x.is_finite() {
            (self.desired.yaw + look.x) % TAU
        } else {
            self.desired.yaw % TAU
        };
        let target_pitch = clamp_pitch(
            if look.y.is_finite() {
                self.desired.pitch + look.y
            } else {
                self.desired.pitch
            },
            settings.pitch_limit,
        );
        let orbit_weight = damping_weight(settings.orbit_damping, seconds);
        let prev_yaw = self.current.map_or(target_yaw, |pose| pose.yaw);
        let prev_pitch = self.current.map_or(target_pitch, |pose| pose.pitch);
        let yaw_diff = (target_yaw - prev_yaw + PI).rem_euclid(TAU) - PI;
        let yaw = (prev_yaw + yaw_diff * orbit_weight) % TAU;
        let pitch = clamp_pitch(
            prev_pitch + (target_pitch - prev_pitch) * orbit_weight,
            settings.pitch_limit,
        );

        let rotation = view_rotation(yaw, -pitch);
        let pan = rotation
            * Vec3::new(-controls.pan.x, controls.pan.y, 0.0)
            * (settings.pan_sensitivity * distance);
        let target_focus = if pan.is_finite() {
            self.desired.focus + pan
        } else {
            self.desired.focus
        };
        let prev_focus = self.current.map_or(target_focus, |pose| pose.focus);
        let focus = prev_focus.lerp(target_focus, damping_weight(settings.pan_damping, seconds));

        let pivot = origin + focus;
        let offset = rotation * (Vec3::Z * distance);
        if !(pivot + offset).is_finite() {
            return None;
        }
        self.desired = OrbitPose {
            distance: goal,
            yaw: target_yaw,
            pitch: target_pitch,
            focus: target_focus,
        };
        self.current = Some(OrbitPose {
            distance,
            yaw,
            pitch,
            focus,
        });
        Some(OrbitShot {
            pivot,
            offset,
            rotation,
        })
    }
}

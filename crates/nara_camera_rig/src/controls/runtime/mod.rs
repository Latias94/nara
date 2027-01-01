mod checkpoint;
mod cursor;
mod pbr_override;
mod plugin;
mod step;

use nara_core::Quat;
pub use plugin::{CAMERA_RIG_PLUGIN_ID, CameraRigPlugin};
use std::f32::consts::FRAC_PI_2;

const MAX_PITCH: f32 = FRAC_PI_2 - 0.001;

pub(super) fn clamp_pitch(pitch: f32, limit: f32) -> f32 {
    let limit = limit.clamp(0.0, MAX_PITCH);
    pitch.clamp(-limit, limit)
}

pub(super) fn view_rotation(yaw: f32, pitch: f32) -> Quat {
    Quat::from_rotation_y(yaw) * Quat::from_rotation_x(pitch)
}

// A non-positive rig setting disables damping, including during paused pose edits.
pub(super) fn damping_weight(damping: f32, seconds: f32) -> f32 {
    if damping <= 0.0 && seconds.is_finite() && seconds >= 0.0 {
        1.0
    } else {
        crate::exp_decay_weight(damping, seconds)
    }
}

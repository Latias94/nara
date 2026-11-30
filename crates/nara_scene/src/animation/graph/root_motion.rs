use std::{mem, time::Duration};

use bevy_ecs::component::Component;
use nara_core::{EntityUuid, Quat, Vec3};

use crate::animation::{KeyframeValue, PropertyPlaybackMode, PropertyTrack, player::sample_time};

/// Enables local root motion extraction and holds the latest animation tick's delta.
#[derive(Component, Debug, Default)]
pub struct RootMotion3d {
    root: Option<EntityUuid>,
    delta: RootMotionDelta,
}

impl RootMotion3d {
    /// Selects an authored root. `None` selects the entity playing the graph.
    #[must_use]
    pub const fn new(root: Option<EntityUuid>) -> Self {
        Self {
            root,
            delta: RootMotionDelta::IDENTITY,
        }
    }

    /// Returns the authored root, or `None` when the graph owner is the root.
    #[must_use]
    pub const fn root(&self) -> Option<EntityUuid> {
        self.root
    }

    /// Returns the most recent delta, or identity after it has been taken.
    #[must_use]
    pub const fn delta(&self) -> RootMotionDelta {
        self.delta
    }

    /// Returns the latest delta and resets it to identity.
    pub fn take_delta(&mut self) -> RootMotionDelta {
        mem::take(&mut self.delta)
    }

    pub(super) fn set_delta(&mut self, delta: RootMotionDelta) {
        self.delta = delta;
    }
}

/// A rigid displacement expressed in the starting pose's local frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RootMotionDelta {
    pub translation: Vec3,
    pub rotation: Quat,
}

impl RootMotionDelta {
    pub const IDENTITY: Self = Self {
        translation: Vec3::ZERO,
        rotation: Quat::IDENTITY,
    };

    /// Composes unit-rotation deltas in order. `next` starts in the frame reached by `self`.
    #[must_use]
    pub fn then(self, next: Self) -> Self {
        let rotation = self.rotation.as_dquat().normalize();
        let translation = self.translation.as_dvec3() + rotation * next.translation.as_dvec3();
        Self {
            translation: translation.as_vec3(),
            rotation: (rotation * next.rotation.as_dquat()).normalize().as_quat(),
        }
    }
}

impl Default for RootMotionDelta {
    fn default() -> Self {
        Self::IDENTITY
    }
}

pub(super) fn sample_delta(
    tracks: (Option<&PropertyTrack>, Option<&PropertyTrack>),
    duration: Duration,
    mode: PropertyPlaybackMode,
    before: Duration,
    after: Duration,
) -> Option<RootMotionDelta> {
    if tracks.0.is_none() && tracks.1.is_none() {
        return Some(RootMotionDelta::IDENTITY);
    }

    let (before_time, after_time, wraps) = clip_interval(duration, mode, before, after);
    let before = sample_pose(tracks, before_time)?;
    if before_time == after_time && wraps == 0 {
        return Some(RootMotionDelta::IDENTITY);
    }
    let after = sample_pose(tracks, after_time)?;
    let before_translation = before.translation.as_dvec3();
    let after_translation = after.translation.as_dvec3();
    let mut translation = after_translation - before_translation;
    let mut rotation = after.rotation.as_dquat();

    if wraps != 0 {
        let start = sample_pose(tracks, Duration::ZERO)?;
        let end = sample_pose(tracks, duration)?;
        let origin = start.translation.as_dvec3();
        let mut cycle_translation = end.translation.as_dvec3() - origin;
        if start.rotation == end.rotation || start.rotation == -end.rotation {
            // Identical endpoint orientations give a pure translation for each wrap.
            translation += cycle_translation * wraps as f64;
        } else {
            // In coordinates centered at the authored start, the wrap maps the start pose to
            // the end pose. Apply its power to place the final sample in the initial cycle.
            let mut cycle_rotation =
                (end.rotation.as_dquat() * start.rotation.as_dquat().conjugate()).normalize();
            if wraps < 0 {
                cycle_rotation = cycle_rotation.conjugate();
                cycle_translation = cycle_rotation * -cycle_translation;
            }

            let mut position = after_translation - origin;
            let mut remaining = wraps.unsigned_abs();
            loop {
                if remaining & 1 != 0 {
                    position = cycle_translation + cycle_rotation * position;
                    rotation = (cycle_rotation * rotation).normalize();
                }
                remaining >>= 1;
                if remaining == 0 {
                    break;
                }
                cycle_translation += cycle_rotation * cycle_translation;
                cycle_rotation = (cycle_rotation * cycle_rotation).normalize();
            }
            translation = (origin - before_translation) + position;
        }
    }

    let inverse = before.rotation.as_dquat().normalize().conjugate();
    let delta = RootMotionDelta {
        translation: (inverse * translation).as_vec3(),
        rotation: (inverse * rotation).normalize().as_quat(),
    };
    (delta.translation.is_finite() && delta.rotation.is_finite()).then_some(delta)
}

pub(super) fn mirror_rotation(rotation: Quat) -> Quat {
    let [x, y, z, w] = rotation.to_array();
    Quat::from_xyzw(x, -y, -z, w)
}

fn clip_interval(
    duration: Duration,
    mode: PropertyPlaybackMode,
    before: Duration,
    after: Duration,
) -> (Duration, Duration, i128) {
    let length = duration.as_nanos();
    if length == 0 {
        return (Duration::ZERO, Duration::ZERO, 0);
    }
    match mode {
        PropertyPlaybackMode::Once | PropertyPlaybackMode::PingPong => (
            sample_time(before, duration, mode),
            sample_time(after, duration, mode),
            0,
        ),
        PropertyPlaybackMode::Loop => {
            let before = before.as_nanos();
            let after = after.as_nanos();
            // Even Duration::MAX expressed in nanoseconds fits in i128.
            let wraps = (after / length) as i128 - (before / length) as i128;
            (
                Duration::from_nanos_u128(before % length),
                Duration::from_nanos_u128(after % length),
                wraps,
            )
        }
    }
}

fn sample_pose(
    (translation, rotation): (Option<&PropertyTrack>, Option<&PropertyTrack>),
    time: Duration,
) -> Option<RootMotionDelta> {
    let translation = match translation.map(|track| track.sample(time)).as_deref() {
        Some(KeyframeValue::Vec3(value)) if value.is_finite() => *value,
        None => Vec3::ZERO,
        _ => return None,
    };
    let rotation = match rotation.map(|track| track.sample(time)).as_deref() {
        Some(KeyframeValue::Quat(value)) if value.is_finite() && value.length_squared() > 0.0 => {
            *value
        }
        None => Quat::IDENTITY,
        _ => return None,
    };
    Some(RootMotionDelta {
        translation,
        rotation,
    })
}

#[cfg(test)]
mod tests;

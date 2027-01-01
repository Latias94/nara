use std::f32::consts::{PI, TAU};

use super::OrbitCamera3d;
use crate::input::{CameraInput, CameraInputTarget, RigControls, RoutedInput};
use nara_core::{Quat, Vec3};
use nara_ecs::{Component, Entity};

use super::runtime::{clamp_pitch, damping_weight, view_rotation};

/// Input and smoothed pose for an [`OrbitCamera3d`].
#[derive(Component, Debug, Default)]
#[component(clone_behavior = Ignore)]
pub struct OrbitCameraState3d {
    authored: Option<OrbitPose>,
    desired: OrbitPose,
    current: Option<OrbitPose>,
    origin: Option<(Entity, Vec3)>,
    pub(crate) target_exempt: bool,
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

impl OrbitCameraState3d {
    /// Snaps damped state to the current desired `focus`, `yaw`, `pitch`, and `distance`.
    pub fn reset_damping(&mut self) {
        self.current = None;
    }

    pub(super) fn rebase(&mut self, translate: impl Fn(Vec3) -> Vec3) {
        if let Some(authored) = &mut self.authored {
            authored.focus = translate(authored.focus);
        }
        self.desired.focus = translate(self.desired.focus);
        if let Some(current) = &mut self.current {
            current.focus = translate(current.focus);
        }
    }

    pub(super) fn rebase_target(&mut self, translate: impl Fn(Entity, Vec3) -> Vec3) {
        if let Some((target, origin)) = self.origin.as_mut() {
            *origin = translate(*target, *origin);
        }
    }

    pub(crate) fn target(&self) -> Option<Entity> {
        self.origin.map(|(target, _)| target)
    }

    pub(super) fn eye(&self) -> Option<Vec3> {
        let (_, origin) = self.origin?;
        let current = self.current?;
        let rotation = view_rotation(current.yaw, -current.pitch);
        let eye = origin + current.focus + rotation * (Vec3::Z * current.distance);
        eye.is_finite().then_some(eye)
    }

    pub(super) fn target_changed(&self, target: Entity, position: Vec3) -> bool {
        self.current.is_none() || self.origin != Some((target, position))
    }

    pub(super) fn controls(
        &mut self,
        input: &CameraInput,
        target: Option<CameraInputTarget>,
    ) -> RigControls {
        self.input.sample(input, target)
    }

    pub(super) fn wants_cursor_grab(&self) -> bool {
        self.input.wants_cursor_grab()
    }

    pub(super) fn advance(
        &mut self,
        settings: &OrbitCamera3d,
        (target, origin): (Entity, Vec3),
        controls: RigControls,
        seconds: f32,
    ) -> Option<OrbitShot> {
        let min = settings.min_distance;
        let max = settings.max_distance;
        if !(seconds.is_finite()
            && seconds >= 0.
            && min.is_finite()
            && max.is_finite()
            && 0.0 < min
            && min <= max
            && settings.distance.is_finite()
            && settings.yaw.is_finite()
            && settings.pitch.is_finite()
            && settings.focus.is_finite()
            && settings.pitch_limit.is_finite()
            && !settings.zoom_damping.is_nan()
            && !settings.orbit_damping.is_nan()
            && !settings.pan_damping.is_nan())
        {
            return None;
        }
        let authored = OrbitPose {
            distance: settings.distance,
            yaw: settings.yaw,
            pitch: settings.pitch,
            focus: settings.focus,
        };
        let previous = self.authored;
        let mut desired = self.desired;
        if previous.is_none_or(|last| last.distance != authored.distance) {
            desired.distance = authored.distance;
        }
        if previous.is_none_or(|last| last.yaw != authored.yaw) {
            desired.yaw = authored.yaw;
        }
        if previous.is_none_or(|last| last.pitch != authored.pitch) {
            desired.pitch = authored.pitch;
        }
        if previous.is_none_or(|last| last.focus != authored.focus) {
            desired.focus = authored.focus;
        }
        let prior_goal = desired.distance.clamp(min, max);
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
        let w = f64::from(damping_weight(settings.zoom_damping, seconds));
        let distance = if w <= 0.0 {
            current
        } else if w >= 1.0 {
            goal
        } else {
            ((1.0 - w) * f64::from(current) + w * f64::from(goal)) as f32
        }
        .clamp(min, max);

        let look = controls.look * settings.orbit_sensitivity;
        let target_yaw = if look.x.is_finite() {
            (desired.yaw % TAU + look.x % TAU) % TAU
        } else {
            desired.yaw % TAU
        };
        let target_pitch = clamp_pitch(
            if look.y.is_finite() {
                desired.pitch + look.y
            } else {
                desired.pitch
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
            desired.focus + pan
        } else {
            desired.focus
        };
        let prev_focus = self.current.map_or(target_focus, |pose| pose.focus);
        let focus = prev_focus.lerp(target_focus, damping_weight(settings.pan_damping, seconds));

        let pivot = origin + focus;
        let offset = rotation * (Vec3::Z * distance);
        if !(pivot + offset).is_finite() {
            return None;
        }
        self.authored = Some(authored);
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
        self.origin = Some((target, origin));
        Some(OrbitShot {
            pivot,
            offset,
            rotation,
        })
    }
}

#[test]
fn rejected_targets_are_atomic_and_large_finite_angles_wrap_before_addition() {
    let settings = OrbitCamera3d {
        yaw: f32::MAX,
        orbit_sensitivity: 1.,
        ..Default::default()
    };
    let mut state = OrbitCameraState3d::default();
    let target = Entity::PLACEHOLDER;
    assert!(
        state
            .advance(&settings, (target, Vec3::NAN), Default::default(), 1.)
            .is_none()
    );
    assert!(state.authored.is_none());
    let input = RigControls {
        look: nara_core::Vec2::new(f32::MAX, 0.),
        ..Default::default()
    };
    let shot = state
        .advance(&settings, (target, Vec3::ZERO), input, 1.)
        .unwrap();
    assert!(shot.rotation.is_finite() && shot.offset.is_finite());
}

#[test]
fn instant_zoom_reaches_the_minimum_across_eight_orders_of_magnitude() {
    let settings = OrbitCamera3d {
        distance: 1e8,
        min_distance: 0.5,
        max_distance: 1e8,
        zoom_sensitivity: 1.,
        zoom_damping: 0.,
        ..Default::default()
    };
    let mut state = OrbitCameraState3d::default();
    let shot = state
        .advance(
            &settings,
            (Entity::PLACEHOLDER, Vec3::ZERO),
            RigControls {
                wheel: 100.,
                ..Default::default()
            },
            1.,
        )
        .unwrap();
    assert_eq!(state.current.unwrap().distance, 0.5);
    assert_eq!(shot.offset, Vec3::Z * 0.5);
}

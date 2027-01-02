use nara_core::{InputSeatId, Quat, Vec3};
use nara_ecs::Component;
use nara_reflect::Schema;
#[cfg(feature = "runtime")]
use {
    super::runtime::{MAX_PITCH, clamp_pitch, view_rotation},
    crate::input::{CameraInput, CameraInputTarget, RoutedInput},
    nara_core::Vec2,
    nara_scene::spatial::Transform,
    std::f32::consts::TAU,
};

#[cfg(feature = "runtime")]
type InputState = RoutedInput;
#[cfg(not(feature = "runtime"))]
type InputState = ();

#[cfg(feature = "runtime")]
/// An explicit fly-camera sample independent of windowing, ECS schedules, and UI frameworks.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FlyCameraCommand3d {
    /// Axis strengths in `[-1, 1]`. Positive values move right, world up, and camera forward.
    pub movement: Vec3,
    /// Angular displacement in radians, positive left and up.
    pub look_delta: Vec2,
    pub boost: bool,
}

/// A camera with WASD flight, Q/E descent/ascent, right-button raw mouse look, scroll speed
/// control while looking, Shift boost, and frame-rate-independent exponential motion damping.
#[derive(Component, Debug, Schema)]
#[schema(
    id = "nara.FlyCamera3d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
#[cfg_attr(feature = "runtime", require(Transform))]
pub struct FlyCamera3d {
    /// `None` disables stock input, for example when an editor drives `Self::apply` directly.
    pub input_seat: Option<InputSeatId>,
    /// Unboosted scene units per second.
    pub speed: f32,
    /// Minimum flight speed allowed when adjusting speed with the mouse wheel.
    pub min_speed: f32,
    /// Maximum flight speed allowed when adjusting speed with the mouse wheel.
    pub max_speed: f32,
    /// Logarithmic speed change per wheel line while right-mouse looking. Zero disables scroll speed.
    pub speed_scroll_sensitivity: f32,
    pub boost_multiplier: f32,
    /// Radians per pointer delta unit (raw mouse counts when available, otherwise logical pixels).
    pub look_sensitivity: f32,
    /// Maximum up/down look angle in radians, kept short of the poles.
    pub pitch_limit: f32,
    /// Exponential movement velocity response in inverse seconds. Zero snaps immediately.
    pub move_damping: f32,
    /// Exponential look smoothing response in inverse seconds. Zero applies mouse look immediately.
    pub look_damping: f32,
    /// Locks and hides the OS cursor while right-mouse looking for infinite raw mouse rotation.
    pub grab_cursor_on_look: bool,
    #[schema(skip)]
    #[cfg_attr(not(feature = "runtime"), allow(dead_code))]
    velocity: Vec3,
    #[schema(skip)]
    #[cfg_attr(not(feature = "runtime"), allow(dead_code))]
    target_angles: Option<(f64, f64)>,
    #[schema(skip)]
    #[cfg_attr(not(feature = "runtime"), allow(dead_code))]
    current_angles: Option<(f64, f64)>,
    #[schema(skip)]
    #[cfg_attr(not(feature = "runtime"), allow(dead_code))]
    last_rotation: Option<Quat>,
    #[schema(skip)]
    #[cfg_attr(not(feature = "runtime"), allow(dead_code))]
    input: InputState,
}

impl Default for FlyCamera3d {
    fn default() -> Self {
        Self {
            input_seat: Some(InputSeatId::PRIMARY),
            speed: 6.0,
            min_speed: 0.5,
            max_speed: 120.0,
            speed_scroll_sensitivity: 0.15,
            boost_multiplier: 3.0,
            look_sensitivity: 0.003,
            pitch_limit: 89.0_f32.to_radians(),
            move_damping: 16.0,
            look_damping: 0.0,
            grab_cursor_on_look: true,
            velocity: Vec3::ZERO,
            target_angles: None,
            current_angles: None,
            last_rotation: None,
            #[cfg(feature = "runtime")]
            input: RoutedInput::default(),
            #[cfg(not(feature = "runtime"))]
            input: (),
        }
    }
}

impl FlyCamera3d {
    #[must_use]
    pub fn with_speed(mut self, speed: f32) -> Self {
        self.speed = speed;
        self
    }

    #[must_use]
    pub fn with_speed_range(mut self, min_speed: f32, max_speed: f32) -> Self {
        self.min_speed = min_speed;
        self.max_speed = max_speed;
        self
    }

    #[must_use]
    pub fn with_speed_scroll_sensitivity(mut self, sensitivity: f32) -> Self {
        self.speed_scroll_sensitivity = sensitivity;
        self
    }

    #[must_use]
    pub fn with_boost_multiplier(mut self, boost_multiplier: f32) -> Self {
        self.boost_multiplier = boost_multiplier;
        self
    }

    #[must_use]
    pub fn with_look_sensitivity(mut self, look_sensitivity: f32) -> Self {
        self.look_sensitivity = look_sensitivity;
        self
    }

    #[must_use]
    pub fn with_pitch_limit(mut self, pitch_limit: f32) -> Self {
        self.pitch_limit = pitch_limit;
        self
    }

    #[must_use]
    pub fn with_move_damping(mut self, move_damping: f32) -> Self {
        self.move_damping = move_damping;
        self
    }

    #[must_use]
    pub fn with_look_damping(mut self, look_damping: f32) -> Self {
        self.look_damping = look_damping;
        self
    }

    #[must_use]
    pub fn with_grab_cursor_on_look(mut self, grab: bool) -> Self {
        self.grab_cursor_on_look = grab;
        self
    }

    #[must_use]
    pub fn with_input_seat(mut self, seat: Option<InputSeatId>) -> Self {
        self.input_seat = seat;
        self
    }
}

#[cfg(feature = "runtime")]
impl FlyCamera3d {
    /// Clears smoothed velocity and look targets, for example after teleporting the camera.
    pub fn reset_motion(&mut self) {
        self.velocity = Vec3::ZERO;
        self.target_angles = None;
        self.current_angles = None;
        self.last_rotation = None;
    }

    /// Applies look and then movement statelessly to a world-space pose, preserving its scale.
    /// Look is already a displacement and is not multiplied by `delta_seconds`.
    pub fn apply(&self, pose: &mut Transform, command: FlyCameraCommand3d, delta_seconds: f32) {
        if !delta_seconds.is_finite() || delta_seconds < 0.0 {
            return;
        }
        let mut rotation = pose.orientation();
        if command.look_delta.is_finite()
            && command.look_delta != Vec2::ZERO
            && self.pitch_limit.is_finite()
        {
            let (yaw, pitch) = extract_yaw_pitch(rotation);
            let pitch = clamp_pitch(pitch + command.look_delta.y, self.pitch_limit);
            let yaw = normalize_yaw(f64::from(yaw) + f64::from(command.look_delta.x % TAU)) as f32;
            let next = view_rotation(yaw, pitch);
            if next.is_finite() {
                rotation = next;
                pose.rotation = rotation;
            }
        }
        if command.movement.is_finite() {
            let velocity = self.desired_velocity(rotation, command);
            let translation = (pose.translation.as_dvec3()
                + velocity.as_dvec3() * f64::from(delta_seconds))
            .as_vec3();
            if translation.is_finite() {
                pose.translation = translation;
            }
        }
    }

    /// Advances the stateful rig with authoritative yaw/pitch, wheel speed adjustment, and
    /// exact closed-form exponential velocity damping (independent of frame rate partitioning).
    pub(super) fn advance(
        &mut self,
        pose: &mut Transform,
        command: FlyCameraCommand3d,
        wheel: f32,
        delta_seconds: f32,
    ) {
        if !delta_seconds.is_finite() || delta_seconds <= 0.0 {
            return;
        }
        if self.input.is_looking()
            && wheel.is_finite()
            && wheel != 0.0
            && self.speed_scroll_sensitivity.is_finite()
            && self.speed_scroll_sensitivity > 0.0
            && self.min_speed.is_finite()
            && self.max_speed.is_finite()
            && 0.0 < self.min_speed
            && self.min_speed <= self.max_speed
        {
            let factor = (wheel * self.speed_scroll_sensitivity).exp();
            if factor.is_finite() {
                self.speed = (self.speed * factor).clamp(self.min_speed, self.max_speed);
            }
        }

        let mut rotation = pose.orientation();
        let look_damping = if self.look_damping > 0.0 {
            self.look_damping
        } else {
            0.0
        };
        let has_look_delta = command.look_delta.is_finite() && command.look_delta != Vec2::ZERO;
        let has_pending_look = self.target_angles != self.current_angles && look_damping > 0.0;
        if (has_look_delta || has_pending_look) && self.pitch_limit.is_finite() {
            let externally_changed = self
                .last_rotation
                .is_none_or(|prev| prev.dot(rotation).abs() < 1.0 - 1e-5);
            if externally_changed || self.target_angles.is_none() || self.current_angles.is_none() {
                let (yaw, pitch) = extract_yaw_pitch(rotation);
                let angles = (normalize_yaw(f64::from(yaw)), f64::from(pitch));
                self.target_angles = Some(angles);
                self.current_angles = Some(angles);
            }
            let (mut target_yaw, mut target_pitch) = self.target_angles.unwrap();
            let (mut current_yaw, mut current_pitch) = self.current_angles.unwrap();
            if has_look_delta {
                target_yaw = normalize_yaw(target_yaw + f64::from(command.look_delta.x % TAU));
                target_pitch = clamp_pitch_f64(
                    target_pitch + f64::from(command.look_delta.y),
                    self.pitch_limit,
                );
                self.target_angles = Some((target_yaw, target_pitch));
            }
            if look_damping > 0.0 {
                let alpha = f64::from(crate::exp_decay_weight(look_damping, delta_seconds));
                let yaw_diff = normalize_yaw(target_yaw - current_yaw);
                current_yaw = normalize_yaw(current_yaw + yaw_diff * alpha);
                current_pitch = clamp_pitch_f64(
                    current_pitch + (target_pitch - current_pitch) * alpha,
                    self.pitch_limit,
                );
                if normalize_yaw(target_yaw - current_yaw).abs() < 1e-5
                    && (target_pitch - current_pitch).abs() < 1e-5
                {
                    current_yaw = target_yaw;
                    current_pitch = target_pitch;
                }
            } else {
                current_yaw = target_yaw;
                current_pitch = target_pitch;
            }
            let next = view_rotation(current_yaw as f32, current_pitch as f32);
            if next.is_finite() {
                rotation = next;
                pose.rotation = rotation;
                self.current_angles = Some((current_yaw, current_pitch));
                self.last_rotation = Some(rotation);
            }
        }

        let target_velocity = if command.movement.is_finite() {
            self.desired_velocity(rotation, command)
        } else {
            Vec3::ZERO
        };
        let damping = if self.move_damping > 0.0 {
            self.move_damping
        } else {
            0.0
        };
        let dt = f64::from(delta_seconds);
        let target = target_velocity.as_dvec3();
        let (displacement, mut velocity) = if damping > 0.0 {
            // Keep the exact exponential integral wide through the position sum.
            // A finite final position can require displacement beyond f32::MAX.
            let k = f64::from(damping);
            let weight = -(-k * dt).exp_m1();
            let initial = self.velocity.as_dvec3();
            (
                target * dt + (initial - target) * (weight / k),
                initial.lerp(target, weight).as_vec3(),
            )
        } else {
            (target * dt, target_velocity)
        };
        let translation = (pose.translation.as_dvec3() + displacement).as_vec3();
        if translation.is_finite() && velocity.is_finite() {
            if target_velocity == Vec3::ZERO && velocity.length_squared() < 1e-8 {
                velocity = Vec3::ZERO;
            }
            pose.translation = translation;
            self.velocity = velocity;
        }
    }

    fn desired_velocity(&self, rotation: Quat, command: FlyCameraCommand3d) -> Vec3 {
        let axes = command.movement.clamp(Vec3::NEG_ONE, Vec3::ONE);
        let direction =
            (rotation * Vec3::new(axes.x, 0.0, -axes.z) + Vec3::Y * axes.y).clamp_length_max(1.0);
        let boost = if command.boost {
            self.boost_multiplier.max(1.0)
        } else {
            1.0
        };
        let velocity = direction * (self.speed.max(0.0) * boost);
        if velocity.is_finite() {
            velocity
        } else {
            Vec3::ZERO
        }
    }

    pub(super) fn sample_controls(
        &mut self,
        input: &CameraInput,
        target: Option<CameraInputTarget>,
    ) -> (FlyCameraCommand3d, f32) {
        let controls = self.input.sample(input, target);
        let command = FlyCameraCommand3d {
            movement: controls.movement,
            look_delta: -controls.look * self.look_sensitivity,
            boost: controls.boost,
        };
        (command, controls.wheel)
    }

    pub(super) fn wants_cursor_grab(&self) -> bool {
        self.grab_cursor_on_look && self.input.is_looking()
    }
}

#[cfg(feature = "runtime")]
fn normalize_yaw(yaw: f64) -> f64 {
    use std::f64::consts::{PI, TAU};
    if (-PI..PI).contains(&yaw) {
        return if yaw == 0.0 { 0.0 } else { yaw };
    }
    let mut wrapped = yaw % TAU;
    if wrapped >= PI {
        wrapped -= TAU;
    } else if wrapped < -PI {
        wrapped += TAU;
    }
    if wrapped >= PI {
        -PI
    } else if wrapped == 0.0 {
        0.0
    } else {
        wrapped
    }
}

#[cfg(feature = "runtime")]
fn clamp_pitch_f64(pitch: f64, limit: f32) -> f64 {
    let limit = f64::from(limit.clamp(0.0, MAX_PITCH));
    pitch.clamp(-limit, limit)
}

#[cfg(feature = "runtime")]
fn extract_yaw_pitch(rotation: Quat) -> (f32, f32) {
    let forward = rotation * Vec3::NEG_Z;
    let horizontal = forward.x.hypot(forward.z);
    let yaw = if horizontal > 1e-5 {
        (-forward.x).atan2(-forward.z)
    } else {
        let right = rotation * Vec3::X;
        (-right.z).atan2(right.x)
    };
    let pitch = forward.y.atan2(horizontal);
    (yaw, pitch)
}

#[cfg(all(test, feature = "runtime"))]
#[test]
fn extreme_boost_and_velocity_reversal_do_not_poison_motion() {
    let mut fly = FlyCamera3d::default()
        .with_speed(f32::MAX)
        .with_move_damping(1.);
    let mut pose = Transform::default();
    for (movement, boost) in [(Vec3::X, true), (Vec3::X, false), (-Vec3::X, false)] {
        fly.advance(
            &mut pose,
            FlyCameraCommand3d {
                movement,
                boost,
                ..Default::default()
            },
            0.,
            1.,
        );
        assert!(fly.velocity.is_finite() && pose.translation.is_finite());
    }
    assert!(fly.velocity.x < 0.);
    fly.speed = 1.;
    fly.advance(&mut pose, Default::default(), 0., f32::MAX);
    assert_eq!(fly.velocity, Vec3::ZERO);
}

#[cfg(all(test, feature = "runtime"))]
#[test]
fn wide_fly_displacement_commits_position_and_velocity_together() {
    for (damping, speed) in [(2., 3e38), (0., 2e38)] {
        let mut fly = FlyCamera3d::default()
            .with_speed(speed)
            .with_move_damping(damping);
        let mut pose = Transform::from_xyz(-2e38, 0., 0.);
        let command = FlyCameraCommand3d {
            movement: Vec3::X,
            ..Default::default()
        };
        fly.advance(&mut pose, command, 0., 2.);
        let integral = if damping == 0. {
            2.
        } else {
            2. + (-4_f64).exp_m1() / 2.
        };
        let expected = (f64::from(-2e38_f32) + f64::from(speed) * integral) as f32;
        assert_eq!(pose.translation.x, expected);
        assert!(fly.velocity.x.is_finite() && fly.velocity.x > 0.);
        let before = (pose.translation, fly.velocity);
        fly.advance(
            &mut pose,
            FlyCameraCommand3d {
                movement: -Vec3::X,
                ..command
            },
            0.,
            10.,
        );
        assert_eq!((pose.translation, fly.velocity), before);
    }
}

#[cfg(all(test, feature = "runtime"))]
#[test]
fn look_damping_checks_post_step_residual_symmetrically_and_normalizes_yaw() {
    use std::f64::consts::PI as PI_F64;

    let mut fly = FlyCamera3d::default().with_look_damping(10.0);
    let mut pose = Transform::default();

    // Negative yaw delta normalizes cleanly into [-PI, PI) and damps smoothly.
    fly.advance(
        &mut pose,
        FlyCameraCommand3d {
            look_delta: Vec2::new(-0.02, 0.02),
            ..Default::default()
        },
        0.0,
        1e-4,
    );
    let (cur_yaw, cur_pitch) = fly.current_angles.unwrap();
    let (tgt_yaw, tgt_pitch) = fly.target_angles.unwrap();
    assert!((-PI_F64..PI_F64).contains(&cur_yaw) && (-PI_F64..PI_F64).contains(&tgt_yaw));
    assert!(tgt_yaw < cur_yaw && cur_yaw < 0.0);
    assert!(cur_yaw != tgt_yaw && cur_pitch != tgt_pitch);

    // At large step where post-step residual drops below 1e-5, yaw and pitch snap cleanly even
    // when pre-step yaw_diff is large (0.02 >> 1e-5).
    fly.advance(&mut pose, FlyCameraCommand3d::default(), 0.0, 2.0);
    assert_eq!(fly.current_angles, fly.target_angles);

    // Verify tiny dt with a 2e-5 rad delta (just above 1e-5) advances gradually rather than snapping.
    let mut small = FlyCamera3d::default().with_look_damping(10.0);
    let mut small_pose = Transform::default();
    small.advance(
        &mut small_pose,
        FlyCameraCommand3d {
            look_delta: Vec2::new(2e-5, 2e-5),
            ..Default::default()
        },
        0.0,
        1e-6,
    );
    let (cy, cp) = small.current_angles.unwrap();
    let (ty, tp) = small.target_angles.unwrap();
    assert!(
        cy < ty && cp < tp,
        "tiny dt must not snap: ({cy}, {cp}) vs ({ty}, {tp})"
    );
    // Step with alpha ~ 0.63 so post-step residual 2e-5 * 0.37 = 7.4e-6 < 1e-5 snaps symmetrically!
    small.advance(&mut small_pose, FlyCameraCommand3d::default(), 0.0, 0.1);
    assert_eq!(small.current_angles, small.target_angles);
}

#[cfg(all(test, feature = "runtime"))]
#[test]
fn look_damping_at_identity_yaw_converges_without_zero_tau_oscillation() {
    let mut fly = FlyCamera3d::default().with_look_damping(1.0);
    let mut pose = Transform::IDENTITY;
    let dt = 1.0 / 120.0;

    fly.advance(
        &mut pose,
        FlyCameraCommand3d {
            look_delta: Vec2::new(-2e-5, 0.0),
            ..Default::default()
        },
        0.0,
        dt,
    );
    let mut prev_yaw = fly.current_angles.unwrap().0;
    assert!(
        prev_yaw < 0.0 && prev_yaw > -2e-5,
        "first damped negative step must stay negative without wrapping: {prev_yaw}"
    );

    let mut converged_step = None;
    for step in 1..200 {
        fly.advance(&mut pose, FlyCameraCommand3d::default(), 0.0, dt);
        let cur_yaw = fly.current_angles.unwrap().0;
        assert!(
            cur_yaw <= prev_yaw && cur_yaw >= -2e-5 - 1e-12,
            "yaw must decrease monotonically without 0 <-> TAU oscillation at step {step}: {cur_yaw} vs {prev_yaw}"
        );
        prev_yaw = cur_yaw;
        if fly.current_angles == fly.target_angles {
            converged_step = Some(step);
            break;
        }
    }
    assert!(
        converged_step.is_some(),
        "damped tiny negative look delta must converge within 200 frames at 120 FPS"
    );
    let final_yaw = extract_yaw_pitch(pose.orientation()).0;
    assert!(
        (final_yaw + 2e-5).abs() < 1e-6,
        "unexpected final yaw: {final_yaw}"
    );
}

#[cfg(all(test, feature = "runtime"))]
#[test]
fn tiny_negative_yaw_delta_rotates_strictly_negative_at_zero_and_three_rad() {
    let command = FlyCameraCommand3d {
        look_delta: Vec2::new(-2e-7, 0.0),
        ..Default::default()
    };
    for initial_yaw in [0.0_f32, 3.0_f32] {
        // Stateless apply.
        let fly = FlyCamera3d::default();
        let mut pose = Transform::from_rotation(Quat::from_rotation_y(initial_yaw));
        let before = extract_yaw_pitch(pose.orientation()).0;
        fly.apply(&mut pose, command, 0.0);
        let after = extract_yaw_pitch(pose.orientation()).0;
        assert!(
            after < before && before - after < 1e-5,
            "apply at yaw={initial_yaw} must rotate strictly negative: before={before}, after={after}"
        );

        // Stateful advance (both undamped and damped).
        for damping in [0.0_f32, 1.0_f32] {
            let mut fly = FlyCamera3d::default().with_look_damping(damping);
            let mut pose = Transform::from_rotation(Quat::from_rotation_y(initial_yaw));
            let before = extract_yaw_pitch(pose.orientation()).0;
            fly.advance(&mut pose, command, 0.0, 1.0 / 120.0);
            let after = extract_yaw_pitch(pose.orientation()).0;
            assert!(
                after < before && before - after < 1e-5,
                "advance(damping={damping}) at yaw={initial_yaw} must rotate strictly negative: before={before}, after={after}"
            );
        }
    }
}

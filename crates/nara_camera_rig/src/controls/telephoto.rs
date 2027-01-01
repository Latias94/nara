use nara_core::{EntityUuid, Vec2, Vec3};
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, Schema};
#[cfg(feature = "runtime")]
use {
    super::spring_arm::ArmGoal,
    nara_ecs::Entity,
    nara_render_data::{Camera, CameraProjection},
    nara_scene::spatial::Transform,
};

#[derive(Debug, Clone, Copy, Component, Schema, PartialEq)]
#[schema(
    id = "nara.TelephotoRig",
    version = 1,
    group = "Camera",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
#[cfg_attr(feature = "runtime", require(Transform, TelephotoState))]
pub struct TelephotoRig {
    pub target: Option<EntityUuid>,
    pub fov_y: f32,
    pub pitch: f32,
    pub yaw: f32,
    pub distance: f32,
    pub pivot_offset: Vec3,
    pub deadzone: Vec2,
    pub smooth_time: f32,
    pub sway_amplitude: Vec2,
    pub sway_hz: f32,
}
impl Default for TelephotoRig {
    fn default() -> Self {
        Self {
            target: None,
            fov_y: 24_f32.to_radians(),
            pitch: (-30_f32).to_radians(),
            yaw: 30_f32.to_radians(),
            distance: 24.,
            pivot_offset: Vec3::Y,
            deadzone: Vec2::new(1.2, 0.8),
            smooth_time: 0.18,
            sway_amplitude: Vec2::new(0.06, 0.025),
            sway_hz: 0.18,
        }
    }
}
impl TelephotoRig {
    #[cfg(feature = "runtime")]
    pub fn preset() -> (Camera, Self) {
        let rig = Self::default();
        let mut camera = Camera::pbr_3d();
        camera.projection = CameraProjection::Perspective {
            fov_y: rig.fov_y,
            near: 0.1,
            far: None,
        };
        (camera, rig)
    }
    pub fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        let nonnegative = |n: f32| n.is_finite() && n >= 0.;
        for (key, valid) in [
            (
                "fov_y",
                (18_f32.to_radians()..=30_f32.to_radians()).contains(&self.fov_y),
            ),
            ("pitch", self.pitch.abs() < std::f32::consts::FRAC_PI_2),
            ("yaw", self.yaw.is_finite()),
            ("distance", self.distance.is_finite() && self.distance > 0.),
            ("pivot_offset", self.pivot_offset.is_finite()),
            (
                "deadzone",
                self.deadzone.is_finite() && self.deadzone.min_element() >= 0.,
            ),
            ("smooth_time", nonnegative(self.smooth_time)),
            (
                "sway_amplitude",
                self.sway_amplitude.is_finite() && self.sway_amplitude.min_element() >= 0.,
            ),
            ("sway_hz", nonnegative(self.sway_hz)),
        ] {
            if !valid {
                return Err(ComponentCodecError::invalid_field(
                    key,
                    "valid telephoto parameter",
                ));
            }
        }
        Ok(())
    }
}
#[cfg(feature = "runtime")]
#[derive(Component, Default)]
#[component(clone_behavior = Ignore)]
pub(crate) struct TelephotoState {
    pub target: Option<Entity>,
    // Keep residual motion below the local f32 grid across frames and rebases.
    pivot: [f64; 3],
    projection: Option<CameraProjection>,
    pub(super) rejected_frame: Option<u64>,
    pub offset: Vec3,
    pub exempt: bool,
    elapsed: f64,
}
#[cfg(feature = "runtime")]
impl TelephotoState {
    pub(super) fn update_projection(&mut self, rig: &TelephotoRig, camera: &mut Camera) -> bool {
        if let CameraProjection::Perspective { near, far, .. } = camera.projection
            && rig.validate_schema().is_ok()
            && near.is_finite()
            && near > 0.
            && rig.distance > near
            && far.is_none_or(|f| f.is_finite() && f > near)
        {
            let projection = CameraProjection::Perspective {
                fov_y: rig.fov_y,
                near,
                far,
            };
            self.projection = Some(projection);
            camera.projection = projection;
            true
        } else {
            if let Some(last) = self.projection {
                camera.projection = last;
            }
            false
        }
    }

    pub(super) fn rebase(&mut self, poses: &nara_scene::WorldOriginRebasePoses3d, delta: Vec3) {
        if let Some(target) = self.target {
            // Measure the residual around the expected shift, not around the cached pivot.
            // This keeps both a tiny pivot and a tiny displacement correction in f64.
            let shift = if self.exempt { Vec3::ZERO } else { -delta };
            let residual = poses.translate_position(target, -shift, shift);
            self.pivot = std::array::from_fn(|i| {
                self.pivot[i] + f64::from(shift[i]) + f64::from(residual[i])
            });
        }
    }

    pub(super) fn eye(&self) -> Vec3 {
        Vec3::from_array(std::array::from_fn(|i| {
            (self.pivot[i] + f64::from(self.offset[i])) as f32
        }))
    }

    pub(super) fn advance(
        &mut self,
        rig: &TelephotoRig,
        target: Entity,
        position: Vec3,
        seconds: f32,
    ) -> Option<ArmGoal> {
        if !seconds.is_finite() || seconds < 0. {
            return None;
        }
        let rotation = super::runtime::view_rotation(rig.yaw, rig.pitch);
        let goal = position.as_dvec3() + rig.pivot_offset.as_dvec3();
        let mut pivot = goal;
        if self.target == Some(target) {
            pivot = self.pivot.into();
            let basis = rotation.as_dquat().normalize();
            let d = basis.conjugate() * (goal - pivot);
            let half = (rig.deadzone * 0.5).extend(0.).as_dvec3();
            let weight = if rig.smooth_time > 0. {
                f64::from(crate::exp_decay_weight(rig.smooth_time.recip(), seconds))
            } else {
                1.
            };
            pivot += basis * (d - d.clamp(-half, half)) * weight;
            self.elapsed += f64::from(seconds);
        } else {
            self.target = Some(target);
            self.elapsed = 0.;
        }
        self.pivot = pivot.to_array();
        let phi = std::f64::consts::TAU * f64::from(rig.sway_hz) * self.elapsed;
        self.offset = rotation
            * Vec3::new(
                rig.sway_amplitude.x * phi.sin() as f32,
                rig.sway_amplitude.y * (2. * phi).sin() as f32,
                rig.distance,
            );
        Some(ArmGoal {
            target,
            pivot: pivot.as_vec3(),
            offset: self.offset,
            rotation,
        })
    }
}

#[cfg(all(test, feature = "runtime"))]
#[test]
fn fixed_angles_preserve_span_sway_and_elapsed_across_step_rates() {
    let settings = TelephotoRig::default();
    let sample = |hz: u32, seconds: f32| {
        let mut state = TelephotoState::default();
        let target = Entity::PLACEHOLDER;
        let initial = state.advance(&settings, target, Vec3::ZERO, 0.).unwrap();
        assert!((initial.offset.length() - 24.).abs() < 1e-5);
        for _ in 0..hz {
            state.advance(&settings, target, Vec3::ZERO, seconds / hz as f32);
        }
        initial.rotation.conjugate() * state.offset
    };
    let quarter = sample(60, 0.25 / settings.sway_hz);
    assert!(quarter.abs_diff_eq(Vec3::new(0.06, 0., 24.), 1e-5));
    for hz in [30, 60, 120] {
        assert!(sample(hz, 2.).abs_diff_eq(sample(120, 2.), 1e-4));
    }
}

#[cfg(all(test, feature = "runtime"))]
#[test]
fn large_coordinate_eye_is_step_invariant_and_keeps_subgrid_motion_after_rebase() {
    let rig = TelephotoRig {
        yaw: 0.,
        pitch: 0.,
        ..Default::default()
    };
    let sample = |hz| {
        let mut state = TelephotoState::default();
        let target = Entity::PLACEHOLDER;
        state.advance(&rig, target, Vec3::Z * 2048., 0.);
        for _ in 0..hz {
            state.advance(&rig, target, Vec3::Z * 2049., 1. / hz as f32);
        }
        let eye = state.eye();
        state.rebase(&Default::default(), Vec3::Z * 2048.);
        let expected = 25. - (-1.0_f64 / f64::from(rig.smooth_time)).exp();
        assert!((f64::from(state.eye().z) - expected).abs() < 2e-6);
        eye
    };
    let reference = sample(120);
    for hz in [30, 60] {
        assert!(sample(hz).abs_diff_eq(reference, 1e-4));
    }
}

#[cfg(all(test, feature = "runtime"))]
#[test]
fn invalid_time_does_not_bind_or_advance_telephoto() {
    let mut state = TelephotoState::default();
    for seconds in [-1., f32::NAN, f32::INFINITY] {
        assert!(
            state
                .advance(
                    &TelephotoRig::default(),
                    Entity::PLACEHOLDER,
                    Vec3::ZERO,
                    seconds
                )
                .is_none()
        );
        assert!(state.target.is_none());
    }
}

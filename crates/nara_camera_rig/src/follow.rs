use nara_core::{Affine2, EntityUuid, Vec2};
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, Schema};

/// Follows an entity in the same scene instance without changing the authored camera pose.
#[derive(Debug, Default, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.CameraFollow",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
pub struct CameraFollow {
    pub target: Option<EntityUuid>,
    pub deadzone: Vec2,
    pub smooth_time: f32,
    pub pixel_snap: Option<f32>,
    pub look_ahead: Vec2,
    /// Seconds for the look-ahead velocity to approach a new sample exponentially.
    #[schema(range(min_inclusive = 0.0))]
    pub look_ahead_smooth_time: f32,
    /// Per-axis speed needed to begin leading. Leading stops below half this speed.
    #[schema(range(min_inclusive = 0.0))]
    pub look_ahead_speed_threshold: f32,
}

impl CameraFollow {
    #[must_use]
    pub const fn with_target(mut self, target: EntityUuid) -> Self {
        self.target = Some(target);
        self
    }

    #[must_use]
    pub const fn with_deadzone(mut self, size: Vec2) -> Self {
        self.deadzone = size;
        self
    }

    #[must_use]
    pub const fn with_pixel_snap(mut self, pixels_per_world_unit: f32) -> Self {
        self.pixel_snap = Some(pixels_per_world_unit);
        self
    }

    #[must_use]
    pub const fn with_look_ahead(mut self, seconds: Vec2) -> Self {
        self.look_ahead = seconds;
        self
    }

    #[must_use]
    pub const fn with_smooth_time(mut self, seconds: f32) -> Self {
        self.smooth_time = seconds;
        self
    }

    #[must_use]
    pub fn tracking_goal(self, base: Affine2, center: Vec2, target: Vec2) -> Vec2 {
        if !self.deadzone.is_finite()
            || self.deadzone.min_element() < 0.0
            || self.deadzone == Vec2::ZERO
        {
            return target;
        }
        let half_zone = self.deadzone * 0.5;
        let determinant = base.matrix2.determinant();
        if !determinant.is_finite() || determinant == 0. {
            return center;
        }
        let delta = base.matrix2.inverse() * (target - center);
        let outside = delta - delta.clamp(-half_zone, half_zone);
        let goal = center + base.transform_vector2(outside);
        if goal.is_finite() { goal } else { center }
    }

    #[must_use]
    pub fn follow_weight(self, delta: f32) -> f32 {
        smoothing_weight(self.smooth_time, delta)
    }
}

fn smoothing_weight(smooth_time: f32, delta: f32) -> f32 {
    if smooth_time.is_finite() && smooth_time > 0.0 {
        -(-crate::finite_nonnegative(delta) / smooth_time).exp_m1()
    } else {
        // A disabled damper also snaps on zero-time presentation resamples.
        1.0
    }
}

/// Frames a group using the rig's follow smoothing for both the center and the zoom.
#[derive(Debug, Clone, PartialEq, Component, Schema)]
#[schema(
    id = "nara.CameraFraming",
    version = 1,
    group = "Camera",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
#[require(CameraFollow)]
pub struct CameraFraming {
    /// Target origins in the same scene instance.
    pub targets: Vec<EntityUuid>,
    /// Padding on each side of the group in unzoomed camera-space units.
    pub margin: Vec2,
    #[schema(range(min_exclusive = 0.0))]
    pub min_zoom: f32,
    #[schema(range(min_exclusive = 0.0))]
    pub max_zoom: f32,
}

impl Default for CameraFraming {
    fn default() -> Self {
        Self {
            targets: Vec::new(),
            margin: Vec2::splat(16.0),
            min_zoom: 0.25,
            max_zoom: 4.0,
        }
    }
}

impl CameraFraming {
    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        if !self.margin.is_finite() || self.margin.min_element() < 0.0 {
            return Err(ComponentCodecError::invalid_field(
                "margin",
                "finite nonnegative padding on both axes",
            ));
        }
        if !self.min_zoom.is_finite() || self.min_zoom <= 0. {
            return Err(ComponentCodecError::invalid_field(
                "min_zoom",
                "a finite positive zoom",
            ));
        }
        if !self.max_zoom.is_finite() || self.max_zoom <= 0. || self.max_zoom < self.min_zoom {
            return Err(ComponentCodecError::invalid_field(
                "max_zoom",
                "a zoom at least as large as min_zoom",
            ));
        }
        Ok(())
    }
}

#[cfg(feature = "runtime")]
mod tracking;
#[cfg(feature = "runtime")]
pub use tracking::{CameraFollowTarget, CameraTargetGroup, CameraTracking};
#[cfg(feature = "runtime")]
pub(crate) use tracking::{
    CameraRigExtraction, FramingOrigin2d, ensure_rig_state, rebase_tracking,
};
#[cfg(feature = "runtime")]
mod flat;
#[cfg(feature = "runtime")]
pub(crate) use flat::*;
#[cfg(feature = "runtime")]
impl CameraFollow {
    pub fn pixel_art(preset: crate::PixelArtPreset2d) -> Self {
        Self {
            pixel_snap: preset.pixel_snap.then_some(1.),
            ..Self::default()
        }
    }
}

#[test]
fn framing_requires_positive_finite_zoom_limits() {
    for zoom in [0., -1., f32::INFINITY, f32::NAN] {
        assert!(
            CameraFraming {
                min_zoom: zoom,
                ..Default::default()
            }
            .validate_schema()
            .is_err()
        );
        assert!(
            CameraFraming {
                max_zoom: zoom,
                ..Default::default()
            }
            .validate_schema()
            .is_err()
        );
    }
}

#[test]
fn follow_damping_and_singular_deadzone_are_bounded() {
    let follow = CameraFollow::default()
        .with_smooth_time(0.5)
        .with_deadzone(Vec2::ONE);
    for delta in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -1., 0.] {
        assert_eq!(follow.follow_weight(delta), 0.);
    }
    assert_eq!(follow.follow_weight(f32::MAX), 1.);
    assert_eq!(CameraFollow::default().follow_weight(0.), 1.);
    assert_eq!(
        follow.tracking_goal(Affine2::from_scale(Vec2::ZERO), Vec2::ONE, Vec2::ZERO),
        Vec2::ONE
    );
}

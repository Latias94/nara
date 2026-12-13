use nara_core::{Affine2, EntityUuid, Vec2};
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, Schema};

/// An axis-aligned world rectangle that contains the camera footprint when it fits.
#[derive(Debug, Default, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.CameraBounds2d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
#[require(CameraRig2d)]
pub struct CameraBounds2d {
    pub min: Vec2,
    pub max: Vec2,
}

impl CameraBounds2d {
    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        if !self.is_valid() {
            return Err(ComponentCodecError::invalid_field(
                "max",
                "finite camera bounds with min <= max on both axes",
            ));
        }
        Ok(())
    }
    #[must_use]
    pub const fn new(min: Vec2, max: Vec2) -> Self {
        Self { min, max }
    }

    #[must_use]
    pub fn is_valid(self) -> bool {
        self.min.is_finite() && self.max.is_finite() && self.min.cmple(self.max).all()
    }

    #[must_use]
    pub fn center_limits(self, half_view: Vec2) -> (Vec2, Vec2) {
        let midpoint = self.min * 0.5 + self.max * 0.5;
        (
            (self.min + half_view).min(midpoint),
            (self.max - half_view).max(midpoint),
        )
    }
}

/// Follows an entity in the same scene instance without changing the authored camera pose.
#[derive(Debug, Default, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.CameraRig2d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
pub struct CameraRig2d {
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

impl CameraRig2d {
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
    pub const fn with_pixel_snap(mut self, world_units_per_pixel: f32) -> Self {
        self.pixel_snap = Some(world_units_per_pixel);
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
        let delta = base.matrix2.inverse() * (target - center);
        let outside = delta - delta.clamp(-half_zone, half_zone);
        let goal = center + base.transform_vector2(outside);
        if goal.is_finite() { goal } else { center }
    }

    #[must_use]
    pub fn follow_weight(self, delta: f32) -> f32 {
        if self.smooth_time.is_finite() && self.smooth_time > 0.0 {
            -(-delta / self.smooth_time).exp_m1()
        } else {
            1.0
        }
    }
}

/// Frames a group using the rig's follow smoothing for both the center and the zoom.
#[derive(Debug, Clone, PartialEq, Component, Schema)]
#[schema(
    id = "nara.CameraFraming2d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
#[require(CameraRig2d)]
pub struct CameraFraming2d {
    /// Target origins in the same scene instance.
    pub targets: Vec<EntityUuid>,
    /// Padding on each side of the group in unzoomed camera-space units.
    pub margin: Vec2,
    #[schema(range(min_exclusive = 0.0))]
    pub min_zoom: f32,
    #[schema(range(min_exclusive = 0.0))]
    pub max_zoom: f32,
}

impl Default for CameraFraming2d {
    fn default() -> Self {
        Self {
            targets: Vec::new(),
            margin: Vec2::splat(16.0),
            min_zoom: 0.25,
            max_zoom: 4.0,
        }
    }
}

impl CameraFraming2d {
    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        if !self.margin.is_finite() || self.margin.min_element() < 0.0 {
            return Err(ComponentCodecError::invalid_field(
                "margin",
                "finite nonnegative padding on both axes",
            ));
        }
        if self.max_zoom < self.min_zoom {
            return Err(ComponentCodecError::invalid_field(
                "max_zoom",
                "a zoom at least as large as min_zoom",
            ));
        }
        Ok(())
    }
}

/// Authored settings for seeded view shake. The renderer tracks and decays live trauma.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.CameraShake2d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
pub struct CameraShake2d {
    #[schema(range = 0.0..=1.0)]
    pub initial_trauma: f32,
    pub decay: f32,
    pub max_translation: Vec2,
    pub max_rotation: f32,
    /// Multiplies the stock axis frequencies. Zero holds the noise at a fixed phase.
    #[schema(range(min_inclusive = 0.0))]
    pub frequency: f32,
    pub seed: u32,
}

impl Default for CameraShake2d {
    fn default() -> Self {
        Self {
            initial_trauma: 0.0,
            decay: 1.5,
            max_translation: Vec2::splat(6.0),
            max_rotation: 0.03,
            frequency: 1.0,
            seed: 0,
        }
    }
}

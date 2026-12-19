use nara_core::{InputSeatId, Vec3};
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, Schema, SchemaValue};
#[cfg(feature = "3d")]
use nara_scene::spatial::Transform3d;

use crate::schema_values::PoseEntity3d;

/// The authored rest pose and control settings for an orbit camera.
#[derive(Component, Debug, Clone, Copy, PartialEq, Schema)]
#[schema(
    id = "nara.OrbitCamera3d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
#[cfg_attr(feature = "3d", require(Transform3d))]
pub struct OrbitCamera3d {
    /// Input seat. `None` disables stock controls.
    pub input_seat: Option<InputSeatId>,
    /// A live entity or scene-local target. If unset, the rig orbits `focus` in world space.
    pub target: Option<PoseEntity3d>,
    pub focus: Vec3,
    pub yaw: f32,
    pub pitch: f32,
    pub pitch_limit: f32,
    pub distance: f32,
    pub min_distance: f32,
    pub max_distance: f32,
    pub zoom_damping: f32,
    pub orbit_damping: f32,
    pub pan_damping: f32,
    pub orbit_sensitivity: f32,
    pub pan_sensitivity: f32,
    pub zoom_sensitivity: f32,
    pub grab_cursor_on_drag: bool,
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
        }
    }
}

impl OrbitCamera3d {
    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        if !self.min_distance.is_finite() || self.min_distance <= 0.0 {
            return Err(ComponentCodecError::invalid_field(
                "min_distance",
                "a positive finite minimum orbit distance",
            ));
        }
        if !self.max_distance.is_finite() || self.max_distance < self.min_distance {
            return Err(ComponentCodecError::invalid_field(
                "max_distance",
                "a finite maximum orbit distance greater than or equal to min_distance",
            ));
        }
        Ok(())
    }
    #[must_use]
    pub const fn with_input_seat(mut self, input_seat: Option<InputSeatId>) -> Self {
        self.input_seat = input_seat;
        self
    }

    #[must_use]
    pub const fn with_distance_range(mut self, min: f32, max: f32) -> Self {
        self.min_distance = min;
        self.max_distance = max;
        self
    }

    #[must_use]
    pub fn with_target(mut self, target: impl Into<PoseEntity3d>) -> Self {
        self.target = Some(target.into());
        self
    }

    #[must_use]
    pub const fn with_focus(mut self, focus: Vec3) -> Self {
        self.focus = focus;
        self
    }

    #[must_use]
    pub const fn with_distance(mut self, distance: f32) -> Self {
        self.distance = distance;
        self
    }

    #[must_use]
    pub const fn with_angles(mut self, yaw: f32, pitch: f32) -> Self {
        self.yaw = yaw;
        self.pitch = pitch;
        self
    }

    #[must_use]
    pub const fn with_zoom_damping(mut self, damping: f32) -> Self {
        self.zoom_damping = damping;
        self
    }

    #[must_use]
    pub const fn with_orbit_damping(mut self, damping: f32) -> Self {
        self.orbit_damping = damping;
        self
    }

    #[must_use]
    pub const fn with_pan_damping(mut self, damping: f32) -> Self {
        self.pan_damping = damping;
        self
    }

    #[must_use]
    pub const fn with_grab_cursor_on_drag(mut self, grab: bool) -> Self {
        self.grab_cursor_on_drag = grab;
        self
    }
}

/// A third-person camera looking back along an arm toward a damped target pivot.
#[derive(Component, Debug, Clone, Copy, PartialEq, Schema)]
#[schema(
    id = "nara.SpringArm3d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
#[cfg_attr(feature = "3d", require(Transform3d))]
pub struct SpringArm3d {
    pub target: Option<PoseEntity3d>,
    pub pivot_offset: Vec3,
    pub offset: Vec3,
    pub follow_damping: f32,
    pub extension_damping: f32,
    pub max_lag_distance: Option<f32>,
    pub collision: Option<SpringArmSweep3d>,
}

/// Authored settings for a seeded camera-local presentation offset.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.CameraShake3d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
pub struct CameraShake3d {
    #[schema(range = 0.0..=1.0)]
    pub initial_trauma: f32,
    /// Trauma removed per virtual second.
    #[schema(range(min_inclusive = 0.0))]
    pub decay: f32,
    pub max_translation: Vec3,
    /// Maximum pitch, yaw, and roll in radians.
    pub max_rotation: Vec3,
    /// Noise rate in lattice cells per virtual second.
    #[schema(range(min_inclusive = 0.0))]
    pub frequency: f32,
    pub seed: u32,
}

impl Default for CameraShake3d {
    fn default() -> Self {
        Self {
            initial_trauma: 0.0,
            decay: 1.5,
            max_translation: Vec3::splat(0.1),
            max_rotation: Vec3::splat(0.03),
            frequency: 10.0,
            seed: 0,
        }
    }
}

/// Durable sphere-sweep settings. Gameplay can supply a live exclusion and query filter.
#[derive(Debug, Clone, Copy, PartialEq, SchemaValue)]
pub struct SpringArmSweep3d {
    #[schema(range(min_exclusive = 0.0))]
    pub radius: f32,
    #[schema(range(min_inclusive = 0.0))]
    pub padding: f32,
}

impl Default for SpringArmSweep3d {
    fn default() -> Self {
        Self {
            radius: 0.25,
            padding: 0.05,
        }
    }
}

impl Default for SpringArm3d {
    fn default() -> Self {
        Self::new(Vec3::Z * 6.0)
    }
}

impl SpringArm3d {
    #[must_use]
    pub const fn new(offset: Vec3) -> Self {
        Self {
            target: None,
            pivot_offset: Vec3::ZERO,
            offset,
            follow_damping: 10.0,
            extension_damping: 6.0,
            max_lag_distance: None,
            collision: None,
        }
    }

    #[must_use]
    pub fn with_target(mut self, target: impl Into<PoseEntity3d>) -> Self {
        self.target = Some(target.into());
        self
    }

    #[must_use]
    pub const fn with_pivot_offset(mut self, pivot_offset: Vec3) -> Self {
        self.pivot_offset = pivot_offset;
        self
    }

    #[must_use]
    pub const fn with_follow_damping(mut self, follow_damping: f32) -> Self {
        self.follow_damping = follow_damping;
        self
    }

    #[must_use]
    pub const fn with_extension_damping(mut self, extension_damping: f32) -> Self {
        self.extension_damping = extension_damping;
        self
    }

    #[must_use]
    pub const fn with_max_lag_distance(mut self, max_lag_distance: Option<f32>) -> Self {
        self.max_lag_distance = max_lag_distance;
        self
    }

    #[must_use]
    pub const fn with_offset(mut self, offset: Vec3) -> Self {
        self.offset = offset;
        self
    }

    #[must_use]
    pub const fn with_collision(mut self, sweep: SpringArmSweep3d) -> Self {
        self.collision = Some(sweep);
        self
    }
}

/// Physical lens of a render camera or virtual shot. World units are meters.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.CameraLens3d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial
)]
pub struct CameraLens3d {
    pub focal_length_mm: f32,
    pub sensor_height_mm: f32,
    pub f_stop: f32,
    pub focus_distance: f32,
}

impl Default for CameraLens3d {
    fn default() -> Self {
        Self {
            focal_length_mm: 35.0,
            sensor_height_mm: 24.0,
            f_stop: 4.0,
            focus_distance: 12.0,
        }
    }
}

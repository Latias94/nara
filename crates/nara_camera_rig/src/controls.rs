use nara_core::{InputSeatId, Vec3};
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, Schema, SchemaValue};
#[cfg(feature = "runtime")]
use nara_scene::spatial::Transform;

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
#[cfg_attr(feature = "runtime", require(Transform))]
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
#[cfg_attr(feature = "runtime", require(Transform))]
pub struct SpringArm3d {
    pub target: Option<PoseEntity3d>,
    pub pivot_offset: Vec3,
    pub offset: Vec3,
    pub follow_damping: f32,
    pub extension_damping: f32,
    pub max_lag_distance: Option<f32>,
    pub collision: Option<SpringArmSweep3d>,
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

// Squaring a finite arm offset can exceed f32 even when its length fits.
#[cfg(feature = "runtime")]
pub(crate) fn arm_length_and_direction(offset: Vec3) -> (f32, Vec3) {
    let wide = offset.as_dvec3();
    let length = wide.length();
    let direction = if length > 0.0 {
        (wide / length).as_vec3()
    } else {
        Vec3::ZERO
    };
    (length as f32, direction)
}

mod fly;
mod telephoto;
pub use fly::*;
pub use telephoto::*;
#[cfg(feature = "runtime")]
mod orbit;
#[cfg(feature = "runtime")]
mod runtime;
#[cfg(feature = "runtime")]
mod spring_arm;
#[cfg(feature = "physics-3d")]
pub use spring_arm::SpringArmCollision3d;
#[cfg(feature = "runtime")]
pub(crate) use spring_arm::{DirectedArm, EyeSolver};
#[cfg(feature = "runtime")]
pub use {
    orbit::OrbitCameraState3d,
    runtime::{CAMERA_RIG_PLUGIN_ID, CameraRigPlugin},
    spring_arm::SpringArmState3d,
};

#[cfg(feature = "runtime")]
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum RigIssue {
    MissingPhysicalCamera,
    InvalidBounds,
    ConfinerTooSmall,
    ConfinerCollisionConflict,
    TelephotoConflict,
    InvalidTelephoto,
}
#[cfg(feature = "runtime")]
#[derive(Default, nara_ecs::Resource)]
pub struct RigDiagnostics(pub Vec<(nara_ecs::Entity, RigIssue)>);
#[cfg(feature = "runtime")]
impl RigDiagnostics {
    pub(crate) fn report(&mut self, entity: nara_ecs::Entity, issue: RigIssue) {
        if !self.0.contains(&(entity, issue)) {
            self.0.push((entity, issue))
        }
    }
}

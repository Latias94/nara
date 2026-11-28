use std::{
    f32::consts::{FRAC_PI_2, FRAC_PI_4},
    time::Duration,
};

use nara_core::Vec3;
use rapier3d::{
    control::{CharacterAutostep, CharacterLength, KinematicCharacterController},
    prelude::SharedShape,
};

use crate::{
    Collider3d, PhysicsError, PhysicsPose3d, PhysicsQueryFilter3d, PhysicsWorld3d, native_vector,
    nonnegative_finite, positive_finite, query::validate_sweep, scene_vector, unit_vector,
};

/// Optional automatic traversal of small steps.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CharacterAutostep3d {
    /// Maximum step height in scene units, greater than zero.
    pub max_height: f32,
    /// Minimum clear width on top of the step, in scene units.
    pub min_width: f32,
    /// Allow stepping onto dynamic bodies.
    pub include_dynamic_bodies: bool,
}

/// Movement configuration for a [`CharacterController3d`]. Angles are in radians.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CharacterConfig3d {
    /// World-space up. The constructor normalizes this vector.
    pub up: Vec3,
    /// Separation from obstacles in scene units, greater than zero.
    pub margin: f32,
    pub max_slope_climb_angle: f32,
    pub min_slope_slide_angle: f32,
    /// Maximum downward snap distance in scene units when leaving support.
    pub snap_to_ground: Option<f32>,
    pub autostep: Option<CharacterAutostep3d>,
}

impl Default for CharacterConfig3d {
    fn default() -> Self {
        Self {
            up: Vec3::Y,
            margin: 0.01,
            max_slope_climb_angle: FRAC_PI_4,
            min_slope_slide_angle: FRAC_PI_4,
            snap_to_ground: None,
            autostep: None,
        }
    }
}

/// A reusable convex shape and movement configuration for sweeps with sliding and grounding.
///
/// The caller owns pose, gravity, and velocity. If the starting position might overlap an
/// obstacle, check placement with [`PhysicsWorld3d::overlap_shape`].
#[derive(Clone, Debug)]
pub struct CharacterController3d {
    shape: SharedShape,
    native: KinematicCharacterController,
}

impl CharacterController3d {
    /// Validates the shape and config and prepares a reusable controller.
    pub fn new(shape: &Collider3d, config: CharacterConfig3d) -> Result<Self, PhysicsError> {
        if shape.is_concave() {
            return Err(PhysicsError::ConcaveQueryShape);
        }
        if !positive_finite(config.margin) {
            return Err(PhysicsError::InvalidMargin);
        }
        let up = unit_vector(config.up).ok_or(PhysicsError::InvalidCharacterUp)?;
        if !(0.0..=FRAC_PI_2).contains(&config.max_slope_climb_angle)
            || !(0.0..=FRAC_PI_2).contains(&config.min_slope_slide_angle)
        {
            return Err(PhysicsError::InvalidSlopeAngle);
        }
        if config
            .snap_to_ground
            .is_some_and(|distance| !nonnegative_finite(distance))
            || config.autostep.is_some_and(|step| {
                !positive_finite(step.max_height) || !nonnegative_finite(step.min_width)
            })
        {
            return Err(PhysicsError::InvalidCharacterDistance);
        }
        Ok(Self {
            shape: shape.native_shape()?,
            native: KinematicCharacterController {
                up: native_vector(up),
                offset: CharacterLength::Absolute(config.margin),
                // A shallow recast from the exact skin boundary can project travel upward
                // even on a flat floor. Scale the separating step with the skin.
                normal_nudge_factor: config.margin * 0.1,
                max_slope_climb_angle: config.max_slope_climb_angle,
                min_slope_slide_angle: config.min_slope_slide_angle,
                snap_to_ground: config.snap_to_ground.map(CharacterLength::Absolute),
                autostep: config.autostep.map(|step| CharacterAutostep {
                    max_height: CharacterLength::Absolute(step.max_height),
                    min_width: CharacterLength::Absolute(step.min_width),
                    include_dynamic_bodies: step.include_dynamic_bodies,
                }),
                ..Default::default()
            },
        })
    }
}

/// The effective movement of a character after contact, slopes, and optional stepping.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CharacterMovement3d {
    /// Apply this world displacement once to the authored pose.
    pub translation: Vec3,
    pub grounded: bool,
    /// The solver allowed unrestricted tangential travel at a contact.
    pub sliding: bool,
    /// Number of native collision callbacks. Repeated hits on one collider are possible.
    pub collision_count: u32,
}

impl PhysicsWorld3d {
    /// Computes a character's movement against the latest committed physics state.
    ///
    /// Pass an already integrated world displacement for `delta`. Set `filter.exclude` to the
    /// character's entity if it has a collider. The controller only queries the world.
    pub fn move_character(
        &self,
        character: &CharacterController3d,
        pose: PhysicsPose3d,
        displacement: Vec3,
        delta: Duration,
        filter: PhysicsQueryFilter3d,
    ) -> Result<CharacterMovement3d, PhysicsError> {
        let pose = validate_sweep(&character.shape, pose, displacement)?;
        let mut collision_count = 0;
        let movement = character.native.move_shape(
            delta.as_secs_f32(),
            &self.queries(filter),
            character.shape.as_ref(),
            &pose,
            native_vector(displacement),
            |_| collision_count += 1,
        );
        Ok(CharacterMovement3d {
            translation: scene_vector(movement.translation),
            grounded: movement.grounded,
            sliding: movement.is_sliding_down_slope,
            collision_count,
        })
    }
}

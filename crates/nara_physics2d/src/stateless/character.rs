use std::time::Duration;

use nara_core::Vec2;

use crate::{Collider2d, PhysicsPose2d};

use super::{
    CharacterMovement, CollisionError, StaticCollisionScene, StaticQueryFilter, StaticShape2d,
};

/// A reusable shape and top-down character-controller preset for stateless scenes.
///
/// No pose, velocity, grounded status, or movement history is retained. The character is never
/// inserted into a scene. Call [`Self::overlaps`] to admit source, checkpoint, or resume poses:
/// initial penetration is not automatically recovered by [`Self::move_shape`].
#[derive(Clone, Debug)]
pub struct StatelessTopDownCharacter {
    shape: StaticShape2d,
    margin: f32,
    #[cfg(feature = "rapier")]
    controller: rapier2d::control::KinematicCharacterController,
}

impl StatelessTopDownCharacter {
    /// Admits the shape's finite, strictly positive local AABB and separation margin once.
    ///
    /// Uses sliding, no autostep or ground snap, fixed unit Y up, unrestricted slope angles,
    /// and an absolute separation margin.
    pub fn new(shape: &Collider2d, margin: f32) -> Result<Self, CollisionError> {
        if !margin.is_finite() || margin <= 0.0 {
            return Err(CollisionError::InvalidMargin);
        }
        if shape.is_line() {
            return Err(CollisionError::InvalidGeometry(
                "Character shape must have a finite local AABB with strictly positive extents",
            ));
        }
        let static_shape = StaticShape2d::new(shape).map_err(|_| {
            CollisionError::InvalidGeometry(
                "Character shape must have a finite local AABB with strictly positive extents",
            )
        })?;
        #[cfg(feature = "rapier")]
        {
            let aabb = static_shape.rapier_shape().compute_local_aabb();
            if !aabb.mins.is_finite()
                || !aabb.maxs.is_finite()
                || !aabb.extents().is_finite()
                || aabb.extents().min_element() <= 0.0
            {
                return Err(CollisionError::InvalidGeometry(
                    "Character shape must have a finite local AABB with strictly positive extents",
                ));
            }
        }
        Ok(Self {
            shape: static_shape,
            margin,
            #[cfg(feature = "rapier")]
            controller: crate::character::top_down_controller(margin),
        })
    }

    /// Sweeps the shape and returns the effective displacement without mutating the scene.
    ///
    /// `desired` is a world displacement, already integrated over `delta` by the caller.
    /// Zero duration is valid and does not rescale `desired`. Sensors are excluded.
    pub fn move_shape(
        &self,
        scene: &StaticCollisionScene,
        pose: PhysicsPose2d,
        desired: Vec2,
        delta: Duration,
    ) -> Result<CharacterMovement, CollisionError> {
        if !pose.is_finite() {
            return Err(CollisionError::InvalidPose);
        }
        let seconds = delta.as_secs_f32();
        if !nara_physics::has_finite_squared_length(desired.to_array())
            || !(pose.translation + desired).is_finite()
            || !seconds.is_finite()
        {
            return Err(CollisionError::InvalidMovement);
        }
        scene.move_top_down_character(self, pose, desired, delta)
    }

    /// Tests intersection at a proposed world pose, excluding sensors.
    ///
    /// This checks actual shape intersection, not the controller's separation margin. It does
    /// not move or recover the character, and does not insert it into the scene.
    pub fn overlaps(
        &self,
        scene: &StaticCollisionScene,
        pose: PhysicsPose2d,
    ) -> Result<bool, CollisionError> {
        if !pose.is_finite() {
            return Err(CollisionError::InvalidPose);
        }
        scene.overlaps_shape(&self.shape, pose, StaticQueryFilter::default())
    }

    /// Borrows the [`Collider2d`] geometry used by movement and overlap queries.
    #[must_use]
    pub fn shape(&self) -> &Collider2d {
        self.shape.source()
    }

    /// Returns the separation margin configured on this character.
    #[must_use]
    pub const fn margin(&self) -> f32 {
        self.margin
    }

    pub(crate) fn shape_inner(&self) -> &StaticShape2d {
        &self.shape
    }

    #[cfg(feature = "rapier")]
    pub(crate) fn rapier_controller(&self) -> &rapier2d::control::KinematicCharacterController {
        &self.controller
    }
}

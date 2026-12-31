//! Immutable 2D static collision scenes, spatial queries, and stateless character movement.
//!
//! Callers own scene replacement, character poses, time, and application or ECS integration.
//!
//! Build a scene once for each set of static geometry. Queries and character movement borrow its
//! acceleration structure. Supply an already integrated world displacement and its fixed
//! duration separately. Placement checks exclude sensors and do not recover initial penetration.
//!
//! ```
//! use std::time::Duration;
//!
//! use nara_core::{Mat3, Vec2};
//! use nara_physics2d::{
//!     Collider2d, PhysicsPose2d,
//!     stateless::{StaticCollisionScene, StatelessTopDownCharacter, affine_box_collider},
//! };
//!
//! # fn main() -> Result<(), nara_physics2d::stateless::CollisionError> {
//! let wall = affine_box_collider(
//!     Vec2::ZERO,
//!     Vec2::new(0.05, 4.0),
//!     Mat3::from_translation(Vec2::new(2.0, 0.0)),
//! )?;
//! let scene = StaticCollisionScene::new([wall])?;
//! let character = StatelessTopDownCharacter::new(&Collider2d::circle(0.25), 0.01)?;
//! let start = PhysicsPose2d::IDENTITY;
//! assert!(!character.overlaps(&scene, start)?);
//!
//! let delta = Duration::from_millis(16);
//! let desired = Vec2::new(4.0, 1.0) * delta.as_secs_f32();
//! let movement = character.move_shape(&scene, start, desired, delta)?;
//! let moved = PhysicsPose2d::new(start.translation + movement.translation, start.rotation);
//! assert!(!character.overlaps(&scene, moved)?);
//! # Ok(())
//! # }
//! ```

mod character;
mod geometry;
mod scene;

pub use crate::CharacterMovement;
pub use character::StatelessTopDownCharacter;
pub use geometry::{
    StaticAabb2d, StaticCollider2d, StaticShape2d, affine_box_collider, shape_collider,
};
pub use nara_physics::{
    StaticColliderId, StaticQueryFilter, StaticRayHit, StaticShapeContact, StaticShapeContacts,
};
pub use scene::StaticCollisionScene;

use crate::PhysicsError2d;
use thiserror::Error;

/// A stateless collision operation could not build valid geometry or complete a query.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum CollisionError {
    /// Geometry is nonfinite, degenerate, or cannot retain its required solver representation.
    #[error("Invalid collision geometry: {0}")]
    InvalidGeometry(&'static str),
    /// A supplied collider is still attached to a rigid body.
    #[error("Static collision scenes require standalone colliders without a rigid-body parent")]
    AttachedCollider,
    /// Two colliders were assigned the same ID.
    #[error("Static collider ID {0} is duplicated")]
    DuplicateId(StaticColliderId),
    /// The requested clearance is negative, nonfinite, or expands the query beyond finite bounds.
    #[error("Contact clearance must be finite and nonnegative with representable query bounds")]
    InvalidClearance,
    /// The ray hit cannot supply a finite surface point and normal.
    #[error("Ray hit on static collider {0} has unrepresentable surface geometry")]
    InvalidRayHit(StaticColliderId),
    /// The character's separation margin is not finite and strictly positive.
    #[error("Character margin must be finite and strictly positive")]
    InvalidMargin,
    /// The supplied character pose contains nonfinite values.
    #[error("Character pose must contain only finite values")]
    InvalidPose,
    /// The supplied character displacement or duration contains nonfinite values.
    #[error("Character displacement and duration must contain only finite values")]
    InvalidMovement,
    /// A shared physics shape, pose, or ray validation failed.
    #[error(transparent)]
    Physics(#[from] PhysicsError2d),
}

/// Both solvers must provide finite witnesses and a usable separating direction.
pub(crate) fn checked_contact(
    id: StaticColliderId,
    point: nara_core::Vec2,
    query_point: nara_core::Vec2,
    normal: nara_core::Vec2,
    clearance: f32,
) -> Option<StaticShapeContact<nara_core::Vec2>> {
    if !point.is_finite() || !query_point.is_finite() || !clearance.is_finite() {
        return None;
    }
    Some(StaticShapeContact::new(
        id,
        point,
        query_point,
        normal.try_normalize()?,
        clearance,
    ))
}

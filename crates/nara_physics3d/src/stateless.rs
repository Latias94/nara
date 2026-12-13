//! Immutable Rapier3D collision queries without a physics plugin, ECS world, or simulation step.
//!
//! Build a [`StaticCollisionScene`] once from standalone colliders, then reuse it for surface
//! rays and signed shape contacts. Callers choose which authored objects form the scene and
//! supply their world poses. There is no loading of external geometry or dynamic state.

mod scene;

use nara_core::{Affine3A, Mat3, Quat};
use nara_scene::components::MeshCollider3d;
use rapier3d::{
    math::Pose,
    prelude::{Collider, ColliderBuilder, SharedShape},
};
use thiserror::Error;

use crate::{
    Collider3d, CompoundCollider3d, PhysicsError3d, PhysicsPose3d,
    collider::{collider_from_mesh, validate_shape_pose},
};

pub use nara_physics::{
    StaticColliderId, StaticQueryFilter, StaticRayHit, StaticShapeContact, StaticShapeContacts,
};
pub use rapier3d as rapier;
pub use scene::StaticCollisionScene;

/// A stateless collision operation could not build valid geometry or complete a query.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum CollisionError {
    /// A supplied collider is still attached to a native rigid body.
    #[error("Static collision scenes require standalone colliders without a rigid-body parent")]
    AttachedCollider,
    /// Two colliders were assigned the same ID.
    #[error("Static collider ID {0} is duplicated")]
    DuplicateId(StaticColliderId),
    /// The requested clearance is negative, nonfinite, or expands the query beyond finite bounds.
    #[error("Contact clearance must be finite and nonnegative with representable query bounds")]
    InvalidClearance,
    /// The native ray hit cannot supply a finite surface point and normal.
    #[error("Ray hit on static collider {0} has unrepresentable surface geometry")]
    InvalidRayHit(StaticColliderId),
    /// A shared physics shape, pose, or ray validation failed.
    #[error(transparent)]
    Physics(#[from] PhysicsError3d),
}

/// Builds a standalone collider from Nara geometry and a rigid world pose.
///
/// Dimensions are in scene units and independent of visual scale and shear. For authored
/// inline shapes, use [`Collider3d::from_source`] and compose the authored orientations along
/// the hierarchy separately from the affine map used for the world translation.
pub fn shape_collider(shape: &Collider3d, pose: PhysicsPose3d) -> Result<Collider, CollisionError> {
    build_collider(shape.native_shape()?, pose.native()?)
}

/// Places cooked or code-first convex parts at a rigid world pose for stateless queries.
pub fn compound_collider(
    shape: &CompoundCollider3d,
    pose: PhysicsPose3d,
) -> Result<Collider, CollisionError> {
    build_collider(shape.shape.clone(), pose.native()?)
}

/// Builds a standalone bounds or triangle collider from an already resolved rest-pose mesh.
///
/// `world_from_local` is the complete authored affine transform. `world_rotation` is the
/// composed rigid rotation. The residual affine map is baked into local geometry just as in
/// fixed-step physics, so this preserves mesh scale and shear.
pub fn mesh_collider(
    mesh: &MeshCollider3d,
    world_from_local: Affine3A,
    world_rotation: Quat,
) -> Result<Collider, CollisionError> {
    let pose = PhysicsPose3d::new(world_from_local.translation.into(), world_rotation).native()?;
    let rotation = PhysicsPose3d::from_native(&pose).rotation;
    let residual = Mat3::from_quat(rotation.conjugate()) * Mat3::from(world_from_local.matrix3);
    let (shape, local_offset) = collider_from_mesh(mesh, residual)?;
    build_collider(shape.native_shape()?, pose * local_offset)
}

fn build_collider(shape: SharedShape, pose: Pose) -> Result<Collider, CollisionError> {
    validate_shape_pose(&shape, &pose)?;
    Ok(ColliderBuilder::new(shape).position(pose).build())
}

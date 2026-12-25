//! Immutable 3D collision queries without a physics plugin, ECS world, or simulation step.
//!
//! Build a [`StaticCollisionScene`] once from standalone [`StaticCollider3d`] instances, then
//! reuse it for surface rays and signed shape contacts. Callers choose which authored objects
//! form the scene and supply their world poses. There is no loading of external geometry or
//! dynamic state.

mod scene;

use nara_core::{Affine3A, Quat, Vec3};
use nara_scene::components::MeshCollider3d;
use thiserror::Error;

use crate::{Collider3d, CompoundCollider3d, PhysicsBackend, PhysicsError3d, PhysicsPose3d};
#[cfg(feature = "rapier")]
use crate::{collider::validate_shape_pose, scene_vector};

pub use nara_physics::{
    StaticColliderId, StaticQueryFilter, StaticRayHit, StaticShapeContact, StaticShapeContacts,
};
pub use scene::StaticCollisionScene;

/// A stateless collision operation could not build valid geometry or complete a query.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum CollisionError {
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
    /// The requested physics backend feature is not compiled into `nara_physics3d`.
    #[error("Physics backend {0:?} is not compiled into nara_physics3d")]
    BackendUnavailable(PhysicsBackend),
    /// The overlap query encountered a shape pair (such as concave-vs-concave) whose
    /// intersection cannot be determined by the active backend.
    #[error("Overlap query encountered an unsupported shape pair")]
    UnsupportedShapePair,
    /// A shared physics shape, pose, or ray validation failed.
    #[error(transparent)]
    Physics(#[from] PhysicsError3d),
}

/// Axis-aligned bounding box in 3D scene coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StaticAabb3d {
    pub mins: Vec3,
    pub maxs: Vec3,
}

impl StaticAabb3d {
    #[must_use]
    pub fn extents(self) -> Vec3 {
        self.maxs - self.mins
    }

    #[must_use]
    pub fn is_finite(self) -> bool {
        let ext = self.extents();
        self.mins.is_finite()
            && self.maxs.is_finite()
            && ext.is_finite()
            && ext.min_element() >= 0.0
    }
}

#[derive(Clone, Debug)]
enum StaticShapeSource3d {
    Primitive(Collider3d),
    Compound(#[allow(dead_code)] CompoundCollider3d),
}

/// An opaque, reusable 3D shape for stateless collision queries.
#[derive(Clone, Debug)]
pub struct StaticShape3d {
    source: StaticShapeSource3d,
    #[cfg(feature = "rapier")]
    rapier: rapier3d::prelude::SharedShape,
    #[cfg(all(feature = "baryx", not(feature = "rapier")))]
    baryx: Vec<(baryx_3d::Transform3, baryx_3d::Shape3d)>,
    #[cfg(all(feature = "baryx", feature = "rapier"))]
    baryx:
        std::sync::OnceLock<Result<Vec<(baryx_3d::Transform3, baryx_3d::Shape3d)>, PhysicsError3d>>,
}

impl StaticShape3d {
    /// Builds a stateless query shape from a validated [`Collider3d`].
    pub fn new(shape: &Collider3d) -> Result<Self, CollisionError> {
        #[cfg(feature = "rapier")]
        let rapier = shape.native_shape()?;
        #[cfg(all(feature = "baryx", not(feature = "rapier")))]
        let baryx = {
            let bx = crate::backend::baryx::BaryxShape3d::from_collider_for_static(shape)?;
            vec![(bx.local_offset, bx.shape)]
        };
        Ok(Self {
            source: StaticShapeSource3d::Primitive(shape.clone()),
            #[cfg(feature = "rapier")]
            rapier,
            #[cfg(all(feature = "baryx", not(feature = "rapier")))]
            baryx,
            #[cfg(all(feature = "baryx", feature = "rapier"))]
            baryx: std::sync::OnceLock::new(),
        })
    }

    /// Builds a stateless query shape from a validated [`CompoundCollider3d`].
    pub fn from_compound(shape: &CompoundCollider3d) -> Result<Self, CollisionError> {
        #[cfg(feature = "rapier")]
        let rapier = shape.inner.rapier.clone();
        #[cfg(all(feature = "baryx", not(feature = "rapier")))]
        let baryx = shape.inner.baryx_compound(shape.parts())?.parts.clone();
        Ok(Self {
            source: StaticShapeSource3d::Compound(shape.clone()),
            #[cfg(feature = "rapier")]
            rapier,
            #[cfg(all(feature = "baryx", not(feature = "rapier")))]
            baryx,
            #[cfg(all(feature = "baryx", feature = "rapier"))]
            baryx: std::sync::OnceLock::new(),
        })
    }

    /// Returns whether this shape is a single convex volume (excluding concave meshes,
    /// heightfields, and multi-part compounds).
    #[must_use]
    pub fn is_convex(&self) -> bool {
        match &self.source {
            StaticShapeSource3d::Primitive(shape) => !shape.is_concave(),
            StaticShapeSource3d::Compound(_) => false,
        }
    }

    /// Computes the world-space axis-aligned bounding box of this shape at `pose`.
    #[must_use]
    pub fn compute_aabb(&self, pose: PhysicsPose3d) -> StaticAabb3d {
        #[cfg(feature = "rapier")]
        {
            let native = pose.native().unwrap_or(rapier3d::math::Pose::IDENTITY);
            let aabb = self.rapier.compute_aabb(&native);
            StaticAabb3d {
                mins: scene_vector(aabb.mins),
                maxs: scene_vector(aabb.maxs),
            }
        }
        #[cfg(all(feature = "baryx", not(feature = "rapier")))]
        {
            crate::backend::baryx::compute_static_aabb_3d(&self.baryx, pose)
        }
    }

    #[cfg(feature = "rapier")]
    pub(crate) fn rapier_shape(&self) -> &rapier3d::prelude::SharedShape {
        &self.rapier
    }

    #[cfg(feature = "baryx")]
    pub(crate) fn baryx_parts(
        &self,
    ) -> Result<&[(baryx_3d::Transform3, baryx_3d::Shape3d)], PhysicsError3d> {
        #[cfg(not(feature = "rapier"))]
        {
            Ok(&self.baryx)
        }
        #[cfg(feature = "rapier")]
        {
            self.baryx
                .get_or_init(|| match &self.source {
                    StaticShapeSource3d::Primitive(shape) => {
                        let bx =
                            crate::backend::baryx::BaryxShape3d::from_collider_for_static(shape)?;
                        Ok(vec![(bx.local_offset, bx.shape)])
                    }
                    StaticShapeSource3d::Compound(compound) => Ok(compound
                        .inner
                        .baryx_compound(compound.parts())?
                        .parts
                        .clone()),
                })
                .as_deref()
                .map_err(|&error| error)
        }
    }
}

/// An opaque standalone 3D collider placed at a world pose for [`StaticCollisionScene`].
#[derive(Clone, Debug)]
pub struct StaticCollider3d {
    shape: StaticShape3d,
    pose: PhysicsPose3d,
    sensor: bool,
    enabled: bool,
    user_data: u128,
}

impl StaticCollider3d {
    /// The underlying stateless query shape.
    #[must_use]
    pub fn shape(&self) -> &StaticShape3d {
        &self.shape
    }

    /// The collider's world pose.
    #[must_use]
    pub fn position(&self) -> &PhysicsPose3d {
        &self.pose
    }

    /// Whether this collider is marked as a sensor.
    #[must_use]
    pub fn is_sensor(&self) -> bool {
        self.sensor
    }

    /// Marks this collider as a sensor or solid surface.
    #[must_use]
    pub fn with_sensor(mut self, sensor: bool) -> Self {
        self.sensor = sensor;
        self
    }

    /// Whether this collider participates in queries.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Enables or disables this collider in stateless queries.
    #[must_use]
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Opaque caller user data attached to this collider.
    #[must_use]
    pub fn user_data(&self) -> u128 {
        self.user_data
    }

    /// Attaches caller user data to this collider.
    #[must_use]
    pub fn with_user_data(mut self, user_data: u128) -> Self {
        self.user_data = user_data;
        self
    }

    /// Computes the world-space axis-aligned bounding box of this collider.
    #[must_use]
    pub fn compute_aabb(&self) -> StaticAabb3d {
        self.shape.compute_aabb(self.pose)
    }

    #[cfg(feature = "rapier")]
    pub(crate) fn to_rapier_collider(&self) -> Result<rapier3d::prelude::Collider, CollisionError> {
        let native_pose = self.pose.native()?;
        Ok(
            rapier3d::prelude::ColliderBuilder::new(self.shape.rapier.clone())
                .position(native_pose)
                .sensor(self.sensor)
                .enabled(self.enabled)
                .user_data(self.user_data)
                .build(),
        )
    }
}

/// Builds a standalone collider from Nara geometry and a rigid world pose.
///
/// Dimensions are in scene units and independent of visual scale and shear. For authored
/// inline shapes, use [`Collider3d::from_source`] and compose the authored orientations along
/// the hierarchy separately from the affine map used for the world translation.
pub fn shape_collider(
    shape: &Collider3d,
    pose: PhysicsPose3d,
) -> Result<StaticCollider3d, CollisionError> {
    let static_shape = StaticShape3d::new(shape)?;
    build_collider(static_shape, pose)
}

/// Places cooked or code-first convex parts at a rigid world pose for stateless queries.
pub fn compound_collider(
    shape: &CompoundCollider3d,
    pose: PhysicsPose3d,
) -> Result<StaticCollider3d, CollisionError> {
    let static_shape = StaticShape3d::from_compound(shape)?;
    build_collider(static_shape, pose)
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
) -> Result<StaticCollider3d, CollisionError> {
    let (shape, pose) = Collider3d::from_mesh_collider(mesh, world_from_local, world_rotation)?;
    shape_collider(&shape, pose)
}

fn build_collider(
    shape: StaticShape3d,
    pose: PhysicsPose3d,
) -> Result<StaticCollider3d, CollisionError> {
    let pose = pose.validated()?;
    #[cfg(feature = "rapier")]
    {
        let native_pose = pose.native()?;
        validate_shape_pose(&shape.rapier, &native_pose)?;
    }
    #[cfg(all(feature = "baryx", not(feature = "rapier")))]
    {
        let tf = crate::backend::baryx::to_bx_tf3(pose)?;
        for (local, sh) in shape.baryx_parts()? {
            let bounds = sh.world_aabb(crate::backend::baryx::compose_tf3(tf, *local));
            let ext = bounds.max - bounds.min;
            if !bounds.min.is_finite()
                || !bounds.max.is_finite()
                || !nara_physics::has_finite_squared_length([ext.x, ext.y, ext.z])
            {
                return Err(PhysicsError3d::InvalidCollider.into());
            }
        }
    }
    Ok(StaticCollider3d {
        shape,
        pose,
        sensor: false,
        enabled: true,
        user_data: 0,
    })
}

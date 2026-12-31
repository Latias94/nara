use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    f32::consts::{FRAC_PI_2, PI, TAU},
    sync::Arc,
    time::Duration,
};

use baryx_3d::{
    Aabb3, AngularMotor3d, AngularMotorSpring3d, BackFaceMode, BodyDesc3d, BodyId, BodyPose3d,
    BodyType, Box3d, Capsule3d, CastControl3d, CollisionFilter, CommandBuffer3d, ContactEventKind,
    ConvexHull3d, Cylinder3d, DigestMode, HeightField3d, JointDesc3d, JointDrive3d, JointFrame3d,
    JointId, JointKind3d as BxJointKind3d, LockedAxes3d as BxLockedAxes3d, Quat as BxQuat,
    QueryFilter3d, Ray3d, SensorMode, Shape3d, ShapeCastStatus, ShapeDesc3d, ShapeId, SimdMode,
    Sphere3d, SwingTwistJoint3d, SymMat3, Transform3, TriMesh3d, Vec3 as BxVec3, World3d,
    WorldShapeCastHit3d,
    foundation::binary::{BinaryLimits, BinaryReader, WorldKind, decode_frame},
    geom::{
        cast_shape_3d, collide_shapes_3d, manifold::visit_oriented_patches_3d, overlap_shape_3d,
        point_in_shape_3d, project_point_bounded_3d, raycast_shape_3d,
    },
};
use baryx_character::{
    CharacterContact, CharacterContactListener, CharacterSettings3d, CharacterVirtual3d,
    GroundState, UpdateSettings,
};
use nara_app::{FixedBytes, FixedTime, SpatialDiscontinuity};
#[cfg(feature = "debug-draw")]
use nara_core::Color;
use nara_core::{Mat3, Quat, Vec3};
use nara_ecs::{
    Commands, DetectChanges, Entity, EntityHashMap, EntityHashSet, EntityWorldMut, MessageCursor,
    Messages, Query, With, bevy_ecs::change_detection::Tick, bevy_ecs::error::warn,
};
use nara_physics::{
    AreaOverlaps, AreaProperty, ContactManifold, ContactPair, ContactPoint, FluidEffects,
    PhysicsBodySample, PhysicsInterpolation, PhysicsInterpolationSettings, RigidBodyMode,
    canonical_entity_pair, point_acceleration, submerged_fraction,
};
use nara_scene::{
    EntityOrderKey, SpatialRoots, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
    components::{MeshCollider3d, MeshColliderMode},
};

#[cfg(not(feature = "rapier"))]
use crate::stateless::StaticAabb3d;
use crate::{
    CharacterConfig3d, CharacterMovement3d, CharacterPush, Collider3d, ColliderGeometry3d,
    ColliderMass3d, ColliderSpec, CollisionGroups3d, CompoundColliderGeometry3d, ContactEvent3d,
    ContactForceEvent3d, ExternalImpulse3d, ExternalImpulseAtPoint3d, ImpactEvent3d, Joint3d,
    JointKind3d, JointMotor3d, LockedAxes3d, MassProperties3d, PhysicsArea3d, PhysicsAreaEvent3d,
    PhysicsError3d, PhysicsMaterial, PhysicsPose3d, PhysicsQueryFilter3d, PointProjection3d,
    PreparedShape3d, RayHit3d, RigidBody3d, ShapeHit3d, Sleeping3d, StepForce3d, Teleport3d,
    Velocity3d,
    collider::collider_from_mesh_pose,
    dynamics::ConsumedImpulses,
    events::PhysicsMessages3d,
    joint::JointInputs,
    nonnegative_finite, normalize_rotation, positive_finite,
    simulation::{
        AreaInputs, BodyFilter, BodyInput, BodyOutput, DirtyBodies, HierarchyPosition,
        PreviousPhysicsPose3d, RebaseInputs, SpatialAncestors, composed_pose, registration_order,
    },
    stateless::{
        CollisionError, StaticCollider3d, StaticColliderId, StaticQueryFilter, StaticRayHit,
        StaticShape3d, StaticShapeContact, StaticShapeContacts,
    },
    unit_vector,
    vehicle::{Support, VehicleBodySnapshot, VehicleInputs, VehiclePhysicsBackend, VehicleStep},
};

use nara_physics::{GROUND_DOT, GROUND_PREDICTION, baryx_equivalent_damping};

const MIN_BARYX_HALF_EXTENT: f32 = 0.0025;
const DEFAULT_BARYX_SUBSTEPS: u32 = 4;

fn thin_box_trimesh(he: Vec3) -> Result<Shape3d, PhysicsError3d> {
    let (x, y, z) = (he.x, he.y, he.z);
    let vertices = vec![
        BxVec3::new(-x, -y, -z),
        BxVec3::new(x, -y, -z),
        BxVec3::new(x, y, -z),
        BxVec3::new(-x, y, -z),
        BxVec3::new(-x, -y, z),
        BxVec3::new(x, -y, z),
        BxVec3::new(x, y, z),
        BxVec3::new(-x, y, z),
    ];
    let indices = vec![
        [0, 3, 2],
        [0, 2, 1],
        [4, 5, 6],
        [4, 6, 7],
        [0, 1, 5],
        [0, 5, 4],
        [3, 7, 6],
        [3, 6, 2],
        [0, 4, 7],
        [0, 7, 3],
        [1, 2, 6],
        [1, 6, 5],
    ];
    let mesh =
        TriMesh3d::try_new(vertices, indices).map_err(|_| PhysicsError3d::InvalidCollider)?;
    Ok(Shape3d::TriMesh(Arc::new(mesh)))
}

#[inline]
pub(crate) fn to_bx_vec3(v: Vec3) -> BxVec3 {
    BxVec3::new(v.x, v.y, v.z)
}

#[inline]
pub(crate) fn from_bx_vec3(v: BxVec3) -> Vec3 {
    Vec3::new(v.x, v.y, v.z)
}

#[inline]
pub(crate) fn to_bx_quat(q: Quat) -> BxQuat {
    let n = normalize_rotation(q);
    BxQuat::from_xyzw(n.x, n.y, n.z, n.w)
}

#[inline]
pub(crate) fn from_bx_quat(q: BxQuat) -> Quat {
    Quat::from_xyzw(q.x, q.y, q.z, q.w)
}

#[inline]
pub(crate) fn to_bx_tf3(pose: PhysicsPose3d) -> Result<Transform3, PhysicsError3d> {
    if !pose.translation.is_finite() || !pose.rotation.is_finite() {
        return Err(PhysicsError3d::InvalidPose);
    }
    Ok(Transform3 {
        p: to_bx_vec3(pose.translation),
        q: to_bx_quat(pose.rotation),
    })
}

#[inline]
pub(crate) fn to_bx_pose3(pose: PhysicsPose3d) -> Result<BodyPose3d, PhysicsError3d> {
    let tf = to_bx_tf3(pose)?;
    Ok(BodyPose3d::new(tf.p, tf.q))
}

#[inline]
pub(crate) fn from_bx_pose3(pose: BodyPose3d) -> PhysicsPose3d {
    PhysicsPose3d::new(from_bx_vec3(pose.p), from_bx_quat(pose.q))
}

#[inline]
pub(crate) fn from_bx_tf3(tf: Transform3) -> PhysicsPose3d {
    PhysicsPose3d::new(from_bx_vec3(tf.p), from_bx_quat(tf.q))
}

#[inline]
pub(crate) fn compose_tf3(parent: Transform3, local: Transform3) -> Transform3 {
    Transform3 {
        p: parent.p + parent.q.rotate(local.p),
        q: (parent.q * local.q).normalize(),
    }
}

#[inline]
fn inverse_tf3(tf: Transform3) -> Transform3 {
    let q_inv = tf.q.conjugate();
    Transform3 {
        p: q_inv.rotate(-tf.p),
        q: q_inv,
    }
}

#[inline]
fn sym_mat3_finite(i: SymMat3) -> bool {
    i.xx.is_finite()
        && i.yy.is_finite()
        && i.zz.is_finite()
        && i.xy.is_finite()
        && i.xz.is_finite()
        && i.yz.is_finite()
}

/// Scale-aware positive-definite & invertible inertia check matching Baryx's solver requirements
/// without introducing a dimensionful floor that distorts small bodies.
fn valid_inertia(inertia: SymMat3) -> bool {
    if !sym_mat3_finite(inertia) || !inertia.is_positive_definite_f64() {
        return false;
    }
    let inv = inertia.inverse_or_zero();
    sym_mat3_finite(inv) && inv.xx > 0.0 && inv.yy > 0.0 && inv.zz > 0.0
}

fn invert_spd_sym_mat3_scale_aware(i: SymMat3) -> Option<Mat3> {
    if !sym_mat3_finite(i) || !i.is_positive_definite_f64() {
        return None;
    }
    let scale = f64::from(i.xx.abs().max(i.yy.abs()).max(i.zz.abs()));
    if !(scale.is_finite() && scale > 0.0) {
        return None;
    }
    let inv_s = 1.0 / scale;
    let a = f64::from(i.xx) * inv_s;
    let b = f64::from(i.xy) * inv_s;
    let c = f64::from(i.xz) * inv_s;
    let d = f64::from(i.yy) * inv_s;
    let e = f64::from(i.yz) * inv_s;
    let f = f64::from(i.zz) * inv_s;
    let c00 = d * f - e * e;
    let c01 = -(b * f - c * e);
    let c02 = b * e - c * d;
    let c11 = a * f - c * c;
    let c12 = -(a * e - b * c);
    let c22 = a * d - b * b;
    let det = a * c00 + b * c01 + c * c02;
    if !(det.is_finite() && det > 1.0e-12) {
        return None;
    }
    let k = inv_s / det;
    let out = Mat3::from_cols(
        Vec3::new((c00 * k) as f32, (c01 * k) as f32, (c02 * k) as f32),
        Vec3::new((c01 * k) as f32, (c11 * k) as f32, (c12 * k) as f32),
        Vec3::new((c02 * k) as f32, (c12 * k) as f32, (c22 * k) as f32),
    );
    out.is_finite().then_some(out)
}

#[inline]
fn to_bx_filter(groups: CollisionGroups3d) -> CollisionFilter {
    CollisionFilter::new(groups.memberships.0, groups.filters.0)
}

#[inline]
fn to_bx_locked_axes(locks: LockedAxes3d) -> BxLockedAxes3d {
    let mut bits = 0u8;
    if locks.lock_translation_x {
        bits |= BxLockedAxes3d::LOCK_LIN_X.0;
    }
    if locks.lock_translation_y {
        bits |= BxLockedAxes3d::LOCK_LIN_Y.0;
    }
    if locks.lock_translation_z {
        bits |= BxLockedAxes3d::LOCK_LIN_Z.0;
    }
    if locks.lock_rotation_x {
        bits |= BxLockedAxes3d::LOCK_ANG_X.0;
    }
    if locks.lock_rotation_y {
        bits |= BxLockedAxes3d::LOCK_ANG_Y.0;
    }
    if locks.lock_rotation_z {
        bits |= BxLockedAxes3d::LOCK_ANG_Z.0;
    }
    BxLockedAxes3d(bits)
}

fn positive_vector(value: Vec3) -> bool {
    value.is_finite() && value.min_element() > 0.0
}

/// Validated `baryx-3d` representation of a single [`Collider3d`].
#[derive(Clone, Debug)]
pub(crate) struct BaryxShape3d {
    pub(crate) shape: Shape3d,
    /// Local offset relative to the authored collider frame (nonzero for centered `HeightField3d`).
    pub(crate) local_offset: Transform3,
}

impl BaryxShape3d {
    pub(crate) fn from_collider(collider: &Collider3d) -> Result<Self, PhysicsError3d> {
        Self::from_collider_inner(collider, false)
    }

    pub(crate) fn from_collider_for_static(collider: &Collider3d) -> Result<Self, PhysicsError3d> {
        Self::from_collider_inner(collider, true)
    }

    pub(crate) fn from_mesh_bounds_collider(collider: &Collider3d) -> Result<Self, PhysicsError3d> {
        Self::from_collider_inner(collider, true)
    }

    fn from_collider_inner(
        collider: &Collider3d,
        allow_thin_box_trimesh: bool,
    ) -> Result<Self, PhysicsError3d> {
        let (shape, local_offset) = match collider {
            Collider3d::Cuboid { half_extents } => {
                if !positive_vector(*half_extents) {
                    return Err(PhysicsError3d::InvalidCollider);
                }
                if allow_thin_box_trimesh && half_extents.min_element() < MIN_BARYX_HALF_EXTENT {
                    (thin_box_trimesh(*half_extents)?, Transform3::IDENTITY)
                } else {
                    let b = Box3d::try_new(to_bx_vec3(*half_extents))
                        .map_err(|_| PhysicsError3d::InvalidCollider)?;
                    (Shape3d::Box(b), Transform3::IDENTITY)
                }
            }
            Collider3d::Sphere { radius } => {
                if !positive_finite(*radius) {
                    return Err(PhysicsError3d::InvalidCollider);
                }
                let s = Sphere3d::try_new(*radius).map_err(|_| PhysicsError3d::InvalidCollider)?;
                (Shape3d::Sphere(s), Transform3::IDENTITY)
            }
            Collider3d::CapsuleY {
                half_height,
                radius,
            } => {
                if !positive_finite(*half_height) || !positive_finite(*radius) {
                    return Err(PhysicsError3d::InvalidCollider);
                }
                let c = Capsule3d::try_vertical(*half_height, *radius)
                    .map_err(|_| PhysicsError3d::InvalidCollider)?;
                (Shape3d::Capsule(c), Transform3::IDENTITY)
            }
            Collider3d::CylinderY {
                half_height,
                radius,
            } => {
                if !positive_finite(*half_height) || !positive_finite(*radius) {
                    return Err(PhysicsError3d::InvalidCollider);
                }
                let c = Cylinder3d::try_new(*half_height, *radius)
                    .map_err(|_| PhysicsError3d::InvalidCollider)?;
                (Shape3d::Cylinder(c), Transform3::IDENTITY)
            }
            Collider3d::ConvexHull { points } => {
                if points.len() < 4 || !points.iter().all(|p| p.is_finite()) {
                    return Err(PhysicsError3d::InvalidCollider);
                }
                let bx_pts: Vec<BxVec3> = points.iter().copied().map(to_bx_vec3).collect();
                let hull = ConvexHull3d::try_from_points(&bx_pts, 0.0)
                    .map_err(|_| PhysicsError3d::InvalidCollider)?;
                (Shape3d::ConvexHull(Arc::new(hull)), Transform3::IDENTITY)
            }
            Collider3d::TriMesh { vertices, indices } => {
                if indices.is_empty()
                    || u32::try_from(indices.len()).is_err()
                    || vertices.iter().any(|v| !v.is_finite())
                {
                    return Err(PhysicsError3d::InvalidCollider);
                }
                for &[a, b, c] in indices.iter() {
                    let [Some(va), Some(vb), Some(vc)] =
                        [a, b, c].map(|i| vertices.get(i as usize).copied())
                    else {
                        return Err(PhysicsError3d::InvalidCollider);
                    };
                    if !positive_finite((vb - va).cross(vc - va).length_squared()) {
                        return Err(PhysicsError3d::InvalidCollider);
                    }
                }
                let bx_verts: Vec<BxVec3> = vertices.iter().copied().map(to_bx_vec3).collect();
                let mesh = TriMesh3d::try_new(bx_verts, indices.to_vec())
                    .map_err(|_| PhysicsError3d::InvalidCollider)?;
                (Shape3d::TriMesh(Arc::new(mesh)), Transform3::IDENTITY)
            }
            Collider3d::Heightfield {
                rows,
                columns,
                heights,
                scale,
            } => {
                if *rows < 2
                    || *columns < 2
                    || rows.checked_mul(*columns) != Some(heights.len())
                    || u32::try_from(heights.len()).is_err()
                    || !positive_vector(*scale)
                    || heights.iter().any(|h| !(h * scale.y).is_finite())
                {
                    return Err(PhysicsError3d::InvalidCollider);
                }
                let triangles = ((rows - 1) * (columns - 1)).checked_mul(2);
                if triangles.is_none_or(|count| u32::try_from(count).is_err()) {
                    return Err(PhysicsError3d::InvalidCollider);
                }
                // Baryx HeightField3d uses per-cell spacing and (0, 0) corner origin.
                // Nara Heightfield uses full X/Z spans centered at local (0, 0).
                let cell_scale = BxVec3::new(
                    scale.x / (*columns - 1) as f32,
                    scale.y,
                    scale.z / (*rows - 1) as f32,
                );
                let field = HeightField3d::try_new(
                    *rows as u32,
                    *columns as u32,
                    cell_scale,
                    heights.to_vec(),
                    None,
                    None,
                )
                .map_err(|_| PhysicsError3d::InvalidCollider)?
                .with_back_face_mode(BackFaceMode::CollideWithBackFaces);
                let local_offset = Transform3 {
                    p: BxVec3::new(-0.5 * scale.x, 0.0, -0.5 * scale.z),
                    q: BxQuat::IDENTITY,
                };
                (Shape3d::HeightField(Arc::new(field)), local_offset)
            }
        };
        let built = Self {
            shape,
            local_offset,
        };
        built.validate_pose(Transform3::IDENTITY)?;
        if !matches!(built.shape, Shape3d::TriMesh(_) | Shape3d::HeightField(_)) {
            let mp = built.shape.mass_properties(1.0);
            if !positive_finite(mp.mass)
                || !(1.0 / mp.mass).is_finite()
                || !mp.center.is_finite()
                || !valid_inertia(mp.inertia)
            {
                return Err(PhysicsError3d::InvalidCollider);
            }
        }
        Ok(built)
    }

    pub(crate) fn compute_aabb(&self, tf: Transform3) -> Aabb3 {
        self.shape.world_aabb(compose_tf3(tf, self.local_offset))
    }

    pub(crate) fn validate_pose(&self, tf: Transform3) -> Result<(), PhysicsError3d> {
        let bounds = self.compute_aabb(tf);
        let extents = bounds.max - bounds.min;
        let center = (bounds.min + bounds.max) * 0.5;
        if bounds.min.is_finite()
            && bounds.max.is_finite()
            && center.is_finite()
            && nara_physics::has_finite_squared_length([extents.x, extents.y, extents.z])
            && extents.x.max(extents.y).max(extents.z) > 0.0
        {
            Ok(())
        } else {
            Err(PhysicsError3d::InvalidCollider)
        }
    }

    pub(crate) fn unit_mass_properties(&self, local_pose: Transform3) -> (f32, Vec3, SymMat3) {
        let mp = self.shape.mass_properties(1.0);
        if mp.mass <= 0.0 || !mp.mass.is_finite() {
            return (0.0, Vec3::ZERO, SymMat3::default());
        }
        let tf = compose_tf3(local_pose, self.local_offset);
        let com = from_bx_vec3(tf.p + tf.q.rotate(mp.center));
        let inertia = rotate_sym_mat3(mp.inertia, tf.q);
        (mp.mass, com, inertia)
    }
}

/// Validated `baryx-3d` representation of a [`crate::CompoundCollider3d`].
#[derive(Clone, Debug)]
pub(crate) struct BaryxCompound3d {
    pub(crate) parts: Vec<(Transform3, Shape3d)>,
}

impl BaryxCompound3d {
    pub(crate) fn from_parts(
        parts: &[(PhysicsPose3d, Collider3d)],
    ) -> Result<Self, PhysicsError3d> {
        if parts.is_empty() || u32::try_from(parts.len()).is_err() {
            return Err(PhysicsError3d::InvalidCollider);
        }
        let mut expanded = Vec::with_capacity(parts.len());
        for (pose, part) in parts {
            if part.is_concave() {
                return Err(PhysicsError3d::InvalidCollider);
            }
            let tf = to_bx_tf3(*pose)?;
            let shape = BaryxShape3d::from_collider(part)?;
            shape.validate_pose(tf)?;
            expanded.push((compose_tf3(tf, shape.local_offset), shape.shape));
        }
        let built = Self { parts: expanded };
        let (mass, com, inertia) = built.unit_mass_properties(Transform3::IDENTITY);
        if !positive_finite(mass)
            || !(1.0 / mass).is_finite()
            || !com.is_finite()
            || !valid_inertia(inertia)
        {
            return Err(PhysicsError3d::InvalidCollider);
        }
        Ok(built)
    }

    pub(crate) fn compute_aabb(&self, world: Transform3) -> Aabb3 {
        let mut min = BxVec3::new(f32::INFINITY, f32::INFINITY, f32::INFINITY);
        let mut max = BxVec3::new(f32::NEG_INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
        for (local, shape) in &self.parts {
            let b = shape.world_aabb(compose_tf3(world, *local));
            min = BxVec3::new(min.x.min(b.min.x), min.y.min(b.min.y), min.z.min(b.min.z));
            max = BxVec3::new(max.x.max(b.max.x), max.y.max(b.max.y), max.z.max(b.max.z));
        }
        Aabb3::new(min, max)
    }

    pub(crate) fn unit_mass_properties(&self, local_offset: Transform3) -> (f32, Vec3, SymMat3) {
        let mut total_mass = 0.0f64;
        let mut weighted_com = Vec3::ZERO.as_dvec3();
        let mut part_props = Vec::with_capacity(self.parts.len());
        for (local, shape) in &self.parts {
            let mp = shape.mass_properties(1.0);
            let m = f64::from(mp.mass);
            if m > 0.0 && m.is_finite() {
                let tf = compose_tf3(local_offset, *local);
                let c = from_bx_vec3(tf.p + tf.q.rotate(mp.center)).as_dvec3();
                let rot_i = rotate_sym_mat3(mp.inertia, tf.q);
                total_mass += m;
                weighted_com += c * m;
                part_props.push((m, c, rot_i));
            }
        }
        if total_mass <= 0.0 {
            return (0.0, Vec3::ZERO, SymMat3::default());
        }
        let com = weighted_com / total_mass;
        let mut xx = 0.0f64;
        let mut yy = 0.0f64;
        let mut zz = 0.0f64;
        let mut xy = 0.0f64;
        let mut xz = 0.0f64;
        let mut yz = 0.0f64;
        for (m, c, rot_i) in part_props {
            let d = c - com;
            let d2 = d.length_squared();
            xx += f64::from(rot_i.xx) + m * (d2 - d.x * d.x);
            yy += f64::from(rot_i.yy) + m * (d2 - d.y * d.y);
            zz += f64::from(rot_i.zz) + m * (d2 - d.z * d.z);
            xy += f64::from(rot_i.xy) - m * d.x * d.y;
            xz += f64::from(rot_i.xz) - m * d.x * d.z;
            yz += f64::from(rot_i.yz) - m * d.y * d.z;
        }
        let inertia = SymMat3 {
            xx: xx as f32,
            yy: yy as f32,
            zz: zz as f32,
            xy: xy as f32,
            xz: xz as f32,
            yz: yz as f32,
        };
        (total_mass as f32, com.as_vec3(), inertia)
    }
}

fn rotate_sym_mat3(inertia: SymMat3, q: BxQuat) -> SymMat3 {
    let dq = from_bx_quat(q).as_dquat();
    let r0 = dq * Vec3::X.as_dvec3();
    let r1 = dq * Vec3::Y.as_dvec3();
    let r2 = dq * Vec3::Z.as_dvec3();
    let r = [[r0.x, r1.x, r2.x], [r0.y, r1.y, r2.y], [r0.z, r1.z, r2.z]];
    let m = [
        [
            f64::from(inertia.xx),
            f64::from(inertia.xy),
            f64::from(inertia.xz),
        ],
        [
            f64::from(inertia.xy),
            f64::from(inertia.yy),
            f64::from(inertia.yz),
        ],
        [
            f64::from(inertia.xz),
            f64::from(inertia.yz),
            f64::from(inertia.zz),
        ],
    ];
    let mut rm = [[0.0f64; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            rm[i][j] = r[i][0] * m[0][j] + r[i][1] * m[1][j] + r[i][2] * m[2][j];
        }
    }
    let mut out = [[0.0f64; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            out[i][j] = rm[i][0] * r[j][0] + rm[i][1] * r[j][1] + rm[i][2] * r[j][2];
        }
    }
    SymMat3 {
        xx: out[0][0] as f32,
        yy: out[1][1] as f32,
        zz: out[2][2] as f32,
        xy: (0.5 * (out[0][1] + out[1][0])) as f32,
        xz: (0.5 * (out[0][2] + out[2][0])) as f32,
        yz: (0.5 * (out[1][2] + out[2][1])) as f32,
    }
}

fn scale_sym_mat3(inertia: SymMat3, scale: f32) -> SymMat3 {
    let s = f64::from(scale);
    SymMat3 {
        xx: (f64::from(inertia.xx) * s) as f32,
        yy: (f64::from(inertia.yy) * s) as f32,
        zz: (f64::from(inertia.zz) * s) as f32,
        xy: (f64::from(inertia.xy) * s) as f32,
        xz: (f64::from(inertia.xz) * s) as f32,
        yz: (f64::from(inertia.yz) * s) as f32,
    }
}

/// Validated `baryx-character` 3D controller descriptor.
#[derive(Clone, Debug)]
pub(crate) struct BaryxCharacter3d {
    pub(crate) shape: BaryxShape3d,
    pub(crate) config: CharacterConfig3d,
    pub(crate) up: Vec3,
    pub(crate) push_mass: Option<f32>,
}

impl BaryxCharacter3d {
    pub(crate) fn new(
        collider: &Collider3d,
        config: CharacterConfig3d,
        up: Vec3,
    ) -> Result<Self, PhysicsError3d> {
        let shape = BaryxShape3d::from_collider(collider)?;
        let push_mass = config.push_dynamic_bodies.then(|| {
            config
                .character_mass
                .unwrap_or_else(|| shape.shape.mass_properties(1.0).mass.max(1.0e-3))
        });
        Ok(Self {
            shape,
            config,
            up,
            push_mass,
        })
    }
}

#[derive(Clone)]
struct BaryxPendingPush {
    target_entity: Entity,
    local_point: Vec3,
    direction: Vec3,
    velocity: Vec3,
    push: CharacterPush,
}

#[derive(Clone)]
pub(crate) struct BaryxBodyCollider {
    spec: ColliderSpec,
    shapes: Vec<ShapeId>,
    sensor: bool,
    groups: CollisionGroups3d,
    material: PhysicsMaterial,
    mesh_residual: Option<Mat3>,
    mesh_source: Option<MeshCollider3d>,
    base_offset: Transform3,
    offset: Transform3,
    mass: Option<MassProperties3d>,
}

#[derive(Clone)]
pub(crate) struct BaryxBodyEntry {
    pub(crate) body_id: BodyId,
    pub(crate) motion: RigidBodyMode,
    pub(crate) collider: Option<BaryxBodyCollider>,
    pub(crate) pose: PreviousPhysicsPose3d,
    pub(crate) order: EntityOrderKey,
    pub(crate) parented_position: Option<HierarchyPosition>,
    pub(crate) transform_written: Option<Tick>,
    pub(crate) velocity_written: Option<Tick>,
    pub(crate) sleeping_written: Option<Tick>,
    pub(crate) last_velocity: Option<Velocity3d>,
    pub(crate) sleeping: Option<Sleeping3d>,
    pub(crate) was_awake: bool,
    pub(crate) locked_axes: LockedAxes3d,
    pub(crate) ccd: bool,
    pub(crate) damping: (f32, f32),
    pub(crate) applied_damping: (f32, f32),
    pub(crate) gravity_scale: f32,
    pub(crate) applied_gravity_scale: f32,
    pub(crate) user_force: Vec3,
    pub(crate) user_torque: Vec3,
    step_force: StepForce3d,
    pub(crate) cached_mass: f32,
    pub(crate) cached_local_com: Vec3,
    pub(crate) cached_local_inertia: SymMat3,
    pub(crate) mass_version: u64,
    pub(crate) pending_kinematic_target: Option<PhysicsPose3d>,
    pub(crate) kinematic_vel: (Vec3, Vec3),
    pub(crate) vehicle_quiet_time: f32,
}

#[derive(Clone)]
struct BaryxJointEntry {
    joint_id: JointId,
    order: EntityOrderKey,
    spec: Joint3d,
    motor: Option<JointMotor3d>,
    endpoint_bodies: (BodyId, BodyId),
    endpoint_mass_versions: (u64, u64),
}

#[derive(Clone, Default)]
struct BaryxAreaState {
    overlaps: AreaOverlaps,
    errors: BTreeMap<Entity, PhysicsError3d>,
}

/// Snapshot captured for [`crate::PhysicsCheckpoint3d`] when running on Baryx 3D.
pub(crate) struct BaryxCheckpoint3d {
    binary_state: Vec<u8>,
    limits: BinaryLimits,
    expected_digest: [u8; 32],
    gravity: Vec3,
    per_contact_friction: bool,
    last_step_dt: f32,
    posture_residuals: EntityHashMap<[f64; 3]>,
    pending_pushes: Vec<BaryxPendingPush>,
    areas: BaryxAreaState,
    bodies: EntityHashMap<BaryxBodyEntry>,
    body_entities: HashMap<BodyId, Entity>,
    shape_entities: HashMap<ShapeId, Entity>,
    zero_mask_entities: EntityHashSet,
    retired_order: EntityHashMap<EntityOrderKey>,
    active_contacts: nara_physics::ContactLifecycle<Vec3>,
    active_shape_pairs: HashMap<(Entity, Entity, bool), BTreeSet<(ShapeId, ShapeId)>>,
    pending_rebase_contacts: Vec<(ContactPair<Vec3>, bool)>,
    vehicle_supports: EntityHashMap<Support>,
    visual_bodies: Vec<Entity>,
    moving_bodies: Vec<Entity>,
    errors: EntityHashMap<PhysicsError3d>,
    joints: EntityHashMap<BaryxJointEntry>,
    joint_errors: EntityHashMap<PhysicsError3d>,
    initialized: bool,
    velocity_kinematics: EntityHashSet,
    writeback: Vec<Entity>,
    written: Vec<Entity>,
}

// Invalid ECS input retires the body. A rejected native edit preserves the committed body.
enum BodySyncError {
    Invalid(PhysicsError3d),
    RolledBack(PhysicsError3d),
}
impl From<PhysicsError3d> for BodySyncError {
    fn from(error: PhysicsError3d) -> Self {
        Self::Invalid(error)
    }
}

fn edit_body<T>(
    world: &mut World3d,
    scratch: &mut baryx_3d::World3dCoreCheckpoint,
    transactional: bool,
    edit: impl FnOnce(&mut World3d) -> Result<T, PhysicsError3d>,
) -> Result<T, BodySyncError> {
    if !transactional {
        return edit(world).map_err(BodySyncError::Invalid);
    }
    let mut reason = PhysicsError3d::InvalidCollider;
    world
        .try_core_transaction(scratch, |world| {
            edit(world).map_err(|err| {
                reason = err;
                baryx_3d::PhysicsError::InvalidHandle
            })
        })
        .map_err(|_| BodySyncError::RolledBack(reason))
}

// Standalone integrations retain their best-effort edit policy. Networked
// ticks keep the first error and roll back before consuming ECS commands.
macro_rules! checked_native {
    ($this:ident,$operation:expr) => {{
        let result = $operation;
        #[cfg(feature = "reelback")]
        if let Err(error) = result
            && $this.storage.host().is_some()
        {
            $this
                .failure
                .get_or_insert(PhysicsError3d::NetworkNative(error));
        }
        #[cfg(not(feature = "reelback"))]
        let _ = result;
    }};
}
#[cfg(feature = "reelback")]
pub mod network;
#[allow(clippy::large_enum_variant)]
pub(crate) enum BaryxStorage {
    Standalone(World3d),
    #[cfg(feature = "reelback")]
    Networked(Box<network::NaraBaryxHost3d>),
}
impl BaryxStorage {
    pub(crate) fn world(&self) -> &World3d {
        match self {
            Self::Standalone(w) => w,
            #[cfg(feature = "reelback")]
            Self::Networked(h) => h.world(),
        }
    }
    fn world_mut(&mut self) -> &mut World3d {
        match self {
            Self::Standalone(w) => w,
            #[cfg(feature = "reelback")]
            Self::Networked(h) => h.world_mut(),
        }
    }
}

pub(crate) struct BaryxWorld3d {
    pub(crate) storage: BaryxStorage,
    #[cfg(feature = "reelback")]
    network: network::Bindings,
    #[cfg(feature = "reelback")]
    failure: Option<PhysicsError3d>,
    edit_scratch: baryx_3d::World3dCoreCheckpoint,
    #[cfg(test)]
    fail_attach_at: Option<usize>,
    gravity: Vec3,
    per_contact_friction: bool,
    last_step_dt: f32,
    pub(crate) posture_residuals: EntityHashMap<[f64; 3]>,
    pending_pushes: Vec<BaryxPendingPush>,
    areas: BaryxAreaState,
    pub(crate) bodies: EntityHashMap<BaryxBodyEntry>,
    body_entities: HashMap<BodyId, Entity>,
    shape_entities: HashMap<ShapeId, Entity>,
    zero_mask_entities: EntityHashSet,
    retired_order: EntityHashMap<EntityOrderKey>,
    active_contacts: nara_physics::ContactLifecycle<Vec3>,
    active_shape_pairs: HashMap<(Entity, Entity, bool), BTreeSet<(ShapeId, ShapeId)>>,
    pending_rebase_contacts: Vec<(ContactPair<Vec3>, bool)>,
    pub(crate) vehicle_supports: EntityHashMap<Support>,
    step_area_forces: EntityHashMap<Vec3>,
    vehicle_wrenched_this_step: EntityHashSet,
    vehicle_woken_this_step: EntityHashSet,
    pub(crate) visual_bodies: Vec<Entity>,
    pub(crate) moving_bodies: Vec<Entity>,
    pub(crate) errors: EntityHashMap<PhysicsError3d>,
    joints: EntityHashMap<BaryxJointEntry>,
    joint_errors: EntityHashMap<PhysicsError3d>,
    pub(crate) initialized: bool,
    pub(crate) reconcile_ecs: bool,
    velocity_kinematics: EntityHashSet,
    writeback: Vec<Entity>,
    pub(crate) written: Vec<Entity>,
    #[cfg(test)]
    pub(crate) bodies_synced_last_tick: usize,
    #[cfg(test)]
    pub(crate) bodies_written_back_last_tick: usize,
    #[cfg(test)]
    pub(crate) body_rows_scanned_last_tick: usize,
}

impl Default for BaryxWorld3d {
    fn default() -> Self {
        let mut world = World3d::new();
        let _ = world.sync_queries();
        Self {
            storage: BaryxStorage::Standalone(world),
            #[cfg(feature = "reelback")]
            network: Default::default(),
            #[cfg(feature = "reelback")]
            failure: None,
            edit_scratch: Default::default(),
            #[cfg(test)]
            fail_attach_at: None,
            gravity: Vec3::new(0.0, -9.81, 0.0),
            per_contact_friction: false,
            last_step_dt: 0.0,
            posture_residuals: EntityHashMap::default(),
            pending_pushes: Vec::new(),
            areas: BaryxAreaState::default(),
            bodies: EntityHashMap::default(),
            body_entities: HashMap::new(),
            shape_entities: HashMap::new(),
            zero_mask_entities: EntityHashSet::default(),
            retired_order: EntityHashMap::default(),
            active_contacts: nara_physics::ContactLifecycle::default(),
            active_shape_pairs: HashMap::new(),
            pending_rebase_contacts: Vec::new(),
            vehicle_supports: EntityHashMap::default(),
            step_area_forces: EntityHashMap::default(),
            vehicle_wrenched_this_step: EntityHashSet::default(),
            vehicle_woken_this_step: EntityHashSet::default(),
            visual_bodies: Vec::new(),
            moving_bodies: Vec::new(),
            errors: EntityHashMap::default(),
            joints: EntityHashMap::default(),
            joint_errors: EntityHashMap::default(),
            initialized: false,
            reconcile_ecs: false,
            velocity_kinematics: EntityHashSet::default(),
            writeback: Vec::new(),
            written: Vec::new(),
            #[cfg(test)]
            bodies_synced_last_tick: 0,
            #[cfg(test)]
            bodies_written_back_last_tick: 0,
            #[cfg(test)]
            body_rows_scanned_last_tick: 0,
        }
    }
}

impl BaryxWorld3d {
    pub(crate) fn enable_per_contact_friction(&mut self) {
        self.per_contact_friction = true;
    }

    pub(crate) fn state_digest(&self) -> Result<[u8; 32], PhysicsError3d> {
        self.storage
            .world()
            .state_digest(DigestMode::ExactInternal)
            .map_err(|_| PhysicsError3d::InvalidPose)
    }

    pub(crate) fn encode_binary_state(&self) -> Result<Vec<u8>, PhysicsError3d> {
        let mut bytes = Vec::new();
        self.storage
            .world()
            .encode_binary_state(&mut bytes)
            .map_err(|_| PhysicsError3d::InvalidPose)?;
        Ok(bytes)
    }

    pub(crate) fn gravity(&self) -> Vec3 {
        self.gravity
    }

    pub(crate) fn set_gravity(&mut self, gravity: Vec3) -> Result<(), PhysicsError3d> {
        if !gravity.is_finite() {
            return Err(PhysicsError3d::InvalidGravity);
        }
        if self.gravity != gravity {
            self.gravity = gravity;
            self.storage
                .world_mut()
                .set_gravity(to_bx_vec3(gravity))
                .map_err(|_| PhysicsError3d::InvalidGravity)?;
            for entry in self.bodies.values_mut() {
                if entry.motion == RigidBodyMode::Dynamic {
                    entry.vehicle_quiet_time = 0.0;
                    checked_native!(
                        self,
                        self.storage
                            .world_mut()
                            .set_body_sleeping(entry.body_id, false)
                    );
                }
            }
        }
        Ok(())
    }

    pub(crate) fn body_error(&self, entity: Entity) -> Option<PhysicsError3d> {
        self.errors
            .get(&entity)
            .or_else(|| self.areas.errors.get(&entity))
            .copied()
    }

    pub(crate) fn joint_error(&self, entity: Entity) -> Option<PhysicsError3d> {
        self.joint_errors.get(&entity).copied()
    }

    pub(crate) fn contains_joint(&self, entity: Entity) -> bool {
        self.joints.contains_key(&entity)
    }

    pub(crate) fn body_pose(&self, entity: Entity) -> Option<PhysicsPose3d> {
        let entry = self.bodies.get(&entity)?;
        let pose = self.storage.world().body_transform(entry.body_id)?;
        Some(from_bx_pose3(pose))
    }

    pub(crate) fn entity_order(&self, entity: Entity) -> EntityOrderKey {
        self.bodies
            .get(&entity)
            .map(|entry| entry.order)
            .or_else(|| self.retired_order.get(&entity).copied())
            .unwrap_or(EntityOrderKey::Runtime(entity))
    }

    fn collider_world_pose(
        &self,
        entry: &BaryxBodyEntry,
        col: &BaryxBodyCollider,
    ) -> PhysicsPose3d {
        let body_tf = self
            .storage
            .world()
            .body_transform(entry.body_id)
            .map(|p| Transform3 { p: p.p, q: p.q })
            .unwrap_or(Transform3::IDENTITY);
        let local = compose_tf3(col.offset, col.base_offset);
        from_bx_tf3(compose_tf3(body_tf, local))
    }

    pub(crate) fn colliders(&self) -> Vec<ColliderGeometry3d<'_>> {
        self.bodies
            .iter()
            .filter_map(|(&entity, entry)| {
                let col = entry.collider.as_ref()?;
                let ColliderSpec::Primitive(spec) = &col.spec else {
                    return None;
                };
                let body = match entry.motion {
                    RigidBodyMode::Static => RigidBody3d::Static,
                    RigidBodyMode::Dynamic => RigidBody3d::Dynamic,
                    RigidBodyMode::KinematicPosition => RigidBody3d::KinematicPosition,
                    RigidBodyMode::KinematicVelocity => RigidBody3d::KinematicVelocity,
                };
                Some(ColliderGeometry3d {
                    entity,
                    part_index: 0,
                    body,
                    shape: spec,
                    pose: self.collider_world_pose(entry, col),
                    sensor: col.sensor,
                })
            })
            .collect()
    }

    pub(crate) fn static_geometry(&self) -> Vec<ColliderGeometry3d<'_>> {
        let mut colliders: Vec<_> = self
            .bodies
            .iter()
            .filter_map(|(&entity, entry)| {
                let col = entry.collider.as_ref()?;
                (entry.motion == RigidBodyMode::Static && !col.sensor)
                    .then(|| (entity, &col.spec, self.collider_world_pose(entry, col)))
            })
            .collect();
        colliders.sort_unstable_by_key(|&(entity, _, _)| entity);
        colliders
            .into_iter()
            .flat_map(|(entity, spec, pose)| {
                let (primitive, parts) = match spec {
                    ColliderSpec::Primitive(shape) => (Some(shape), &[][..]),
                    ColliderSpec::Compound(compound) => (None, compound.parts()),
                };
                primitive
                    .into_iter()
                    .map(move |shape| ColliderGeometry3d {
                        entity,
                        part_index: 0,
                        body: RigidBody3d::Static,
                        shape,
                        pose,
                        sensor: false,
                    })
                    .chain(
                        parts
                            .iter()
                            .enumerate()
                            .map(move |(part_index, (local, shape))| ColliderGeometry3d {
                                entity,
                                part_index,
                                body: RigidBody3d::Static,
                                shape,
                                pose: PhysicsPose3d::new(
                                    pose.translation + pose.rotation * local.translation,
                                    pose.rotation * normalize_rotation(local.rotation),
                                ),
                                sensor: false,
                            }),
                    )
            })
            .collect()
    }

    pub(crate) fn compound_colliders(&self) -> Vec<CompoundColliderGeometry3d<'_>> {
        self.bodies
            .iter()
            .filter_map(|(&entity, entry)| {
                let col = entry.collider.as_ref()?;
                let ColliderSpec::Compound(spec) = &col.spec else {
                    return None;
                };
                Some(CompoundColliderGeometry3d {
                    entity,
                    pose: self.collider_world_pose(entry, col),
                    sensor: col.sensor,
                    parts: spec.parts(),
                })
            })
            .collect()
    }

    pub(crate) fn record_character_target(
        &mut self,
        entity: Entity,
        base: PhysicsPose3d,
        target: PhysicsPose3d,
    ) {
        if let Some(entry) = self.bodies.get_mut(&entity)
            && base == entry.pose.current
        {
            entry.pose.character_target = Some(target);
        }
    }

    pub(crate) fn committed_bodies(&self) -> Vec<PhysicsBodySample<PhysicsPose3d, Velocity3d>> {
        let mut samples: Vec<_> = self
            .bodies
            .iter()
            .filter_map(|(&entity, entry)| {
                let pose = from_bx_pose3(self.storage.world().body_transform(entry.body_id)?);
                let velocity = if entry.motion == RigidBodyMode::KinematicPosition {
                    Velocity3d {
                        linear: entry.kinematic_vel.0,
                        angular: entry.kinematic_vel.1,
                    }
                } else {
                    let (lin, ang) = self
                        .storage
                        .world()
                        .body_velocity(entry.body_id)
                        .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
                    Velocity3d {
                        linear: from_bx_vec3(lin),
                        angular: from_bx_vec3(ang),
                    }
                };
                let awake = self
                    .storage
                    .world()
                    .is_body_awake(entry.body_id)
                    .unwrap_or(false);
                Some(PhysicsBodySample {
                    entity,
                    pose,
                    velocity,
                    sleeping: entry.motion == RigidBodyMode::Dynamic && !awake,
                })
            })
            .collect();
        samples.sort_unstable_by_key(|sample| self.entity_order(sample.entity));
        samples
    }

    pub(crate) fn committed_contacts(&self) -> Vec<ContactPair<Vec3>> {
        let mut contacts: Vec<_> = self.active_contacts.values().copied().collect();
        contacts.sort_unstable_by_key(|pair| {
            (
                self.entity_order(pair.a),
                self.entity_order(pair.b),
                pair.is_sensor,
            )
        });
        contacts
    }

    pub(crate) fn committed_collider_spec(
        &self,
        e: Entity,
    ) -> Option<(&ColliderSpec, Option<MassProperties3d>)> {
        self.bodies
            .get(&e)?
            .collider
            .as_ref()
            .map(|c| (&c.spec, c.mass))
    }

    pub(crate) fn committed_joint(&self, e: Entity) -> Option<(Joint3d, Option<JointMotor3d>)> {
        self.joints.get(&e).map(|entry| (entry.spec, entry.motor))
    }

    pub(crate) fn try_capture_checkpoint(&self) -> Result<BaryxCheckpoint3d, PhysicsError3d> {
        #[cfg(feature = "reelback")]
        if self.storage.host().is_some() {
            return Err(PhysicsError3d::CheckpointFailed);
        }
        let binary_state = self
            .encode_binary_state()
            .map_err(|_| PhysicsError3d::CheckpointFailed)?;
        let expected_digest = self
            .state_digest()
            .map_err(|_| PhysicsError3d::CheckpointFailed)?;
        Ok(BaryxCheckpoint3d {
            limits: self.checkpoint_binary_limits(&binary_state)?,
            binary_state,
            expected_digest,
            gravity: self.gravity,
            per_contact_friction: self.per_contact_friction,
            last_step_dt: self.last_step_dt,
            posture_residuals: self.posture_residuals.clone(),
            pending_pushes: self.pending_pushes.clone(),
            areas: self.areas.clone(),
            bodies: self.bodies.clone(),
            body_entities: self.body_entities.clone(),
            shape_entities: self.shape_entities.clone(),
            zero_mask_entities: self.zero_mask_entities.clone(),
            retired_order: self.retired_order.clone(),
            active_contacts: self.active_contacts.clone(),
            active_shape_pairs: self.active_shape_pairs.clone(),
            pending_rebase_contacts: self.pending_rebase_contacts.clone(),
            vehicle_supports: self.vehicle_supports.clone(),
            visual_bodies: self.visual_bodies.clone(),
            moving_bodies: self.moving_bodies.clone(),
            errors: self.errors.clone(),
            joints: self.joints.clone(),
            joint_errors: self.joint_errors.clone(),
            initialized: self.initialized,
            velocity_kinematics: self.velocity_kinematics.clone(),
            writeback: self.writeback.clone(),
            written: self.written.clone(),
        })
    }

    fn checkpoint_binary_limits(&self, bytes: &[u8]) -> Result<BinaryLimits, PhysicsError3d> {
        // Preserve the full legal terrain envelope for a single 4096 x 4096 cell field.
        self.mounted_limits(
            bytes,
            BinaryLimits {
                max_vertices: 4097 * 4097,
                max_triangles: 4096 * 4096 * 2,
                ..Default::default()
            },
        )
    }

    fn mounted_limits(
        &self,
        bytes: &[u8],
        mut limits: BinaryLimits,
    ) -> Result<BinaryLimits, PhysicsError3d> {
        // Capture trusted ceilings alongside the snapshot. Restoring never derives a budget
        // from a potentially damaged frame. The generation pools include retired slots.
        let [bodies, shapes, joints, _] = stat_reader(bytes)
            .and_then(|(mut r, _)| stat_pools(&mut r))
            .ok_or(PhysicsError3d::CheckpointFailed)?;
        limits.max_total_bytes = limits.max_total_bytes.max(bytes.len());
        limits.max_bodies = limits.max_bodies.max(bodies);
        limits.max_shapes = limits.max_shapes.max(shapes);
        limits.max_joints = limits.max_joints.max(joints);
        // Native conversion can turn a thin static box into a mesh. Count mounted parts
        // even when the shape table can deduplicate some of their backing storage.
        let mut vertices = 0usize;
        let mut triangles = 0usize;
        self.storage.world().visit_shapes(|_, _, desc| {
            let (v, t) = match &desc.shape {
                Shape3d::TriMesh(mesh) => (mesh.vertices().len(), mesh.indices().len()),
                Shape3d::HeightField(field) => (
                    field.samples().len(),
                    (field.rows() as usize - 1)
                        .saturating_mul(field.cols() as usize - 1)
                        .saturating_mul(2),
                ),
                Shape3d::ConvexHull(hull) => {
                    let v = hull.vertices().len();
                    // A triangulated convex polyhedron has 2V - 4 triangles.
                    (v, v.saturating_mul(2).saturating_sub(4))
                }
                _ => (0, 0),
            };
            vertices = vertices.saturating_add(v);
            triangles = triangles.saturating_add(t);
        });
        limits.max_vertices = limits.max_vertices.max(vertices);
        limits.max_triangles = limits.max_triangles.max(triangles);
        Ok(limits)
    }

    pub(crate) fn try_restore_checkpoint(
        &mut self,
        cp: &BaryxCheckpoint3d,
    ) -> Result<(), PhysicsError3d> {
        #[cfg(feature = "reelback")]
        if self.storage.host().is_some() {
            return Err(PhysicsError3d::CheckpointFailed);
        }
        let limits = cp.limits;

        // Decode and verify into a fresh temporary world before mutating `self`.
        let mut staged = World3d::new();
        staged
            .decode_binary_state_with_limits(&cp.binary_state, limits)
            .map_err(|_| PhysicsError3d::CheckpointFailed)?;
        staged
            .sync_queries()
            .map_err(|_| PhysicsError3d::CheckpointFailed)?;
        let restored_digest = staged
            .state_digest(DigestMode::ExactInternal)
            .map_err(|_| PhysicsError3d::CheckpointFailed)?;
        if restored_digest != cp.expected_digest {
            return Err(PhysicsError3d::CheckpointFailed);
        }
        for entry in cp.bodies.values() {
            if staged.body_transform(entry.body_id).is_none() {
                return Err(PhysicsError3d::CheckpointFailed);
            }
        }
        for &sid in cp.shape_entities.keys() {
            if staged.shape(sid).is_none() {
                return Err(PhysicsError3d::CheckpointFailed);
            }
        }
        for entry in cp.joints.values() {
            if staged.joint_desc(entry.joint_id).is_none() {
                return Err(PhysicsError3d::CheckpointFailed);
            }
        }

        // All checks passed: commit atomically.
        *self.storage.world_mut() = staged;
        self.gravity = cp.gravity;
        self.per_contact_friction = cp.per_contact_friction;
        self.last_step_dt = cp.last_step_dt;
        self.posture_residuals = cp.posture_residuals.clone();
        self.pending_pushes = cp.pending_pushes.clone();
        self.areas = cp.areas.clone();
        self.bodies = cp.bodies.clone();
        self.body_entities = cp.body_entities.clone();
        self.shape_entities = cp.shape_entities.clone();
        self.zero_mask_entities = cp.zero_mask_entities.clone();
        self.retired_order = cp.retired_order.clone();
        self.active_contacts = cp.active_contacts.clone();
        self.active_shape_pairs = cp.active_shape_pairs.clone();
        self.pending_rebase_contacts = cp.pending_rebase_contacts.clone();
        self.vehicle_supports = cp.vehicle_supports.clone();
        self.step_area_forces.clear();
        self.vehicle_wrenched_this_step.clear();
        self.vehicle_woken_this_step.clear();
        self.visual_bodies = cp.visual_bodies.clone();
        self.moving_bodies = cp.moving_bodies.clone();
        self.errors = cp.errors.clone();
        self.joints = cp.joints.clone();
        self.joint_errors = cp.joint_errors.clone();
        self.initialized = cp.initialized;
        self.reconcile_ecs = true;
        self.velocity_kinematics = cp.velocity_kinematics.clone();
        self.writeback = cp.writeback.clone();
        self.written = cp.written.clone();
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn corrupt_checkpoint_for_test(cp: &mut BaryxCheckpoint3d) {
        cp.binary_state.truncate(cp.binary_state.len() / 2);
    }

    fn shape_part_index(&self, entity: Entity, sid: ShapeId) -> u32 {
        self.bodies
            .get(&entity)
            .and_then(|entry| entry.collider.as_ref())
            .and_then(|col| col.shapes.iter().position(|&id| id == sid))
            .unwrap_or(usize::MAX) as u32
    }

    fn sort_pending_rebase_contacts(&mut self) {
        let bodies = &self.bodies;
        let retired = &self.retired_order;
        let order = |e: Entity| {
            bodies
                .get(&e)
                .map(|b| b.order)
                .or_else(|| retired.get(&e).copied())
                .unwrap_or(EntityOrderKey::Runtime(e))
        };
        // Stable sort preserves per-(a, b, is_sensor) chronological enter/exit sequence.
        self.pending_rebase_contacts
            .sort_by_key(|(pair, _)| (order(pair.a), order(pair.b), pair.is_sensor));
    }

    pub(crate) fn encode_solver_state(&self, entities: &[Entity], out: &mut FixedBytes<'_>) {
        let native_caches = match self.extract_native_solver_caches() {
            Ok(caches) => caches,
            Err(e) => {
                out.fail(e);
                return;
            }
        };
        self.encode_components(entities, out, Some(native_caches));
    }
    fn encode_components(
        &self,
        entities: &[Entity],
        out: &mut FixedBytes<'_>,
        caches: Option<NativeSolverCaches>,
    ) {
        let include_native = caches.is_some();
        let native_caches = caches.unwrap_or_default();

        out.floats(self.gravity.to_array());
        out.flag(self.per_contact_friction);
        out.flag(self.initialized);
        out.f32(self.last_step_dt);

        let canon_f32 = |v: f32| {
            if v == 0.0 {
                0.0_f32.to_bits()
            } else {
                v.to_bits()
            }
        };
        let canon_vec3 = |v: Vec3| [canon_f32(v.x), canon_f32(v.y), canon_f32(v.z)];

        let mut pushes: Vec<_> = self
            .pending_pushes
            .iter()
            .filter_map(|push| {
                let ord = out.order(push.target_entity);
                (ord != u64::MAX).then_some((
                    (
                        ord,
                        canon_vec3(push.local_point),
                        canon_vec3(push.direction),
                        canon_vec3(push.velocity),
                        push.push.push_dynamic_bodies,
                        canon_f32(push.push.character_mass),
                        push.push.max_push_mass.map(canon_f32),
                        canon_f32(push.push.push_impulse_scale),
                    ),
                    push,
                ))
            })
            .collect();
        pushes.sort_unstable_by_key(|(key, _)| *key);
        out.len_prefix(pushes.len());
        for (_, push) in pushes {
            out.entity(push.target_entity);
            out.floats(push.local_point.to_array());
            out.floats(push.direction.to_array());
            out.floats(push.velocity.to_array());
            push.push.encode_settings(out);
        }

        let mut rebase_events: Vec<_> = self
            .pending_rebase_contacts
            .iter()
            .filter(|(p, _)| out.order(p.a) != u64::MAX && out.order(p.b) != u64::MAX)
            .collect();
        rebase_events.sort_by_key(|(p, _)| (out.order(p.a), out.order(p.b), p.is_sensor));
        out.len_prefix(rebase_events.len());
        for (p, started) in rebase_events {
            out.entity(p.a);
            out.entity(p.b);
            out.flag(*started);
            out.flag(p.is_sensor);
            out.floats(p.point.to_array());
            out.floats(p.normal.to_array());
            out.f32(p.penetration);
        }

        // Canonical active compound/primitive shape-pair contact sets (zero native handle IDs).
        type ShapePartKey = (u64, u32);
        let mut active_pairs: Vec<(ShapePartKey, ShapePartKey, bool)> = Vec::new();
        for (&(_, _, is_sensor), shape_pairs) in &self.active_shape_pairs {
            for &(sa, sb) in shape_pairs {
                let (Some(&ea), Some(&eb)) =
                    (self.shape_entities.get(&sa), self.shape_entities.get(&sb))
                else {
                    continue;
                };
                let (oa, ob) = (out.order(ea), out.order(eb));
                let ka = (oa, self.shape_part_index(ea, sa));
                let kb = (ob, self.shape_part_index(eb, sb));
                let (first, second) = if ka <= kb { (ka, kb) } else { (kb, ka) };
                active_pairs.push((first, second, is_sensor));
            }
        }
        active_pairs.sort_unstable();
        active_pairs.dedup();
        out.len_prefix(active_pairs.len());
        for ((oa, pa), (ob, pb), is_sensor) in active_pairs {
            out.u64(oa);
            out.u64(u64::from(pa));
            out.u64(ob);
            out.u64(u64::from(pb));
            out.flag(is_sensor);
        }

        if include_native {
            for e in entities {
                out.option(self.vehicle_supports.get(e), |o, s| s.encode(o));
            }
        }

        let mut area_pairs: Vec<_> = self.areas.overlaps.pairs().collect();
        area_pairs.sort_unstable_by_key(|&(a, b)| (out.order(a), out.order(b)));
        out.len_prefix(area_pairs.len());
        for (a, b) in area_pairs {
            out.entity(a);
            out.entity(b);
        }

        for &e in entities {
            out.option(self.joints.get(&e), |out, j| {
                out.entity(j.spec.first);
                out.entity(j.spec.second);
                if !include_native {
                    return;
                }
                let Some(cache) = native_caches.joint_caches.get(&j.joint_id) else {
                    out.fail(nara_app::FixedDigestError::Encoding(
                        "missing Baryx 3D joint".into(),
                    ));
                    return;
                };
                out.option(Some(cache), |o, cache| {
                    o.floats(cache.linear);
                    o.floats(cache.angular);
                    o.floats(cache.rows);
                    o.f32(cache.phase);
                    o.f32(cache.last_h);
                });
            });
            let body = self.bodies.get(&e);
            #[cfg(feature = "reelback")]
            let body = body.or_else(|| self.network.parked.get(&e));
            out.option(body, |out, entry| {
                out.tag(entry.motion as u8);
                out.tag(to_bx_locked_axes(entry.locked_axes).0);
                out.flag(entry.ccd);
                let awake = self
                    .storage
                    .world()
                    .is_body_awake(entry.body_id)
                    .unwrap_or(false);
                out.flag(awake);
                out.flag(entry.was_awake);
                let sleep_timer = if !include_native {
                    0.0
                } else if let Some(&timer) = native_caches.body_sleep.get(&entry.body_id) {
                    timer
                } else {
                    out.fail(nara_app::FixedDigestError::Encoding(
                        "missing Baryx 3D body".into(),
                    ));
                    return;
                };
                out.floats([
                    entry.gravity_scale,
                    entry.applied_gravity_scale,
                    entry.damping.0,
                    entry.damping.1,
                    entry.applied_damping.0,
                    entry.applied_damping.1,
                    entry.cached_mass,
                    sleep_timer,
                    entry.vehicle_quiet_time,
                ]);
                out.floats(
                    native_caches
                        .sleep_drift
                        .get(&entry.body_id)
                        .copied()
                        .unwrap_or_default(),
                );
                out.floats(entry.cached_local_com.to_array());
                out.floats([
                    entry.cached_local_inertia.xx,
                    entry.cached_local_inertia.yy,
                    entry.cached_local_inertia.zz,
                    entry.cached_local_inertia.xy,
                    entry.cached_local_inertia.xz,
                    entry.cached_local_inertia.yz,
                ]);
                out.floats(entry.user_force.to_array());
                out.floats(entry.user_torque.to_array());
                let pose = self
                    .storage
                    .world()
                    .body_transform(entry.body_id)
                    .map(from_bx_pose3)
                    .unwrap_or(PhysicsPose3d::IDENTITY);
                out.floats(pose.translation.to_array());
                out.quat(pose.rotation.to_array());
                let (lin, ang) = self
                    .storage
                    .world()
                    .body_velocity(entry.body_id)
                    .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
                out.floats(from_bx_vec3(lin).to_array());
                out.floats(from_bx_vec3(ang).to_array());
                out.floats(entry.kinematic_vel.0.to_array());
                out.floats(entry.kinematic_vel.1.to_array());
                out.option(entry.pending_kinematic_target, |o, t| {
                    o.floats(t.translation.to_array());
                    o.quat(t.rotation.to_array());
                });
                out.floats(entry.pose.previous.translation.to_array());
                out.quat(entry.pose.previous.rotation.to_array());
                out.floats(entry.pose.current.translation.to_array());
                out.quat(entry.pose.current.rotation.to_array());
                out.option(entry.pose.character_target, |o, t| {
                    o.floats(t.translation.to_array());
                    o.quat(t.rotation.to_array());
                });
                out.flag(entry.pose.snap);
                out.u64(entry.pose.tick);
                out.option(entry.parented_position.as_ref(), |o, p| {
                    o.option(p.translation_root, |o, root| o.entity(root));
                    o.flag(p.root_has_exact_override);
                    for x in p.translation {
                        o.f64(x);
                    }
                });
                out.option(entry.last_velocity, |o, v| {
                    o.floats(v.linear.to_array());
                    o.floats(v.angular.to_array());
                });
                out.option(entry.sleeping, |o, s| {
                    o.flag(s.sleeping);
                    o.flag(s.can_sleep);
                });
                out.option(self.posture_residuals.get(&e), |o, residual| {
                    for &axis in residual {
                        o.f64(axis);
                    }
                });
                out.option(entry.collider.as_ref(), |o, col| {
                    o.flag(col.sensor);
                    o.floats([col.material.friction, col.material.restitution]);
                    o.u64(u64::from(col.groups.memberships.0));
                    o.u64(u64::from(col.groups.filters.0));
                    let col_offset = from_bx_tf3(col.offset);
                    o.floats(col_offset.translation.to_array());
                    o.quat(col_offset.rotation.to_array());
                    let base = from_bx_tf3(col.base_offset);
                    o.floats(base.translation.to_array());
                    o.quat(base.rotation.to_array());
                    o.option(col.mesh_residual, |o, m| o.floats(m.to_cols_array()));
                });
            });
        }

        // Canonical native contact warm-start caches (both awake and sleeping), ordered by
        // durable entity ordinal + compound part index (zero native slot/generation IDs).
        {
            type CanonWarm = (
                [u32; 3],
                [u32; 3],
                [u32; 3],
                u32,
                u32,
                u32,
                Vec<([f32; 3], [f32; 3], u32, f32)>,
                [f32; 3],
                [f32; 3],
                [f32; 3],
                f32,
                f32,
            );
            type CanonContactEntry = ((ShapePartKey, ShapePartKey), bool, bool, Vec<CanonWarm>);
            let mut canonical_contacts: Vec<CanonContactEntry> = Vec::new();
            for pair in native_caches.contact_warms {
                let (Some(&ea), Some(&eb)) = (
                    self.shape_entities.get(&pair.shapes[0]),
                    self.shape_entities.get(&pair.shapes[1]),
                ) else {
                    continue;
                };
                let (oa, ob) = (out.order(ea), out.order(eb));
                let ka = (oa, self.shape_part_index(ea, pair.shapes[0]));
                let kb = (ob, self.shape_part_index(eb, pair.shapes[1]));
                let flip = ka > kb;
                let key = if flip { (kb, ka) } else { (ka, kb) };
                let mut warms: Vec<CanonWarm> = pair
                    .warms
                    .into_iter()
                    .map(|mut w| {
                        if flip {
                            w.normal = [-w.normal[0], -w.normal[1], -w.normal[2]];
                            w.slide = [-w.slide[0], -w.slide[1], -w.slide[2]];
                            w.roll = [-w.roll[0], -w.roll[1], -w.roll[2]];
                            for i in 0..w.count.min(4) {
                                w.anchors[i].swap(0, 1);
                                let fid = w.ids[i];
                                if ((fid >> 16) & 0xff) == 2 {
                                    let a = ((fid >> 8) & 0xff) ^ 0x80;
                                    let b = (fid & 0xff) ^ 0x80;
                                    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                                    w.ids[i] = (2 << 16) | (lo << 8) | hi;
                                } else {
                                    w.ids[i] = fid ^ (1 << 31);
                                }
                            }
                        }
                        let mut pts: Vec<([f32; 3], [f32; 3], u32, f32)> = (0..w.count.min(4))
                            .map(|i| (w.anchors[i][0], w.anchors[i][1], w.ids[i], w.lambda[i]))
                            .collect();
                        pts.sort_unstable_by_key(|p| {
                            (
                                p.2,
                                p.0.map(|v| (v + 0.0).to_bits()),
                                p.1.map(|v| (v + 0.0).to_bits()),
                                (p.3 + 0.0).to_bits(),
                            )
                        });
                        let n_key = w.normal.map(|v| (v + 0.0).to_bits());
                        let s_key = w.slide.map(|v| (v + 0.0).to_bits());
                        let r_key = w.roll.map(|v| (v + 0.0).to_bits());
                        (
                            n_key,
                            s_key,
                            r_key,
                            (w.spin + 0.0).to_bits(),
                            (w.last_h + 0.0).to_bits(),
                            w.count as u32,
                            pts,
                            w.normal,
                            w.slide,
                            w.roll,
                            w.spin,
                            w.last_h,
                        )
                    })
                    .collect();
                warms.sort_unstable_by_key(|a| (a.0, a.1, a.2, a.3, a.4, a.5));
                canonical_contacts.push((key, pair.touching, pair.is_sensor, warms));
            }
            canonical_contacts.sort_unstable_by_key(|a| (a.0, a.1, a.2));
            out.len_prefix(canonical_contacts.len());
            for (((oa, pa), (ob, pb)), touching, is_sensor, warms) in canonical_contacts {
                out.u64(oa);
                out.u64(u64::from(pa));
                out.u64(ob);
                out.u64(u64::from(pb));
                out.flag(touching);
                out.flag(is_sensor);
                out.len_prefix(warms.len());
                for (_, _, _, _, _, _, pts, normal, slide, roll, spin, last_h) in warms {
                    out.floats(normal);
                    out.floats(slide);
                    out.floats(roll);
                    out.floats([spin, last_h]);
                    out.len_prefix(pts.len());
                    for (la, lb, fid, lambda) in pts {
                        out.floats(la);
                        out.floats(lb);
                        out.u64(u64::from(fid));
                        out.f32(lambda);
                    }
                }
            }
        }
    }

    pub(crate) fn contact_manifolds(
        &self,
        first: Entity,
        second: Entity,
    ) -> Vec<ContactManifold<Vec3>> {
        let (a, b) = if self.entity_order(first) <= self.entity_order(second) {
            (first, second)
        } else {
            (second, first)
        };
        let mut result = Vec::new();
        self.storage.world().visit_contact_manifolds(|sa, sb, m| {
            let (Some(&ea), Some(&eb)) =
                (self.shape_entities.get(&sa), self.shape_entities.get(&sb))
            else {
                return;
            };
            if self.is_sensor_entity(ea) || self.is_sensor_entity(eb) {
                return;
            }
            let forward = ea == a && eb == b;
            let reverse = ea == b && eb == a;
            if !forward && !reverse {
                return;
            }
            let (Some(entry_a), Some(entry_b)) = (self.bodies.get(&ea), self.bodies.get(&eb))
            else {
                return;
            };
            let (Some(col_a), Some(col_b)) = (entry_a.collider.as_ref(), entry_b.collider.as_ref())
            else {
                return;
            };
            let (Some(pose_a), Some(pose_b), Some(desc_a), Some(desc_b)) = (
                self.storage.world().body_transform(entry_a.body_id),
                self.storage.world().body_transform(entry_b.body_id),
                self.storage.world().shape(sa),
                self.storage.world().shape(sb),
            ) else {
                return;
            };
            let body_tf_a = Transform3 {
                p: pose_a.p,
                q: pose_a.q,
            };
            let body_tf_b = Transform3 {
                p: pose_b.p,
                q: pose_b.q,
            };
            let shape_world_a = compose_tf3(body_tf_a, desc_a.local_transform);
            let shape_world_b = compose_tf3(body_tf_b, desc_b.local_transform);
            let col_local_a = compose_tf3(col_a.offset, col_a.base_offset);
            let col_local_b = compose_tf3(col_b.offset, col_b.base_offset);
            let part_tf_a = compose_tf3(inverse_tf3(col_local_a), desc_a.local_transform);
            let part_tf_b = compose_tf3(inverse_tf3(col_local_b), desc_b.local_transform);

            let raw_normal = from_bx_vec3(m.normal);
            let out_normal = if reverse { -raw_normal } else { raw_normal };
            let points = m
                .points()
                .iter()
                .map(|p| {
                    let world_a =
                        from_bx_vec3(shape_world_a.p + shape_world_a.q.rotate(p.local_anchor_a));
                    let world_b =
                        from_bx_vec3(shape_world_b.p + shape_world_b.q.rotate(p.local_anchor_b));
                    let local_a = from_bx_vec3(part_tf_a.p + part_tf_a.q.rotate(p.local_anchor_a));
                    let local_b = from_bx_vec3(part_tf_b.p + part_tf_b.q.rotate(p.local_anchor_b));
                    let mut cp = ContactPoint {
                        local_a,
                        local_b,
                        world_a,
                        world_b,
                        distance: (world_b - world_a).dot(raw_normal),
                    };
                    if reverse {
                        std::mem::swap(&mut cp.local_a, &mut cp.local_b);
                        std::mem::swap(&mut cp.world_a, &mut cp.world_b);
                    }
                    cp
                })
                .collect();
            result.push(ContactManifold {
                a,
                b,
                normal: out_normal,
                points,
            });
        });
        result
    }

    pub(crate) fn contacts_with(&self, entity: Entity) -> Vec<ContactPair<Vec3>> {
        let mut contacts: Vec<_> = self
            .active_contacts
            .values()
            .copied()
            .filter(|pair| pair.a == entity || pair.b == entity)
            .collect();
        contacts.sort_unstable_by_key(|pair| {
            (
                self.entity_order(pair.a),
                self.entity_order(pair.b),
                pair.is_sensor,
            )
        });
        contacts
    }

    fn is_sensor_entity(&self, entity: Entity) -> bool {
        self.bodies
            .get(&entity)
            .and_then(|b| b.collider.as_ref())
            .is_some_and(|c| c.sensor)
    }

    fn extract_native_solver_caches(
        &self,
    ) -> Result<NativeSolverCaches, nara_app::FixedDigestError> {
        let bytes = self
            .encode_binary_state()
            .map_err(|e| nara_app::FixedDigestError::Encoding(Box::new(e)))?;
        solver_caches(&bytes)
    }

    fn filter_includes_zero_mask(&self, entity: Entity, filter: PhysicsQueryFilter3d) -> bool {
        if filter.exclude == Some(entity) || filter.exclude_entities.contains(&Some(entity)) {
            return false;
        }
        let Some(entry) = self.bodies.get(&entity) else {
            return false;
        };
        let Some(col) = entry.collider.as_ref() else {
            return false;
        };
        filter.include_sensors || !col.sensor
    }

    fn query_filter<'a>(
        &self,
        filter: PhysicsQueryFilter3d,
        excluded: &'a mut [BodyId; 4],
    ) -> QueryFilter3d<'a> {
        let mut count = 0;
        for entity in filter.exclude_entities.into_iter().flatten() {
            if let Some(body) = self.bodies.get(&entity) {
                excluded[count] = body.body_id;
                count += 1;
            }
        }
        QueryFilter3d {
            collision: filter.groups.map_or(CollisionFilter::ALL, to_bx_filter),
            sensor_mode: if filter.include_sensors {
                SensorMode::Include
            } else {
                SensorMode::Exclude
            },
            exclude_body: filter
                .exclude
                .and_then(|e| self.bodies.get(&e).map(|b| b.body_id)),
            ..QueryFilter3d::ALL
        }
        .exclude_bodies(&excluded[..count])
    }

    fn compare_hits(
        &self,
        a_distance: f32,
        a: Entity,
        b_distance: f32,
        b: Entity,
    ) -> std::cmp::Ordering {
        (a_distance + 0.0)
            .total_cmp(&(b_distance + 0.0))
            .then_with(|| self.entity_order(a).cmp(&self.entity_order(b)))
    }

    fn validate_ray_3d(
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
    ) -> Result<(Ray3d, Vec3), PhysicsError3d> {
        let Some(dir) = unit_vector(direction) else {
            return Err(PhysicsError3d::InvalidRay);
        };
        if !origin.is_finite()
            || !nonnegative_finite(max_distance)
            || !(origin + dir * max_distance).is_finite()
        {
            return Err(PhysicsError3d::InvalidRay);
        }
        Ok((
            Ray3d {
                origin: to_bx_vec3(origin),
                dir: to_bx_vec3(dir),
                max_t: max_distance,
            },
            dir,
        ))
    }

    fn raycast_zero_mask_entity(&self, entity: Entity, ray: Ray3d) -> Option<RayHit3d> {
        let entry = self.bodies.get(&entity)?;
        let col = entry.collider.as_ref()?;
        let body_pose = self.storage.world().body_transform(entry.body_id)?;
        let body_tf = Transform3 {
            p: body_pose.p,
            q: body_pose.q,
        };
        let mut best: Option<RayHit3d> = None;
        for &sid in &col.shapes {
            let Some(desc) = self.storage.world().shape(sid) else {
                continue;
            };
            let world_tf = compose_tf3(body_tf, desc.local_transform);
            let candidate = if point_in_shape_3d(&desc.shape, world_tf, ray.origin) {
                RayHit3d {
                    entity,
                    distance: 0.0,
                    point: from_bx_vec3(ray.origin),
                    normal: Vec3::ZERO,
                }
            } else if let Some(hit) = raycast_shape_3d(&desc.shape, world_tf, ray, SimdMode::Auto)
                && hit.t >= 0.0
                && hit.t <= ray.max_t
            {
                RayHit3d {
                    entity,
                    distance: hit.t,
                    point: from_bx_vec3(hit.point),
                    normal: from_bx_vec3(hit.normal),
                }
            } else {
                continue;
            };
            if best.is_none_or(|prior| candidate.distance < prior.distance) {
                best = Some(candidate);
            }
        }
        best
    }

    pub(crate) fn intersects_ray_with_predicate(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<bool, PhysicsError3d> {
        Ok(self
            .cast_ray_with_predicate(origin, direction, max_distance, filter, include)?
            .is_some())
    }

    pub(crate) fn cast_ray_with_predicate(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<Option<RayHit3d>, PhysicsError3d> {
        let (ray, _dir) = Self::validate_ray_3d(origin, direction, max_distance)?;
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let mut best: Option<RayHit3d> = None;
        self.storage
            .world()
            .cast_ray_with_control(ray, qf, |hit| {
                let Some(&entity) = self.body_entities.get(&hit.body_id) else {
                    return CastControl3d::Continue;
                };
                if !include(entity) {
                    return CastControl3d::Continue;
                }
                let dist = (hit.t as f32).max(0.0);
                if dist > max_distance {
                    return CastControl3d::Continue;
                }
                let candidate = RayHit3d {
                    entity,
                    distance: dist,
                    point: from_bx_vec3(hit.point),
                    normal: if hit.started_inside {
                        Vec3::ZERO
                    } else {
                        from_bx_vec3(hit.normal)
                    },
                };
                let better = best.is_none_or(|prior| {
                    self.compare_hits(
                        candidate.distance,
                        candidate.entity,
                        prior.distance,
                        prior.entity,
                    )
                    .is_lt()
                });
                if better {
                    best = Some(candidate);
                }
                CastControl3d::Continue
            })
            .map_err(|_| PhysicsError3d::QueryUnavailable)?;
        if filter.groups.is_none() && !self.zero_mask_entities.is_empty() {
            for &entity in &self.zero_mask_entities {
                if !self.filter_includes_zero_mask(entity, filter) || !include(entity) {
                    continue;
                }
                if let Some(candidate) = self.raycast_zero_mask_entity(entity, ray)
                    && best.is_none_or(|prior| {
                        self.compare_hits(
                            candidate.distance,
                            candidate.entity,
                            prior.distance,
                            prior.entity,
                        )
                        .is_lt()
                    })
                {
                    best = Some(candidate);
                }
            }
        }
        Ok(best)
    }

    pub(crate) fn cast_ray_all(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Vec<RayHit3d>, PhysicsError3d> {
        let (ray, _dir) = Self::validate_ray_3d(origin, direction, max_distance)?;
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let mut per_entity: EntityHashMap<RayHit3d> = EntityHashMap::default();
        self.storage
            .world()
            .cast_ray_with_control(ray, qf, |hit| {
                let Some(&entity) = self.body_entities.get(&hit.body_id) else {
                    return CastControl3d::Continue;
                };
                let dist = (hit.t as f32).max(0.0);
                if dist > max_distance {
                    return CastControl3d::Continue;
                }
                let candidate = RayHit3d {
                    entity,
                    distance: dist,
                    point: from_bx_vec3(hit.point),
                    normal: if hit.started_inside {
                        Vec3::ZERO
                    } else {
                        from_bx_vec3(hit.normal)
                    },
                };
                per_entity
                    .entry(entity)
                    .and_modify(|prior| {
                        if candidate.distance < prior.distance {
                            *prior = candidate;
                        }
                    })
                    .or_insert(candidate);
                CastControl3d::Continue
            })
            .map_err(|_| PhysicsError3d::QueryUnavailable)?;
        if filter.groups.is_none() && !self.zero_mask_entities.is_empty() {
            for &entity in &self.zero_mask_entities {
                if !self.filter_includes_zero_mask(entity, filter) {
                    continue;
                }
                if let Some(candidate) = self.raycast_zero_mask_entity(entity, ray) {
                    per_entity
                        .entry(entity)
                        .and_modify(|prior| {
                            if candidate.distance < prior.distance {
                                *prior = candidate;
                            }
                        })
                        .or_insert(candidate);
                }
            }
        }
        let mut hits: Vec<RayHit3d> = per_entity.values().copied().collect();
        hits.sort_unstable_by(|a, b| self.compare_hits(a.distance, a.entity, b.distance, b.entity));
        Ok(hits)
    }

    pub(crate) fn project_point(
        &self,
        point: Vec3,
        solid: bool,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Option<PointProjection3d>, PhysicsError3d> {
        if !point.is_finite() {
            return Err(PhysicsError3d::InvalidQueryPoint);
        }
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let bx_pt = to_bx_vec3(point);
        let mut best: Option<PointProjection3d> = None;
        if let Some(first) = self
            .storage
            .world()
            .project_point(bx_pt, f32::MAX, qf)
            .map_err(|_| PhysicsError3d::InvalidQueryPoint)?
        {
            let search_r = if solid && first.inside {
                1.0e-3
            } else {
                first.distance + 1.0e-3
            };
            let pad = BxVec3::splat(search_r);
            let bounds = Aabb3::new(bx_pt - pad, bx_pt + pad);
            let mut candidates = Vec::new();
            self.storage
                .world()
                .query_aabb(bounds, qf, &mut candidates)
                .map_err(|_| PhysicsError3d::QueryUnavailable)?;
            if !candidates.contains(&first.shape) {
                candidates.push(first.shape);
            }
            for sid in candidates {
                let Some(&entity) = self.shape_entities.get(&sid) else {
                    continue;
                };
                let Some(entry) = self.bodies.get(&entity) else {
                    continue;
                };
                let (Some(desc), Some(body_pose)) = (
                    self.storage.world().shape(sid),
                    self.storage.world().body_transform(entry.body_id),
                ) else {
                    continue;
                };
                let body_tf = Transform3 {
                    p: body_pose.p,
                    q: body_pose.q,
                };
                let world_tf = compose_tf3(body_tf, desc.local_transform);
                let h = project_point_bounded_3d(
                    &desc.shape,
                    world_tf,
                    bx_pt,
                    search_r,
                    SimdMode::Auto,
                );
                if !h.distance.is_finite() {
                    continue;
                }
                let (projected, distance) = if solid && h.inside {
                    (point, 0.0)
                } else {
                    let p = from_bx_vec3(h.point);
                    (p, point.distance(p))
                };
                let cand = PointProjection3d {
                    entity,
                    point: projected,
                    distance,
                    is_inside: h.inside,
                };
                best = Some(match best {
                    Some(prev)
                        if !self
                            .compare_hits(prev.distance, prev.entity, cand.distance, cand.entity)
                            .is_gt() =>
                    {
                        prev
                    }
                    _ => cand,
                });
            }
        }
        if filter.groups.is_none() && !self.zero_mask_entities.is_empty() {
            for &entity in &self.zero_mask_entities {
                if !self.filter_includes_zero_mask(entity, filter) {
                    continue;
                }
                let Some(entry) = self.bodies.get(&entity) else {
                    continue;
                };
                let Some(col) = entry.collider.as_ref() else {
                    continue;
                };
                let Some(body_pose) = self.storage.world().body_transform(entry.body_id) else {
                    continue;
                };
                let body_tf = Transform3 {
                    p: body_pose.p,
                    q: body_pose.q,
                };
                for &sid in &col.shapes {
                    let Some(desc) = self.storage.world().shape(sid) else {
                        continue;
                    };
                    let world_tf = compose_tf3(body_tf, desc.local_transform);
                    let search_r = best.map_or(f32::MAX, |b| b.distance + 1.0e-3);
                    let h = project_point_bounded_3d(
                        &desc.shape,
                        world_tf,
                        bx_pt,
                        search_r,
                        SimdMode::Auto,
                    );
                    if !h.distance.is_finite() {
                        continue;
                    }
                    let (projected, distance) = if solid && h.inside {
                        (point, 0.0)
                    } else {
                        let p = from_bx_vec3(h.point);
                        (p, point.distance(p))
                    };
                    let cand = PointProjection3d {
                        entity,
                        point: projected,
                        distance,
                        is_inside: h.inside,
                    };
                    best = Some(match best {
                        Some(prev)
                            if !self
                                .compare_hits(
                                    prev.distance,
                                    prev.entity,
                                    cand.distance,
                                    cand.entity,
                                )
                                .is_gt() =>
                        {
                            prev
                        }
                        _ => cand,
                    });
                }
            }
        }
        Ok(best)
    }

    pub(crate) fn colliders_at_point(
        &self,
        point: Vec3,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Vec<Entity>, PhysicsError3d> {
        if !point.is_finite() {
            return Err(PhysicsError3d::InvalidQueryPoint);
        }
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let bx_pt = to_bx_vec3(point);
        let mut shapes = Vec::new();
        self.storage
            .world()
            .overlap_point(bx_pt, qf, &mut shapes)
            .map_err(|_| PhysicsError3d::QueryUnavailable)?;
        let mut entities: Vec<Entity> = shapes
            .into_iter()
            .filter_map(|sid| self.shape_entities.get(&sid).copied())
            .collect();
        if filter.groups.is_none() && !self.zero_mask_entities.is_empty() {
            for &entity in &self.zero_mask_entities {
                if !self.filter_includes_zero_mask(entity, filter) {
                    continue;
                }
                let Some(entry) = self.bodies.get(&entity) else {
                    continue;
                };
                let Some(col) = entry.collider.as_ref() else {
                    continue;
                };
                let Some(body_pose) = self.storage.world().body_transform(entry.body_id) else {
                    continue;
                };
                let body_tf = Transform3 {
                    p: body_pose.p,
                    q: body_pose.q,
                };
                if col.shapes.iter().any(|&sid| {
                    self.storage.world().shape(sid).is_some_and(|desc| {
                        point_in_shape_3d(
                            &desc.shape,
                            compose_tf3(body_tf, desc.local_transform),
                            bx_pt,
                        )
                    })
                }) {
                    entities.push(entity);
                }
            }
        }
        entities.sort_unstable_by_key(|&e| self.entity_order(e));
        entities.dedup();
        Ok(entities)
    }

    pub(crate) fn cast_prepared_with_predicate(
        &self,
        shape: &PreparedShape3d,
        pose: PhysicsPose3d,
        displacement: Vec3,
        filter: PhysicsQueryFilter3d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<Option<ShapeHit3d>, PhysicsError3d> {
        if shape.inner.source.is_concave() {
            return Err(PhysicsError3d::ConcaveQueryShape);
        }
        let bx_shape = shape.inner.baryx_shape()?;
        let tf = to_bx_tf3(pose)?;
        let destination = pose.translation + displacement;
        if !nara_physics::has_finite_squared_length(displacement.to_array())
            || !destination.is_finite()
        {
            return Err(PhysicsError3d::InvalidDisplacement);
        }
        bx_shape.validate_pose(tf)?;
        bx_shape.validate_pose(Transform3 {
            p: to_bx_vec3(destination),
            q: tf.q,
        })?;
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let start_tf = compose_tf3(tf, bx_shape.local_offset);
        let start_pose = BodyPose3d::new(start_tf.p, start_tf.q);
        let bx_disp = to_bx_vec3(displacement);
        let mut scratch = baryx_3d::ShapeCastScratch3d::default();
        let mut raw_entity_min: EntityHashMap<f32> = EntityHashMap::default();
        // Accept/reject ONLY in the predicate; consume Baryx's final post-internal-edge-removal
        // winner returned by `cast_shape_with_scratch` and propagate native query errors.
        let native_hit = self
            .storage
            .world()
            .cast_shape_with_scratch(
                &bx_shape.shape,
                start_pose,
                bx_disp,
                qf,
                &mut scratch,
                |hit| {
                    if !matches!(
                        hit.status,
                        ShapeCastStatus::Hit
                            | ShapeCastStatus::InitialOverlap
                            | ShapeCastStatus::ZeroMotion
                    ) {
                        return false;
                    }
                    let Some(&entity) = self.body_entities.get(&hit.body) else {
                        return false;
                    };
                    if !include(entity) {
                        return false;
                    }
                    let frac = hit.fraction.clamp(0.0, 1.0);
                    raw_entity_min
                        .entry(entity)
                        .and_modify(|min| *min = min.min(frac))
                        .or_insert(frac);
                    true
                },
            )
            .map_err(|_| PhysicsError3d::InvalidDisplacement)?;

        let mut best: Option<ShapeHit3d> = native_hit.and_then(|hit| {
            let entity = *self.body_entities.get(&hit.body)?;
            Some(ShapeHit3d {
                entity,
                fraction: hit.fraction.clamp(0.0, 1.0),
                point: from_bx_vec3(hit.witness_target),
                normal: from_bx_vec3(hit.surface_normal),
            })
        });

        // Deterministic entity-order tie-breaking without bypassing internal-edge elimination:
        // if another accepted entity had a raw hit at <= winning fraction with lower order,
        // re-run the native cast filtered to those tied higher-priority entities.
        if let Some(winner) = best {
            let winner_order = self.entity_order(winner.entity);
            let tied_higher: EntityHashSet = raw_entity_min
                .into_iter()
                .filter_map(|(entity, frac)| {
                    (entity != winner.entity
                        && frac <= winner.fraction
                        && self.entity_order(entity) < winner_order)
                        .then_some(entity)
                })
                .collect();
            if !tied_higher.is_empty() {
                let mut candidates: Vec<Entity> = tied_higher.into_iter().collect();
                candidates.sort_unstable_by_key(|&e| self.entity_order(e));
                for candidate_entity in candidates {
                    if let Ok(Some(hit)) = self.storage.world().cast_shape_with_scratch(
                        &bx_shape.shape,
                        start_pose,
                        bx_disp,
                        qf,
                        &mut scratch,
                        |hit| {
                            matches!(
                                hit.status,
                                ShapeCastStatus::Hit
                                    | ShapeCastStatus::InitialOverlap
                                    | ShapeCastStatus::ZeroMotion
                            ) && self.body_entities.get(&hit.body) == Some(&candidate_entity)
                        },
                    ) {
                        let cand = ShapeHit3d {
                            entity: candidate_entity,
                            fraction: hit.fraction.clamp(0.0, 1.0),
                            point: from_bx_vec3(hit.witness_target),
                            normal: from_bx_vec3(hit.surface_normal),
                        };
                        if self
                            .compare_hits(
                                cand.fraction,
                                cand.entity,
                                winner.fraction,
                                winner.entity,
                            )
                            .is_lt()
                        {
                            best = Some(cand);
                            break;
                        }
                    }
                }
            }
        }

        if filter.groups.is_none() && !self.zero_mask_entities.is_empty() {
            for &entity in &self.zero_mask_entities {
                if !self.filter_includes_zero_mask(entity, filter) || !include(entity) {
                    continue;
                }
                let Some(entry) = self.bodies.get(&entity) else {
                    continue;
                };
                let Some(col) = entry.collider.as_ref() else {
                    continue;
                };
                let Some(body_pose) = self.storage.world().body_transform(entry.body_id) else {
                    continue;
                };
                let body_tf = Transform3 {
                    p: body_pose.p,
                    q: body_pose.q,
                };
                for &sid in &col.shapes {
                    let Some(desc) = self.storage.world().shape(sid) else {
                        continue;
                    };
                    let world_tf = compose_tf3(body_tf, desc.local_transform);
                    if let Some(hit) = cast_shape_3d(
                        &bx_shape.shape,
                        start_tf,
                        bx_disp,
                        &desc.shape,
                        world_tf,
                        1.0,
                        SimdMode::Auto,
                    ) && matches!(
                        hit.status,
                        ShapeCastStatus::Hit
                            | ShapeCastStatus::InitialOverlap
                            | ShapeCastStatus::ZeroMotion
                    ) {
                        let cand = ShapeHit3d {
                            entity,
                            fraction: hit.fraction.clamp(0.0, 1.0),
                            point: from_bx_vec3(hit.witness_target),
                            normal: from_bx_vec3(hit.surface_normal),
                        };
                        if best.is_none_or(|prior| {
                            self.compare_hits(
                                cand.fraction,
                                cand.entity,
                                prior.fraction,
                                prior.entity,
                            )
                            .is_lt()
                        }) {
                            best = Some(cand);
                        }
                    }
                }
            }
        }
        Ok(best)
    }

    pub(crate) fn overlap_aabb_into(
        &self,
        min: Vec3,
        max: Vec3,
        filter: PhysicsQueryFilter3d,
        hits: &mut Vec<Entity>,
    ) -> Result<(), PhysicsError3d> {
        if !min.is_finite()
            || !max.is_finite()
            || min.x > max.x
            || min.y > max.y
            || min.z > max.z
            || !(max - min).length_squared().is_finite()
        {
            return Err(PhysicsError3d::InvalidQueryBounds);
        }
        hits.clear();
        let query_aabb = Aabb3::new(to_bx_vec3(min), to_bx_vec3(max));
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let mut shapes = Vec::new();
        self.storage
            .world()
            .query_aabb(query_aabb, qf, &mut shapes)
            .map_err(|_| PhysicsError3d::QueryUnavailable)?;
        for sid in shapes {
            if let Some(&entity) = self.shape_entities.get(&sid) {
                hits.push(entity);
            }
        }
        if filter.groups.is_none() && !self.zero_mask_entities.is_empty() {
            for &entity in &self.zero_mask_entities {
                if !self.filter_includes_zero_mask(entity, filter) {
                    continue;
                }
                if let Some(bounds) = self.entity_world_aabb(entity)
                    && bounds.min.x <= query_aabb.max.x
                    && bounds.max.x >= query_aabb.min.x
                    && bounds.min.y <= query_aabb.max.y
                    && bounds.max.y >= query_aabb.min.y
                    && bounds.min.z <= query_aabb.max.z
                    && bounds.max.z >= query_aabb.min.z
                {
                    hits.push(entity);
                }
            }
        }
        hits.sort_unstable_by_key(|&e| self.entity_order(e));
        hits.dedup();
        Ok(())
    }

    pub(crate) fn overlap_prepared_into(
        &self,
        shape: &PreparedShape3d,
        pose: PhysicsPose3d,
        filter: PhysicsQueryFilter3d,
        hits: &mut Vec<Entity>,
    ) -> Result<(), PhysicsError3d> {
        if shape.inner.source.is_concave() {
            return Err(PhysicsError3d::ConcaveQueryShape);
        }
        let bx_shape = shape.inner.baryx_shape()?;
        let tf = to_bx_tf3(pose)?;
        bx_shape.validate_pose(tf)?;
        hits.clear();
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let query_tf = compose_tf3(tf, bx_shape.local_offset);
        let mut shapes = Vec::new();
        self.storage
            .world()
            .overlap_shape(
                &bx_shape.shape,
                BodyPose3d::new(query_tf.p, query_tf.q),
                qf,
                &mut shapes,
            )
            .map_err(|_| PhysicsError3d::QueryUnavailable)?;
        for sid in shapes {
            if let Some(&entity) = self.shape_entities.get(&sid) {
                hits.push(entity);
            }
        }
        if filter.groups.is_none() && !self.zero_mask_entities.is_empty() {
            for &entity in &self.zero_mask_entities {
                if !self.filter_includes_zero_mask(entity, filter) {
                    continue;
                }
                let Some(entry) = self.bodies.get(&entity) else {
                    continue;
                };
                let Some(col) = entry.collider.as_ref() else {
                    continue;
                };
                let Some(body_pose) = self.storage.world().body_transform(entry.body_id) else {
                    continue;
                };
                let body_tf = Transform3 {
                    p: body_pose.p,
                    q: body_pose.q,
                };
                if col.shapes.iter().any(|&sid| {
                    self.storage.world().shape(sid).is_some_and(|desc| {
                        overlap_shape_3d(
                            &bx_shape.shape,
                            query_tf,
                            &desc.shape,
                            compose_tf3(body_tf, desc.local_transform),
                            SimdMode::Auto,
                        )
                    })
                }) {
                    hits.push(entity);
                }
            }
        }
        hits.sort_unstable_by_key(|&e| self.entity_order(e));
        hits.dedup();
        Ok(())
    }

    pub(crate) fn intersects_prepared(
        &self,
        shape: &PreparedShape3d,
        pose: PhysicsPose3d,
        filter: PhysicsQueryFilter3d,
    ) -> Result<bool, PhysicsError3d> {
        let mut hits = Vec::new();
        self.overlap_prepared_into(shape, pose, filter, &mut hits)?;
        Ok(!hits.is_empty())
    }

    pub(crate) fn posture_blocked(
        &self,
        entity: Entity,
        collider: &Collider3d,
        origin: PhysicsPose3d,
        travel: Vec3,
        filter: PhysicsQueryFilter3d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<bool, PhysicsError3d> {
        if !self.bodies.contains_key(&entity) {
            return Ok(true);
        }
        let prepared = PreparedShape3d::new(collider)?;
        let hit = self.cast_prepared_with_predicate(&prepared, origin, travel, filter, include)?;
        Ok(hit.is_some())
    }

    pub(crate) fn set_posture_pose(
        &mut self,
        entity: Entity,
        new_base: PhysicsPose3d,
    ) -> Result<(), PhysicsError3d> {
        let pose = to_bx_pose3(new_base)?;
        if let Some(entry) = self.bodies.get(&entity) {
            checked_native!(
                self,
                self.storage
                    .world_mut()
                    .set_body_transform(entry.body_id, pose.p, pose.q)
            );
            checked_native!(self, self.storage.world_mut().sync_queries());
        }
        Ok(())
    }

    pub(crate) fn move_character(
        &self,
        character: &crate::CharacterController3d,
        pose: PhysicsPose3d,
        displacement: Vec3,
        delta: Duration,
        filter: PhysicsQueryFilter3d,
    ) -> Result<CharacterMovement3d, PhysicsError3d> {
        let (movement, _) =
            self.sweep_character_3d(character, pose, displacement, delta, (filter, None), |_| {
                true
            })?;
        Ok(movement)
    }

    pub(crate) fn move_character_and_push_matching(
        &mut self,
        character: &crate::CharacterController3d,
        pose: PhysicsPose3d,
        displacement: Vec3,
        delta: Duration,
        (filter, settings): (PhysicsQueryFilter3d, Option<CharacterPush>),
        include: impl Fn(Entity) -> bool,
    ) -> Result<CharacterMovement3d, PhysicsError3d> {
        let (movement, pushes) = self.sweep_character_3d(
            character,
            pose,
            displacement,
            delta,
            (filter, settings),
            include,
        )?;
        self.pending_pushes.extend(pushes);
        Ok(movement)
    }

    #[allow(clippy::too_many_arguments)]
    fn probe_character_ground(
        &self,
        shape: &BaryxShape3d,
        pose: PhysicsPose3d,
        up: Vec3,
        config: CharacterConfig3d,
        qf: QueryFilter3d,
        include: &impl Fn(Entity) -> bool,
        only_entity: Option<Entity>,
    ) -> Result<Option<(Entity, Vec3, f32, Vec3)>, PhysicsError3d> {
        let tf = to_bx_tf3(pose)?;
        let query_tf = compose_tf3(tf, shape.local_offset);
        let prediction = config.margin + GROUND_PREDICTION;
        let mut hits: Vec<WorldShapeCastHit3d> = Vec::new();
        self.storage
            .world()
            .collide_shape(
                &shape.shape,
                BodyPose3d::new(query_tf.p, query_tf.q),
                prediction,
                qf,
                &mut hits,
            )
            .map_err(|_| PhysicsError3d::QueryUnavailable)?;
        let mut best: Option<(Entity, Vec3, f32, Vec3)> = None;
        for h in hits {
            if h.separation > prediction || !h.separation.is_finite() {
                continue;
            }
            let Some(&entity) = self.body_entities.get(&h.body) else {
                continue;
            };
            if only_entity.is_some_and(|only| only != entity) || !include(entity) {
                continue;
            }
            let surf = from_bx_vec3(h.surface_normal).normalize_or_zero();
            let cont = from_bx_vec3(h.contact_normal).normalize_or_zero();
            let normal = if surf.dot(up) >= GROUND_DOT {
                surf
            } else if cont.dot(up) >= GROUND_DOT {
                cont
            } else {
                continue;
            };
            let point = from_bx_vec3(h.witness_target);
            let cand = (entity, normal, h.separation, point);
            best = Some(match best {
                Some(prev) => {
                    let better = (cand.2, -cand.1.dot(up), self.entity_order(cand.0))
                        < (prev.2, -prev.1.dot(up), self.entity_order(prev.0));
                    if better { cand } else { prev }
                }
                None => cand,
            });
        }
        Ok(best)
    }

    fn platform_velocity_at(&self, entity: Entity, point: Vec3) -> Vec3 {
        let Some(entry) = self.bodies.get(&entity) else {
            return Vec3::ZERO;
        };
        if entry.motion == RigidBodyMode::Static {
            return Vec3::ZERO;
        }
        let Some(pose) = self.storage.world().body_transform(entry.body_id) else {
            return Vec3::ZERO;
        };
        let world_com = from_bx_vec3(pose.p + pose.q.rotate(to_bx_vec3(entry.cached_local_com)));
        if entry.motion == RigidBodyMode::KinematicPosition {
            entry.kinematic_vel.0 + entry.kinematic_vel.1.cross(point - world_com)
        } else {
            let (lin, ang) = self
                .storage
                .world()
                .body_velocity(entry.body_id)
                .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
            from_bx_vec3(lin) + from_bx_vec3(ang).cross(point - world_com)
        }
    }

    fn sweep_character_3d(
        &self,
        character: &crate::CharacterController3d,
        pose: PhysicsPose3d,
        displacement: Vec3,
        delta: Duration,
        (filter, settings): (PhysicsQueryFilter3d, Option<CharacterPush>),
        include: impl Fn(Entity) -> bool,
    ) -> Result<(CharacterMovement3d, Vec<BaryxPendingPush>), PhysicsError3d> {
        let bx_char = character.baryx_controller()?;
        let tf = to_bx_tf3(pose)?;
        let destination = pose.translation + displacement;
        if !nara_physics::has_finite_squared_length(displacement.to_array())
            || !destination.is_finite()
        {
            return Err(PhysicsError3d::InvalidDisplacement);
        }
        bx_char.shape.validate_pose(tf)?;
        bx_char.shape.validate_pose(Transform3 {
            p: to_bx_vec3(destination),
            q: tf.q,
        })?;
        let seconds = delta.as_secs_f32();
        let push = settings
            .or_else(|| {
                bx_char.push_mass.map(|character_mass| CharacterPush {
                    character_mass,
                    ..Default::default()
                })
            })
            .filter(|p| p.push_dynamic_bodies && !delta.is_zero());
        if push.is_some() && !(displacement / seconds).length_squared().is_finite() {
            return Err(PhysicsError3d::InvalidDisplacement);
        }

        let config = bx_char.config;
        let up = bx_char.up;
        let mut excluded = [BodyId::default(); 4];
        let qf = QueryFilter3d {
            sensor_mode: SensorMode::Exclude,
            ..self.query_filter(filter, &mut excluded)
        };
        let dt = if seconds > 1.0e-6 {
            seconds
        } else {
            1.0 / 60.0
        };
        let query_view = self
            .storage
            .world()
            .query_view()
            .map_err(|_| PhysicsError3d::InvalidPose)?;

        struct EntityFilterListener<'a, F: Fn(Entity) -> bool> {
            body_entities: &'a HashMap<BodyId, Entity>,
            include: &'a F,
        }
        impl<F: Fn(Entity) -> bool> CharacterContactListener<BxVec3, BxVec3>
            for EntityFilterListener<'_, F>
        {
            fn validate(&mut self, contact: &CharacterContact<BxVec3, BxVec3>) -> bool {
                self.body_entities
                    .get(&contact.body)
                    .is_some_and(|&entity| (self.include)(entity))
            }
        }

        let mut movement = CharacterMovement3d::default();
        let mut pushes = Vec::new();
        let mut pushed_entities = EntityHashSet::default();

        let mut run_segment = |seg_pose: PhysicsPose3d,
                               seg_disp: Vec3,
                               seg_qf: QueryFilter3d,
                               seg_include: &dyn Fn(Entity) -> bool,
                               allow_autostep: bool,
                               allow_stick: bool,
                               record_pushes: bool|
         -> Result<(Vec3, bool), PhysicsError3d> {
            if seg_disp == Vec3::ZERO {
                return Ok((Vec3::ZERO, false));
            }
            let seg_tf = to_bx_tf3(seg_pose)?;
            let desired_vel = seg_disp / dt;
            let sanitized_mass = push
                .and_then(|p| {
                    (p.character_mass.is_finite() && p.character_mass > 0.0)
                        .then_some(p.character_mass)
                })
                .unwrap_or(70.0)
                .max(1.0e-3);

            let exec_virtual = |walk_stairs: bool| -> Result<CharacterVirtual3d, PhysicsError3d> {
                let mut char_settings = CharacterSettings3d::new(bx_char.shape.shape.clone())
                    .with_up(to_bx_vec3(up))
                    .map_err(|_| PhysicsError3d::InvalidCharacterUp)?;
                char_settings.max_slope_angle =
                    config.max_slope_climb_angle.min(FRAC_PI_2 - 1.0e-4);
                char_settings.mass = sanitized_mass;
                // We compute bounded Nara CharacterPush impulses deterministically after the sweep.
                char_settings.max_strength = 0.0;
                char_settings.character_padding = config.margin;
                char_settings.collision_tolerance = (config.margin * 0.1).max(1.0e-4);
                char_settings.predictive_contact_distance = (config.margin * 2.0).max(0.05);
                char_settings.step_up = config
                    .autostep
                    .map_or(BxVec3::ZERO, |s| to_bx_vec3(up * s.max_height));
                char_settings.walk_stairs_min_step_forward =
                    config.autostep.map_or(0.02, |s| s.min_width.max(0.001));
                char_settings.stick_to_floor_step_down = config
                    .snap_to_ground
                    .map_or(BxVec3::ZERO, |d| to_bx_vec3(-up * d));
                // Character settings outlive a query. Enforce the borrowed exclusions in the listener.
                char_settings.filter = QueryFilter3d {
                    excluded_bodies: &[],
                    ..seg_qf
                };

                let mut virtual_char = CharacterVirtual3d::new(char_settings, seg_tf.p)
                    .map_err(|_| PhysicsError3d::InvalidPose)?;
                virtual_char
                    .set_rotation(seg_tf.q)
                    .map_err(|_| PhysicsError3d::InvalidPose)?;
                virtual_char
                    .set_relative_velocity(to_bx_vec3(desired_vel))
                    .map_err(|_| PhysicsError3d::InvalidDisplacement)?;

                let mut listener = EntityFilterListener {
                    body_entities: &self.body_entities,
                    include: &|entity| {
                        seg_include(entity)
                            && self
                                .bodies
                                .get(&entity)
                                .is_none_or(|b| !seg_qf.excluded_bodies.contains(&b.body_id))
                    },
                };
                let mut commands = CommandBuffer3d::default();
                let update_settings = UpdateSettings {
                    walk_stairs,
                    stick_to_floor: allow_stick && config.snap_to_ground.is_some(),
                };
                virtual_char
                    .extended_update_with(
                        dt,
                        BxVec3::ZERO,
                        update_settings,
                        &query_view,
                        &[],
                        &mut listener,
                        &mut commands,
                    )
                    .map_err(|_| PhysicsError3d::InvalidDisplacement)?;
                Ok(virtual_char)
            };

            let want_autostep = allow_autostep && config.autostep.is_some();
            let exclude_dynamic_autostep =
                want_autostep && config.autostep.is_some_and(|s| !s.include_dynamic_bodies);

            let virtual_char = if exclude_dynamic_autostep {
                let no_step = exec_virtual(false)?;
                let has_non_dynamic_block = no_step.active_contacts().iter().any(|c| {
                    if c.is_sensor || !c.had_collision {
                        return false;
                    }
                    let normal = from_bx_vec3(c.surface_normal).normalize_or_zero();
                    let facing = normal.dot(up);
                    let is_wall = facing >= -GROUND_DOT
                        && facing.clamp(-1.0, 1.0).acos() >= config.max_slope_climb_angle;
                    if !is_wall {
                        return false;
                    }
                    self.body_entities
                        .get(&c.body)
                        .and_then(|e| self.bodies.get(e))
                        .is_some_and(|entry| entry.motion != RigidBodyMode::Dynamic)
                });
                if has_non_dynamic_block {
                    let stepped = exec_virtual(true)?;
                    let no_step_end = from_bx_vec3(no_step.position());
                    let step_end = from_bx_vec3(stepped.position());
                    let climbed = (step_end - no_step_end).dot(up) > 1.0e-3;
                    if climbed {
                        let landing_pose = PhysicsPose3d::new(step_end, seg_pose.rotation);
                        let landed_on_dynamic = self
                            .probe_character_ground(
                                &bx_char.shape,
                                landing_pose,
                                up,
                                config,
                                seg_qf,
                                &seg_include,
                                None,
                            )?
                            .and_then(|(e, ..)| self.bodies.get(&e))
                            .is_some_and(|entry| entry.motion == RigidBodyMode::Dynamic)
                            || stepped.active_contacts().iter().any(|c| {
                                !c.is_sensor
                                    && c.had_collision
                                    && from_bx_vec3(c.surface_normal).normalize_or_zero().dot(up)
                                        >= GROUND_DOT
                                    && self
                                        .body_entities
                                        .get(&c.body)
                                        .and_then(|e| self.bodies.get(e))
                                        .is_some_and(|entry| entry.motion == RigidBodyMode::Dynamic)
                            });
                        if landed_on_dynamic { no_step } else { stepped }
                    } else {
                        stepped
                    }
                } else {
                    no_step
                }
            } else {
                exec_virtual(want_autostep)?
            };

            let end_pos = from_bx_vec3(virtual_char.position());
            let is_sliding = virtual_char.ground_state() == GroundState::OnSteepGround;
            for c in virtual_char.active_contacts() {
                if c.is_sensor || !c.had_collision {
                    continue;
                }
                movement.collision_count += 1;
                let normal = from_bx_vec3(c.surface_normal).normalize_or_zero();
                let entity = self.body_entities.get(&c.body).copied();
                let facing = normal.dot(up);
                if facing < -GROUND_DOT && !movement.hit_ceiling {
                    movement.hit_ceiling = true;
                    movement.ceiling_normal = Some(normal);
                    movement.ceiling_entity = entity;
                } else if facing >= -GROUND_DOT
                    && movement.wall_normal.is_none()
                    && facing.clamp(-1.0, 1.0).acos() >= config.max_slope_climb_angle
                {
                    movement.wall_normal = Some(normal);
                    movement.wall_entity = entity;
                }
                if record_pushes
                    && let Some(push_cfg) = push
                    && let Some(target_entity) = entity
                    && let Some(target_entry) = self.bodies.get(&target_entity)
                    && target_entry.motion == RigidBodyMode::Dynamic
                    && pushed_entities.insert(target_entity)
                {
                    let push_dir = -normal;
                    let incoming = seg_disp / seconds;
                    if incoming.dot(push_dir) > 0.0 {
                        let target_pose = self
                            .storage
                            .world()
                            .body_transform(target_entry.body_id)
                            .unwrap_or(BodyPose3d::new(BxVec3::ZERO, BxQuat::IDENTITY));
                        let local_point =
                            from_bx_vec3(target_pose.q.inv_rotate(c.position - target_pose.p));
                        pushes.push(BaryxPendingPush {
                            target_entity,
                            local_point,
                            direction: push_dir,
                            velocity: incoming,
                            push: push_cfg,
                        });
                    }
                }
            }
            Ok((end_pos - seg_pose.translation, is_sliding))
        };

        let starting_ground =
            self.probe_character_ground(&bx_char.shape, pose, up, config, qf, &include, None)?;
        let vertical = up * displacement.dot(up);
        let horizontal = displacement - vertical;
        let non_slip_ground = starting_ground
            .filter(|&(_, normal, _, _)| normal.dot(up) >= config.min_slope_slide_angle.cos());
        let split_grounded_sweep = non_slip_ground.is_some()
            && displacement.dot(up) < 0.0
            && horizontal.length_squared() > 0.0;

        let (swept_translation, mut sliding) = if split_grounded_sweep {
            let (first_t, first_s) =
                run_segment(pose, horizontal, qf, &include, true, false, true)?;
            let mid = PhysicsPose3d::new(pose.translation + first_t, pose.rotation);
            let (second_t, second_s) = run_segment(mid, vertical, qf, &include, false, true, true)?;
            (first_t + second_t, first_s || second_s)
        } else {
            let settled_idle = horizontal.length_squared() == 0.0
                && displacement.dot(up) <= 0.0
                && non_slip_ground
                    .is_some_and(|(_, _, dist, _)| dist >= 0.0 && dist <= config.margin + 1.0e-4);
            if settled_idle {
                (Vec3::ZERO, false)
            } else {
                let (swept_t, swept_s) =
                    run_segment(pose, displacement, qf, &include, true, true, true)?;
                let still_settled = horizontal.length_squared() == 0.0
                    && displacement.dot(up) < 0.0
                    && !swept_s
                    && non_slip_ground.is_some_and(|(_, _, dist, _)| {
                        dist >= 0.0 && dist <= config.margin + 1.0e-4
                    });
                (if still_settled { Vec3::ZERO } else { swept_t }, swept_s)
            }
        };

        let end = PhysicsPose3d::new(pose.translation + swept_translation, pose.rotation);
        let separation_axis = starting_ground.map_or(up, |(_, n, _, _)| n);
        let taking_off = displacement.dot(separation_axis) > 0.0
            && swept_translation.dot(separation_axis) > config.margin * 0.1;
        let mut ground = if taking_off {
            None
        } else {
            self.probe_character_ground(&bx_char.shape, end, up, config, qf, &include, None)?
        };

        let mut carry = Vec3::ZERO;
        if let Some((support_entity, _, _, support_point)) = starting_ground
            && ground.is_none_or(|(g_entity, _, _, _)| g_entity == support_entity)
            && seconds > 0.0
        {
            let carry_disp = self.platform_velocity_at(support_entity, support_point) * seconds;
            if carry_disp != Vec3::ZERO {
                if !nara_physics::has_finite_squared_length(carry_disp.to_array())
                    || !(end.translation + carry_disp).is_finite()
                {
                    return Err(PhysicsError3d::InvalidDisplacement);
                }
                bx_char.shape.validate_pose(Transform3 {
                    p: to_bx_vec3(end.translation + carry_disp),
                    q: tf.q,
                })?;
                let mut obstacles_qf = qf;
                let mut obstacles = [BodyId::default(); 5];
                if let Some(support_entry) = self.bodies.get(&support_entity) {
                    let n = qf.excluded_bodies.len();
                    obstacles[..n].copy_from_slice(qf.excluded_bodies);
                    obstacles[n] = support_entry.body_id;
                    obstacles_qf = qf.exclude_bodies(&obstacles[..=n]);
                }
                let obstacles_include = |e: Entity| e != support_entity && include(e);
                let (carried_t, carried_s) = run_segment(
                    end,
                    carry_disp,
                    obstacles_qf,
                    &obstacles_include,
                    false,
                    false,
                    true,
                )?;
                carry = carried_t;
                sliding |= carried_s;
                let carried_end = PhysicsPose3d::new(end.translation + carry, end.rotation);
                ground = self.probe_character_ground(
                    &bx_char.shape,
                    carried_end,
                    up,
                    config,
                    obstacles_qf,
                    &obstacles_include,
                    None,
                )?;
                if !taking_off {
                    let relative_end =
                        PhysicsPose3d::new(end.translation + carry - carry_disp, end.rotation);
                    if let Some(hit) = self.probe_character_ground(
                        &bx_char.shape,
                        relative_end,
                        up,
                        config,
                        qf,
                        &include,
                        Some(support_entity),
                    )? {
                        ground = Some(match ground {
                            Some(other) => {
                                let better = (hit.2, -hit.1.dot(up), self.entity_order(hit.0))
                                    < (other.2, -other.1.dot(up), self.entity_order(other.0));
                                if better { hit } else { other }
                            }
                            None => hit,
                        });
                    }
                }
            }
        }

        movement.translation = swept_translation + carry;
        movement.sliding = sliding;
        movement.ground_carry = carry;
        movement.grounded = ground.is_some();
        if let Some((ground_entity, ground_normal, _, _)) = ground {
            movement.ground_normal = Some(ground_normal);
            movement.ground_entity = Some(ground_entity);
            movement.slope_angle = Some(ground_normal.dot(up).clamp(0.0, 1.0).acos());
        }
        Ok((movement, pushes))
    }

    fn apply_character_pushes(&mut self) {
        for push in self.pending_pushes.drain(..) {
            let Some(entry) = self.bodies.get_mut(&push.target_entity) else {
                continue;
            };
            if entry.motion != RigidBodyMode::Dynamic || entry.cached_mass <= 0.0 {
                continue;
            }
            let Some(pose) = self.storage.world().body_transform(entry.body_id) else {
                continue;
            };
            let (lin, ang) = self
                .storage
                .world()
                .body_velocity(entry.body_id)
                .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
            let world_point = from_bx_vec3(pose.p + pose.q.rotate(to_bx_vec3(push.local_point)));
            let world_com =
                from_bx_vec3(pose.p + pose.q.rotate(to_bx_vec3(entry.cached_local_com)));
            let r = world_point - world_com;
            let point_vel = from_bx_vec3(lin) + from_bx_vec3(ang).cross(r);
            let rel_speed = (push.velocity - point_vel).dot(push.direction);
            let impulse_mag = push.push.impulse(entry.cached_mass, rel_speed);
            if impulse_mag > 0.0 && impulse_mag.is_finite() {
                let impulse = push.direction * impulse_mag;
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .apply_impulse(entry.body_id, to_bx_vec3(impulse))
                );
                entry.vehicle_quiet_time = 0.0;
            }
        }
    }

    fn close_entity_contacts(&mut self, entity: Entity, filter_sensor: Option<bool>) {
        let mut to_close: Vec<ContactPair<Vec3>> = self
            .active_contacts
            .values()
            .copied()
            .filter(|pair| {
                (pair.a == entity || pair.b == entity)
                    && filter_sensor.is_none_or(|is_sensor| pair.is_sensor == is_sensor)
            })
            .collect();
        to_close.sort_unstable_by_key(|pair| {
            (
                self.entity_order(pair.a),
                self.entity_order(pair.b),
                pair.is_sensor,
            )
        });
        for pair in to_close {
            let (ca, cb) = canonical_entity_pair(pair.a, pair.b);
            self.active_shape_pairs.remove(&(ca, cb, pair.is_sensor));
            self.pending_rebase_contacts
                .extend(self.active_contacts.transition(pair, false));
        }
        self.active_shape_pairs.retain(|&(a, b, is_sensor), _| {
            !((a == entity || b == entity)
                && filter_sensor.is_none_or(|sensor| is_sensor == sensor))
        });
        self.sort_pending_rebase_contacts();
    }

    fn retire_body(&mut self, entity: Entity) {
        #[cfg(feature = "reelback")]
        if let Some(h) = self.storage.host() {
            let exit = reelback_core::CompletedTick(h.world().step_index());
            if let Err(e) = self.quarantine(entity, exit) {
                self.failure = Some(e);
            } else {
                self.network.ecs_parked.insert(entity);
            }
            return;
        }
        self.posture_residuals.remove(&entity);
        self.velocity_kinematics.remove(&entity);
        self.zero_mask_entities.remove(&entity);
        // Close any active contact/sensor pairs involving this entity in deterministic order.
        self.close_entity_contacts(entity, None);
        if let Some(entry) = self.bodies.remove(&entity) {
            self.retired_order.insert(entity, entry.order);
            if let Some(col) = entry.collider {
                for sid in col.shapes {
                    self.shape_entities.remove(&sid);
                }
            }
            self.body_entities.remove(&entry.body_id);
            checked_native!(self, self.storage.world_mut().destroy_body(entry.body_id));
        }
        self.errors.remove(&entity);
    }

    fn compute_collider_mass_props(
        spec: &ColliderSpec,
        col_local: Transform3,
        mass: Option<MassProperties3d>,
        dynamic: bool,
    ) -> Result<(f32, Vec3, SymMat3), PhysicsError3d> {
        let (unit_mass, unit_com, unit_inertia) = match spec {
            ColliderSpec::Primitive(p) => {
                let bx = if dynamic {
                    BaryxShape3d::from_collider(p)?
                } else {
                    BaryxShape3d::from_collider_for_static(p)?
                };
                bx.unit_mass_properties(col_local)
            }
            ColliderSpec::Compound(c) => {
                let bx = c.inner.baryx_compound(c.parts())?;
                bx.unit_mass_properties(col_local)
            }
        };
        if !dynamic {
            let local_com = mass.and_then(|m| m.center_of_mass).unwrap_or_else(|| {
                if unit_mass > 0.0 && unit_com.is_finite() {
                    unit_com
                } else {
                    from_bx_vec3(col_local.p)
                }
            });
            if !local_com.is_finite() {
                return Err(PhysicsError3d::InvalidMassProperties);
            }
            return Ok((0.0, local_com, SymMat3::default()));
        }
        if unit_mass <= 0.0 {
            return Err(PhysicsError3d::InvalidMassProperties);
        }
        let (m, com, inertia) = match mass {
            Some(MassProperties3d {
                mass: ColliderMass3d::Mass(explicit_mass),
                center_of_mass,
            }) => {
                let scale = explicit_mass / unit_mass;
                (
                    explicit_mass,
                    center_of_mass.unwrap_or(unit_com),
                    scale_sym_mat3(unit_inertia, scale),
                )
            }
            Some(MassProperties3d {
                mass: ColliderMass3d::Density(d),
                center_of_mass,
            }) => (
                unit_mass * d,
                center_of_mass.unwrap_or(unit_com),
                scale_sym_mat3(unit_inertia, d),
            ),
            None => (unit_mass, unit_com, unit_inertia),
        };
        let inv = inertia.inverse_or_zero();
        if !positive_finite(m)
            || !(1.0 / m).is_finite()
            || !com.is_finite()
            || !valid_inertia(inertia)
            || !inertia.is_positive_definite_f64()
            || !(inv.zz > 0.0 && sym_mat3_finite(inv))
        {
            return Err(PhysicsError3d::InvalidMassProperties);
        }
        Ok((m, com, inertia))
    }

    fn synchronize_body(
        &mut self,
        input: crate::simulation::BodyInputItem<'_, '_>,
        ancestors: &SpatialAncestors,
        visited: &mut EntityHashSet,
        default_mode: PhysicsInterpolation,
    ) -> Result<ConsumedImpulses, BodySyncError> {
        let entity = input.entity;
        let motion = input.kind.copied().unwrap_or_default().mode;
        if input.parent.is_some() && motion.requires_root() {
            return Err(BodySyncError::Invalid(
                if motion == RigidBodyMode::Dynamic {
                    PhysicsError3d::ParentedDynamic
                } else {
                    PhysicsError3d::ParentedVelocityKinematic
                },
            ));
        }
        if input.dynamics.dominance_or_default() != 0 {
            return Err(BodySyncError::Invalid(PhysicsError3d::UnsupportedDominance));
        }
        let body_type = match motion {
            RigidBodyMode::Static => BodyType::Static,
            RigidBodyMode::KinematicPosition | RigidBodyMode::KinematicVelocity => {
                BodyType::Kinematic
            }
            RigidBodyMode::Dynamic => BodyType::Dynamic,
        };
        if body_type == BodyType::Dynamic
            && input
                .collider
                .as_deref()
                .is_some_and(Collider3d::is_concave)
        {
            return Err(BodySyncError::Invalid(
                PhysicsError3d::ConcaveDynamicCollider,
            ));
        }
        if input.collider.is_some() && input.compound.is_some() {
            return Err(BodySyncError::Invalid(PhysicsError3d::ConflictingColliders));
        }
        let generated = input
            .mesh_collider
            .as_ref()
            .filter(|_| input.collider.is_none() && input.compound.is_none());
        if body_type == BodyType::Dynamic && generated.is_some() {
            return Err(BodySyncError::Invalid(PhysicsError3d::DynamicMeshCollider));
        }
        input.dynamics.validate()?;
        let mass = input.mass.copied();
        if let Some(mass) = mass {
            mass.validate()?;
        }
        let offset = to_bx_tf3(input.offset.copied().unwrap_or_default().0)?;
        let material = input.material.copied().unwrap_or_default();
        if !material.is_valid() {
            return Err(BodySyncError::Invalid(PhysicsError3d::InvalidMaterial));
        }
        if material.restitution > 1.0 {
            return Err(BodySyncError::Invalid(
                PhysicsError3d::UnsupportedRestitution,
            ));
        }
        let groups = input.groups.copied().unwrap_or_default();
        let locks = input.dynamics.locked_axes_or_default();
        let damping = input.dynamics.damping_or_default();
        let gravity_scale = input.dynamics.gravity_scale_or_default();
        let ccd_enabled = body_type == BodyType::Dynamic && input.ccd;

        let prior = self.bodies.get(&entity);
        let local = PhysicsPose3d::from_transform(input.local);
        let edited = prior.is_some_and(|entry| {
            local != entry.pose.current && Some(local) != entry.pose.character_target
        });
        let mode = input.interpolation.copied().unwrap_or(default_mode);
        let velocity_driven = motion == RigidBodyMode::KinematicVelocity;
        let reposition = motion.should_reposition(edited, input.teleport, mode);

        let (pose_tf, parented_position) = match prior {
            Some(entry)
                if entry.motion == motion
                    && (motion == RigidBodyMode::Dynamic || velocity_driven)
                    && !reposition =>
            {
                let p = self
                    .storage
                    .world()
                    .body_transform(entry.body_id)
                    .unwrap_or(BodyPose3d::new(BxVec3::ZERO, BxQuat::IDENTITY));
                (Transform3 { p: p.p, q: p.q }, None)
            }
            _ => {
                let (authored_pose, position) = input.authored_pose(ancestors, visited)?;
                (to_bx_tf3(authored_pose)?, position)
            }
        };

        let prior_collider = prior.and_then(|e| e.collider.as_ref());
        let has_collider =
            input.collider.is_some() || input.compound.is_some() || generated.is_some();
        let prior_has_concave = prior_collider.is_some_and(|c| {
            c.shapes.iter().any(|&sid| {
                self.storage
                    .world()
                    .shape(sid)
                    .is_some_and(|d| d.shape.is_concave())
            })
        });
        let force_dynamic_rebuild = body_type == BodyType::Dynamic
            && prior.is_some_and(|e| e.motion != RigidBodyMode::Dynamic)
            && prior_has_concave;

        type ColliderReplacement3d = (
            ColliderSpec,
            Vec<(Transform3, Shape3d)>,
            Transform3,
            Option<Mat3>,
            Option<MeshCollider3d>,
        );
        let replacement: Option<ColliderReplacement3d> = if let Some(spec) = input.collider.as_ref()
        {
            let unchanged = !self.reconcile_ecs
                && !self.errors.contains_key(&entity)
                && !spec.is_changed()
                && !force_dynamic_rebuild;
            if !force_dynamic_rebuild
                && prior_collider.is_some_and(|c| {
                    c.mesh_residual.is_none()
                        && matches!(&c.spec, ColliderSpec::Primitive(prev) if unchanged || prev == &**spec)
                })
            {
                None
            } else {
                let bx = if body_type == BodyType::Dynamic {
                    BaryxShape3d::from_collider(spec)?
                } else {
                    BaryxShape3d::from_collider_for_static(spec)?
                };
                Some((
                    ColliderSpec::Primitive((**spec).clone()),
                    vec![(bx.local_offset, bx.shape)],
                    Transform3::IDENTITY,
                    None,
                    None,
                ))
            }
        } else if let Some(spec) = input.compound.as_ref() {
            let unchanged = !self.reconcile_ecs
                && !self.errors.contains_key(&entity)
                && !spec.is_changed()
                && !force_dynamic_rebuild;
            if !force_dynamic_rebuild
                && prior_collider.is_some_and(
                    |c| matches!(&c.spec, ColliderSpec::Compound(prev) if unchanged || prev == &**spec),
                )
            {
                None
            } else {
                let bx = spec.inner.baryx_compound(spec.parts())?;
                Some((
                    ColliderSpec::Compound((**spec).clone()),
                    bx.parts.clone(),
                    Transform3::IDENTITY,
                    None,
                    None,
                ))
            }
        } else if let Some(mesh) = generated {
            let pose_rotation = from_bx_quat(pose_tf.q);
            let residual = Mat3::from_quat(pose_rotation.conjugate())
                * Mat3::from(input.global.affine().matrix3);
            let unchanged = !self.errors.contains_key(&entity)
                && prior_collider.is_some_and(|c| {
                    c.mesh_residual
                        .is_some_and(|prev| prev.abs_diff_eq(residual, 1.0e-6))
                        && c.mesh_source.as_ref().is_some_and(|prev| {
                            prev.mode == mesh.mode && Arc::ptr_eq(&prev.mesh, &mesh.mesh)
                        })
                });
            if unchanged {
                None
            } else {
                let (spec, base_pose) = collider_from_mesh_pose(mesh, residual)?;
                let base_offset = to_bx_tf3(base_pose)?;
                let bx = if mesh.mode == MeshColliderMode::Bounds {
                    BaryxShape3d::from_mesh_bounds_collider(&spec)?
                } else {
                    BaryxShape3d::from_collider(&spec)?
                };
                Some((
                    ColliderSpec::Primitive(spec),
                    vec![(bx.local_offset, bx.shape)],
                    base_offset,
                    Some(residual),
                    Some((**mesh).clone()),
                ))
            }
        } else {
            None
        };

        let base_offset = replacement
            .as_ref()
            .map(|(_, _, base, _, _)| *base)
            .or_else(|| prior_collider.map(|c| c.base_offset))
            .unwrap_or(Transform3::IDENTITY);
        let local_pose = compose_tf3(offset, base_offset);
        if let Some((_, parts, _, _, _)) = &replacement {
            let world_local = compose_tf3(pose_tf, local_pose);
            for (part_tf, sh) in parts {
                let bounds = sh.world_aabb(compose_tf3(world_local, *part_tf));
                let ext = bounds.max - bounds.min;
                if !bounds.min.is_finite()
                    || !bounds.max.is_finite()
                    || !nara_physics::has_finite_squared_length([ext.x, ext.y, ext.z])
                {
                    return Err(BodySyncError::Invalid(PhysicsError3d::InvalidCollider));
                }
            }
        }

        // Pre-validate mass properties BEFORE mutating native body or shapes so failures
        // leave zero partial state or mismatched body types.
        let target_spec: Option<&ColliderSpec> =
            replacement.as_ref().map(|(spec, ..)| spec).or_else(|| {
                has_collider
                    .then(|| prior_collider.map(|c| &c.spec))
                    .flatten()
            });
        let precomputed_mass = if let Some(spec) = target_spec {
            Some(Self::compute_collider_mass_props(
                spec,
                local_pose,
                mass,
                body_type == BodyType::Dynamic,
            )?)
        } else {
            None
        };

        let order = EntityOrderKey::new(entity, input.identity);
        #[cfg(feature = "reelback")]
        let order = self.network.order(entity, order);
        let created = prior.is_none();
        let init_damping = if self.last_step_dt > 0.0 && self.last_step_dt.is_finite() {
            (
                baryx_equivalent_damping(damping.linear, self.last_step_dt, DEFAULT_BARYX_SUBSTEPS),
                baryx_equivalent_damping(
                    damping.angular,
                    self.last_step_dt,
                    DEFAULT_BARYX_SUBSTEPS,
                ),
            )
        } else {
            (damping.linear, damping.angular)
        };
        let shape_changed = replacement.is_some();
        let type_changed = !created && prior.is_some_and(|e| e.motion != motion);
        let old_sensor = prior_collider.map(|c| c.sensor);
        let remount = shape_changed || (!has_collider && prior_collider.is_some());
        let edit = remount
            || type_changed
            || prior_collider.is_some_and(|c| {
                c.groups != groups
                    || c.sensor != input.sensor
                    || c.material != material
                    || c.mass != mass
                    || c.offset != offset
            });
        #[cfg(feature = "reelback")]
        let networked = self.storage.host().is_some();
        #[cfg(feature = "reelback")]
        let user_data = if networked {
            self.network
                .keys
                .get(&entity)
                .ok_or(PhysicsError3d::NetworkIdentity)?
                .network_id
                .get()
        } else {
            entity.to_bits()
        };
        #[cfg(not(feature = "reelback"))]
        let user_data = entity.to_bits();
        let prior = self.bodies.get_mut(&entity);
        let staged = edit_body(
            self.storage.world_mut(),
            &mut self.edit_scratch,
            edit,
            |world| {
                let mut staged = if created {
                    let mut desc = BodyDesc3d::default();
                    desc.body_type = body_type;
                    desc.position = pose_tf.p;
                    desc.rotation = pose_tf.q;
                    desc.locked_axes = to_bx_locked_axes(locks);
                    desc.linear_damping = init_damping.0;
                    desc.angular_damping = init_damping.1;
                    desc.gravity_scale = gravity_scale;
                    desc.is_bullet = ccd_enabled;
                    desc.user_data = user_data;
                    if velocity_driven {
                        let vel = input.dynamics.velocity_or_default();
                        desc.linear_velocity = to_bx_vec3(vel.linear);
                        desc.angular_velocity = to_bx_vec3(vel.angular);
                    }
                    let body_id = world.create_body(desc).map_err(|_e| {
                        #[cfg(feature = "reelback")]
                        if networked {
                            return PhysicsError3d::NetworkNative(_e);
                        }
                        PhysicsError3d::InvalidPose
                    })?;
                    Some(BaryxBodyEntry {
                        body_id,
                        motion,
                        collider: None,
                        pose: PreviousPhysicsPose3d::new(local),
                        order,
                        parented_position,
                        transform_written: None,
                        velocity_written: None,
                        sleeping_written: None,
                        last_velocity: None,
                        sleeping: None,
                        was_awake: body_type == BodyType::Dynamic,
                        locked_axes: locks,
                        ccd: ccd_enabled,
                        damping: (damping.linear, damping.angular),
                        applied_damping: init_damping,
                        gravity_scale,
                        applied_gravity_scale: gravity_scale,
                        user_force: Vec3::ZERO,
                        user_torque: Vec3::ZERO,
                        step_force: StepForce3d::default(),
                        cached_mass: 0.0,
                        cached_local_com: Vec3::ZERO,
                        cached_local_inertia: SymMat3::default(),
                        mass_version: 0,
                        pending_kinematic_target: None,
                        kinematic_vel: (Vec3::ZERO, Vec3::ZERO),
                        vehicle_quiet_time: 0.0,
                    })
                } else if edit {
                    prior.as_deref().cloned()
                } else {
                    None
                };
                // Pose-only synchronization needs neither a checkpoint nor a collider clone.
                let entry = staged.as_mut().or(prior).expect("new or existing body");
                let body_id = entry.body_id;
                // If switching body type AND replacing/removing shapes (e.g. Static TriMesh -> Dynamic
                // Sphere), detach incompatible old shapes FIRST, then migrate native body type, and
                // only commit wrapper `motion` after native migration succeeds.
                if type_changed {
                    if (replacement.is_some() || !has_collider)
                        && let Some(old) = entry.collider.take()
                    {
                        for sid in old.shapes {
                            world
                                .detach_shape(sid)
                                .map_err(|_| PhysicsError3d::InvalidCollider)?;
                        }
                    }
                    world
                        .set_body_type(body_id, body_type)
                        .map_err(|_| PhysicsError3d::InvalidCollider)?;
                }

                entry.order = order;
                entry.parented_position = parented_position;
                entry.motion = motion;
                entry.pose.snap |= edited || type_changed || input.teleport;
                entry.pose.character_target = None;
                if !created {
                    if type_changed {
                        entry.kinematic_vel = (Vec3::ZERO, Vec3::ZERO);
                        entry.vehicle_quiet_time = 0.0;
                        entry.was_awake = body_type == BodyType::Dynamic;
                    }
                    if type_changed || reposition {
                        world
                            .set_body_transform(body_id, pose_tf.p, pose_tf.q)
                            .map_err(|_| PhysicsError3d::InvalidPose)?;
                        entry.pending_kinematic_target = None;
                        entry.kinematic_vel = (Vec3::ZERO, Vec3::ZERO);
                        entry.vehicle_quiet_time = 0.0;
                    } else if motion == RigidBodyMode::KinematicPosition {
                        world
                            .set_kinematic_target(body_id, pose_tf.p, pose_tf.q)
                            .map_err(|_| PhysicsError3d::InvalidPose)?;
                        entry.pending_kinematic_target = Some(from_bx_tf3(pose_tf));
                    } else if motion == RigidBodyMode::Static {
                        let current = world.body_transform(body_id);
                        let target = BodyPose3d::new(pose_tf.p, pose_tf.q);
                        if current != Some(target) {
                            world
                                .set_body_transform(body_id, pose_tf.p, pose_tf.q)
                                .map_err(|_| PhysicsError3d::InvalidPose)?;
                        }
                    }
                    if entry.ccd != ccd_enabled && body_type == BodyType::Dynamic {
                        world
                            .set_body_bullet(body_id, ccd_enabled)
                            .map_err(|_| PhysicsError3d::InvalidPose)?;
                        entry.ccd = ccd_enabled;
                    }
                }

                let mut mass_changed = created || type_changed || shape_changed;
                let density_for_shape = match mass {
                    Some(MassProperties3d {
                        mass: ColliderMass3d::Density(d),
                        ..
                    }) => d,
                    _ => 1.0,
                };

                if let Some((spec, parts, new_base_offset, mesh_residual, mesh_source)) =
                    replacement
                {
                    if let Some(old) = entry.collider.take() {
                        for sid in old.shapes {
                            world
                                .detach_shape(sid)
                                .map_err(|_| PhysicsError3d::InvalidCollider)?;
                        }
                    }
                    // Stage all mounted ShapeIds locally and roll back on partial failure so zero
                    // ShapeIds leak into `self.shape_entities`.
                    let mut staged = Vec::with_capacity(parts.len());
                    for (part_tf, sh) in parts {
                        let mut desc = ShapeDesc3d::new(sh);
                        desc.local_transform = compose_tf3(local_pose, part_tf);
                        desc.density = density_for_shape;
                        desc.friction = material.friction;
                        desc.restitution = material.restitution;
                        desc.filter = to_bx_filter(groups);
                        desc.is_sensor = input.sensor;
                        desc.enable_hit_events = true;
                        desc.user_data = user_data;
                        #[cfg(test)]
                        if self.fail_attach_at == Some(staged.len() + 1) {
                            return Err(PhysicsError3d::InvalidCollider);
                        }
                        let id = world
                            .attach_shape(body_id, desc)
                            .map_err(|_| PhysicsError3d::InvalidCollider)?;
                        staged.push(id);
                    }
                    entry.collider = Some(BaryxBodyCollider {
                        spec,
                        shapes: staged,
                        sensor: input.sensor,
                        groups,
                        material,
                        mesh_residual,
                        mesh_source,
                        base_offset: new_base_offset,
                        offset,
                        mass: None,
                    });
                } else if !has_collider {
                    if let Some(old) = entry.collider.take() {
                        for sid in old.shapes {
                            world
                                .detach_shape(sid)
                                .map_err(|_| PhysicsError3d::InvalidCollider)?;
                        }
                        entry.cached_mass = 0.0;
                        entry.cached_local_com = Vec3::ZERO;
                        entry.cached_local_inertia = SymMat3::default();
                        entry.mass_version = entry.mass_version.wrapping_add(1);
                        mass_changed = true;
                    }
                } else if let Some(col) = &mut entry.collider {
                    if col.sensor != input.sensor {
                        for &sid in &col.shapes {
                            world
                                .set_shape_sensor(sid, input.sensor)
                                .map_err(|_| PhysicsError3d::InvalidCollider)?;
                        }
                        col.sensor = input.sensor;
                        mass_changed = true;
                    }
                    if col.groups != groups {
                        let f = to_bx_filter(groups);
                        for &sid in &col.shapes {
                            world
                                .set_shape_filter(sid, f)
                                .map_err(|_| PhysicsError3d::InvalidCollider)?;
                        }
                        col.groups = groups;
                        // `set_shape_filter` calls `clear_mass_override` in baryx-3d, so re-apply
                        // custom mass/COM/inertia overrides below.
                        mass_changed = true;
                    }
                    if col.material != material {
                        for &sid in &col.shapes {
                            world
                                .set_shape_material(
                                    sid,
                                    material.friction,
                                    material.restitution,
                                    0.0,
                                )
                                .map_err(|_| PhysicsError3d::InvalidMaterial)?;
                        }
                        col.material = material;
                    }
                    if col.offset != offset {
                        let new_local = compose_tf3(offset, col.base_offset);
                        match &col.spec {
                            ColliderSpec::Primitive(p) => {
                                let extra = if body_type == BodyType::Dynamic {
                                    BaryxShape3d::from_collider(p)
                                } else {
                                    BaryxShape3d::from_collider_for_static(p)
                                }
                                .map(|b| b.local_offset)
                                .unwrap_or(Transform3::IDENTITY);
                                let combined = compose_tf3(new_local, extra);
                                for &sid in &col.shapes {
                                    world
                                        .set_shape_local_transform(sid, combined)
                                        .map_err(|_| PhysicsError3d::InvalidCollider)?;
                                }
                            }
                            ColliderSpec::Compound(c) => {
                                let bx = c.inner.baryx_compound(c.parts())?;
                                for (&sid, (part_tf, _)) in col.shapes.iter().zip(&bx.parts) {
                                    world
                                        .set_shape_local_transform(
                                            sid,
                                            compose_tf3(new_local, *part_tf),
                                        )
                                        .map_err(|_| PhysicsError3d::InvalidCollider)?;
                                }
                            }
                        }
                        col.offset = offset;
                        mass_changed = true;
                    }
                    mass_changed |= col.mass != mass;
                }

                if mass_changed {
                    if body_type == BodyType::Dynamic {
                        if let Some((m, com, inertia)) = precomputed_mass
                            && let Some(col) = &mut entry.collider
                        {
                            world
                                .set_body_mass_properties(body_id, m, to_bx_vec3(com), inertia)
                                .map_err(|_| PhysicsError3d::InvalidMassProperties)?;
                            entry.cached_mass = m;
                            entry.cached_local_com = com;
                            entry.cached_local_inertia = inertia;
                            entry.mass_version = entry.mass_version.wrapping_add(1);
                            col.mass = mass;
                        } else {
                            entry.cached_mass = 0.0;
                            entry.cached_local_com = Vec3::ZERO;
                            entry.cached_local_inertia = SymMat3::default();
                            entry.mass_version = entry.mass_version.wrapping_add(1);
                        }
                    } else {
                        let local_com = precomputed_mass.map_or(Vec3::ZERO, |(_, com, _)| com);
                        entry.cached_mass = 0.0;
                        entry.cached_local_com = local_com;
                        entry.cached_local_inertia = SymMat3::default();
                        if type_changed {
                            entry.mass_version = entry.mass_version.wrapping_add(1);
                        }
                        if let Some(col) = &mut entry.collider {
                            col.mass = mass;
                        }
                    }
                }

                Ok(staged)
            },
        )?;
        #[cfg(feature = "reelback")]
        if networked && created {
            let id = staged
                .as_ref()
                .ok_or(PhysicsError3d::NetworkIdentity)?
                .body_id;
            let key = self.network.keys[&entity];
            self.storage
                .host_mut()?
                .bind_existing_body(key, id)
                .map_err(|_| BodySyncError::RolledBack(PhysicsError3d::NetworkIdentity))?;
        }
        // Publish contact transitions and handle changes only after the native commit.
        if !created && remount {
            self.close_entity_contacts(entity, None);
        } else if let Some(sensor) = old_sensor
            && sensor != input.sensor
        {
            self.close_entity_contacts(entity, Some(sensor));
        }
        if velocity_driven {
            self.velocity_kinematics.insert(entity);
        } else {
            self.velocity_kinematics.remove(&entity);
        }
        let previous = staged.and_then(|body| self.bodies.insert(entity, body));
        let body_id = self.bodies[&entity].body_id;
        if created {
            self.body_entities.insert(body_id, entity);
        }
        if remount {
            if let Some(old) = previous.and_then(|e| e.collider) {
                for shape in old.shapes {
                    self.shape_entities.remove(&shape);
                }
            }
            if let Some(col) = &self.bodies[&entity].collider {
                for shape in &col.shapes {
                    self.shape_entities.insert(*shape, entity);
                }
            }
        }
        let entry = self.bodies.get_mut(&entity).unwrap();
        if entry.collider.is_some() && (groups.memberships.0 == 0 || groups.filters.0 == 0) {
            self.zero_mask_entities.insert(entity);
        } else {
            self.zero_mask_entities.remove(&entity);
        }
        // Synchronize sleeping state without needlessly calling `set_body_can_sleep` (which
        // wakes the connected island in baryx-3d even when the flag is unchanged).
        let sleeping = input.sleeping.copied();
        if body_type == BodyType::Dynamic && (sleeping.is_some() || entry.sleeping.is_some()) {
            let desired = sleeping.unwrap_or_default();
            let prev_can_sleep = entry.sleeping.is_none_or(|s| s.can_sleep);
            if created || type_changed || prev_can_sleep != desired.can_sleep {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .set_body_can_sleep(body_id, desired.can_sleep)
                );
            }
            let request = sleeping
                .filter(|_| type_changed || sleeping != entry.sleeping)
                .map(|s| s.sleeping);
            if !desired.can_sleep || request == Some(false) {
                checked_native!(
                    self,
                    self.storage.world_mut().set_body_sleeping(body_id, false)
                );
                entry.vehicle_quiet_time = 0.0;
            } else if request == Some(true) {
                checked_native!(
                    self,
                    self.storage.world_mut().set_body_sleeping(body_id, true)
                );
                entry.vehicle_quiet_time = 0.0;
            }
        }
        entry.sleeping = sleeping;

        // Synchronize dynamics.
        if velocity_driven {
            let velocity = input.dynamics.velocity_or_default();
            let current = self
                .storage
                .world()
                .body_velocity(body_id)
                .map(|(l, a)| Velocity3d {
                    linear: from_bx_vec3(l),
                    angular: from_bx_vec3(a),
                })
                .unwrap_or_default();
            if velocity != current {
                checked_native!(
                    self,
                    self.storage.world_mut().set_body_velocity(
                        body_id,
                        to_bx_vec3(velocity.linear),
                        to_bx_vec3(velocity.angular),
                    )
                );
            }
            return Ok(ConsumedImpulses::default());
        }
        if body_type != BodyType::Dynamic {
            return Ok(ConsumedImpulses::default());
        }

        if entry.locked_axes != locks {
            checked_native!(
                self,
                self.storage
                    .world_mut()
                    .set_body_locked_axes(body_id, to_bx_locked_axes(locks))
            );
            entry.locked_axes = locks;
        }
        let last_vel = if type_changed {
            None
        } else {
            entry.last_velocity
        };
        let authored_vel = input
            .dynamics
            .velocity_opt()
            .filter(|v| Some(*v) != last_vel);
        let current_vel = self
            .storage
            .world()
            .body_velocity(body_id)
            .map(|(l, a)| Velocity3d {
                linear: from_bx_vec3(l),
                angular: from_bx_vec3(a),
            })
            .unwrap_or_default();
        let mut desired_vel = authored_vel.unwrap_or(current_vel);
        locks.constrain_velocity(&mut desired_vel);
        if desired_vel != current_vel {
            checked_native!(
                self,
                self.storage.world_mut().set_body_velocity(
                    body_id,
                    to_bx_vec3(desired_vel.linear),
                    to_bx_vec3(desired_vel.angular),
                )
            );
            entry.vehicle_quiet_time = 0.0;
        }
        if entry.damping != (damping.linear, damping.angular) {
            entry.damping = (damping.linear, damping.angular);
            checked_native!(
                self,
                self.storage
                    .world_mut()
                    .set_body_damping(body_id, init_damping.0, init_damping.1)
            );
            entry.applied_damping = init_damping;
            entry.vehicle_quiet_time = 0.0;
        }
        if entry.gravity_scale != gravity_scale {
            checked_native!(
                self,
                self.storage
                    .world_mut()
                    .set_body_gravity_scale(body_id, gravity_scale)
            );
            entry.gravity_scale = gravity_scale;
            entry.applied_gravity_scale = gravity_scale;
            entry.vehicle_quiet_time = 0.0;
        }

        let force = input.dynamics.force_or_default();
        let step_force = input.dynamics.step_force_or_default();
        let force_at_point = input.dynamics.force_at_point_or_default();
        let body_pose = self
            .storage
            .world()
            .body_transform(body_id)
            .unwrap_or(BodyPose3d::new(pose_tf.p, pose_tf.q));
        let world_com =
            from_bx_vec3(body_pose.p + body_pose.q.rotate(to_bx_vec3(entry.cached_local_com)));
        let lever = force_at_point.point - world_com;
        let user_force = force.force + force_at_point.force;
        let user_torque = force.torque + lever.cross(force_at_point.force);
        if !(user_force + step_force.force).is_finite()
            || !(user_torque + step_force.torque).is_finite()
        {
            return Err(BodySyncError::Invalid(PhysicsError3d::InvalidForce));
        }
        entry.user_force = user_force;
        entry.user_torque = user_torque;
        entry.step_force = step_force;
        let step_force_consumed = step_force != StepForce3d::default();
        let impulse = input
            .dynamics
            .impulse_opt()
            .filter(|i| *i != ExternalImpulse3d::default());
        let impulse_at_point = input
            .dynamics
            .impulse_at_point_opt()
            .filter(|i| i.impulse != Vec3::ZERO);
        if entry.cached_mass <= 0.0 {
            return Ok(ConsumedImpulses {
                step_force: step_force_consumed,
                ..ConsumedImpulses::default()
            });
        }
        if let Some(imp) = impulse_at_point {
            let lever = imp.point - world_com;
            if !lever.cross(imp.impulse).is_finite() {
                return Err(BodySyncError::Invalid(PhysicsError3d::InvalidImpulse));
            }
            checked_native!(
                self,
                self.storage.world_mut().apply_impulse_at_point(
                    body_id,
                    to_bx_vec3(imp.impulse),
                    to_bx_vec3(imp.point),
                )
            );
            entry.vehicle_quiet_time = 0.0;
        }
        if let Some(imp) = impulse {
            if imp.impulse != Vec3::ZERO {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .apply_impulse(body_id, to_bx_vec3(imp.impulse))
                );
            }
            if imp.torque_impulse != Vec3::ZERO {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .apply_angular_impulse(body_id, to_bx_vec3(imp.torque_impulse))
                );
            }
            entry.vehicle_quiet_time = 0.0;
        }
        Ok(ConsumedImpulses {
            center: impulse.is_some(),
            at_point: impulse_at_point.is_some(),
            step_force: step_force_consumed,
        })
    }

    fn compute_spring_softness(&self, spec: Joint3d, stiffness: f32, damping: f32) -> (f32, f32) {
        let inv_mass = |entity: Entity| -> f32 {
            self.bodies
                .get(&entity)
                .filter(|e| e.motion == RigidBodyMode::Dynamic && e.cached_mass > 0.0)
                .map_or(0.0, |e| 1.0 / e.cached_mass)
        };
        let inv_sum = inv_mass(spec.first) + inv_mass(spec.second);
        let eff_mass = if inv_sum > 0.0 {
            (1.0 / inv_sum).max(1.0e-6)
        } else {
            1.0
        };
        let omega = (stiffness / eff_mass).sqrt();
        let hertz = (omega / TAU).clamp(0.01, 120.0);
        let damping_ratio = (damping / (2.0 * (stiffness * eff_mass).sqrt())).clamp(0.0, 10.0);
        (hertz, damping_ratio)
    }

    #[allow(clippy::too_many_arguments)]
    fn compute_axis_motor_drive(
        &self,
        spec: Joint3d,
        body_a: BodyId,
        body_b: BodyId,
        anchor_a: BxVec3,
        rot_a: BxQuat,
        anchor_b: BxVec3,
        rot_b: BxQuat,
        m: JointMotor3d,
    ) -> JointDrive3d {
        let pa_tf = self
            .storage
            .world()
            .body_transform(body_a)
            .unwrap_or(BodyPose3d::new(BxVec3::ZERO, BxQuat::IDENTITY));
        let pb_tf = self
            .storage
            .world()
            .body_transform(body_b)
            .unwrap_or(BodyPose3d::new(BxVec3::ZERO, BxQuat::IDENTITY));
        let (lin_a, ang_a) = self
            .storage
            .world()
            .body_velocity(body_a)
            .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
        let (lin_b, ang_b) = self
            .storage
            .world()
            .body_velocity(body_b)
            .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
        let qa = from_bx_quat(pa_tf.q) * from_bx_quat(rot_a);
        let qb = from_bx_quat(pb_tf.q) * from_bx_quat(rot_b);
        let axis = qa * Vec3::X;

        match spec.kind {
            JointKind3d::Revolute { .. } => {
                let current_vel = (from_bx_vec3(ang_b) - from_bx_vec3(ang_a)).dot(axis);
                if m.stiffness > 0.0 {
                    let rel = qa.conjugate() * qb;
                    let current = 2.0 * rel.x.atan2(rel.w);
                    let err = ((f64::from(m.target_pos) - f64::from(current)
                        + std::f64::consts::PI)
                        .rem_euclid(std::f64::consts::TAU)
                        - std::f64::consts::PI) as f32;
                    let speed = m.target_vel + err * (m.stiffness / m.damping.max(1.0)).min(60.0);
                    JointDrive3d {
                        speed,
                        max_effort: m.max_force,
                    }
                } else {
                    let effort = if m.damping > 0.0 {
                        (m.damping * (m.target_vel - current_vel).abs()).min(m.max_force)
                    } else {
                        0.0
                    };
                    JointDrive3d {
                        speed: m.target_vel,
                        max_effort: effort,
                    }
                }
            }
            JointKind3d::Prismatic { .. } => {
                let wa = from_bx_vec3(pa_tf.p + pa_tf.q.rotate(anchor_a));
                let wb = from_bx_vec3(pb_tf.p + pb_tf.q.rotate(anchor_b));
                let com_a = self
                    .bodies
                    .get(&spec.first)
                    .map_or(Vec3::ZERO, |e| e.cached_local_com);
                let com_b = self
                    .bodies
                    .get(&spec.second)
                    .map_or(Vec3::ZERO, |e| e.cached_local_com);
                let world_com_a = from_bx_vec3(pa_tf.p + pa_tf.q.rotate(to_bx_vec3(com_a)));
                let world_com_b = from_bx_vec3(pb_tf.p + pb_tf.q.rotate(to_bx_vec3(com_b)));
                let va = from_bx_vec3(lin_a) + from_bx_vec3(ang_a).cross(wa - world_com_a);
                let vb = from_bx_vec3(lin_b) + from_bx_vec3(ang_b).cross(wb - world_com_b);
                let current_vel = (vb - va).dot(axis);
                if m.stiffness > 0.0 {
                    let current = (wb - wa).dot(axis);
                    let err = m.target_pos - current;
                    let speed = m.target_vel + err * (m.stiffness / m.damping.max(1.0)).min(60.0);
                    JointDrive3d {
                        speed,
                        max_effort: m.max_force,
                    }
                } else {
                    let effort = if m.damping > 0.0 {
                        (m.damping * (m.target_vel - current_vel).abs()).min(m.max_force)
                    } else {
                        0.0
                    };
                    JointDrive3d {
                        speed: m.target_vel,
                        max_effort: effort,
                    }
                }
            }
            _ => JointDrive3d {
                speed: m.target_vel,
                max_effort: m.max_force,
            },
        }
    }

    fn synchronize_joints(&mut self, joints: &JointInputs) {
        self.joint_errors.clear();
        let mut to_remove: Vec<Entity> = self
            .joints
            .keys()
            .copied()
            .filter(|&owner| !joints.contains(owner))
            .collect();
        to_remove.sort_unstable_by_key(|owner| registration_order(self.joints[owner].order));
        for owner in to_remove {
            if let Some(entry) = self.joints.remove(&owner) {
                checked_native!(self, self.storage.world_mut().destroy_joint(entry.joint_id));
            }
        }

        let mut ordered: Vec<(EntityOrderKey, Entity)> = joints
            .iter()
            .map(|(owner, _, _, id)| (EntityOrderKey::new(owner, id), owner))
            .collect();
        #[cfg(feature = "reelback")]
        for (order, owner) in &mut ordered {
            *order = self.network.order(*owner, *order);
        }
        ordered.sort_unstable_by_key(|&(order, _)| registration_order(order));

        for (order, owner) in ordered {
            let Ok((_, &joint, motor, _)) = joints.get(owner) else {
                continue;
            };
            #[cfg(feature = "reelback")]
            if self.storage.host().is_some() {
                if self.network.parked.contains_key(&joint.first)
                    || self.network.parked.contains_key(&joint.second)
                {
                    continue;
                }
                if !self.network.keys.contains_key(&owner) {
                    self.failure = Some(PhysicsError3d::NetworkIdentity);
                    return;
                }
            }
            let motor = motor.copied();
            let current_endpoints = self
                .bodies
                .get(&joint.first)
                .zip(self.bodies.get(&joint.second))
                .map(|(a, b)| ((a.body_id, b.body_id), (a.mass_version, b.mass_version)));
            let mut update_spring: Option<(JointId, f32, f32, (u64, u64))> = None;
            let mut update_drive: Option<(JointId, JointDrive3d)> = None;
            let needs_recreate = if let (Some(entry), Some((endpoint_bodies, mass_versions))) =
                (self.joints.get(&owner), current_endpoints)
            {
                if entry.spec == joint
                    && entry.motor == motor
                    && entry.endpoint_bodies == endpoint_bodies
                {
                    if let JointKind3d::Spring {
                        stiffness, damping, ..
                    } = joint.kind
                        && entry.endpoint_mass_versions != mass_versions
                    {
                        let (hertz, zeta) = self.compute_spring_softness(joint, stiffness, damping);
                        update_spring = Some((entry.joint_id, hertz, zeta, mass_versions));
                    }
                    if let Some(m) = motor
                        && matches!(
                            joint.kind,
                            JointKind3d::Revolute { .. } | JointKind3d::Prismatic { .. }
                        )
                        && let Some(desc) = self.storage.world().joint_desc(entry.joint_id).copied()
                    {
                        let drive = self.compute_axis_motor_drive(
                            joint,
                            desc.body_a,
                            desc.body_b,
                            desc.frame.local_anchor_a,
                            desc.frame.local_rot_a,
                            desc.frame.local_anchor_b,
                            desc.frame.local_rot_b,
                            m,
                        );
                        let current_drive = match desc.kind {
                            BxJointKind3d::Revolute(_, d) | BxJointKind3d::Prismatic(_, d) => d,
                            _ => None,
                        };
                        if current_drive != Some(drive) {
                            update_drive = Some((entry.joint_id, drive));
                        }
                    }
                    false
                } else {
                    true
                }
            } else {
                true
            };
            if !needs_recreate {
                if let Some(entry) = self.joints.get_mut(&owner) {
                    entry.order = order;
                }
                if let Some((jid, hertz, zeta, versions)) = update_spring {
                    checked_native!(
                        self,
                        self.storage
                            .world_mut()
                            .set_joint_softness(jid, hertz, zeta)
                    );
                    if let Some(entry) = self.joints.get_mut(&owner) {
                        entry.endpoint_mass_versions = versions;
                    }
                }
                if let Some((jid, drive)) = update_drive {
                    checked_native!(
                        self,
                        self.storage.world_mut().set_joint_drive(jid, Some(drive))
                    );
                }
                continue;
            }
            if let Some(old) = self.joints.remove(&owner) {
                checked_native!(self, self.storage.world_mut().destroy_joint(old.joint_id));
            }
            match self.insert_joint(joint, motor, order) {
                Ok(entry) => {
                    self.joints.insert(owner, entry);
                }
                Err(error) => {
                    self.joint_errors.insert(owner, error);
                }
            }
        }
    }

    fn insert_joint(
        &mut self,
        spec: Joint3d,
        motor: Option<JointMotor3d>,
        order: EntityOrderKey,
    ) -> Result<BaryxJointEntry, PhysicsError3d> {
        if spec.first == spec.second {
            return Err(PhysicsError3d::JointSameBody);
        }
        let (body_a, mass_ver_a) = self
            .bodies
            .get(&spec.first)
            .map(|b| (b.body_id, b.mass_version))
            .ok_or(PhysicsError3d::JointBodyUnavailable(spec.first))?;
        let (body_b, mass_ver_b) = self
            .bodies
            .get(&spec.second)
            .map(|b| (b.body_id, b.mass_version))
            .ok_or(PhysicsError3d::JointBodyUnavailable(spec.second))?;

        let local_axis = unit_vector(spec.local_axis).ok_or(PhysicsError3d::InvalidJoint)?;
        let alignment = Quat::from_rotation_arc(Vec3::X, local_axis);
        let has_axis = matches!(
            spec.kind,
            JointKind3d::Revolute { .. } | JointKind3d::Prismatic { .. } | JointKind3d::Spherical
        );
        let align_frame = |pose: PhysicsPose3d| -> Result<(BxVec3, BxQuat), PhysicsError3d> {
            let tf = to_bx_tf3(pose).map_err(|_| PhysicsError3d::InvalidJoint)?;
            let rot = if has_axis {
                to_bx_quat(from_bx_quat(tf.q) * alignment)
            } else {
                tf.q
            };
            Ok((tf.p, rot))
        };
        let (anchor_a, rot_a) = align_frame(spec.first_frame)?;
        let (anchor_b, rot_b) = align_frame(spec.second_frame)?;

        if let Some(m) = motor
            && (!has_axis
                || !m.target_pos.is_finite()
                || !m.target_vel.is_finite()
                || ![m.stiffness, m.damping, m.max_force]
                    .into_iter()
                    .all(nonnegative_finite))
        {
            return Err(PhysicsError3d::InvalidJoint);
        }
        if let Some(angle) = spec.cone_limit
            && (spec.kind != JointKind3d::Spherical || !(0.0..=PI).contains(&angle))
        {
            return Err(PhysicsError3d::InvalidJoint);
        }

        let mut hertz = 0.0;
        let mut damping_ratio = 1.0;

        let kind = match spec.kind {
            JointKind3d::Fixed => BxJointKind3d::Fixed,
            JointKind3d::Spherical => {
                if spec.cone_limit.is_some() || motor.is_some() {
                    let cone = spec.cone_limit.unwrap_or(PI);
                    let mut st = SwingTwistJoint3d::new(cone, cone, -PI, PI);
                    if let Some(m) = motor {
                        let target_q = to_bx_quat(Quat::from_rotation_x(m.target_pos));
                        let freq = if m.stiffness > 0.0 {
                            (m.stiffness.sqrt() / TAU).clamp(0.01, 60.0)
                        } else {
                            0.0
                        };
                        let zeta = if m.stiffness > 0.0 {
                            (m.damping / (2.0 * m.stiffness.sqrt())).clamp(0.0, 10.0)
                        } else {
                            1.0
                        };
                        let twist_spring = AngularMotorSpring3d::new(freq, zeta, m.max_force);
                        st = st.with_motor(AngularMotor3d::position_and_velocity(
                            target_q,
                            BxVec3::new(m.target_vel, 0.0, 0.0),
                            AngularMotorSpring3d::OFF,
                            twist_spring,
                        ));
                    }
                    BxJointKind3d::SwingTwist(st)
                } else {
                    BxJointKind3d::Spherical
                }
            }
            JointKind3d::Revolute { limits } => {
                let lim = match limits {
                    Some([min, max]) => {
                        if !min.is_finite() || !max.is_finite() || min > max {
                            return Err(PhysicsError3d::InvalidJoint);
                        }
                        Some((min, max))
                    }
                    None => None,
                };
                let drive = motor.map(|m| {
                    self.compute_axis_motor_drive(
                        spec, body_a, body_b, anchor_a, rot_a, anchor_b, rot_b, m,
                    )
                });
                BxJointKind3d::Revolute(lim, drive)
            }
            JointKind3d::Prismatic { limits } => {
                let lim = match limits {
                    Some([min, max]) => {
                        if !min.is_finite() || !max.is_finite() || min > max {
                            return Err(PhysicsError3d::InvalidJoint);
                        }
                        Some((min, max))
                    }
                    None => None,
                };
                let drive = motor.map(|m| {
                    self.compute_axis_motor_drive(
                        spec, body_a, body_b, anchor_a, rot_a, anchor_b, rot_b, m,
                    )
                });
                BxJointKind3d::Prismatic(lim, drive)
            }
            JointKind3d::Spring {
                rest_length,
                stiffness,
                damping,
            } => {
                if !positive_finite(rest_length)
                    || !positive_finite(stiffness)
                    || !nonnegative_finite(damping)
                {
                    return Err(PhysicsError3d::InvalidJoint);
                }
                (hertz, damping_ratio) = self.compute_spring_softness(spec, stiffness, damping);
                BxJointKind3d::Distance(rest_length, rest_length)
            }
        };

        let mut desc = JointDesc3d::new(
            body_a,
            body_b,
            JointFrame3d {
                local_anchor_a: anchor_a,
                local_anchor_b: anchor_b,
                local_rot_a: rot_a,
                local_rot_b: rot_b,
            },
            kind,
        );
        desc.hertz = hertz;
        desc.zeta = damping_ratio;
        desc.collide_connected = spec.contacts_enabled;
        desc.break_force = None;
        desc.break_torque = None;
        desc.user_data = 0;
        let joint_id = self
            .storage
            .world_mut()
            .create_joint(desc)
            .map_err(|_| PhysicsError3d::InvalidJoint)?;
        Ok(BaryxJointEntry {
            joint_id,
            order,
            spec,
            motor,
            endpoint_bodies: (body_a, body_b),
            endpoint_mass_versions: (mass_ver_a, mass_ver_b),
        })
    }

    fn collect_active_areas<'a>(
        &mut self,
        inputs: &'a AreaInputs,
    ) -> Vec<(Entity, &'a PhysicsArea3d)> {
        self.areas.errors.clear();
        let mut active = Vec::new();
        for (entity, settings) in &inputs.areas {
            if !settings.is_valid() {
                self.areas
                    .errors
                    .insert(entity, PhysicsError3d::InvalidPhysicsArea);
                continue;
            }
            if !self.is_sensor_entity(entity) {
                self.areas
                    .errors
                    .insert(entity, PhysicsError3d::AreaRequiresSensor);
                continue;
            }
            if settings.enabled {
                active.push((entity, settings));
            }
        }
        active.sort_unstable_by_key(|&(entity, settings)| {
            (Reverse(settings.priority), self.entity_order(entity))
        });
        active
    }

    fn entity_world_aabb(&self, entity: Entity) -> Option<Aabb3> {
        let entry = self.bodies.get(&entity)?;
        let col = entry.collider.as_ref()?;
        let body_pose = self.storage.world().body_transform(entry.body_id)?;
        let body_tf = Transform3 {
            p: body_pose.p,
            q: body_pose.q,
        };
        let local = compose_tf3(col.offset, col.base_offset);
        let world_tf = compose_tf3(body_tf, local);
        match &col.spec {
            ColliderSpec::Primitive(p) => {
                let bx = BaryxShape3d::from_collider_for_static(p).ok()?;
                Some(bx.compute_aabb(world_tf))
            }
            ColliderSpec::Compound(c) => {
                let bx = c.inner.baryx_compound(c.parts()).ok()?;
                Some(bx.compute_aabb(world_tf))
            }
        }
    }

    #[allow(clippy::type_complexity)]
    fn collide_entity_pair(
        &self,
        a: Entity,
        b: Entity,
    ) -> Option<(Vec3, Vec3, f32, Vec<(ShapeId, ShapeId)>)> {
        let entry_a = self.bodies.get(&a)?;
        let entry_b = self.bodies.get(&b)?;
        let col_a = entry_a.collider.as_ref()?;
        let col_b = entry_b.collider.as_ref()?;
        let pose_a = self.storage.world().body_transform(entry_a.body_id)?;
        let pose_b = self.storage.world().body_transform(entry_b.body_id)?;
        let tf_body_a = Transform3 {
            p: pose_a.p,
            q: pose_a.q,
        };
        let tf_body_b = Transform3 {
            p: pose_b.p,
            q: pose_b.q,
        };
        let mut best: Option<(Vec3, Vec3, f32)> = None;
        let mut overlapping_shapes = Vec::new();
        for &sa in &col_a.shapes {
            let Some(desc_a) = self.storage.world().shape(sa) else {
                continue;
            };
            let tf_a = compose_tf3(tf_body_a, desc_a.local_transform);
            for &sb in &col_b.shapes {
                let Some(desc_b) = self.storage.world().shape(sb) else {
                    continue;
                };
                let tf_b = compose_tf3(tf_body_b, desc_b.local_transform);
                let m = collide_shapes_3d(
                    &desc_a.shape,
                    tf_a,
                    &desc_b.shape,
                    tf_b,
                    0.0,
                    SimdMode::Auto,
                );
                let normal = from_bx_vec3(m.normal);
                let mut pair_hit = false;
                for p in m.points() {
                    if p.separation <= 0.0 {
                        pair_hit = true;
                        let pen = (-p.separation).max(0.0);
                        let pt = from_bx_vec3(p.point);
                        if best.is_none_or(|(_, _, prev_pen)| pen > prev_pen) {
                            best = Some((pt, normal, pen));
                        }
                    }
                }
                if pair_hit {
                    overlapping_shapes.push(canonical_shape_pair(sa, sb));
                }
            }
        }
        best.map(|(pt, n, pen)| (pt, n, pen, overlapping_shapes))
    }

    fn pair_groups_and_joints_allow(&self, a: Entity, b: Entity) -> bool {
        let (Some(ea), Some(eb)) = (self.bodies.get(&a), self.bodies.get(&b)) else {
            return false;
        };
        let (Some(ca), Some(cb)) = (ea.collider.as_ref(), eb.collider.as_ref()) else {
            return false;
        };
        if (ca.groups.memberships.0 & cb.groups.filters.0) == 0
            || (cb.groups.memberships.0 & ca.groups.filters.0) == 0
        {
            return false;
        }
        !self.joints.values().any(|j| {
            !j.spec.contacts_enabled
                && ((j.spec.first == a && j.spec.second == b)
                    || (j.spec.first == b && j.spec.second == a))
        })
    }

    #[allow(clippy::type_complexity)]
    fn collect_kinematic_solid_contacts(
        &mut self,
    ) -> HashMap<(Entity, Entity), (ContactPair<Vec3>, Vec<(ShapeId, ShapeId)>)> {
        let mut pairs = HashMap::new();
        let non_dynamic_mask =
            (1u8 << (BodyType::Static as u8)) | (1u8 << (BodyType::Kinematic as u8));
        for (&entity, entry) in &self.bodies {
            if !matches!(
                entry.motion,
                RigidBodyMode::KinematicPosition | RigidBodyMode::KinematicVelocity
            ) {
                continue;
            }
            let Some(col) = entry.collider.as_ref() else {
                continue;
            };
            if col.sensor {
                continue;
            }
            let Some(bounds) = self.entity_world_aabb(entity) else {
                continue;
            };
            let qf = QueryFilter3d {
                body_types: non_dynamic_mask,
                collision: to_bx_filter(col.groups),
                sensor_mode: SensorMode::Exclude,
                exclude_body: Some(entry.body_id),
                ..QueryFilter3d::ALL
            };
            let mut candidates = Vec::new();
            checked_native!(
                self,
                self.storage.world().query_aabb(bounds, qf, &mut candidates)
            );
            let mut visited = EntityHashSet::default();
            for sid in candidates {
                let Some(&other) = self.shape_entities.get(&sid) else {
                    continue;
                };
                if other == entity || !visited.insert(other) {
                    continue;
                }
                let Some(other_entry) = self.bodies.get(&other) else {
                    continue;
                };
                if other_entry.motion == RigidBodyMode::Dynamic || self.is_sensor_entity(other) {
                    continue;
                }
                let (a, b) = if self.entity_order(entity) <= self.entity_order(other) {
                    (entity, other)
                } else {
                    (other, entity)
                };
                if pairs.contains_key(&(a, b)) || !self.pair_groups_and_joints_allow(a, b) {
                    continue;
                }
                if let Some((point, normal, penetration, shape_pairs)) =
                    self.collide_entity_pair(a, b)
                {
                    pairs.insert(
                        (a, b),
                        (
                            ContactPair {
                                a,
                                b,
                                point,
                                normal,
                                penetration,
                                is_sensor: false,
                            },
                            shape_pairs,
                        ),
                    );
                }
            }
        }
        pairs
    }

    #[allow(clippy::type_complexity)]
    fn collect_sensor_overlaps(
        &mut self,
    ) -> HashMap<(Entity, Entity), (ContactPair<Vec3>, Vec<(ShapeId, ShapeId)>)> {
        let mut pairs = HashMap::new();
        for (&entity, entry) in &self.bodies {
            let Some(col) = entry.collider.as_ref() else {
                continue;
            };
            if !col.sensor {
                continue;
            }
            let Some(bounds) = self.entity_world_aabb(entity) else {
                continue;
            };
            let qf = QueryFilter3d {
                collision: to_bx_filter(col.groups),
                sensor_mode: SensorMode::Include,
                exclude_body: Some(entry.body_id),
                ..QueryFilter3d::ALL
            };
            let mut candidates = Vec::new();
            checked_native!(
                self,
                self.storage.world().query_aabb(bounds, qf, &mut candidates)
            );
            let mut visited = EntityHashSet::default();
            for sid in candidates {
                let Some(&other) = self.shape_entities.get(&sid) else {
                    continue;
                };
                if other == entity || !visited.insert(other) {
                    continue;
                }
                let Some(other_entry) = self.bodies.get(&other) else {
                    continue;
                };
                // Static-static sensor pairs do not trigger solver events.
                if entry.motion == RigidBodyMode::Static
                    && other_entry.motion == RigidBodyMode::Static
                {
                    continue;
                }
                let (a, b) = if self.entity_order(entity) <= self.entity_order(other) {
                    (entity, other)
                } else {
                    (other, entity)
                };
                if pairs.contains_key(&(a, b)) || !self.pair_groups_and_joints_allow(a, b) {
                    continue;
                }
                if let Some((point, normal, penetration, shape_pairs)) =
                    self.collide_entity_pair(a, b)
                {
                    pairs.insert(
                        (a, b),
                        (
                            ContactPair {
                                a,
                                b,
                                point,
                                normal,
                                penetration,
                                is_sensor: true,
                            },
                            shape_pairs,
                        ),
                    );
                }
            }
        }
        pairs
    }

    fn refresh_rebase_contacts(&mut self) {
        let current_kinematic = self.collect_kinematic_solid_contacts();
        let current_sensors = self.collect_sensor_overlaps();
        let mut ordered_kin: Vec<_> = current_kinematic.values().cloned().collect();
        ordered_kin.sort_unstable_by_key(|(pair, _)| {
            (
                self.entity_order(pair.a),
                self.entity_order(pair.b),
                pair.is_sensor,
            )
        });
        for (pair, shape_pairs) in ordered_kin {
            let (ca, cb) = canonical_entity_pair(pair.a, pair.b);
            self.active_shape_pairs
                .insert((ca, cb, false), shape_pairs.into_iter().collect());
            self.pending_rebase_contacts
                .extend(self.active_contacts.transition(pair, true));
        }
        let mut ordered_sensors: Vec<_> = current_sensors.values().cloned().collect();
        ordered_sensors.sort_unstable_by_key(|(pair, _)| {
            (
                self.entity_order(pair.a),
                self.entity_order(pair.b),
                pair.is_sensor,
            )
        });
        for (pair, shape_pairs) in ordered_sensors {
            let (ca, cb) = canonical_entity_pair(pair.a, pair.b);
            self.active_shape_pairs
                .insert((ca, cb, true), shape_pairs.into_iter().collect());
            self.pending_rebase_contacts
                .extend(self.active_contacts.transition(pair, true));
        }
        let mut stale: Vec<ContactPair<Vec3>> = self
            .active_contacts
            .values()
            .copied()
            .filter(|pair| {
                if pair.is_sensor {
                    !current_sensors.contains_key(&(pair.a, pair.b))
                } else {
                    let a_dyn = self
                        .bodies
                        .get(&pair.a)
                        .is_some_and(|e| e.motion == RigidBodyMode::Dynamic);
                    let b_dyn = self
                        .bodies
                        .get(&pair.b)
                        .is_some_and(|e| e.motion == RigidBodyMode::Dynamic);
                    !a_dyn && !b_dyn && !current_kinematic.contains_key(&(pair.a, pair.b))
                }
            })
            .collect();
        stale.sort_unstable_by_key(|pair| {
            (
                self.entity_order(pair.a),
                self.entity_order(pair.b),
                pair.is_sensor,
            )
        });
        for pair in stale {
            let (ca, cb) = canonical_entity_pair(pair.a, pair.b);
            self.active_shape_pairs.remove(&(ca, cb, pair.is_sensor));
            self.pending_rebase_contacts
                .extend(self.active_contacts.transition(pair, false));
        }
        self.sort_pending_rebase_contacts();
    }

    #[allow(clippy::type_complexity)]
    fn sample_areas<'a>(
        &mut self,
        active: &[(Entity, &'a PhysicsArea3d)],
        messages: &mut Vec<PhysicsAreaEvent3d>,
        mut overlapping: Option<
            &mut BTreeMap<(EntityOrderKey, Entity), Vec<(Entity, &'a PhysicsArea3d)>>,
        >,
    ) {
        let dyn_filter = QueryFilter3d {
            body_types: 1 << (BodyType::Dynamic as u8),
            sensor_mode: SensorMode::Exclude,
            ..QueryFilter3d::ALL
        };
        for &(area_entity, settings) in active {
            let Some(area_entry) = self.bodies.get(&area_entity) else {
                continue;
            };
            let Some(area_col) = area_entry.collider.as_ref() else {
                continue;
            };
            let Some(area_pose) = self.storage.world().body_transform(area_entry.body_id) else {
                continue;
            };
            let area_body_tf = Transform3 {
                p: area_pose.p,
                q: area_pose.q,
            };
            let qf = QueryFilter3d {
                collision: to_bx_filter(area_col.groups),
                exclude_body: Some(area_entry.body_id),
                ..dyn_filter
            };
            let mut candidates = Vec::new();
            let mut needs_exact_check = false;
            for &sid in &area_col.shapes {
                let Some(desc) = self.storage.world().shape(sid) else {
                    continue;
                };
                let world_tf = compose_tf3(area_body_tf, desc.local_transform);
                if desc.shape.is_concave() {
                    needs_exact_check = true;
                    let bounds = desc.shape.world_aabb(world_tf);
                    let mut part_hits = Vec::new();
                    checked_native!(
                        self,
                        self.storage.world().query_aabb(bounds, qf, &mut part_hits)
                    );
                    candidates.extend(part_hits);
                } else {
                    let mut part_hits = Vec::new();
                    checked_native!(
                        self,
                        self.storage.world().overlap_shape(
                            &desc.shape,
                            BodyPose3d::new(world_tf.p, world_tf.q),
                            qf,
                            &mut part_hits,
                        )
                    );
                    candidates.extend(part_hits);
                }
            }
            let mut visited = EntityHashSet::default();
            for sid in candidates {
                let Some(&body_entity) = self.shape_entities.get(&sid) else {
                    continue;
                };
                if body_entity == area_entity || !visited.insert(body_entity) {
                    continue;
                }
                let Some(body_entry) = self.bodies.get(&body_entity) else {
                    continue;
                };
                if body_entry.motion != RigidBodyMode::Dynamic {
                    continue;
                }
                let Some(body_col) = body_entry.collider.as_ref() else {
                    continue;
                };
                if body_col.groups.memberships.0 & settings.affected_layers.0 == 0 {
                    continue;
                }
                if needs_exact_check && self.collide_entity_pair(area_entity, body_entity).is_none()
                {
                    continue;
                }
                self.areas.overlaps.sample(area_entity, body_entity);
                if let Some(map) = overlapping.as_deref_mut() {
                    map.entry((self.entity_order(body_entity), body_entity))
                        .or_default()
                        .push((area_entity, settings));
                }
            }
        }
        let bodies = &self.bodies;
        let retired = &self.retired_order;
        let order = |e: Entity| {
            bodies
                .get(&e)
                .map(|b| b.order)
                .or_else(|| retired.get(&e).copied())
                .unwrap_or(EntityOrderKey::Runtime(e))
        };
        self.areas.overlaps.finish_sample(
            |area, body| (order(area), order(body)),
            |area, body, entered| {
                messages.push(if entered {
                    PhysicsAreaEvent3d::Entered { area, body }
                } else {
                    PhysicsAreaEvent3d::Exited { area, body }
                });
            },
        );
    }

    #[allow(clippy::type_complexity)]
    fn apply_areas(
        &mut self,
        active: &[(Entity, &PhysicsArea3d)],
        origin_y: f64,
        messages: &mut Vec<PhysicsAreaEvent3d>,
    ) -> (EntityHashMap<(f32, f32, f32)>, EntityHashMap<Vec3>) {
        let mut overlapping = BTreeMap::new();
        self.sample_areas(active, messages, Some(&mut overlapping));
        let mut area_overrides: EntityHashMap<(f32, f32, f32)> = EntityHashMap::default();
        let mut area_forces: EntityHashMap<Vec3> = EntityHashMap::default();
        for ((_, entity), areas) in overlapping {
            let Some(entry) = self.bodies.get(&entity) else {
                continue;
            };
            let body_id = entry.body_id;
            let mass = entry.cached_mass;
            let orig_grav = entry.gravity_scale;
            let (orig_lin, orig_ang) = entry.damping;
            let body_pose = self
                .storage
                .world()
                .body_transform(body_id)
                .unwrap_or(BodyPose3d::new(BxVec3::ZERO, BxQuat::IDENTITY));
            let world_com =
                from_bx_vec3(body_pose.p + body_pose.q.rotate(to_bx_vec3(entry.cached_local_com)));
            let body_bounds = self
                .entity_world_aabb(entity)
                .unwrap_or(Aabb3::new(body_pose.p, body_pose.p));

            let mut gravity = AreaProperty::default();
            let mut lin_damp = AreaProperty::default();
            let mut ang_damp = AreaProperty::default();
            let mut wind = Vec3::ZERO.as_dvec3();
            let mut fluid = FluidEffects::default();

            for &(area_entity, settings) in &areas {
                if gravity.accepts(settings.gravity_mode)
                    && (settings.gravity.is_some() || settings.point_gravity.is_some())
                {
                    let mut accel = settings.gravity.unwrap_or_default().as_dvec3();
                    if let Some(pg) = settings.point_gravity {
                        let area_pose = self
                            .bodies
                            .get(&area_entity)
                            .and_then(|e| self.storage.world().body_transform(e.body_id))
                            .unwrap_or(BodyPose3d::new(BxVec3::ZERO, BxQuat::IDENTITY));
                        let radial_center = from_bx_vec3(area_pose.p).as_dvec3()
                            + from_bx_quat(area_pose.q).as_dquat() * pg.center_offset.as_dvec3();
                        let delta = radial_center - world_com.as_dvec3();
                        let dist = delta.length();
                        if dist > 0.0 {
                            accel += delta / dist
                                * point_acceleration(
                                    pg.strength,
                                    pg.unit_distance,
                                    pg.min_distance,
                                    dist,
                                );
                        }
                    }
                    gravity.contribute(settings.gravity_mode, accel);
                }
                if let Some(d) = settings.linear_damping {
                    lin_damp.contribute(settings.linear_damping_mode, f64::from(d));
                }
                if let Some(d) = settings.angular_damping {
                    ang_damp.contribute(settings.angular_damping_mode, f64::from(d));
                }
                wind += settings.wind_acceleration.as_dvec3();
                if let Some(b) = settings.buoyancy {
                    let area_bounds = self.entity_world_aabb(area_entity);
                    let surface_y = b.surface_y.map_or_else(
                        || area_bounds.map_or(0.0, |a| a.max.y),
                        |abs_y| (f64::from(abs_y) - origin_y) as f32,
                    );
                    let frac = submerged_fraction(body_bounds.min.y, body_bounds.max.y, surface_y);
                    fluid.contribute(frac, b.fluid_density, b.linear_drag, b.angular_drag);
                }
            }

            let baseline = self.gravity.as_dvec3() * f64::from(orig_grav);
            let resolved = gravity.resolve(baseline);
            let mut extra_force = (resolved.unwrap_or_default() + wind) * f64::from(mass);
            extra_force = fluid.apply_buoyancy(extra_force, resolved.unwrap_or(baseline), || {
                entry.collider.as_ref().map_or(0.0, |col| {
                    let col_local = compose_tf3(col.offset, col.base_offset);
                    match &col.spec {
                        ColliderSpec::Primitive(p) => BaryxShape3d::from_collider(p)
                            .map_or(0.0, |b| f64::from(b.unit_mass_properties(col_local).0)),
                        ColliderSpec::Compound(c) => c
                            .inner
                            .baryx_compound(c.parts())
                            .map_or(0.0, |b| f64::from(b.unit_mass_properties(col_local).0)),
                    }
                })
            });
            let [new_lin, new_ang] =
                fluid.resolve_damping(lin_damp, ang_damp, [orig_lin, orig_ang]);
            let new_grav = if resolved.is_some() { 0.0 } else { orig_grav };
            let force_vec = extra_force.as_vec3();
            if !force_vec.is_finite() || !new_lin.is_finite() || !new_ang.is_finite() {
                self.areas
                    .errors
                    .insert(entity, PhysicsError3d::InvalidAreaEffect);
                continue;
            }
            if force_vec != Vec3::ZERO {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .apply_force(body_id, to_bx_vec3(force_vec))
                );
                checked_native!(
                    self,
                    self.storage.world_mut().set_body_sleeping(body_id, false)
                );
                area_forces.insert(entity, force_vec);
            }
            if new_grav != orig_grav || new_lin != orig_lin || new_ang != orig_ang {
                area_overrides.insert(entity, (new_grav, new_lin, new_ang));
            }
        }
        (area_overrides, area_forces)
    }

    #[allow(clippy::type_complexity)]
    fn publish_events(
        &mut self,
        dt: f32,
        pre_step_awake: &HashSet<BodyId>,
        pre_step_kinematic_contacts: HashMap<
            (Entity, Entity),
            (ContactPair<Vec3>, Vec<(ShapeId, ShapeId)>),
        >,
        messages: &mut PhysicsMessages3d<'_>,
    ) {
        let mut transitions = std::mem::take(&mut self.pending_rebase_contacts);

        #[derive(Clone, Copy)]
        struct PairTelemetry3d {
            best_point: Vec3,
            best_normal: Vec3,
            best_pen: f32,
            /// Sum of full-step normal impulses across active manifolds.
            total_n: f32,
            /// Strongest single contact point normal impulse over the step.
            max_n: f32,
            /// Vector sum of full-step normal impulses.
            vec_n: Vec3,
            /// Peak single-substep normal impulse reported by `ContactEventKind::Hit`.
            hit_peak_n: f32,
            /// Sum of last-substep friction vector magnitudes across manifolds.
            total_t: f32,
            /// Geometry for Begin/End fallback even if impulse is zero.
            has_manifold: bool,
        }

        let mut pair_telemetry: HashMap<(Entity, Entity), PairTelemetry3d> = HashMap::new();
        self.storage.world().visit_contact_manifolds(|sa, sb, m| {
            let (Some(&ea), Some(&eb)) =
                (self.shape_entities.get(&sa), self.shape_entities.get(&sb))
            else {
                return;
            };
            if ea == eb || self.is_sensor_entity(ea) || self.is_sensor_entity(eb) {
                return;
            }
            let (Some(entry_a), Some(entry_b)) = (self.bodies.get(&ea), self.bodies.get(&eb))
            else {
                return;
            };
            // Exclude cached manifolds belonging to sleeping/non-participating islands.
            let a_active = entry_a.motion == RigidBodyMode::Dynamic
                && (pre_step_awake.contains(&entry_a.body_id)
                    || self
                        .storage
                        .world()
                        .is_body_awake(entry_a.body_id)
                        .unwrap_or(false));
            let b_active = entry_b.motion == RigidBodyMode::Dynamic
                && (pre_step_awake.contains(&entry_b.body_id)
                    || self
                        .storage
                        .world()
                        .is_body_awake(entry_b.body_id)
                        .unwrap_or(false));
            let (a, b, sign) = if self.entity_order(ea) <= self.entity_order(eb) {
                (ea, eb, 1.0)
            } else {
                (eb, ea, -1.0)
            };
            let normal = from_bx_vec3(m.normal) * sign;
            let mut m_total_n = 0.0f32;
            let mut m_max_n = 0.0f32;
            let mut best_point = Vec3::ZERO;
            let mut best_pen = 0.0f32;
            for p in m.points() {
                let pen = (-p.separation).max(0.0);
                let imp = if a_active || b_active {
                    p.normal_impulse.max(0.0)
                } else {
                    0.0
                };
                m_total_n += imp;
                if imp >= m_max_n {
                    m_max_n = imp;
                    best_point = from_bx_vec3(p.point);
                    best_pen = best_pen.max(pen);
                }
            }
            if !m.points().is_empty() && best_point == Vec3::ZERO {
                best_point = from_bx_vec3(m.points()[0].point);
            }
            let m_total_t = if a_active || b_active {
                m.friction_impulse.length()
            } else {
                0.0
            };
            let entry = pair_telemetry.entry((a, b)).or_insert(PairTelemetry3d {
                best_point,
                best_normal: normal,
                best_pen,
                total_n: 0.0,
                max_n: 0.0,
                vec_n: Vec3::ZERO,
                hit_peak_n: 0.0,
                total_t: 0.0,
                has_manifold: true,
            });
            if !entry.has_manifold || m_max_n > entry.max_n {
                entry.best_point = best_point;
                entry.best_normal = normal;
                entry.best_pen = entry.best_pen.max(best_pen);
                entry.max_n = m_max_n;
                entry.has_manifold = true;
            }
            entry.total_n += m_total_n;
            entry.vec_n += normal * m_total_n;
            entry.total_t += m_total_t;
        });

        let events = self.storage.world().events();
        let contacts = events.contacts.clone();
        let sensors = events.sensors.clone();

        for ev in contacts {
            let (Some(&ea), Some(&eb)) = (
                self.body_entities.get(&ev.body_a),
                self.body_entities.get(&ev.body_b),
            ) else {
                continue;
            };
            if ea == eb {
                continue;
            }
            let (a, b) = if self.entity_order(ea) <= self.entity_order(eb) {
                (ea, eb)
            } else {
                (eb, ea)
            };
            let (ca, cb) = canonical_entity_pair(a, b);
            let shape_pair = canonical_shape_pair(ev.shape_a, ev.shape_b);
            let (point, normal, penetration) = pair_telemetry
                .get(&(a, b))
                .map(|t| (t.best_point, t.best_normal, t.best_pen))
                .or_else(|| {
                    self.collide_entity_pair(a, b)
                        .map(|(p, n, pen, _)| (p, n, pen))
                })
                .unwrap_or_else(|| {
                    let pa = self
                        .storage
                        .world()
                        .body_transform(ev.body_a)
                        .map_or(Vec3::ZERO, |t| from_bx_vec3(t.p));
                    let pb = self
                        .storage
                        .world()
                        .body_transform(ev.body_b)
                        .map_or(Vec3::ZERO, |t| from_bx_vec3(t.p));
                    ((pa + pb) * 0.5, Vec3::ZERO, 0.0)
                });
            match ev.kind {
                ContactEventKind::Begin => {
                    let key = (ca, cb, false);
                    let set = self.active_shape_pairs.entry(key).or_default();
                    let was_empty = set.is_empty();
                    set.insert(shape_pair);
                    if was_empty {
                        let pair = ContactPair {
                            a,
                            b,
                            point,
                            normal,
                            penetration,
                            is_sensor: false,
                        };
                        transitions.extend(self.active_contacts.transition(pair, true));
                    }
                }
                ContactEventKind::End => {
                    let key = (ca, cb, false);
                    let should_end = if let Some(set) = self.active_shape_pairs.get_mut(&key) {
                        set.remove(&shape_pair);
                        if set.is_empty() {
                            self.active_shape_pairs.remove(&key);
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if should_end {
                        let pair = ContactPair {
                            a,
                            b,
                            point,
                            normal,
                            penetration,
                            is_sensor: false,
                        };
                        transitions.extend(self.active_contacts.transition(pair, false));
                    }
                }
                ContactEventKind::Hit { normal_impulse, .. } => {
                    if normal_impulse > 0.0 {
                        let entry = pair_telemetry.entry((a, b)).or_insert(PairTelemetry3d {
                            best_point: point,
                            best_normal: normal,
                            best_pen: penetration,
                            total_n: 0.0,
                            max_n: 0.0,
                            vec_n: Vec3::ZERO,
                            hit_peak_n: 0.0,
                            total_t: 0.0,
                            has_manifold: false,
                        });
                        entry.hit_peak_n = entry.hit_peak_n.max(normal_impulse);
                    }
                }
            }
        }

        // Reconcile Static-Kinematic and Kinematic-Kinematic solid pairs (skipped by baryx-3d solver).
        let mut ordered_kin: Vec<_> = pre_step_kinematic_contacts.values().cloned().collect();
        ordered_kin.sort_unstable_by_key(|(pair, _)| {
            (self.entity_order(pair.a), self.entity_order(pair.b))
        });
        for (pair, shape_pairs) in ordered_kin {
            let (ca, cb) = canonical_entity_pair(pair.a, pair.b);
            self.active_shape_pairs
                .insert((ca, cb, false), shape_pairs.into_iter().collect());
            transitions.extend(self.active_contacts.transition(pair, true));
        }
        let mut ended_kinematic: Vec<ContactPair<Vec3>> = self
            .active_contacts
            .values()
            .copied()
            .filter(|pair| {
                if pair.is_sensor {
                    return false;
                }
                let a_dyn = self
                    .bodies
                    .get(&pair.a)
                    .is_some_and(|e| e.motion == RigidBodyMode::Dynamic);
                let b_dyn = self
                    .bodies
                    .get(&pair.b)
                    .is_some_and(|e| e.motion == RigidBodyMode::Dynamic);
                !a_dyn && !b_dyn && !pre_step_kinematic_contacts.contains_key(&(pair.a, pair.b))
            })
            .collect();
        ended_kinematic
            .sort_unstable_by_key(|pair| (self.entity_order(pair.a), self.entity_order(pair.b)));
        for pair in ended_kinematic {
            let (ca, cb) = canonical_entity_pair(pair.a, pair.b);
            self.active_shape_pairs.remove(&(ca, cb, false));
            transitions.extend(self.active_contacts.transition(pair, false));
        }

        for ev in sensors {
            let (Some(&ea), Some(&eb)) = (
                self.body_entities.get(&ev.sensor_body),
                self.body_entities.get(&ev.visitor_body),
            ) else {
                continue;
            };
            if ea == eb {
                continue;
            }
            let (a, b) = if self.entity_order(ea) <= self.entity_order(eb) {
                (ea, eb)
            } else {
                (eb, ea)
            };
            let (ca, cb) = canonical_entity_pair(a, b);
            let shape_pair = canonical_shape_pair(ev.sensor_shape, ev.visitor_shape);
            let key = (ca, cb, true);
            if ev.entered {
                let set = self.active_shape_pairs.entry(key).or_default();
                let was_empty = set.is_empty();
                set.insert(shape_pair);
                if was_empty {
                    let (point, normal, penetration) = self
                        .collide_entity_pair(a, b)
                        .map(|(p, n, pen, _)| (p, n, pen))
                        .unwrap_or_else(|| {
                            let pa = self
                                .storage
                                .world()
                                .body_transform(ev.sensor_body)
                                .map_or(Vec3::ZERO, |t| from_bx_vec3(t.p));
                            let pb = self
                                .storage
                                .world()
                                .body_transform(ev.visitor_body)
                                .map_or(Vec3::ZERO, |t| from_bx_vec3(t.p));
                            ((pa + pb) * 0.5, Vec3::ZERO, 0.0)
                        });
                    let pair = ContactPair {
                        a,
                        b,
                        point,
                        normal,
                        penetration,
                        is_sensor: true,
                    };
                    transitions.extend(self.active_contacts.transition(pair, true));
                }
            } else {
                let should_end = if let Some(set) = self.active_shape_pairs.get_mut(&key) {
                    set.remove(&shape_pair);
                    if set.is_empty() {
                        self.active_shape_pairs.remove(&key);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if should_end {
                    let pa = self
                        .storage
                        .world()
                        .body_transform(ev.sensor_body)
                        .map_or(Vec3::ZERO, |t| from_bx_vec3(t.p));
                    let pb = self
                        .storage
                        .world()
                        .body_transform(ev.visitor_body)
                        .map_or(Vec3::ZERO, |t| from_bx_vec3(t.p));
                    let pair = ContactPair {
                        a,
                        b,
                        point: (pa + pb) * 0.5,
                        normal: Vec3::ZERO,
                        penetration: 0.0,
                        is_sensor: true,
                    };
                    transitions.extend(self.active_contacts.transition(pair, false));
                }
            }
        }

        let ordered_transitions =
            nara_physics::drain_contact_transitions(&mut transitions, |entity| {
                self.entity_order(entity)
            });
        messages.write_contacts(ordered_transitions);

        if dt > 0.0 {
            let mut force_pairs: Vec<_> = pair_telemetry.into_iter().collect();
            force_pairs
                .sort_unstable_by_key(|&((a, b), _)| (self.entity_order(a), self.entity_order(b)));
            for ((a, b), t) in force_pairs {
                let (total_n, max_n, total_impulse_vec) = if t.hit_peak_n > t.total_n {
                    let vec_n = if t.total_n > 0.0 {
                        t.vec_n * (t.hit_peak_n / t.total_n)
                    } else {
                        t.best_normal * t.hit_peak_n
                    };
                    let peak_max = if t.total_n > 0.0 && (t.total_n - t.max_n).abs() > 1.0e-6 {
                        t.max_n * (t.hit_peak_n / t.total_n)
                    } else {
                        t.hit_peak_n
                    };
                    (t.hit_peak_n, peak_max, vec_n)
                } else {
                    (t.total_n, t.max_n, t.vec_n)
                };
                if max_n > 0.0 {
                    messages.impacts.write(ImpactEvent3d {
                        a,
                        b,
                        point: t.best_point,
                        normal: t.best_normal,
                        total_normal_impulse: total_n,
                        max_normal_impulse: max_n,
                        total_tangent_impulse: t.total_t,
                        // Baryx 3D retains grouped final-substep friction only; do not report
                        // it as per-substep accumulated scalar tangent impulse.
                        tangent_impulse_is_accumulated: false,
                    });
                }
                if total_n > 0.0 {
                    messages.forces.write(ContactForceEvent3d {
                        a,
                        b,
                        total_force: total_impulse_vec / dt,
                        total_force_magnitude: total_n / dt,
                        max_force_direction: t.best_normal,
                        max_force_magnitude: max_n / dt,
                    });
                }
            }
        }
    }

    fn connected_dynamic_island(
        &self,
        seed: Entity,
        contact_adj: &EntityHashMap<Vec<Entity>>,
    ) -> Vec<Entity> {
        let mut visited = EntityHashSet::default();
        let mut stack = Vec::new();
        let mut island = Vec::new();
        if self
            .bodies
            .get(&seed)
            .is_some_and(|e| e.motion == RigidBodyMode::Dynamic)
        {
            visited.insert(seed);
            stack.push(seed);
        }
        while let Some(cur) = stack.pop() {
            island.push(cur);
            for j in self.joints.values() {
                let other = if j.spec.first == cur {
                    Some(j.spec.second)
                } else if j.spec.second == cur {
                    Some(j.spec.first)
                } else {
                    None
                };
                if let Some(next) = other
                    && self
                        .bodies
                        .get(&next)
                        .is_some_and(|e| e.motion == RigidBodyMode::Dynamic)
                    && visited.insert(next)
                {
                    stack.push(next);
                }
            }
            if let Some(neighbors) = contact_adj.get(&cur) {
                for &next in neighbors {
                    if self
                        .bodies
                        .get(&next)
                        .is_some_and(|e| e.motion == RigidBodyMode::Dynamic)
                        && visited.insert(next)
                    {
                        stack.push(next);
                    }
                }
            }
            for support in self.vehicle_supports.values() {
                let Some((chassis, ground)) = support.coupled_bodies() else {
                    continue;
                };
                let other = if chassis == cur {
                    Some(ground)
                } else if ground == cur {
                    Some(chassis)
                } else {
                    None
                };
                if let Some(next) = other
                    && self
                        .bodies
                        .get(&next)
                        .is_some_and(|e| e.motion == RigidBodyMode::Dynamic)
                    && visited.insert(next)
                {
                    stack.push(next);
                }
            }
        }
        island
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn step_physics(
        &mut self,
        time: &FixedTime,
        settings: &PhysicsInterpolationSettings,
        bodies: &Query<BodyInput, BodyFilter>,
        dirty: &DirtyBodies,
        area_inputs: &AreaInputs,
        vehicle_inputs: &mut VehicleInputs,
        ancestors: &SpatialAncestors,
        joints: &JointInputs,
        messages: &mut PhysicsMessages3d<'_>,
        commands: &mut Commands,
        visited: &mut EntityHashSet,
        vehicles: &mut VehicleStep,
    ) {
        #[cfg(feature = "reelback")]
        let backup = match self.begin_step(time.tick(), time.delta().as_secs_f32()) {
            Ok(b) => b,
            Err(e) => {
                self.failure = Some(e);
                return;
            }
        };
        let mut consumed_inputs = Vec::new();
        let mut area_events = Vec::new();

        let mut advance = || {
            for entity in self.written.drain(..) {
                if let Some(entry) = self.bodies.get_mut(&entity) {
                    entry.transform_written = None;
                    entry.velocity_written = None;
                    entry.sleeping_written = None;
                }
            }
            self.initialized = true;
            #[cfg(test)]
            {
                self.bodies_synced_last_tick = 0;
                self.body_rows_scanned_last_tick = dirty.scanned_rows;
            }
            for &entity in &dirty.ordered {
                #[cfg(feature = "reelback")]
                if self.network.parked.contains_key(&entity) {
                    continue;
                }
                if !bodies.contains(entity) && self.bodies.contains_key(&entity) {
                    self.retire_body(entity);
                }
            }
            for &entity in &dirty.ordered {
                #[cfg(feature = "reelback")]
                if self.network.parked.contains_key(&entity) {
                    if !self.network.ecs_parked.contains(&entity) || !bodies.contains(entity) {
                        continue;
                    }
                    if let Err(err) = self.reenter(entity) {
                        self.failure = Some(err);
                        return;
                    }
                    self.reconcile_ecs = true;
                }
                let Ok(input) = bodies.get(entity) else {
                    continue;
                };
                let teleport = input.teleport;
                #[cfg(test)]
                {
                    self.bodies_synced_last_tick += 1;
                }
                match self.synchronize_body(input, ancestors, visited, settings.default_mode) {
                    Ok(consumed) => {
                        self.errors.remove(&entity);
                        if self
                            .bodies
                            .get(&entity)
                            .is_some_and(|e| e.motion != RigidBodyMode::Static)
                        {
                            self.writeback.push(entity);
                        }
                        consumed_inputs.push((entity, teleport, consumed));
                    }
                    Err(BodySyncError::Invalid(error)) => {
                        #[cfg(feature = "reelback")]
                        if self.storage.host().is_some() {
                            self.failure = Some(error);
                            return;
                        }
                        self.retire_body(entity);
                        self.errors.insert(entity, error);
                    }
                    Err(BodySyncError::RolledBack(error)) => {
                        #[cfg(feature = "reelback")]
                        if self.storage.host().is_some() {
                            self.failure = Some(error);
                            return;
                        }
                        self.errors.insert(entity, error);
                    }
                }
            }
            self.apply_character_pushes();
            self.reconcile_ecs = false;
            self.synchronize_joints(joints);
            #[cfg(feature = "reelback")]
            if self.storage.host().is_some() {
                if let Some(&e) = self.joint_errors.values().next() {
                    self.failure = Some(e);
                }
                if self.failure.is_some() {
                    return;
                }
            }

            // Apply persistent user forces/torques before stepping (Baryx clears them per step).
            for entry in self.bodies.values() {
                if entry.motion == RigidBodyMode::Dynamic {
                    if entry.user_force + entry.step_force.force != Vec3::ZERO {
                        checked_native!(
                            self,
                            self.storage.world_mut().apply_force(
                                entry.body_id,
                                to_bx_vec3(entry.user_force + entry.step_force.force),
                            )
                        );
                    }
                    if entry.user_torque + entry.step_force.torque != Vec3::ZERO {
                        checked_native!(
                            self,
                            self.storage.world_mut().apply_torque(
                                entry.body_id,
                                to_bx_vec3(entry.user_torque + entry.step_force.torque),
                            )
                        );
                    }
                }
            }

            checked_native!(self, self.storage.world_mut().sync_queries());
            let pre_step_kinematic_contacts = self.collect_kinematic_solid_contacts();
            let pre_kinematic_poses: Vec<(Entity, PhysicsPose3d, Vec3)> = self
                .bodies
                .iter()
                .filter_map(|(&entity, entry)| {
                    (entry.motion == RigidBodyMode::KinematicPosition)
                        .then(|| {
                            self.storage
                                .world()
                                .body_transform(entry.body_id)
                                .map(from_bx_pose3)
                        })
                        .flatten()
                        .map(|pose| (entity, pose, entry.cached_local_com))
                })
                .collect();

            let dt = time.delta().as_secs_f32();
            #[cfg(feature = "reelback")]
            area_events.extend(
                self.network
                    .area_exits
                    .drain(..)
                    .map(|(area, body)| PhysicsAreaEvent3d::Exited { area, body }),
            );
            let active_areas = self.collect_active_areas(area_inputs);
            let (area_overrides, area_forces) =
                self.apply_areas(&active_areas, area_inputs.origin_y(), &mut area_events);

            // Reconcile cached effective damping and gravity scale ONLY when authored values,
            // area overrides, or step size actually differ, so natural sleep timers are never
            // reset and parked sleeping bodies stay asleep.
            let substeps = self.storage.world().config().substeps.max(1);
            if dt > 0.0 && dt.is_finite() {
                let dt_changed = self.last_step_dt != dt;
                self.last_step_dt = dt;
                for (&entity, entry) in &mut self.bodies {
                    if entry.motion != RigidBodyMode::Dynamic {
                        continue;
                    }
                    let in_area = area_overrides.contains_key(&entity);
                    let (desired_grav, desired_lin, desired_ang) = area_overrides
                        .get(&entity)
                        .copied()
                        .unwrap_or((entry.gravity_scale, entry.damping.0, entry.damping.1));
                    let eff_lin = baryx_equivalent_damping(desired_lin, dt, substeps);
                    let eff_ang = baryx_equivalent_damping(desired_ang, dt, substeps);
                    let awake = self
                        .storage
                        .world()
                        .is_body_awake(entry.body_id)
                        .unwrap_or(false);
                    if entry.applied_gravity_scale != desired_grav {
                        checked_native!(
                            self,
                            self.storage
                                .world_mut()
                                .set_body_gravity_scale(entry.body_id, desired_grav)
                        );
                        entry.applied_gravity_scale = desired_grav;
                        entry.vehicle_quiet_time = 0.0;
                    }
                    if (entry.applied_damping.0 != eff_lin || entry.applied_damping.1 != eff_ang)
                        && (in_area || awake || !dt_changed)
                    {
                        checked_native!(
                            self,
                            self.storage.world_mut().set_body_damping(
                                entry.body_id,
                                eff_lin,
                                eff_ang
                            )
                        );
                        entry.applied_damping = (eff_lin, eff_ang);
                        if in_area {
                            entry.vehicle_quiet_time = 0.0;
                        }
                    }
                }
            }

            self.step_area_forces = area_forces;
            self.vehicle_wrenched_this_step.clear();
            self.vehicle_woken_this_step.clear();
            #[cfg(feature = "reelback")]
            if self.storage.host().is_some() {
                for chassis in std::mem::take(&mut self.network.pending_wakes) {
                    self.wake_dynamic_body(chassis);
                }
                self.network.wheel_ids.clear();
                for wheel in &vehicle_inputs.wheels {
                    if let Some(identity) = wheel.identity {
                        self.network.wheel_ids.insert(wheel.entity, identity.0);
                    }
                }
            }
            if dt > 0.0 && dt.is_finite() && vehicles.collect(self, vehicle_inputs) {
                vehicles.apply(self, vehicle_inputs, dt);
                #[cfg(feature = "reelback")]
                if self.storage.host().is_some()
                    && let Err(e) = self.ordered_supports()
                {
                    self.failure = Some(e);
                    return;
                }
            }

            let pre_step_awake: HashSet<BodyId> = self
                .bodies
                .values()
                .filter_map(|entry| {
                    (entry.motion == RigidBodyMode::Dynamic
                        && self
                            .storage
                            .world()
                            .is_body_awake(entry.body_id)
                            .unwrap_or(false))
                    .then_some(entry.body_id)
                })
                .collect();

            if dt > 0.0 && dt.is_finite() {
                match &mut self.storage {
                    BaryxStorage::Standalone(w) => {
                        let _ = w.step(dt);
                    }
                    #[cfg(feature = "reelback")]
                    BaryxStorage::Networked(h) => {
                        if let Err(e) = network::step_host(h) {
                            self.failure = Some(network::network_error(e));
                            return;
                        }
                    }
                }
            }
            for entry in self.bodies.values_mut() {
                entry.step_force = StepForce3d::default();
            }
            vehicles.restore(self);

            // `apply_force` in baryx-3d resets `sim.sleep = 0` each tick, so track parked vehicle
            // quiet time here and ONLY sleep when EVERY member of the connected dynamic island is
            // quiet, sleepable, force-free, and un-woken (never freeze a coupled moving body!).
            if dt > 0.0 && dt.is_finite() && !self.vehicle_wrenched_this_step.is_empty() {
                let mut contact_adj: EntityHashMap<Vec<Entity>> = EntityHashMap::default();
                self.storage.world().visit_contact_manifolds(|sa, sb, _| {
                    let (Some(&ea), Some(&eb)) =
                        (self.shape_entities.get(&sa), self.shape_entities.get(&sb))
                    else {
                        return;
                    };
                    if ea == eb || self.is_sensor_entity(ea) || self.is_sensor_entity(eb) {
                        return;
                    }
                    if self
                        .bodies
                        .get(&ea)
                        .is_some_and(|e| e.motion == RigidBodyMode::Dynamic)
                        && self
                            .bodies
                            .get(&eb)
                            .is_some_and(|e| e.motion == RigidBodyMode::Dynamic)
                    {
                        contact_adj.entry(ea).or_default().push(eb);
                        contact_adj.entry(eb).or_default().push(ea);
                    }
                });
                let mut wrenched: Vec<Entity> = self.vehicle_wrenched_this_step.drain().collect();
                wrenched.sort_unstable_by_key(|&e| self.entity_order(e));
                for entity in wrenched {
                    let island = self.connected_dynamic_island(entity, &contact_adj);
                    let island_ready = !island.is_empty()
                        && island.iter().all(|&member| {
                            if self.vehicle_woken_this_step.contains(&member)
                                || self
                                    .step_area_forces
                                    .get(&member)
                                    .is_some_and(|f| *f != Vec3::ZERO)
                            {
                                return false;
                            }
                            let Some(entry) = self.bodies.get(&member) else {
                                return false;
                            };
                            let can_sleep = entry.sleeping.is_none_or(|s| s.can_sleep);
                            if !can_sleep
                                || entry.user_force != Vec3::ZERO
                                || entry.user_torque != Vec3::ZERO
                            {
                                return false;
                            }
                            if !self
                                .storage
                                .world()
                                .is_body_awake(entry.body_id)
                                .unwrap_or(false)
                            {
                                return true;
                            }
                            self.storage
                                .world()
                                .body_velocity(entry.body_id)
                                .is_some_and(|(lin, ang)| {
                                    lin.length() <= 0.05 && ang.length() <= 0.05
                                })
                        });
                    let awake = self.bodies.get(&entity).is_some_and(|e| {
                        self.storage
                            .world()
                            .is_body_awake(e.body_id)
                            .unwrap_or(false)
                    });
                    if island_ready && awake {
                        let should_sleep = if let Some(entry) = self.bodies.get_mut(&entity) {
                            entry.vehicle_quiet_time += dt;
                            entry.vehicle_quiet_time >= 0.5
                        } else {
                            false
                        };
                        if should_sleep {
                            let body_id = self.bodies[&entity].body_id;
                            let sleep = self.storage.world_mut().set_body_sleeping(body_id, true);
                            checked_native!(self, sleep);
                            if sleep.is_ok() {
                                for member in island {
                                    if let Some(entry) = self.bodies.get_mut(&member) {
                                        entry.vehicle_quiet_time = 0.0;
                                    }
                                }
                            }
                        }
                    } else if let Some(entry) = self.bodies.get_mut(&entity) {
                        entry.vehicle_quiet_time = 0.0;
                    }
                }
                self.vehicle_woken_this_step.clear();
            }
            self.step_area_forces.clear();
            checked_native!(self, self.storage.world_mut().sync_queries());

            if dt > 0.0 && dt.is_finite() {
                let inv_dt = dt.recip();
                for (entity, old_pose, local_com) in pre_kinematic_poses {
                    if let Some(entry) = self.bodies.get_mut(&entity) {
                        entry.pending_kinematic_target = None;
                        if let Some(new_pose) = self
                            .storage
                            .world()
                            .body_transform(entry.body_id)
                            .map(from_bx_pose3)
                        {
                            let old_com = old_pose.translation + old_pose.rotation * local_com;
                            let new_com = new_pose.translation + new_pose.rotation * local_com;
                            let lin = (new_com - old_com) * inv_dt;
                            let delta_q =
                                (new_pose.rotation * old_pose.rotation.conjugate()).normalize();
                            let delta_q = if delta_q.w < 0.0 { -delta_q } else { delta_q };
                            let ang = delta_q.to_scaled_axis() * inv_dt;
                            entry.kinematic_vel = if lin.is_finite() && ang.is_finite() {
                                (lin, ang)
                            } else {
                                (Vec3::ZERO, Vec3::ZERO)
                            };
                        }
                    }
                }
            }
            if !active_areas.is_empty() {
                self.sample_areas(&active_areas, &mut area_events, None);
            }
            #[cfg(feature = "reelback")]
            if self.failure.is_some() {
                return;
            }
            self.publish_events(dt, &pre_step_awake, pre_step_kinematic_contacts, messages);
            self.retired_order.clear();
        };
        advance();
        #[cfg(feature = "reelback")]
        {
            self.finish_step(backup);
            if self.failure.is_some() {
                return;
            }
        }
        vehicles.publish(vehicle_inputs);
        messages.areas.write_batch(area_events);
        for (entity, teleport, consumed) in consumed_inputs {
            if teleport {
                commands.entity(entity).queue_handled(
                    |mut body: EntityWorldMut| {
                        body.entry::<SpatialDiscontinuity>()
                            .and_modify(|mut discontinuity| discontinuity.bump())
                            .or_insert_with(|| {
                                let mut discontinuity = SpatialDiscontinuity::default();
                                discontinuity.bump();
                                discontinuity
                            });
                        body.remove::<Teleport3d>();
                    },
                    warn,
                );
            }
            if consumed.center {
                commands.entity(entity).insert(ExternalImpulse3d::default());
            }
            if consumed.at_point {
                commands
                    .entity(entity)
                    .insert(ExternalImpulseAtPoint3d::default());
            }
            if consumed.step_force {
                commands.entity(entity).insert(StepForce3d::default());
            }
        }
    }

    pub(crate) fn write_back_dynamic_state(
        &mut self,
        time: &FixedTime,
        state: &mut Query<BodyOutput, With<RigidBody3d>>,
    ) {
        #[cfg(feature = "reelback")]
        if self.failure.is_some() {
            return;
        }
        for entity in self.moving_bodies.drain(..) {
            if let Some(entry) = self.bodies.get_mut(&entity) {
                entry.pose.previous = entry.pose.current;
                entry.pose.tick = 0;
            }
        }
        let mut candidates: Vec<Entity> = std::mem::take(&mut self.writeback);
        for rec in self.storage.world().moved_bodies() {
            if let Some(&entity) = self.body_entities.get(&rec.body_id) {
                candidates.push(entity);
            }
        }
        for (&entity, entry) in &mut self.bodies {
            if entry.motion == RigidBodyMode::Dynamic {
                let awake = self
                    .storage
                    .world()
                    .is_body_awake(entry.body_id)
                    .unwrap_or(false);
                let fell_asleep = entry.was_awake && !awake;
                entry.was_awake = awake;
                if !awake {
                    entry.vehicle_quiet_time = 0.0;
                }
                if awake
                    || fell_asleep
                    || entry.pose.snap
                    || entry.sleeping.is_some_and(|s| s.sleeping != !awake)
                {
                    candidates.push(entity);
                }
            }
        }
        candidates.extend(self.velocity_kinematics.iter().copied());
        candidates.sort_unstable_by_key(|&e| registration_order(self.entity_order(e)));
        candidates.dedup();

        #[cfg(test)]
        let mut written = 0;
        for entity in candidates {
            if self.errors.contains_key(&entity) {
                continue;
            }
            let Some(entry) = self.bodies.get_mut(&entity) else {
                continue;
            };
            let Ok(mut output) = state.get_mut(entity) else {
                continue;
            };
            let local = PhysicsPose3d::from_transform(&output.transform);
            if entry.motion == RigidBodyMode::KinematicPosition {
                if entry.pose.commit(local, time.tick()) {
                    self.moving_bodies.push(entity);
                }
            } else if entry.motion != RigidBodyMode::Static {
                #[cfg(test)]
                {
                    written += 1;
                }
                let Some(bx_pose) = self.storage.world().body_transform(entry.body_id) else {
                    continue;
                };
                let pose = from_bx_pose3(bx_pose);
                if entry.pose.commit(pose, time.tick()) {
                    self.moving_bodies.push(entity);
                }
                let pose_changed = local != pose;
                if pose_changed {
                    pose.write_transform(&mut output.transform);
                    entry.transform_written = Some(output.transform.last_changed());
                }
                let mut velocity_changed = false;
                entry.last_velocity = None;
                if entry.motion == RigidBodyMode::Dynamic
                    && let Some(mut velocity) = output.velocity
                {
                    let (lin, ang) = self
                        .storage
                        .world()
                        .body_velocity(entry.body_id)
                        .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
                    let result = Velocity3d {
                        linear: from_bx_vec3(lin),
                        angular: from_bx_vec3(ang),
                    };
                    entry.last_velocity = Some(result);
                    if *velocity != result {
                        *velocity = result;
                        entry.velocity_written = Some(velocity.last_changed());
                        velocity_changed = true;
                    }
                }
                let mut sleep_changed = false;
                if entry.motion == RigidBodyMode::Dynamic
                    && let Some(ref mut sleep_state) = output.sleeping
                {
                    let sleeping = !self
                        .storage
                        .world()
                        .is_body_awake(entry.body_id)
                        .unwrap_or(false);
                    if sleep_state.sleeping != sleeping {
                        sleep_state.sleeping = sleeping;
                        entry.sleeping_written = Some(sleep_state.last_changed());
                        sleep_changed = true;
                    }
                    entry.sleeping = Some(**sleep_state);
                }
                if pose_changed || velocity_changed || sleep_changed {
                    self.written.push(entity);
                }
            }
        }
        #[cfg(test)]
        {
            self.bodies_written_back_last_tick = written;
        }
    }

    pub(crate) fn rebase_order(&self) -> Vec<Entity> {
        let mut entities: Vec<_> = self.bodies.keys().copied().collect();
        entities.sort_unstable_by_key(|&entity| (self.entity_order(entity), entity));
        entities
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn rebase_physics(
        &mut self,
        event: &WorldOriginRebaseEvent,
        rebased: &WorldOriginRebasePoses3d,
        roots: &mut SpatialRoots,
        inputs: &mut RebaseInputs,
        contacts: &mut Messages<ContactEvent3d>,
        impacts: &mut Messages<ImpactEvent3d>,
    ) {
        #[cfg(feature = "reelback")]
        let backup = match self.begin_rebase() {
            Ok(slot) => slot,
            Err(e) => {
                self.failure = Some(e);
                return;
            }
        };
        let delta = -event.delta;
        let translate_point = |entity, point| rebased.translate_position(entity, point, delta);
        let translate_contact = |first, second, point| {
            let first = translate_point(first, point);
            let second = translate_point(second, point);
            if first == second {
                first
            } else {
                first * 0.5 + second * 0.5
            }
        };

        // Snapshot pre-shift poses for exact authored parented recomposition and exempt checks.
        let pre_poses: EntityHashMap<(BodyPose3d, bool)> = self
            .bodies
            .iter()
            .filter_map(|(&entity, entry)| {
                let pose = self.storage.world().body_transform(entry.body_id)?;
                let awake = self
                    .storage
                    .world()
                    .is_body_awake(entry.body_id)
                    .unwrap_or(false);
                Some((entity, (pose, awake)))
            })
            .collect();

        // Shift the Baryx world by event.delta (preserves sleeping islands and contact warm starts).
        let native_delta = to_bx_vec3(event.delta);
        match &mut self.storage {
            BaryxStorage::Standalone(w) => {
                let _ = w.shift_origin(native_delta);
            }
            #[cfg(feature = "reelback")]
            BaryxStorage::Networked(h) => {
                if let Err(e) = h.shift_origin(native_delta) {
                    self.failure = Some(network::network_error(e));
                    self.finish_rebase(backup);
                    return;
                }
            }
        }

        // Restore origin-exempt bodies and exact parented sub-ULP recomposed translations.
        for entity in self.rebase_order() {
            let Some(entry) = self.bodies.get_mut(&entity) else {
                continue;
            };
            if roots.contains(entity) {
                entry.pose.translate(delta);
                if let Some(residual) = self.posture_residuals.get_mut(&entity) {
                    let rounding = rebased.root_translation_rounding(entity, event.delta);
                    for (axis, error) in residual.iter_mut().zip(rounding.to_array()) {
                        *axis -= f64::from(error);
                    }
                }
            }
            let authored = entry.parented_position.as_mut().map(|position| {
                let previous = position.rounded();
                let recomposed =
                    inputs
                        .ancestors
                        .get(entity)
                        .ok()
                        .and_then(|(local, parent, _)| {
                            composed_pose(
                                entity,
                                local?,
                                Some(parent?),
                                &inputs.ancestors,
                                &mut inputs.visited,
                            )
                            .ok()
                            .map(|(_, committed)| committed)
                        });
                let shift = if let Some(root) = position.translation_root
                    && let Some(committed) = recomposed
                    && committed.translation_root == Some(root)
                {
                    if !roots.contains(root) {
                        Vec3::ZERO.as_dvec3()
                    } else if committed.root_has_exact_override {
                        delta.as_dvec3()
                    } else {
                        delta.as_dvec3()
                            + rebased
                                .root_translation_rounding(root, event.delta)
                                .as_dvec3()
                    }
                } else {
                    let global_shift =
                        translate_point(entity, previous).as_dvec3() - previous.as_dvec3();
                    if global_shift == Vec3::ZERO.as_dvec3() {
                        global_shift
                    } else if let Some(committed) = recomposed {
                        let exact_shift = [
                            committed.translation[0] - position.translation[0],
                            committed.translation[1] - position.translation[1],
                            committed.translation[2] - position.translation[2],
                        ];
                        let margin = f64::from(previous.abs().max_element().max(1.0)) * 1.0e-5;
                        if (exact_shift[0] - global_shift.x).abs() <= margin
                            && (exact_shift[1] - global_shift.y).abs() <= margin
                            && (exact_shift[2] - global_shift.z).abs() <= margin
                        {
                            Vec3::ZERO.as_dvec3()
                                + nara_core::Vec3::X.as_dvec3() * exact_shift[0]
                                + nara_core::Vec3::Y.as_dvec3() * exact_shift[1]
                                + nara_core::Vec3::Z.as_dvec3() * exact_shift[2]
                        } else {
                            global_shift
                        }
                    } else {
                        global_shift
                    }
                };
                for (axis, d) in position.translation.iter_mut().zip(shift.to_array()) {
                    *axis += d;
                }
                (previous.as_dvec3(), position.rounded().as_dvec3())
            });
            let translate = |position: Vec3| {
                authored.map_or_else(
                    || translate_point(entity, position),
                    |(previous, current)| (position.as_dvec3() - previous + current).as_vec3(),
                )
            };
            if let Some(target) = entry.pending_kinematic_target.as_mut() {
                target.translation = translate(target.translation);
            }
            if let Some(&(old_pose, _)) = pre_poses.get(&entity) {
                let desired_p = to_bx_vec3(translate(from_bx_vec3(old_pose.p)));
                let current_pose = self.storage.world().body_transform(entry.body_id);
                if current_pose.is_none_or(|p| p.p != desired_p || p.q != old_pose.q) {
                    checked_native!(
                        self,
                        self.storage.world_mut().set_body_transform(
                            entry.body_id,
                            desired_p,
                            old_pose.q
                        )
                    );
                    if entry.motion == RigidBodyMode::KinematicPosition
                        && let Some(target) = entry.pending_kinematic_target
                    {
                        let target_p = to_bx_vec3(target.translation);
                        let target_q = to_bx_quat(target.rotation);
                        if target_p != desired_p || target_q != old_pose.q {
                            checked_native!(
                                self,
                                self.storage.world_mut().set_kinematic_target(
                                    entry.body_id,
                                    target_p,
                                    target_q
                                )
                            );
                        }
                    }
                }
            }
        }
        // A later pose adjustment can wake an earlier neighbour.
        for entity in self.rebase_order() {
            let entry = &self.bodies[&entity];
            if entry.motion == RigidBodyMode::Dynamic
                && pre_poses.get(&entity).is_some_and(|&(_, awake)| !awake)
                && self.storage.world().is_body_enabled(entry.body_id) == Some(true)
                && self.storage.world().is_body_awake(entry.body_id) == Some(true)
            {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .set_body_sleeping(entry.body_id, true)
                );
            }
        }
        checked_native!(self, self.storage.world_mut().sync_queries());

        #[cfg(feature = "reelback")]
        {
            self.finish_rebase(backup);
            if self.failure.is_some() {
                return;
            }
        }
        for pair in self.active_contacts.values_mut() {
            pair.point = translate_contact(pair.a, pair.b, pair.point);
        }
        for (pair, _) in &mut self.pending_rebase_contacts {
            pair.point = translate_contact(pair.a, pair.b, pair.point);
        }
        for contact in MessageCursor::default().read_mut(contacts) {
            contact.point = translate_contact(contact.a, contact.b, contact.point);
        }
        for impact in MessageCursor::default().read_mut(impacts) {
            impact.point = translate_contact(impact.a, impact.b, impact.point);
        }
        for (entity, mut wheel) in &mut inputs.wheels {
            if let Some(mut contact) = wheel.contact {
                let point = translate_point(contact.entity, contact.point);
                if point != translate_point(entity, contact.point)
                    || translate_point(contact.entity, Vec3::ZERO)
                        != translate_point(entity, Vec3::ZERO)
                {
                    wheel.contact = None;
                    wheel.normal_load = 0.0;
                } else if point != contact.point {
                    contact.point = point;
                    wheel.contact = Some(contact);
                }
            }
        }
        for (entity, mut force) in &mut inputs.forces {
            let point = translate_point(entity, force.point);
            if point != force.point {
                force.point = point;
            }
        }
        for (entity, mut impulse) in &mut inputs.impulses {
            let point = translate_point(entity, impulse.point);
            if point != impulse.point {
                impulse.point = point;
            }
        }
        self.refresh_rebase_contacts();
    }

    #[cfg(feature = "debug-draw")]
    pub(crate) fn debug_draw(
        &self,
        config: &crate::PhysicsDebugDraw3dConfig,
        draw: &mut nara_render_frame::DebugDraw3d,
    ) {
        let mut joints: Vec<_> = self.joints.values().collect();
        joints.sort_unstable_by_key(|j| registration_order(j.order));
        for joint in joints {
            if draw.remaining_lines() == 0 {
                return;
            }
            let (Some(first_entry), Some(second_entry)) = (
                self.bodies.get(&joint.spec.first),
                self.bodies.get(&joint.spec.second),
            ) else {
                continue;
            };
            let (Some(first_pose), Some(second_pose)) = (
                self.storage.world().body_transform(first_entry.body_id),
                self.storage.world().body_transform(second_entry.body_id),
            ) else {
                continue;
            };
            let p1 = from_bx_vec3(first_pose.p);
            let q1 = from_bx_quat(first_pose.q);
            let p2 = from_bx_vec3(second_pose.p);
            let q2 = from_bx_quat(second_pose.q);
            let from = p1 + q1 * joint.spec.first_frame.translation;
            let to = p2 + q2 * joint.spec.second_frame.translation;
            draw.line(p1, from, config.joint_color);
            draw.line(from, to, config.joint_color);
            draw.line(to, p2, config.joint_color);
        }

        let mut heightfield_remaining = config.heightfield_max_lines;
        let mut entities: Vec<_> = self.bodies.keys().copied().collect();
        entities.sort_unstable_by_key(|&e| registration_order(self.entity_order(e)));
        for entity in entities {
            if draw.remaining_lines() == 0 {
                return;
            }
            let Some(entry) = self.bodies.get(&entity) else {
                continue;
            };
            let Some(col) = entry.collider.as_ref() else {
                continue;
            };
            let Some(body_pose) = self.storage.world().body_transform(entry.body_id) else {
                continue;
            };
            let color = if col.sensor {
                config.sensor_color
            } else {
                match entry.motion {
                    RigidBodyMode::KinematicPosition | RigidBodyMode::KinematicVelocity => {
                        config.kinematic_color
                    }
                    RigidBodyMode::Dynamic
                        if !self
                            .storage
                            .world()
                            .is_body_awake(entry.body_id)
                            .unwrap_or(false) =>
                    {
                        config.sleeping_color
                    }
                    RigidBodyMode::Dynamic => config.dynamic_color,
                    RigidBodyMode::Static => config.static_color,
                }
            };
            let body_tf = Transform3 {
                p: body_pose.p,
                q: body_pose.q,
            };
            if let ColliderSpec::Primitive(Collider3d::Cuboid { half_extents }) = col.spec {
                let world_tf = compose_tf3(body_tf, compose_tf3(col.offset, col.base_offset));
                BaryxShapeLines {
                    draw,
                    tf: world_tf,
                    color,
                }
                .cuboid(half_extents);
                continue;
            }
            for &sid in &col.shapes {
                if draw.remaining_lines() == 0 {
                    return;
                }
                let Some(desc) = self.storage.world().shape(sid) else {
                    continue;
                };
                let world_tf = compose_tf3(body_tf, desc.local_transform);
                BaryxShapeLines {
                    draw,
                    tf: world_tf,
                    color,
                }
                .shape(&desc.shape, &mut heightfield_remaining);
            }
        }
    }
}

impl VehiclePhysicsBackend for BaryxWorld3d {
    fn vehicle_entity_order(&self, entity: Entity) -> EntityOrderKey {
        self.entity_order(entity)
    }

    fn vehicle_gravity(&self) -> Vec3 {
        self.gravity
    }

    fn vehicle_supports_mut(&mut self) -> &mut EntityHashMap<Support> {
        &mut self.vehicle_supports
    }

    fn dynamic_chassis_snapshot(&self, entity: Entity) -> Option<VehicleBodySnapshot> {
        let entry = self.bodies.get(&entity)?;
        (entry.motion == RigidBodyMode::Dynamic
            && entry.cached_mass.is_finite()
            && entry.cached_mass > 0.0)
            .then(|| self.make_vehicle_snapshot(entity, entry))
            .flatten()
    }

    fn body_snapshot(&self, entity: Entity) -> Option<VehicleBodySnapshot> {
        let entry = self.bodies.get(&entity)?;
        self.make_vehicle_snapshot(entity, entry)
    }

    fn body_velocity_at_contact(&self, entity: Entity, point: Vec3, dt: f32) -> Vec3 {
        let Some(entry) = self.bodies.get(&entity) else {
            return Vec3::ZERO;
        };
        let Some(pose) = self.storage.world().body_transform(entry.body_id) else {
            return Vec3::ZERO;
        };
        let world_com = from_bx_vec3(pose.p + pose.q.rotate(to_bx_vec3(entry.cached_local_com)));
        if entry.motion == RigidBodyMode::KinematicPosition {
            if let Some(target) = entry.pending_kinematic_target
                && dt > 0.0
            {
                let inv_dt = dt.recip();
                let cur_pose = from_bx_pose3(pose);
                let target_com = target.translation + target.rotation * entry.cached_local_com;
                let lin = (target_com - world_com) * inv_dt;
                let delta_q = (target.rotation * cur_pose.rotation.conjugate()).normalize();
                let delta_q = if delta_q.w < 0.0 { -delta_q } else { delta_q };
                let ang = delta_q.to_scaled_axis() * inv_dt;
                return lin + ang.cross(point - world_com);
            }
            Vec3::ZERO
        } else {
            let (lin, ang) = self
                .storage
                .world()
                .body_velocity(entry.body_id)
                .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
            from_bx_vec3(lin) + from_bx_vec3(ang).cross(point - world_com)
        }
    }

    fn vehicle_cast_ray(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Option<RayHit3d>, PhysicsError3d> {
        self.cast_ray_with_predicate(origin, direction, max_distance, filter, |_| true)
    }

    fn vehicle_cast_ray_all(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: PhysicsQueryFilter3d,
    ) -> Result<Vec<RayHit3d>, PhysicsError3d> {
        self.cast_ray_all(origin, direction, max_distance, filter)
    }

    fn wake_dynamic_body(&mut self, entity: Entity) {
        self.vehicle_woken_this_step.insert(entity);
        let Some(entry) = self.bodies.get_mut(&entity) else {
            return;
        };
        entry.vehicle_quiet_time = 0.0;
        if entry.motion == RigidBodyMode::Dynamic
            && !self
                .storage
                .world()
                .is_body_awake(entry.body_id)
                .unwrap_or(true)
        {
            checked_native!(
                self,
                self.storage
                    .world_mut()
                    .set_body_sleeping(entry.body_id, false)
            );
        }
    }

    fn apply_vehicle_wrench(
        &mut self,
        entity: Entity,
        force: Vec3,
        torque: Vec3,
    ) -> Option<(Vec3, Vec3)> {
        let entry = self.bodies.get(&entity)?;
        if entry.motion != RigidBodyMode::Dynamic {
            return None;
        }
        if !(entry.user_force + entry.step_force.force + force).is_finite()
            || !(entry.user_torque + entry.step_force.torque + torque).is_finite()
        {
            return None;
        }
        // Keep sleeping parked bodies asleep unless `wake_dynamic_body` explicitly woke them.
        if self
            .storage
            .world()
            .is_body_awake(entry.body_id)
            .unwrap_or(false)
        {
            self.vehicle_wrenched_this_step.insert(entity);
            checked_native!(
                self,
                self.storage
                    .world_mut()
                    .apply_force(entry.body_id, to_bx_vec3(force))
            );
            checked_native!(
                self,
                self.storage
                    .world_mut()
                    .apply_torque(entry.body_id, to_bx_vec3(torque))
            );
        }
        Some((entry.user_force, entry.user_torque))
    }

    fn restore_vehicle_wrench(
        &mut self,
        _entity: Entity,
        _original_force: Vec3,
        _original_torque: Vec3,
    ) {
        // Baryx clears transient forces on step; `entry.user_force`/`user_torque` remain unchanged.
    }
}

impl BaryxWorld3d {
    fn make_vehicle_snapshot(
        &self,
        entity: Entity,
        entry: &BaryxBodyEntry,
    ) -> Option<VehicleBodySnapshot> {
        let bx_pose = self.storage.world().body_transform(entry.body_id)?;
        let pose = from_bx_pose3(bx_pose);
        let is_dynamic = entry.motion == RigidBodyMode::Dynamic;
        let is_sleeping = is_dynamic
            && !self
                .storage
                .world()
                .is_body_awake(entry.body_id)
                .unwrap_or(false);
        let center_of_mass = pose.translation + pose.rotation * entry.cached_local_com;
        let (lin, ang) = self
            .storage
            .world()
            .body_velocity(entry.body_id)
            .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
        let inv_m = if is_dynamic && entry.cached_mass > 0.0 {
            1.0 / entry.cached_mass
        } else {
            0.0
        };
        let locks = entry.locked_axes;
        let effective_inv_mass = Vec3::new(
            if locks.lock_translation_x { 0.0 } else { inv_m },
            if locks.lock_translation_y { 0.0 } else { inv_m },
            if locks.lock_translation_z { 0.0 } else { inv_m },
        );
        let effective_world_inv_inertia = if is_dynamic {
            if let Some(local_inv) = invert_spd_sym_mat3_scale_aware(entry.cached_local_inertia) {
                let r = Mat3::from_quat(pose.rotation);
                let world_inv = r * local_inv * r.transpose();
                let rot_mask = Vec3::new(
                    if locks.lock_rotation_x { 0.0 } else { 1.0 },
                    if locks.lock_rotation_y { 0.0 } else { 1.0 },
                    if locks.lock_rotation_z { 0.0 } else { 1.0 },
                );
                Mat3::from_cols(
                    world_inv.x_axis * rot_mask * rot_mask.x,
                    world_inv.y_axis * rot_mask * rot_mask.y,
                    world_inv.z_axis * rot_mask * rot_mask.z,
                )
            } else {
                Mat3::ZERO
            }
        } else {
            Mat3::ZERO
        };
        let gravity_scale = self
            .storage
            .world()
            .body_gravity_scale(entry.body_id)
            .unwrap_or(entry.gravity_scale);
        let area_force = self
            .step_area_forces
            .get(&entity)
            .copied()
            .unwrap_or(Vec3::ZERO);
        Some(VehicleBodySnapshot {
            pose,
            is_dynamic,
            is_sleeping,
            center_of_mass,
            linear_velocity: from_bx_vec3(lin),
            angular_velocity: from_bx_vec3(ang),
            effective_inv_mass,
            effective_world_inv_inertia,
            user_force: entry.user_force + entry.step_force.force + area_force,
            user_torque: entry.user_torque + entry.step_force.torque,
            gravity_scale,
        })
    }
}

/// Static-only `baryx-3d` scene backing [`crate::stateless::StaticCollisionScene`].
pub(crate) struct BaryxStaticScene3d {
    world: World3d,
    body_ids: HashMap<BodyId, StaticColliderId>,
    shape_bodies: HashMap<ShapeId, BodyId>,
    body_sensors: HashMap<BodyId, bool>,
    total_count: usize,
}

impl BaryxStaticScene3d {
    pub(crate) fn build(
        colliders: Vec<(StaticColliderId, StaticCollider3d)>,
    ) -> Result<Self, CollisionError> {
        let mut world = World3d::new();
        let mut body_ids = HashMap::new();
        let mut shape_bodies = HashMap::new();
        let mut body_sensors = HashMap::new();
        let total_count = colliders.len();
        for (id, collider) in colliders {
            let tf = to_bx_tf3(*collider.position())?;
            if !collider.is_enabled() {
                continue;
            }
            let bx_parts = collider.shape().baryx_parts()?;
            for (local_tf, sh) in bx_parts {
                let bounds = sh.world_aabb(compose_tf3(tf, *local_tf));
                let ext = bounds.max - bounds.min;
                if !bounds.min.is_finite()
                    || !bounds.max.is_finite()
                    || !nara_physics::has_finite_squared_length([ext.x, ext.y, ext.z])
                {
                    return Err(PhysicsError3d::InvalidCollider.into());
                }
            }
            let mut desc = BodyDesc3d::static_at(tf.p);
            desc.rotation = tf.q;
            desc.user_data = id as u64;
            let body_id = world
                .create_body(desc)
                .map_err(|_| PhysicsError3d::InvalidPose)?;
            for (local_tf, sh) in bx_parts {
                let mut sd = ShapeDesc3d::new(sh.clone());
                sd.local_transform = *local_tf;
                sd.is_sensor = collider.is_sensor();
                sd.user_data = id as u64;
                let sid = world
                    .attach_shape(body_id, sd)
                    .map_err(|_| PhysicsError3d::InvalidCollider)?;
                shape_bodies.insert(sid, body_id);
            }
            body_ids.insert(body_id, id);
            body_sensors.insert(body_id, collider.is_sensor());
        }
        let _ = world.sync_queries();
        Ok(Self {
            world,
            body_ids,
            shape_bodies,
            body_sensors,
            total_count,
        })
    }

    pub(crate) fn collider_count(&self) -> usize {
        self.total_count
    }

    pub(crate) fn cast_ray(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        solid: bool,
        filter: StaticQueryFilter<'_>,
        include: impl Fn(StaticColliderId) -> bool,
    ) -> Result<Option<StaticRayHit<Vec3>>, CollisionError> {
        let (ray, _) = BaryxWorld3d::validate_ray_3d(origin, direction, max_distance)?;
        let qf = QueryFilter3d {
            sensor_mode: if filter.include_sensors {
                SensorMode::Include
            } else {
                SensorMode::Exclude
            },
            treat_convex_as_solid: solid,
            ..QueryFilter3d::ALL
        };
        let mut best: Option<StaticRayHit<Vec3>> = None;
        let _ = self.world.cast_ray_with_control(ray, qf, |hit| {
            let Some(&id) = self.body_ids.get(&hit.body_id) else {
                return CastControl3d::Continue;
            };
            let is_sensor = self
                .body_sensors
                .get(&hit.body_id)
                .copied()
                .unwrap_or(false);
            if !filter.includes(id, is_sensor) || !include(id) {
                return CastControl3d::Continue;
            }
            let dist = (hit.t as f32).max(0.0);
            if dist > max_distance {
                return CastControl3d::Continue;
            }
            let normal = from_bx_vec3(hit.normal).normalize_or_zero();
            let point = from_bx_vec3(hit.point);
            if !point.is_finite() || normal == Vec3::ZERO {
                return CastControl3d::Continue;
            }
            let candidate = StaticRayHit {
                id,
                distance: dist + 0.0,
                point,
                normal,
            };
            if best.is_none_or(|prior| StaticRayHit::compare(&candidate, &prior).is_lt()) {
                best = Some(candidate);
            }
            CastControl3d::Continue
        });
        Ok(best)
    }

    pub(crate) fn cast_ray_all(
        &self,
        origin: Vec3,
        direction: Vec3,
        max_distance: f32,
        filter: StaticQueryFilter<'_>,
    ) -> Result<Vec<StaticRayHit<Vec3>>, CollisionError> {
        let (ray, _) = BaryxWorld3d::validate_ray_3d(origin, direction, max_distance)?;
        let qf = QueryFilter3d {
            sensor_mode: if filter.include_sensors {
                SensorMode::Include
            } else {
                SensorMode::Exclude
            },
            treat_convex_as_solid: false,
            ..QueryFilter3d::ALL
        };
        let mut per_id: HashMap<StaticColliderId, StaticRayHit<Vec3>> = HashMap::new();
        let _ = self.world.cast_ray_with_control(ray, qf, |hit| {
            let Some(&id) = self.body_ids.get(&hit.body_id) else {
                return CastControl3d::Continue;
            };
            let is_sensor = self
                .body_sensors
                .get(&hit.body_id)
                .copied()
                .unwrap_or(false);
            if !filter.includes(id, is_sensor) {
                return CastControl3d::Continue;
            }
            let dist = (hit.t as f32).max(0.0);
            if dist > max_distance {
                return CastControl3d::Continue;
            }
            let normal = from_bx_vec3(hit.normal).normalize_or_zero();
            let point = from_bx_vec3(hit.point);
            if !point.is_finite() || normal == Vec3::ZERO {
                return CastControl3d::Continue;
            }
            let candidate = StaticRayHit {
                id,
                distance: dist + 0.0,
                point,
                normal,
            };
            per_id
                .entry(id)
                .and_modify(|prior| {
                    if candidate.distance < prior.distance {
                        *prior = candidate;
                    }
                })
                .or_insert(candidate);
            CastControl3d::Continue
        });
        let mut hits: Vec<_> = per_id.into_values().collect();
        hits.sort_unstable_by(StaticRayHit::compare);
        Ok(hits)
    }

    pub(crate) fn shape_contacts(
        &self,
        shape: &StaticShape3d,
        pose: PhysicsPose3d,
        max_clearance: f32,
        filter: StaticQueryFilter<'_>,
    ) -> Result<StaticShapeContacts<Vec3>, CollisionError> {
        if !nara_physics::valid_query_distance(max_clearance) {
            return Err(CollisionError::InvalidClearance);
        }
        let tf = to_bx_tf3(pose)?;
        let parts = shape.baryx_parts()?;
        let mut results = StaticShapeContacts::default();
        let qf = QueryFilter3d {
            sensor_mode: if filter.include_sensors {
                SensorMode::Include
            } else {
                SensorMode::Exclude
            },
            ..QueryFilter3d::ALL
        };
        let mut per_id: HashMap<StaticColliderId, StaticShapeContact<Vec3>> = HashMap::new();
        for (local_tf, sh) in parts {
            let query_tf = compose_tf3(tf, *local_tf);
            let bounds = sh.world_aabb(query_tf);
            let ext = bounds.max - bounds.min;
            if !bounds.min.is_finite()
                || !bounds.max.is_finite()
                || !nara_physics::has_finite_squared_length([ext.x, ext.y, ext.z])
            {
                return Err(PhysicsError3d::InvalidCollider.into());
            }
            let pad = BxVec3::splat(max_clearance);
            let search = Aabb3::new(bounds.min - pad, bounds.max + pad);
            let search_ext = search.max - search.min;
            if !search.min.is_finite() || !search.max.is_finite() || !search_ext.is_finite() {
                return Err(CollisionError::InvalidClearance);
            }
            if sh.is_concave() {
                let mut candidates = Vec::new();
                let _ = self.world.query_aabb(search, qf, &mut candidates);
                for sid in candidates {
                    let Some(&bid) = self.shape_bodies.get(&sid) else {
                        continue;
                    };
                    let Some(&id) = self.body_ids.get(&bid) else {
                        continue;
                    };
                    let is_sensor = self.body_sensors.get(&bid).copied().unwrap_or(false);
                    if !filter.includes(id, is_sensor) {
                        continue;
                    }
                    let (Some(desc), Some(body_pose)) =
                        (self.world.shape(sid), self.world.body_transform(bid))
                    else {
                        continue;
                    };
                    if desc.shape.is_concave() {
                        results.unsupported_ids.push(id);
                        continue;
                    }
                    let target_tf = compose_tf3(
                        Transform3 {
                            p: body_pose.p,
                            q: body_pose.q,
                        },
                        desc.local_transform,
                    );
                    visit_oriented_patches_3d(
                        &desc.shape,
                        target_tf,
                        sh,
                        query_tf,
                        max_clearance,
                        SimdMode::Auto,
                        |_, m, _, _| {
                            let Some(normal) = from_bx_vec3(m.normal).try_normalize() else {
                                return;
                            };
                            for p in m.points() {
                                let witness_target = from_bx_vec3(
                                    target_tf.p + target_tf.q.rotate(p.local_anchor_a),
                                );
                                let witness_query =
                                    from_bx_vec3(query_tf.p + query_tf.q.rotate(p.local_anchor_b));
                                let sep = (witness_query - witness_target).dot(normal);
                                if !sep.is_finite()
                                    || !witness_target.is_finite()
                                    || !witness_query.is_finite()
                                    || sep > max_clearance
                                {
                                    continue;
                                }
                                let candidate = StaticShapeContact::new(
                                    id,
                                    witness_target,
                                    witness_query,
                                    normal,
                                    sep,
                                );
                                per_id
                                    .entry(id)
                                    .and_modify(|prior| {
                                        if candidate.surface_clearance < prior.surface_clearance {
                                            *prior = candidate;
                                        }
                                    })
                                    .or_insert(candidate);
                            }
                        },
                    );
                }
                continue;
            }
            let mut hits: Vec<WorldShapeCastHit3d> = Vec::new();
            let _ = self.world.collide_shape(
                sh,
                BodyPose3d::new(query_tf.p, query_tf.q),
                max_clearance,
                qf,
                &mut hits,
            );
            for h in hits {
                let Some(&id) = self.body_ids.get(&h.body) else {
                    continue;
                };
                let is_sensor = self.body_sensors.get(&h.body).copied().unwrap_or(false);
                if !filter.includes(id, is_sensor) || h.separation > max_clearance {
                    continue;
                }
                let normal = from_bx_vec3(h.contact_normal)
                    .try_normalize()
                    .unwrap_or(Vec3::Y);
                let candidate = StaticShapeContact::new(
                    id,
                    from_bx_vec3(h.witness_target),
                    from_bx_vec3(h.witness_query),
                    normal,
                    h.separation,
                );
                per_id
                    .entry(id)
                    .and_modify(|prior| {
                        if candidate.surface_clearance < prior.surface_clearance {
                            *prior = candidate;
                        }
                    })
                    .or_insert(candidate);
            }
        }
        results.contacts = per_id.into_values().collect();
        results.contacts.sort_unstable_by_key(|c| c.id);
        results.unsupported_ids.sort_unstable();
        results.unsupported_ids.dedup();
        Ok(results)
    }

    pub(crate) fn overlaps_shape(
        &self,
        shape: &StaticShape3d,
        pose: PhysicsPose3d,
        filter: StaticQueryFilter<'_>,
    ) -> Result<bool, CollisionError> {
        let contacts = self.shape_contacts(shape, pose, 0.0, filter)?;
        if contacts.contacts.iter().any(|c| c.surface_clearance <= 0.0) {
            return Ok(true);
        }
        if !contacts.unsupported_ids.is_empty() {
            return Err(CollisionError::UnsupportedShapePair);
        }
        Ok(false)
    }
}

#[inline]
fn canonical_shape_pair(a: ShapeId, b: ShapeId) -> (ShapeId, ShapeId) {
    if a.raw() <= b.raw() { (a, b) } else { (b, a) }
}

struct NativeJointCache {
    linear: [f32; 3],
    angular: [f32; 3],
    rows: [f32; 7],
    phase: f32,
    last_h: f32,
}

struct NativeWarm {
    normal: [f32; 3],
    slide: [f32; 3],
    roll: [f32; 3],
    spin: f32,
    count: usize,
    anchors: [[[f32; 3]; 2]; 4],
    ids: [u32; 4],
    lambda: [f32; 4],
    last_h: f32,
}

struct NativeContactPair {
    shapes: [ShapeId; 2],
    touching: bool,
    is_sensor: bool,
    warms: Vec<NativeWarm>,
}

#[derive(Default)]
struct NativeSolverCaches {
    body_sleep: HashMap<BodyId, f32>,
    sleep_drift: HashMap<BodyId, [f32; 9]>,
    joint_caches: HashMap<JointId, NativeJointCache>,
    contact_warms: Vec<NativeContactPair>,
}

fn read_flag(r: &mut BinaryReader<'_>) -> Option<bool> {
    match r.u8().ok()? {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}
fn read_len(r: &mut BinaryReader<'_>) -> Option<usize> {
    usize::try_from(r.u64().ok()?).ok()
}
fn skip_records(r: &mut BinaryReader<'_>, stride: usize) -> Option<usize> {
    let n = read_len(r)?;
    r.bytes(n.checked_mul(stride)?).ok()?;
    Some(n)
}
fn skip_pool(r: &mut BinaryReader<'_>) -> Option<usize> {
    r.u64().ok()?;
    skip_records(r, 4)
}
fn stat_pools(r: &mut BinaryReader<'_>) -> Option<[usize; 4]> {
    r.bytes(20).ok()?; // tick and gravity
    skip_records(r, 1)?; // solver configuration
    r.u32().ok()?;
    Some([skip_pool(r)?, skip_pool(r)?, skip_pool(r)?, skip_pool(r)?])
}
fn stat_reader(bytes: &[u8]) -> Option<(BinaryReader<'_>, BinaryReader<'_>)> {
    let frame = decode_frame(
        bytes,
        WorldKind::World3d,
        BinaryLimits {
            max_total_bytes: bytes.len(),
            ..Default::default()
        },
    )
    .ok()?;
    let mut r = BinaryReader::new(frame.payload);
    let mut stat = None;
    let mut drift = BinaryReader::new(&[]);
    for tag in [
        b"META", b"STAT", b"SHAP", b"OUTP", b"SOL3", b"SLP3", b"MATL",
    ] {
        let optional = matches!(tag, b"SOL3" | b"SLP3" | b"MATL");
        if optional && !frame.payload[r.position()..].starts_with(tag) {
            continue;
        }
        if r.bytes(4).ok()? != tag || r.u16().ok()? != 1 || r.u16().ok()? != 0 {
            return None;
        }
        let len = read_len(&mut r)?;
        let section = r.bytes(len).ok()?;
        if optional && section.is_empty() {
            return None;
        }
        if tag == b"STAT" {
            stat = Some(BinaryReader::new(section));
        } else if tag == b"SLP3" {
            drift = BinaryReader::new(section);
        }
    }
    if r.remaining() != 0 {
        return None;
    }
    Some((stat?, drift))
}
fn solver_caches(bytes: &[u8]) -> Result<NativeSolverCaches, nara_app::FixedDigestError> {
    stat_reader(bytes)
        .and_then(|(mut r, drift)| parse_baryx_stat_v1_caches(&mut r, drift))
        .ok_or_else(|| {
            nara_app::FixedDigestError::Encoding("malformed Baryx 3D STAT v1 solver cache".into())
        })
}

fn parse_baryx_stat_v1_caches(
    r: &mut BinaryReader<'_>,
    mut drift: BinaryReader<'_>,
) -> Option<NativeSolverCaches> {
    fn read_f32_3(r: &mut BinaryReader<'_>) -> Option<[f32; 3]> {
        Some([
            r.finite_f32().ok()?,
            r.finite_f32().ok()?,
            r.finite_f32().ok()?,
        ])
    }
    fn skip_inline_shape(r: &mut BinaryReader<'_>) -> Option<()> {
        match r.u32().ok()? {
            0 => r.bytes(16).ok()?,  // Sphere: vec3 + f32
            1 => r.bytes(12).ok()?,  // Box: vec3
            2 => r.bytes(8).ok()?,   // Cylinder: 2*f32
            3 => r.bytes(28).ok()?,  // Capsule: 2*vec3 + f32
            9 => r.bytes(16).ok()?,  // HalfSpace: vec3 + f32
            10 => r.bytes(32).ok()?, // TaperedCapsule: 2*vec3 + 2*f32
            11 => r.bytes(16).ok()?, // TaperedCylinder
            13 => r.bytes(12).ok()?, // Empty
            _ => return None,
        };
        Some(())
    }
    fn read_body_sim(
        r: &mut BinaryReader<'_>,
        body_sleep: &mut HashMap<BodyId, f32>,
    ) -> Option<BodyId> {
        let id_raw = r.u64().ok()?;
        let id = BodyId::from_raw((id_raw >> 32) as u32, id_raw as u32);
        // pos(24) + rot(16) + center(12) + inv_mass(4) + inertia(24) = 80
        r.bytes(80).ok()?;
        if read_flag(r)? {
            let _head = r.u64().ok()?;
        }
        // force(12) + torque(12) = 24
        r.bytes(24).ok()?;
        if read_flag(r)? {
            // target pos(24) + rot(16) = 40
            r.bytes(40).ok()?;
        }
        // lin_damp(4) + ang_damp(4) + grav_scale(4) = 12
        r.bytes(12).ok()?;
        let sleep = r.finite_f32().ok()?;
        // steps(4) + iters(4) = 8
        r.bytes(8).ok()?;
        if body_sleep.insert(id, sleep).is_some() {
            return None;
        }
        Some(id)
    }
    fn read_link(
        r: &mut BinaryReader<'_>,
        joint_caches: &mut HashMap<JointId, NativeJointCache>,
    ) -> Option<()> {
        let id_raw = r.u64().ok()?;
        let id = JointId::from_raw((id_raw >> 32) as u32, id_raw as u32);
        // body_a(8) + body_b(8) + tf_a(28) + anchor_b(12) + rot_b(16) + collide(1) = 73
        r.bytes(73).ok()?;
        if read_flag(r)? {
            r.bytes(4).ok()?;
        }
        if read_flag(r)? {
            r.bytes(4).ok()?;
        }
        // hertz(4) + zeta(4) + extra_substeps(4) + extra_iters(4) + user_data(8) = 24
        r.bytes(24).ok()?;
        match r.u32().ok()? {
            0 | 1 => {}
            2 => {
                r.bytes(8).ok()?;
            }
            3 | 4 => {
                if read_flag(r)? {
                    r.bytes(8).ok()?;
                }
                if read_flag(r)? {
                    r.bytes(8).ok()?;
                }
            }
            5 => {
                r.bytes(32).ok()?;
            }
            6 => {
                for _ in 0..6 {
                    match r.u32().ok()? {
                        0 | 1 => {}
                        2 | 3 => {
                            r.bytes(8).ok()?;
                        }
                        _ => return None,
                    }
                }
            }
            7 | 8 => {
                r.bytes(28).ok()?;
            }
            9 => {
                r.bytes(57).ok()?;
            }
            10 => {
                r.bytes(16).ok()?;
                if read_flag(r)? {
                    r.bytes(52).ok()?;
                }
            }
            11 => {
                // Path id, rotation mode, friction, limits, and motor
                r.bytes(13).ok()?;
                if read_flag(r)? {
                    r.bytes(8).ok()?;
                }
                let size = match r.u8().ok()? {
                    0 => 0,
                    1 => 8,
                    2 => 16,
                    _ => return None,
                };
                r.bytes(size).ok()?;
            }
            _ => return None,
        }
        let linear = read_f32_3(r)?;
        let angular = read_f32_3(r)?;
        let mut rows = [0.0f32; 7];
        for slot in &mut rows {
            *slot = r.finite_f32().ok()?;
        }
        let phase = r.finite_f32().ok()?;
        let last_h = r.finite_f32().ok()?;
        if joint_caches
            .insert(
                id,
                NativeJointCache {
                    linear,
                    angular,
                    rows,
                    phase,
                    last_h,
                },
            )
            .is_some()
        {
            return None;
        }
        Some(())
    }
    fn read_contacts(
        r: &mut BinaryReader<'_>,
        contact_warms: &mut Vec<NativeContactPair>,
    ) -> Option<()> {
        let n = read_len(r)?;
        if n > r.remaining() / 42 {
            return None;
        }
        for _ in 0..n {
            let s0_raw = r.u64().ok()?;
            let s1_raw = r.u64().ok()?;
            let _b0_raw = r.u64().ok()?;
            let _b1_raw = r.u64().ok()?;
            let sensor = r.u8().ok()?;
            let touching = read_flag(r)?;
            let nw = usize::try_from(r.u64().ok()?).ok()?;
            if nw > 8 || nw > r.remaining() / 176 || !matches!(sensor, 0 | 1 | 255) {
                return None;
            }
            let mut warms = Vec::with_capacity(nw);
            for _ in 0..nw {
                let normal = read_f32_3(r)?;
                let slide = read_f32_3(r)?;
                let roll = read_f32_3(r)?;
                let spin = r.finite_f32().ok()?;
                let count = r.u32().ok()? as usize;
                if count > 4 {
                    return None;
                }
                let mut anchors = [[[0.0f32; 3]; 2]; 4];
                for pair in &mut anchors {
                    pair[0] = read_f32_3(r)?;
                    pair[1] = read_f32_3(r)?;
                }
                let mut ids = [0u32; 4];
                for id in &mut ids {
                    *id = r.u32().ok()?;
                }
                let mut lambda = [0.0f32; 4];
                for l in &mut lambda {
                    *l = r.finite_f32().ok()?;
                }
                let last_h = r.finite_f32().ok()?;
                warms.push(NativeWarm {
                    normal,
                    slide,
                    roll,
                    spin,
                    count,
                    anchors,
                    ids,
                    lambda,
                    last_h,
                });
            }
            contact_warms.push(NativeContactPair {
                shapes: [
                    ShapeId::from_raw((s0_raw >> 32) as u32, s0_raw as u32),
                    ShapeId::from_raw((s1_raw >> 32) as u32, s1_raw as u32),
                ],
                touching,
                is_sensor: sensor != 255,
                warms,
            });
        }
        Some(())
    }

    let [body_slots, shape_slots, joint_slots, _] = stat_pools(r)?;
    if skip_records(r, 16)? != body_slots || skip_records(r, 8)? != body_slots {
        return None;
    }
    let ns = read_len(r)?;
    if ns != shape_slots || ns > r.remaining() / 19 {
        return None;
    }
    let mut live_shapes = 0;
    for _ in 0..ns {
        r.bytes(16).ok()?; // id + owner
        if read_flag(r)? {
            r.bytes(8).ok()?;
        }
        if read_flag(r)? {
            live_shapes += 1;
            // Local transform, material coefficients, combine rules, filter and sensor.
            r.bytes(63).ok()?;
            if r.u8().ok()? & 0x80 != 0 {
                r.u16().ok()?;
            } // fallback material
            r.u64().ok()?; // user data
            if r.u32().ok()? == u32::MAX {
                skip_inline_shape(r)?;
            }
        }
        if r.u8().ok()? > 2 {
            return None;
        }
    }

    let mut body_sleep = HashMap::new();
    let mut joint_caches = HashMap::new();
    let mut contact_warms = Vec::new();

    // static_set + disabled_set
    for _ in 0..2 {
        let count = usize::try_from(r.u64().ok()?).ok()?;
        for _ in 0..count {
            let _idx = r.u32().ok()?;
            read_body_sim(r, &mut body_sleep)?;
        }
    }
    // awake_set
    let awake_n = usize::try_from(r.u64().ok()?).ok()?;
    // SLP3 indexes the dense awake set. Canonicalize those indices by body identity.
    let mut sleep_drift = HashMap::new();
    let mut next = if drift.remaining() != 0 {
        Some(read_len(&mut drift)?)
    } else {
        None
    };
    for index in 0..awake_n {
        let _idx = r.u32().ok()?;
        let id = read_body_sim(r, &mut body_sleep)?;
        if next == Some(index) {
            let mut values = [0.; 9];
            for value in &mut values {
                *value = drift.finite_f32().ok()?;
            }
            sleep_drift.insert(id, values);
            next = if drift.remaining() != 0 {
                Some(read_len(&mut drift)?)
            } else {
                None
            };
        }
        r.bytes(24).ok()?; // lin_vel + ang_vel
    }
    if next.is_some() {
        return None;
    }
    // sleeping_directory
    let dir_n = usize::try_from(r.u64().ok()?).ok()?;
    for _ in 0..dir_n {
        if !read_flag(r)? {
            continue;
        }
        let sb_n = usize::try_from(r.u64().ok()?).ok()?;
        for _ in 0..sb_n {
            read_body_sim(r, &mut body_sleep)?;
        }
        read_contacts(r, &mut contact_warms)?;
        let sj_n = usize::try_from(r.u64().ok()?).ok()?;
        for _ in 0..sj_n {
            read_link(r, &mut joint_caches)?;
        }
    }
    // awake links + awake contacts
    let links_n = usize::try_from(r.u64().ok()?).ok()?;
    for _ in 0..links_n {
        read_link(r, &mut joint_caches)?;
    }
    read_contacts(r, &mut contact_warms)?;

    if body_sleep.len() > body_slots
        || joint_caches.len() > joint_slots
        || body_sleep.keys().any(|id| id.index as usize >= body_slots)
        || joint_caches
            .keys()
            .any(|id| id.index as usize >= joint_slots)
    {
        return None;
    }
    // Pending contacts, sensors, previous sensor pairs, mass overrides and moves.
    for stride in [32, 32, 32, 48, 123] {
        skip_records(r, stride)?;
    }
    let paths = skip_pool(r)?;
    if read_len(r)? != paths {
        return None;
    }
    for _ in 0..paths {
        if read_flag(r)? {
            read_flag(r)?;
            skip_records(r, 36)?;
        }
    }
    // Nara mounts individual shapes, with no streamed chunks or custom codecs.
    if read_len(r)? != 0 || read_flag(r)? {
        return None;
    }
    r.u64().ok()?; // chunk revision
    if read_len(r)? != 0 {
        return None;
    }
    skip_records(r, 16)?; // ignored pairs
    skip_records(r, 8)?; // planes
    for _ in 0..read_len(r)? {
        r.bytes(12).ok()?;
        let children = skip_pool(r)?;
        r.bytes(children.checked_mul(8)?).ok()?;
    }
    for stride in [28, 24, 24, 24] {
        skip_records(r, stride)?;
    } // surfaces, passages and latches
    r.u64().ok()?; // next custom constraint
    if read_len(r)? != 0 {
        return None;
    }
    if read_flag(r)? {
        let mut seen = vec![false; live_shapes];
        for _ in 0..live_shapes {
            let rank = (r.u32().ok()? as usize).checked_sub(1)?;
            if std::mem::replace(seen.get_mut(rank)?, true) {
                return None;
            }
        }
    }
    if r.remaining() != 0 {
        return None;
    }
    Some(NativeSolverCaches {
        body_sleep,
        sleep_drift,
        joint_caches,
        contact_warms,
    })
}

#[cfg(feature = "debug-draw")]
const DEBUG_RING_SEGMENTS: usize = 24;
#[cfg(feature = "debug-draw")]
const DEBUG_CAP_SEGMENTS: usize = DEBUG_RING_SEGMENTS / 2;

#[cfg(feature = "debug-draw")]
struct BaryxShapeLines<'a> {
    draw: &'a mut nara_render_frame::DebugDraw3d,
    tf: Transform3,
    color: Color,
}

#[cfg(feature = "debug-draw")]
impl BaryxShapeLines<'_> {
    fn world_point(&self, point: Vec3) -> Vec3 {
        from_bx_vec3(self.tf.p + self.tf.q.rotate(to_bx_vec3(point)))
    }

    fn line(&mut self, a: Vec3, b: Vec3) {
        self.draw
            .line(self.world_point(a), self.world_point(b), self.color);
    }

    fn outline(&mut self, mut points: impl Iterator<Item = Vec3>) {
        let Some(first) = points.next() else {
            return;
        };
        let mut previous = first;
        for point in points {
            if self.draw.remaining_lines() == 0 {
                return;
            }
            self.line(previous, point);
            previous = point;
        }
        self.line(previous, first);
    }

    fn ring(&mut self, center: Vec3, x: Vec3, y: Vec3) {
        self.outline((0..DEBUG_RING_SEGMENTS).map(|i| {
            let (sin, cos) = (TAU * i as f32 / DEBUG_RING_SEGMENTS as f32).sin_cos();
            center + x * cos + y * sin
        }));
    }

    fn cuboid(&mut self, half_extents: Vec3) {
        let corners = [
            Vec3::NEG_ONE,
            Vec3::new(1.0, -1.0, -1.0),
            Vec3::new(1.0, 1.0, -1.0),
            Vec3::new(-1.0, 1.0, -1.0),
            Vec3::new(-1.0, -1.0, 1.0),
            Vec3::new(1.0, -1.0, 1.0),
            Vec3::ONE,
            Vec3::new(-1.0, 1.0, 1.0),
        ]
        .map(|p| self.world_point(p * half_extents));
        self.draw.box_outline(corners, self.color);
    }

    fn shape(&mut self, shape: &Shape3d, heightfield_remaining: &mut usize) {
        match shape {
            Shape3d::Box(b) => self.cuboid(from_bx_vec3(b.half_extents)),
            Shape3d::Sphere(s) => {
                let c = from_bx_vec3(s.center);
                let [x, y, z] = [Vec3::X, Vec3::Y, Vec3::Z].map(|axis| axis * s.radius);
                for (a, b) in [(x, y), (x, z), (y, z)] {
                    self.ring(c, a, b);
                }
            }
            Shape3d::Capsule(c) => {
                let a = from_bx_vec3(c.a);
                let b = from_bx_vec3(c.b);
                let center = (a + b) * 0.5;
                let axis_vec = b - a;
                let half_height = axis_vec.length() * 0.5;
                let rot = if half_height > 0.0 {
                    Quat::from_rotation_arc(Vec3::Y, axis_vec / (2.0 * half_height))
                } else {
                    Quat::IDENTITY
                };
                let mut capsule = BaryxShapeLines {
                    draw: self.draw,
                    tf: compose_tf3(
                        self.tf,
                        Transform3 {
                            p: to_bx_vec3(center),
                            q: to_bx_quat(rot),
                        },
                    ),
                    color: self.color,
                };
                for axis in [Vec3::X, Vec3::Z] {
                    let upper = (0..=DEBUG_CAP_SEGMENTS).map(|i| {
                        let (sin, cos) = (PI * i as f32 / DEBUG_CAP_SEGMENTS as f32).sin_cos();
                        axis * (cos * c.radius) + Vec3::Y * (half_height + sin * c.radius)
                    });
                    capsule.outline(upper.clone().chain(upper.map(|p| -p)));
                }
                let x = Vec3::X * c.radius;
                let z = Vec3::Z * c.radius;
                for height in [-half_height, half_height] {
                    capsule.ring(Vec3::Y * height, x, z);
                }
            }
            Shape3d::Cylinder(c) => {
                let top = Vec3::Y * c.half_height;
                let bottom = -top;
                let x = Vec3::X * c.radius;
                let z = Vec3::Z * c.radius;
                self.ring(top, x, z);
                self.ring(bottom, x, z);
                for side in [x, -x, z, -z] {
                    self.line(top + side, bottom + side);
                }
            }
            Shape3d::ConvexHull(hull) => {
                let budget = self.draw.remaining_lines();
                if budget == 0 {
                    return;
                }
                let verts = hull.vertices();
                let (indices, counts) = hull.face_loops_flat();
                let mut seen = HashSet::new();
                let mut perimeter = Vec::new();
                let mut cursor = 0usize;
                for count in counts {
                    let len = count as usize;
                    let loop_verts = &indices[cursor..cursor + len];
                    cursor += len;
                    for i in 0..len {
                        let a = loop_verts[i];
                        let b = loop_verts[(i + 1) % len];
                        let edge = [a.min(b), a.max(b)];
                        if seen.insert(edge) {
                            perimeter.push(edge);
                        }
                    }
                }
                for index in debug_sampled_indices(perimeter.len(), budget) {
                    let [a, b] = perimeter[index];
                    self.line(
                        from_bx_vec3(verts[a as usize]),
                        from_bx_vec3(verts[b as usize]),
                    );
                }
            }
            Shape3d::TriMesh(mesh) => {
                let triangles = mesh.indices();
                let initial_samples = self.draw.remaining_lines().div_ceil(3);
                if initial_samples == 0 {
                    return;
                }
                let stride = triangles.len().div_ceil(initial_samples).max(1);
                let verts = mesh.vertices();
                let mut edges = HashSet::new();
                for &[a, b, c] in
                    (0..stride).flat_map(|offset| triangles.iter().skip(offset).step_by(stride))
                {
                    for (a, b) in [(a, b), (b, c), (c, a)] {
                        if self.draw.remaining_lines() == 0 {
                            return;
                        }
                        if edges.insert([a.min(b), a.max(b)]) {
                            self.line(
                                from_bx_vec3(verts[a as usize]),
                                from_bx_vec3(verts[b as usize]),
                            );
                        }
                    }
                }
            }
            Shape3d::HeightField(hf) => {
                let budget = (*heightfield_remaining).min(self.draw.remaining_lines());
                if budget == 0 {
                    return;
                }
                let rows = hf.rows().saturating_sub(1) as usize;
                let columns = hf.cols().saturating_sub(1) as usize;
                let cols_total = hf.cols() as usize;
                let horizontal_count = (rows + 1) * columns;
                let vertical_count = (columns + 1) * rows;
                let budget = budget.min(horizontal_count + vertical_count);
                let horizontal_budget = budget
                    .div_ceil(2)
                    .min(horizontal_count)
                    .max(budget.saturating_sub(vertical_count));
                let vertical_budget = budget - horizontal_budget;
                let scale = from_bx_vec3(hf.scale());
                let samples = hf.samples();
                let point = |row: usize, col: usize| {
                    Vec3::new(
                        col as f32 * scale.x,
                        samples[row * cols_total + col] * scale.y,
                        row as f32 * scale.z,
                    )
                };
                let horizontal =
                    debug_sampled_indices(horizontal_count, horizontal_budget).map(|index| {
                        let row = index / columns;
                        let col = index % columns;
                        (point(row, col), point(row, col + 1))
                    });
                let vertical =
                    debug_sampled_indices(vertical_count, vertical_budget).map(|index| {
                        let row = index % rows;
                        let col = columns - index / rows;
                        (point(row, col), point(row + 1, col))
                    });
                let before = self.draw.lines().len();
                for (a, b) in horizontal.chain(vertical) {
                    self.line(a, b);
                }
                *heightfield_remaining -= self.draw.lines().len() - before;
            }
            _ => {}
        }
    }
}

#[cfg(feature = "debug-draw")]
fn debug_sampled_indices(total: usize, budget: usize) -> impl Iterator<Item = usize> {
    let count = total.min(budget);
    let span = total.saturating_sub(1) as u128;
    let intervals = count.saturating_sub(1).max(1) as u128;
    (0..count).map(move |index| (index as u128 * span / intervals) as usize)
}

#[cfg(not(feature = "rapier"))]
pub(crate) fn compute_static_aabb_3d(
    parts: &[(Transform3, Shape3d)],
    pose: PhysicsPose3d,
) -> StaticAabb3d {
    let tf = to_bx_tf3(pose).unwrap_or(Transform3::IDENTITY);
    let mut min = BxVec3::new(f32::INFINITY, f32::INFINITY, f32::INFINITY);
    let mut max = BxVec3::new(f32::NEG_INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
    for (local, shape) in parts {
        let b = shape.world_aabb(compose_tf3(tf, *local));
        min = BxVec3::new(min.x.min(b.min.x), min.y.min(b.min.y), min.z.min(b.min.z));
        max = BxVec3::new(max.x.max(b.max.x), max.y.max(b.max.y), max.z.max(b.max.z));
    }
    StaticAabb3d {
        mins: from_bx_vec3(min),
        maxs: from_bx_vec3(max),
    }
}

#[cfg(test)]
mod unit_tests {
    use std::time::Duration;

    use nara_app::{App, FixedTime};
    use nara_core::{Quat, Vec3};
    use nara_scene::spatial::{SpatialPlugin, Transform};

    use super::*;
    use crate::{
        Collider3d, CompoundCollider3d, Joint3d, JointKind3d, MassProperties3d, Physics3dPlugin,
        PhysicsError3d, PhysicsPose3d, PhysicsWorld3d, RigidBody3d, Velocity3d,
    };

    const STEP: Duration = Duration::from_nanos(16_666_667);

    fn baryx_app() -> App {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, Physics3dPlugin::baryx()))
            .unwrap();
        app.insert_resource(FixedTime::new(STEP).unwrap()).unwrap();
        app
    }

    fn baryx_ref(physics: &PhysicsWorld3d) -> &BaryxWorld3d {
        match &physics.inner {
            crate::backend::WorldInner3d::Baryx(baryx) => baryx,
            #[cfg(feature = "rapier")]
            crate::backend::WorldInner3d::Rapier(_) => panic!("expected baryx backend"),
        }
    }

    fn baryx_mut(physics: &mut PhysicsWorld3d) -> &mut BaryxWorld3d {
        match &mut physics.inner {
            crate::backend::WorldInner3d::Baryx(baryx) => baryx,
            #[cfg(feature = "rapier")]
            crate::backend::WorldInner3d::Rapier(_) => panic!("expected baryx backend"),
        }
    }

    #[cfg(feature = "baryx-afterpose")]
    #[test]
    fn afterpose_queries_the_live_backend() {
        use nara_animation::SpatialQuery;
        let mut app = baryx_app();
        app.world_mut().unwrap().spawn((
            RigidBody3d::Static,
            Collider3d::Sphere { radius: 1. },
            Transform::IDENTITY,
        ));
        app.step_fixed(STEP).unwrap();
        let physics = app.world().resource::<PhysicsWorld3d>();
        let query = physics.afterpose_query().unwrap().unwrap();
        let hit = query.cast_ray(Vec3::Y * 2., Vec3::NEG_Y, 3.).unwrap();
        assert!((hit.distance - 1.).abs() < 1e-5);
        assert!(hit.normal.abs_diff_eq(Vec3::Y, 1e-5));
        #[cfg(feature = "rapier")]
        assert!(
            PhysicsWorld3d::with_backend(nara_physics::PhysicsBackend::Rapier)
                .afterpose_query()
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn stat_v1_consumes_tapered_cylinder_empty_and_path_motor() {
        use baryx_3d::{
            EmptyShape3d, PathConstraint3d, PathConstraintPathHermite3d, PathHermitePoint3d,
            PathMotor3d, TaperedCylinder3d,
        };
        let mut backend = BaryxWorld3d::default();
        let w = backend.storage.world_mut();
        let rail = w.create_body(BodyDesc3d::static_at(BxVec3::ZERO)).unwrap();
        let slider = w.create_body(BodyDesc3d::dynamic_at(BxVec3::X)).unwrap();
        w.attach_shape(
            rail,
            ShapeDesc3d::new(Shape3d::Empty(EmptyShape3d::default())),
        )
        .unwrap();
        let cylinder = TaperedCylinder3d::try_new(0.4, 0.2, 0.35, 0.02).unwrap();
        w.attach_shape(slider, ShapeDesc3d::new(Shape3d::TaperedCylinder(cylinder)))
            .unwrap();
        let tangent = BxVec3::X * 4.;
        let path = PathConstraintPathHermite3d::try_new(
            vec![
                PathHermitePoint3d::new(BxVec3::ZERO, tangent, BxVec3::Y),
                PathHermitePoint3d::new(tangent, tangent, BxVec3::Y),
            ],
            false,
        )
        .unwrap();
        let path = w.register_path(Arc::new(path)).unwrap();
        let pc = PathConstraint3d::new(path)
            .with_limits(0.2, 0.8)
            .with_motor(PathMotor3d::Position {
                target_fraction: 0.6,
                frequency: 6.,
                damping_ratio: 1.,
                max_force: 100.,
            });
        let joint = w
            .create_joint(JointDesc3d::path(rail, slider, JointFrame3d::default(), pc))
            .unwrap();
        let caches = backend.extract_native_solver_caches().unwrap();
        assert!(caches.joint_caches.contains_key(&joint));
        assert_eq!(caches.body_sleep.len(), 2);
    }

    #[test]
    fn stat_v1_rejects_trailing_bytes_with_valid_frame_checksum() {
        use baryx_3d::foundation::binary::encode_frame;
        let bytes = BaryxWorld3d::default().encode_binary_state().unwrap();
        let frame = decode_frame(&bytes, WorldKind::World3d, BinaryLimits::default()).unwrap();
        let mut payload = frame.payload.to_vec();
        let stat = payload.windows(4).position(|p| p == b"STAT").unwrap();
        let len = u64::from_le_bytes(payload[stat + 8..stat + 16].try_into().unwrap());
        payload[stat + 8..stat + 16].copy_from_slice(&(len + 1).to_le_bytes());
        payload.insert(stat + 16 + len as usize, 0);
        let mut bad = Vec::new();
        encode_frame(
            &mut bad,
            WorldKind::World3d,
            frame.required_capabilities,
            &payload,
        )
        .unwrap();
        assert!(matches!(
            solver_caches(&bad),
            Err(nara_app::FixedDigestError::Encoding(_))
        ));
    }

    #[test]
    fn checkpoint_restores_multiple_large_native_colliders_and_retired_slots() {
        let mut backend = BaryxWorld3d::default();
        let w = backend.storage.world_mut();
        for i in 0..3 {
            let body = w
                .create_body(BodyDesc3d::static_at(BxVec3::X * (i as f32 * 300.)))
                .unwrap();
            let field = Collider3d::Heightfield {
                rows: 257,
                columns: 257,
                heights: vec![i as f32; 257 * 257].into(),
                scale: Vec3::new(256., 1., 256.),
            };
            let shape = BaryxShape3d::from_collider_for_static(&field).unwrap();
            w.attach_shape(body, ShapeDesc3d::new(shape.shape)).unwrap();
        }
        let body = w.create_body(BodyDesc3d::static_at(BxVec3::ZERO)).unwrap();
        let thin = BaryxShape3d::from_collider_for_static(&Collider3d::Cuboid {
            half_extents: Vec3::new(1., 0.001, 1.),
        })
        .unwrap();
        assert!(matches!(thin.shape, Shape3d::TriMesh(_)));
        w.attach_shape(body, ShapeDesc3d::new(thin.shape)).unwrap();
        let hull = BaryxShape3d::from_collider_for_static(&Collider3d::ConvexHull {
            points: vec![Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::Z].into(),
        })
        .unwrap();
        w.attach_shape(body, ShapeDesc3d::new(hull.shape)).unwrap();
        let retired = w.create_body(BodyDesc3d::static_at(BxVec3::ZERO)).unwrap();
        w.destroy_body(retired).unwrap();
        w.sync_queries().unwrap();
        let mut cp = backend.try_capture_checkpoint().unwrap();
        // Lower the floors to exercise cumulative sizing without allocating a 4097² fixture.
        cp.limits = backend
            .mounted_limits(
                &cp.binary_state,
                BinaryLimits {
                    max_vertices: 1,
                    max_triangles: 1,
                    max_bodies: 1,
                    max_shapes: 1,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(cp.limits.max_vertices, 3 * 257 * 257 + 8 + 4);
        assert_eq!(cp.limits.max_triangles, 3 * 256 * 256 * 2 + 12 + 4);
        assert_eq!(cp.limits.max_bodies, 5);
        assert_eq!(cp.limits.max_shapes, 5);
        let mut restored = BaryxWorld3d::default();
        restored.try_restore_checkpoint(&cp).unwrap();
        assert_eq!(
            restored.state_digest().unwrap(),
            backend.state_digest().unwrap()
        );
    }

    #[test]
    fn rollback_keeps_teleport_and_velocity_until_primitive_retry() {
        let mut app = baryx_app();
        let id = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody3d::Dynamic,
                Collider3d::Sphere { radius: 1. },
                Transform::IDENTITY,
                Velocity3d::default(),
            ))
            .id();
        app.step_fixed(STEP).unwrap();
        let ecs = app.world_mut().unwrap();
        let target = Transform::from_xyz(32., 4., 0.);
        let velocity = Velocity3d {
            linear: Vec3::X * 12.,
            ..Default::default()
        };
        let updated = Collider3d::Sphere { radius: 2. };
        baryx_mut(ecs.resource_mut::<PhysicsWorld3d>().into_inner()).fail_attach_at = Some(1);
        ecs.entity_mut(id)
            .insert((updated.clone(), target, Teleport3d, velocity));
        app.step_fixed(STEP).unwrap();
        let ecs = app.world_mut().unwrap();
        assert!(ecs.resource::<PhysicsWorld3d>().body_error(id).is_some());
        assert_eq!(ecs.get::<Transform>(id), Some(&target));
        assert_eq!(ecs.get::<Velocity3d>(id), Some(&velocity));
        assert!(ecs.get::<Teleport3d>(id).is_some());
        baryx_mut(ecs.resource_mut::<PhysicsWorld3d>().into_inner()).fail_attach_at = None;
        app.step_fixed(STEP).unwrap();
        let ecs = app.world();
        let physics = ecs.resource::<PhysicsWorld3d>();
        assert!(physics.body_error(id).is_none());
        assert!(
            matches!(baryx_ref(physics).committed_collider_spec(id),Some((ColliderSpec::Primitive(spec),_)) if *spec == updated)
        );
        assert!(ecs.get::<Teleport3d>(id).is_none());
        assert!(ecs.get::<Transform>(id).unwrap().translation.x > 32.);
        assert!((ecs.get::<Velocity3d>(id).unwrap().linear.x - 12.).abs() < 0.001);
    }

    #[test]
    fn compound_retry_without_another_ecs_change() {
        let mut app = baryx_app();
        let compound = |radius| {
            CompoundCollider3d::new(
                [0., 3.]
                    .map(|x| {
                        (
                            PhysicsPose3d::new(Vec3::X * x, Quat::IDENTITY),
                            Collider3d::Sphere { radius },
                        )
                    })
                    .to_vec(),
            )
            .unwrap()
        };
        let id = app
            .world_mut()
            .unwrap()
            .spawn((RigidBody3d::Static, compound(0.5), Transform::IDENTITY))
            .id();
        app.step_fixed(STEP).unwrap();
        let ecs = app.world_mut().unwrap();
        baryx_mut(ecs.resource_mut::<PhysicsWorld3d>().into_inner()).fail_attach_at = Some(2);
        ecs.entity_mut(id).insert(compound(1.));
        app.step_fixed(STEP).unwrap();
        assert!(
            app.world()
                .resource::<PhysicsWorld3d>()
                .body_error(id)
                .is_some()
        );
        baryx_mut(
            app.world_mut()
                .unwrap()
                .resource_mut::<PhysicsWorld3d>()
                .into_inner(),
        )
        .fail_attach_at = None;
        app.step_fixed(STEP).unwrap();
        let physics = app.world().resource::<PhysicsWorld3d>();
        assert!(physics.body_error(id).is_none());
        assert!(
            matches!(baryx_ref(physics).committed_collider_spec(id),Some((ColliderSpec::Compound(spec),_)) if *spec == compound(1.))
        );
    }

    #[test]
    fn rolled_back_edit_does_not_repeat_step_force() {
        let mut app = baryx_app();
        let id = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody3d::Dynamic,
                Collider3d::Sphere { radius: 1. },
                Transform::IDENTITY,
                StepForce3d {
                    force: Vec3::X * 120.,
                    torque: Vec3::Z * 120.,
                },
            ))
            .id();
        let speeds = |app: &App| {
            let b = baryx_ref(app.world().resource::<PhysicsWorld3d>());
            let (v, w) = b
                .storage
                .world()
                .body_velocity(b.bodies[&id].body_id)
                .unwrap();
            (v.x, w.z)
        };
        app.step_fixed(STEP).unwrap();
        let first = speeds(&app);
        assert!(first.0 > 0. && first.1 > 0.);
        let ecs = app.world_mut().unwrap();
        assert_eq!(ecs.get::<StepForce3d>(id), Some(&StepForce3d::default()));
        baryx_mut(ecs.resource_mut::<PhysicsWorld3d>().into_inner()).fail_attach_at = Some(1);
        ecs.entity_mut(id).insert(Collider3d::Sphere { radius: 2. });
        app.step_fixed(STEP).unwrap();
        assert!(
            app.world()
                .resource::<PhysicsWorld3d>()
                .body_error(id)
                .is_some()
        );
        let next = speeds(&app);
        assert!((first.0 - next.0).abs() < 1e-5 && (first.1 - next.1).abs() < 1e-5);
    }

    #[test]
    fn second_attach_failure_preserves_native_and_wrapper_contact_state() {
        fn fixture(reject: bool) -> App {
            let mut app = baryx_app();
            let ecs = app.world_mut().unwrap();
            let floor = ecs
                .spawn((
                    RigidBody3d::Static,
                    Collider3d::Sphere { radius: 1. },
                    Transform::IDENTITY,
                ))
                .id();
            ecs.spawn((
                RigidBody3d::Dynamic,
                Collider3d::Sphere { radius: 1. },
                Transform::from_xyz(0., 1.9, 0.),
            ));
            app.step_fixed(STEP).unwrap();
            let physics = app.world().resource::<PhysicsWorld3d>();
            assert!(!baryx_ref(physics).active_shape_pairs.is_empty());
            if reject {
                let ecs = app.world_mut().unwrap();
                baryx_mut(ecs.resource_mut::<PhysicsWorld3d>().into_inner()).fail_attach_at =
                    Some(2);
                ecs.entity_mut(floor).remove::<Collider3d>().insert(
                    CompoundCollider3d::new(
                        [0., 3.]
                            .map(|x| {
                                (
                                    PhysicsPose3d::new(Vec3::X * x, Quat::IDENTITY),
                                    Collider3d::Sphere { radius: 0.5 },
                                )
                            })
                            .to_vec(),
                    )
                    .unwrap(),
                );
            }
            app.step_fixed(STEP).unwrap();
            if reject {
                assert!(
                    app.world()
                        .resource::<PhysicsWorld3d>()
                        .body_error(floor)
                        .is_some()
                );
            }
            app
        }
        let control = fixture(false);
        let failed = fixture(true);
        let a = baryx_ref(control.world().resource::<PhysicsWorld3d>());
        let b = baryx_ref(failed.world().resource::<PhysicsWorld3d>());
        assert_eq!(a.state_digest().unwrap(), b.state_digest().unwrap());
        assert_eq!(a.body_entities, b.body_entities);
        assert_eq!(a.shape_entities, b.shape_entities);
        assert_eq!(a.active_shape_pairs, b.active_shape_pairs);
        assert_eq!(a.committed_contacts(), b.committed_contacts());
        assert_eq!(a.pending_rebase_contacts, b.pending_rebase_contacts);
        for entity in a.bodies.keys() {
            let (ColliderSpec::Primitive(before), mass) =
                a.committed_collider_spec(*entity).unwrap()
            else {
                panic!("expected primitive")
            };
            let (ColliderSpec::Primitive(after), restored_mass) =
                b.committed_collider_spec(*entity).unwrap()
            else {
                panic!("replacement escaped rollback")
            };
            assert_eq!(before, after);
            assert_eq!(mass, restored_mass);
        }
    }

    #[test]
    fn baryx_native_solver_cache_parser_extracts_sleep_contact_and_joint_caches() {
        let mut app = baryx_app();
        let world = app.world_mut().unwrap();
        world.spawn((
            RigidBody3d::Static,
            Collider3d::Cuboid {
                half_extents: Vec3::new(10.0, 0.5, 10.0),
            },
            Transform::from_xyz(0.0, -0.5, 0.0),
        ));
        let resting = world
            .spawn((
                RigidBody3d::Dynamic,
                Collider3d::Cuboid {
                    half_extents: Vec3::splat(0.5),
                },
                Transform::from_xyz(0.0, 0.5, 0.0),
                Velocity3d::default(),
            ))
            .id();
        let anchor = world
            .spawn((RigidBody3d::Static, Transform::from_xyz(4.0, 3.0, 0.0)))
            .id();
        let bob = world
            .spawn((
                RigidBody3d::Dynamic,
                Collider3d::Sphere { radius: 0.3 },
                Transform::from_xyz(4.0, 1.5, 0.0),
                Velocity3d::default(),
            ))
            .id();
        let joint = world
            .spawn(
                Joint3d::new(anchor, bob, JointKind3d::Spherical).with_frames(
                    PhysicsPose3d::IDENTITY,
                    PhysicsPose3d::new(Vec3::Y * 1.5, Quat::IDENTITY),
                ),
            )
            .id();
        for _ in 0..10 {
            app.step_fixed(STEP).unwrap();
        }
        let physics = app.world().resource::<PhysicsWorld3d>();
        let baryx = baryx_ref(physics);
        let caches = baryx
            .extract_native_solver_caches()
            .expect("STAT v1 parser must decode native solver caches");
        let resting_id = baryx.bodies[&resting].body_id;
        assert!(
            caches.body_sleep.contains_key(&resting_id),
            "expected sleep timer entry for resting body"
        );
        assert!(
            !caches.contact_warms.is_empty(),
            "expected contact warm-start cache entry for resting box"
        );
        let joint_id = baryx.joints[&joint].joint_id;
        assert!(
            caches.joint_caches.contains_key(&joint_id),
            "expected joint warm-start cache entry"
        );
    }

    #[test]
    fn baryx_corrupted_checkpoint_restore_fails_cleanly_leaving_world_intact() {
        let mut app = baryx_app();
        let world = app.world_mut().unwrap();
        let ball = world
            .spawn((
                RigidBody3d::Dynamic,
                Collider3d::Sphere { radius: 0.5 },
                Transform::from_xyz(1.0, 2.0, 3.0),
                Velocity3d {
                    linear: Vec3::new(2.0, 0.0, -1.0),
                    angular: Vec3::ZERO,
                },
            ))
            .id();
        for _ in 0..5 {
            app.step_fixed(STEP).unwrap();
        }
        let physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
        let before_digest = physics.baryx_state_digest().expect("digest");
        let before_pose = physics.body_pose(ball).expect("pose");
        let baryx = baryx_mut(physics.into_inner());
        let mut cp = baryx.try_capture_checkpoint().expect("capture");
        BaryxWorld3d::corrupt_checkpoint_for_test(&mut cp);
        assert_eq!(
            baryx.try_restore_checkpoint(&cp),
            Err(PhysicsError3d::CheckpointFailed)
        );
        // Live world must remain 100% intact after failed restore.
        assert_eq!(baryx.state_digest(), Ok(before_digest));
        assert_eq!(baryx.body_pose(ball), Some(before_pose));
    }

    #[test]
    fn baryx_partial_compound_mount_failure_leaks_zero_shape_ids() {
        let mut app = baryx_app();
        // Unit-density compound validates cleanly, while high runtime density overflows inertia on part 2.
        let compound = CompoundCollider3d::new(vec![
            (PhysicsPose3d::IDENTITY, Collider3d::Sphere { radius: 1.0 }),
            (
                PhysicsPose3d::new(Vec3::X * 2.0, Quat::IDENTITY),
                Collider3d::Sphere { radius: 100.0 },
            ),
        ])
        .expect("unit compound validates");
        let entity = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody3d::Dynamic,
                compound,
                MassProperties3d::density(1.0e30),
                Transform::IDENTITY,
            ))
            .id();
        app.step_fixed(STEP).unwrap();
        let physics = app.world().resource::<PhysicsWorld3d>();
        assert!(
            physics.body_error(entity).is_some(),
            "overflowing compound density must report an error"
        );
        let baryx = baryx_ref(physics);
        assert!(
            baryx.shape_entities.is_empty(),
            "failed compound mount must not leak ShapeIds: {:?}",
            baryx.shape_entities
        );
    }

    #[test]
    fn baryx_checkpoint_limits_accommodate_max_legal_heightfield_and_captured_meshes() {
        let mut app = baryx_app();
        let world = app.world_mut().unwrap();
        world.spawn((
            RigidBody3d::Static,
            Collider3d::Heightfield {
                rows: 4,
                columns: 4,
                heights: Arc::from([0.0_f32; 16]),
                scale: Vec3::new(4.0, 1.0, 4.0),
            },
            Transform::IDENTITY,
        ));
        app.step_fixed(STEP).unwrap();
        let baryx = baryx_ref(app.world().resource::<PhysicsWorld3d>());
        let cp = baryx.try_capture_checkpoint().expect("capture heightfield");
        let limits = cp.limits;
        assert!(
            limits.max_vertices >= 4097 * 4097,
            "checkpoint max_vertices {} must accommodate 4097x4097 legal heightfields",
            limits.max_vertices
        );
        assert!(
            limits.max_triangles >= 4096 * 4096 * 2,
            "checkpoint max_triangles {} must accommodate 4096x4096 heightfield triangles",
            limits.max_triangles
        );
        let mut restored = BaryxWorld3d::default();
        restored
            .try_restore_checkpoint(&cp)
            .expect("restore heightfield checkpoint");
        assert_eq!(restored.state_digest(), baryx.state_digest());
    }

    #[test]
    #[should_panic(expected = "restore_checkpoint")]
    fn baryx_3d_restore_checkpoint_panics_on_corrupted_checkpoint_instead_of_swallowing() {
        let mut app = baryx_app();
        app.world_mut().unwrap().spawn((
            RigidBody3d::Dynamic,
            Collider3d::Sphere { radius: 0.5 },
            Transform::IDENTITY,
        ));
        app.step_fixed(STEP).unwrap();
        let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld3d>();
        let mut cp = baryx_ref(&physics).try_capture_checkpoint().unwrap();
        BaryxWorld3d::corrupt_checkpoint_for_test(&mut cp);
        let wrapped = crate::PhysicsCheckpoint3d::from_baryx_for_test(cp);
        physics.restore_checkpoint(&wrapped);
    }

    #[test]
    fn baryx_3d_encode_solver_state_is_deterministic_for_same_target_pushes_and_untracked_entries()
    {
        let mut world = nara_ecs::World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();
        let untracked = world.spawn_empty().id();
        let tracked = [e1, e2];

        let push_a = BaryxPendingPush {
            target_entity: e1,
            local_point: Vec3::new(1.0, 2.0, 3.0),
            direction: Vec3::X,
            velocity: Vec3::new(3.0, 0.0, 0.0),
            push: CharacterPush::default(),
        };
        let push_b = BaryxPendingPush {
            target_entity: e1,
            local_point: Vec3::new(-1.0, 0.5, 0.0),
            direction: Vec3::Y,
            velocity: Vec3::new(0.0, 4.0, 0.0),
            push: CharacterPush::default(),
        };
        let push_untracked = BaryxPendingPush {
            target_entity: untracked,
            local_point: Vec3::ZERO,
            direction: Vec3::X,
            velocity: Vec3::ONE,
            push: CharacterPush::default(),
        };
        let pair_1 = ContactPair {
            a: e1,
            b: e2,
            point: Vec3::ZERO,
            normal: Vec3::Y,
            penetration: 0.1,
            is_sensor: false,
        };
        let pair_2 = ContactPair {
            a: e1,
            b: e2,
            point: Vec3::ONE,
            normal: Vec3::X,
            penetration: 0.2,
            is_sensor: true,
        };
        let pair_untracked = ContactPair {
            a: e1,
            b: untracked,
            point: Vec3::ZERO,
            normal: Vec3::Y,
            penetration: 0.3,
            is_sensor: false,
        };

        let encode = |pushes: Vec<BaryxPendingPush>, contacts: Vec<(ContactPair<Vec3>, bool)>| {
            let b = BaryxWorld3d {
                pending_pushes: pushes,
                pending_rebase_contacts: contacts,
                ..BaryxWorld3d::default()
            };
            let order = |e: Entity| tracked.iter().position(|&t| t == e).map(|i| i as u64);
            let mut out = FixedBytes::new(&order);
            b.encode_solver_state(&tracked, &mut out);
            out.try_finish().unwrap()
        };

        let bytes_ab = encode(
            vec![push_a.clone(), push_b.clone(), push_untracked],
            vec![(pair_1, true), (pair_2, false), (pair_untracked, true)],
        );
        let bytes_ba = encode(vec![push_b, push_a], vec![(pair_2, false), (pair_1, true)]);
        assert_eq!(bytes_ab, bytes_ba);
    }
}

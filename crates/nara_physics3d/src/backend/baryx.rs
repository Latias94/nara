use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap},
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
    geom::{collide_shapes_3d, project_point_bounded_3d},
};
#[cfg(feature = "debug-draw")]
use baryx_3d::{DebugDraw3d as BxDebugDraw3d, DebugDrawFlags};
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
    point_acceleration, submerged_fraction,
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

const MIN_BARYX_HALF_EXTENT: f32 = 0.0025;
const GROUND_DOT: f32 = 1.0e-3;
const GROUND_PREDICTION: f32 = 0.05;
const DEFAULT_BARYX_SUBSTEPS: u32 = 4;

/// Convert a single-step Nara damping coefficient (`v' = v / (1 + d * dt)`) into the
/// equivalent per-substep Baryx rate (`v' = v / (1 + d_sub * dt / N)^N`).
#[inline]
fn baryx_equivalent_damping(damping: f32, dt: f32, substeps: u32) -> f32 {
    if damping <= 0.0 || dt <= 0.0 || substeps <= 1 || !damping.is_finite() || !dt.is_finite() {
        return damping;
    }
    let n = f64::from(substeps);
    let dt64 = f64::from(dt);
    let d64 = f64::from(damping);
    let per_substep = (n / dt64) * ((1.0 + d64 * dt64).powf(1.0 / n) - 1.0);
    if per_substep.is_finite() && per_substep >= 0.0 {
        per_substep as f32
    } else {
        damping
    }
}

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
                || !mp.center.is_finite()
                || !positive_finite(mp.inertia.xx)
                || !positive_finite(mp.inertia.yy)
                || !positive_finite(mp.inertia.zz)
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
            || !com.is_finite()
            || !positive_finite(inertia.xx)
            || !positive_finite(inertia.yy)
            || !positive_finite(inertia.zz)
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
            xx: (xx as f32).max(1.0e-6),
            yy: (yy as f32).max(1.0e-6),
            zz: (zz as f32).max(1.0e-6),
            xy: xy as f32,
            xz: xz as f32,
            yz: yz as f32,
        };
        (total_mass as f32, com.as_vec3(), inertia)
    }
}

fn rotate_sym_mat3(inertia: SymMat3, q: BxQuat) -> SymMat3 {
    let r = Mat3::from_quat(from_bx_quat(q));
    let m = Mat3::from_cols(
        Vec3::new(inertia.xx, inertia.xy, inertia.xz),
        Vec3::new(inertia.xy, inertia.yy, inertia.yz),
        Vec3::new(inertia.xz, inertia.yz, inertia.zz),
    );
    let out = r * m * r.transpose();
    SymMat3 {
        xx: out.x_axis.x.max(1.0e-6),
        yy: out.y_axis.y.max(1.0e-6),
        zz: out.z_axis.z.max(1.0e-6),
        xy: 0.5 * (out.x_axis.y + out.y_axis.x),
        xz: 0.5 * (out.x_axis.z + out.z_axis.x),
        yz: 0.5 * (out.y_axis.z + out.z_axis.y),
    }
}

fn scale_sym_mat3(inertia: SymMat3, scale: f32) -> SymMat3 {
    SymMat3 {
        xx: (inertia.xx * scale).max(1.0e-6),
        yy: (inertia.yy * scale).max(1.0e-6),
        zz: (inertia.zz * scale).max(1.0e-6),
        xy: inertia.xy * scale,
        xz: inertia.xz * scale,
        yz: inertia.yz * scale,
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
    pub(crate) locked_axes: LockedAxes3d,
    pub(crate) ccd: bool,
    pub(crate) damping: (f32, f32),
    pub(crate) gravity_scale: f32,
    pub(crate) user_force: Vec3,
    pub(crate) user_torque: Vec3,
    pub(crate) cached_mass: f32,
    pub(crate) cached_local_com: Vec3,
    pub(crate) cached_local_inertia: SymMat3,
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
}

#[derive(Clone, Default)]
struct BaryxAreaState {
    overlaps: AreaOverlaps,
    errors: BTreeMap<Entity, PhysicsError3d>,
}

/// Snapshot captured for [`crate::PhysicsCheckpoint3d`] when running on Baryx 3D.
pub(crate) struct BaryxCheckpoint3d {
    binary_state: Vec<u8>,
    gravity: Vec3,
    per_contact_friction: bool,
    posture_residuals: EntityHashMap<[f64; 3]>,
    pending_pushes: Vec<BaryxPendingPush>,
    areas: BaryxAreaState,
    bodies: EntityHashMap<BaryxBodyEntry>,
    body_entities: HashMap<BodyId, Entity>,
    shape_entities: HashMap<ShapeId, Entity>,
    retired_order: EntityHashMap<EntityOrderKey>,
    active_contacts: nara_physics::ContactLifecycle<Vec3>,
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

pub(crate) struct BaryxWorld3d {
    pub(crate) world: World3d,
    gravity: Vec3,
    per_contact_friction: bool,
    pub(crate) posture_residuals: EntityHashMap<[f64; 3]>,
    pending_pushes: Vec<BaryxPendingPush>,
    areas: BaryxAreaState,
    pub(crate) bodies: EntityHashMap<BaryxBodyEntry>,
    body_entities: HashMap<BodyId, Entity>,
    shape_entities: HashMap<ShapeId, Entity>,
    retired_order: EntityHashMap<EntityOrderKey>,
    active_contacts: nara_physics::ContactLifecycle<Vec3>,
    pending_rebase_contacts: Vec<(ContactPair<Vec3>, bool)>,
    pub(crate) vehicle_supports: EntityHashMap<Support>,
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
            world,
            gravity: Vec3::new(0.0, -9.81, 0.0),
            per_contact_friction: false,
            posture_residuals: EntityHashMap::default(),
            pending_pushes: Vec::new(),
            areas: BaryxAreaState::default(),
            bodies: EntityHashMap::default(),
            body_entities: HashMap::new(),
            shape_entities: HashMap::new(),
            retired_order: EntityHashMap::default(),
            active_contacts: nara_physics::ContactLifecycle::default(),
            pending_rebase_contacts: Vec::new(),
            vehicle_supports: EntityHashMap::default(),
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
        self.world
            .state_digest(DigestMode::ExactInternal)
            .map_err(|_| PhysicsError3d::InvalidPose)
    }

    pub(crate) fn encode_binary_state(&self) -> Result<Vec<u8>, PhysicsError3d> {
        let mut bytes = Vec::new();
        self.world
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
            self.world
                .set_gravity(to_bx_vec3(gravity))
                .map_err(|_| PhysicsError3d::InvalidGravity)?;
            for entry in self.bodies.values() {
                if entry.motion == RigidBodyMode::Dynamic {
                    let _ = self.world.set_body_sleeping(entry.body_id, false);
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
        let pose = self.world.body_transform(entry.body_id)?;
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
            .world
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
                let pose = from_bx_pose3(self.world.body_transform(entry.body_id)?);
                let (lin, ang) = self
                    .world
                    .body_velocity(entry.body_id)
                    .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
                let awake = self.world.is_body_awake(entry.body_id).unwrap_or(false);
                Some(PhysicsBodySample {
                    entity,
                    pose,
                    velocity: Velocity3d {
                        linear: from_bx_vec3(lin),
                        angular: from_bx_vec3(ang),
                    },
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

    pub(crate) fn capture_checkpoint(&self) -> BaryxCheckpoint3d {
        let binary_state = self.encode_binary_state().unwrap_or_default();
        BaryxCheckpoint3d {
            binary_state,
            gravity: self.gravity,
            per_contact_friction: self.per_contact_friction,
            posture_residuals: self.posture_residuals.clone(),
            pending_pushes: self.pending_pushes.clone(),
            areas: self.areas.clone(),
            bodies: self.bodies.clone(),
            body_entities: self.body_entities.clone(),
            shape_entities: self.shape_entities.clone(),
            retired_order: self.retired_order.clone(),
            active_contacts: self.active_contacts.clone(),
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
        }
    }

    pub(crate) fn restore_checkpoint(&mut self, cp: &BaryxCheckpoint3d) {
        if self.world.decode_binary_state(&cp.binary_state).is_err() {
            let mut fresh = World3d::new();
            let _ = fresh.decode_binary_state(&cp.binary_state);
            self.world = fresh;
        }
        let _ = self.world.sync_queries();
        self.gravity = cp.gravity;
        self.per_contact_friction = cp.per_contact_friction;
        self.posture_residuals = cp.posture_residuals.clone();
        self.pending_pushes = cp.pending_pushes.clone();
        self.areas = cp.areas.clone();
        self.bodies = cp.bodies.clone();
        self.body_entities = cp.body_entities.clone();
        self.shape_entities = cp.shape_entities.clone();
        self.retired_order = cp.retired_order.clone();
        self.active_contacts = cp.active_contacts.clone();
        self.pending_rebase_contacts = cp.pending_rebase_contacts.clone();
        self.vehicle_supports = cp.vehicle_supports.clone();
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
    }

    pub(crate) fn encode_solver_state(&self, entities: &[Entity], out: &mut FixedBytes<'_>) {
        out.floats(self.gravity.to_array());
        out.flag(self.per_contact_friction);
        out.flag(self.initialized);
        out.len_prefix(self.pending_pushes.len());
        for push in &self.pending_pushes {
            out.entity(push.target_entity);
            out.floats(push.local_point.to_array());
            out.floats(push.direction.to_array());
            out.floats(push.velocity.to_array());
            push.push.encode_settings(out);
        }
        out.len_prefix(self.pending_rebase_contacts.len());
        for (p, started) in &self.pending_rebase_contacts {
            out.entity(p.a);
            out.entity(p.b);
            out.flag(*started);
            out.flag(p.is_sensor);
            out.floats(p.point.to_array());
            out.floats(p.normal.to_array());
            out.f32(p.penetration);
        }
        for e in entities {
            out.option(self.vehicle_supports.get(e), |o, s| s.encode(o));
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
            });
            out.option(self.bodies.get(&e), |out, entry| {
                out.tag(entry.motion as u8);
                out.tag(to_bx_locked_axes(entry.locked_axes).0);
                out.flag(entry.ccd);
                out.flag(self.world.is_body_awake(entry.body_id).unwrap_or(false));
                out.floats([
                    entry.gravity_scale,
                    entry.damping.0,
                    entry.damping.1,
                    entry.cached_mass,
                    entry.vehicle_quiet_time,
                ]);
                out.floats(entry.user_force.to_array());
                out.floats(entry.user_torque.to_array());
                let pose = self
                    .world
                    .body_transform(entry.body_id)
                    .map(from_bx_pose3)
                    .unwrap_or(PhysicsPose3d::IDENTITY);
                out.floats(pose.translation.to_array());
                out.quat(pose.rotation.to_array());
                let (lin, ang) = self
                    .world
                    .body_velocity(entry.body_id)
                    .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
                out.floats(from_bx_vec3(lin).to_array());
                out.floats(from_bx_vec3(ang).to_array());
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
                out.option(self.posture_residuals.get(&e), |o, residual| {
                    for &axis in residual {
                        o.f64(axis);
                    }
                });
            });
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
        self.world.visit_contact_manifolds(|sa, sb, m| {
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
            let normal = from_bx_vec3(m.normal);
            let points = m
                .points()
                .iter()
                .map(|p| {
                    let pt = from_bx_vec3(p.point);
                    let mut cp = ContactPoint {
                        local_a: from_bx_vec3(p.local_anchor_a),
                        local_b: from_bx_vec3(p.local_anchor_b),
                        world_a: pt,
                        world_b: pt,
                        distance: p.separation,
                    };
                    if reverse {
                        std::mem::swap(&mut cp.local_a, &mut cp.local_b);
                    }
                    cp
                })
                .collect();
            result.push(ContactManifold {
                a,
                b,
                normal: if reverse { -normal } else { normal },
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

    fn query_filter(&self, filter: PhysicsQueryFilter3d) -> QueryFilter3d {
        let mut qf = QueryFilter3d {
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
        };
        let mut excluded = [None; 4];
        for (slot, entity) in excluded.iter_mut().zip(filter.exclude_entities) {
            *slot = entity.and_then(|e| self.bodies.get(&e).map(|b| b.body_id));
        }
        qf.excluded_bodies = excluded;
        qf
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
        let qf = self.query_filter(filter);
        let mut best: Option<RayHit3d> = None;
        let _ = self.world.cast_ray_with_control(ray, qf, |hit| {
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
        });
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
        let qf = self.query_filter(filter);
        let mut per_entity: EntityHashMap<RayHit3d> = EntityHashMap::default();
        let _ = self.world.cast_ray_with_control(ray, qf, |hit| {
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
        });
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
        let qf = self.query_filter(filter);
        let bx_pt = to_bx_vec3(point);
        let Some(first) = self
            .world
            .project_point(bx_pt, f32::MAX, qf)
            .map_err(|_| PhysicsError3d::InvalidQueryPoint)?
        else {
            return Ok(None);
        };
        let search_r = if solid && first.inside {
            1.0e-3
        } else {
            first.distance + 1.0e-3
        };
        let pad = BxVec3::splat(search_r);
        let bounds = Aabb3::new(bx_pt - pad, bx_pt + pad);
        let mut candidates = Vec::new();
        let _ = self.world.query_aabb(bounds, qf, &mut candidates);
        if !candidates.contains(&first.shape) {
            candidates.push(first.shape);
        }
        let mut best: Option<PointProjection3d> = None;
        for sid in candidates {
            let Some(&entity) = self.shape_entities.get(&sid) else {
                continue;
            };
            let Some(entry) = self.bodies.get(&entity) else {
                continue;
            };
            let (Some(desc), Some(body_pose)) = (
                self.world.shape(sid),
                self.world.body_transform(entry.body_id),
            ) else {
                continue;
            };
            let body_tf = Transform3 {
                p: body_pose.p,
                q: body_pose.q,
            };
            let world_tf = compose_tf3(body_tf, desc.local_transform);
            let h =
                project_point_bounded_3d(&desc.shape, world_tf, bx_pt, search_r, SimdMode::Auto);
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
        let qf = self.query_filter(filter);
        let mut shapes = Vec::new();
        let _ = self.world.overlap_point(to_bx_vec3(point), qf, &mut shapes);
        let mut entities: Vec<Entity> = shapes
            .into_iter()
            .filter_map(|sid| self.shape_entities.get(&sid).copied())
            .collect();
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
        let qf = self.query_filter(filter);
        let start_tf = compose_tf3(tf, bx_shape.local_offset);
        let mut scratch = baryx_3d::ShapeCastScratch3d::default();
        let mut best: Option<ShapeHit3d> = None;
        let _ = self.world.cast_shape_with_scratch(
            &bx_shape.shape,
            BodyPose3d::new(start_tf.p, start_tf.q),
            to_bx_vec3(displacement),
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
                let candidate = ShapeHit3d {
                    entity,
                    fraction: hit.fraction.clamp(0.0, 1.0),
                    point: from_bx_vec3(hit.witness_target),
                    normal: from_bx_vec3(hit.surface_normal),
                };
                if best.is_none_or(|prior| {
                    self.compare_hits(
                        candidate.fraction,
                        candidate.entity,
                        prior.fraction,
                        prior.entity,
                    )
                    .is_lt()
                }) {
                    best = Some(candidate);
                }
                true
            },
        );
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
        let qf = self.query_filter(filter);
        let mut shapes = Vec::new();
        let _ = self.world.query_aabb(
            Aabb3::new(to_bx_vec3(min), to_bx_vec3(max)),
            qf,
            &mut shapes,
        );
        for sid in shapes {
            if let Some(&entity) = self.shape_entities.get(&sid) {
                hits.push(entity);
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
        let qf = self.query_filter(filter);
        let query_tf = compose_tf3(tf, bx_shape.local_offset);
        let mut shapes = Vec::new();
        let _ = self.world.overlap_shape(
            &bx_shape.shape,
            BodyPose3d::new(query_tf.p, query_tf.q),
            qf,
            &mut shapes,
        );
        for sid in shapes {
            if let Some(&entity) = self.shape_entities.get(&sid) {
                hits.push(entity);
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
            let _ = self.world.set_body_transform(entry.body_id, pose.p, pose.q);
            let _ = self.world.sync_queries();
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
    ) -> Option<(Entity, Vec3, f32, Vec3)> {
        let tf = to_bx_tf3(pose).ok()?;
        let query_tf = compose_tf3(tf, shape.local_offset);
        let prediction = config.margin + GROUND_PREDICTION;
        let mut hits: Vec<WorldShapeCastHit3d> = Vec::new();
        let _ = self.world.collide_shape(
            &shape.shape,
            BodyPose3d::new(query_tf.p, query_tf.q),
            prediction,
            qf,
            &mut hits,
        );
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
        best
    }

    fn platform_velocity_at(&self, entity: Entity, point: Vec3) -> Vec3 {
        let Some(entry) = self.bodies.get(&entity) else {
            return Vec3::ZERO;
        };
        if entry.motion == RigidBodyMode::Static {
            return Vec3::ZERO;
        }
        let Some(pose) = self.world.body_transform(entry.body_id) else {
            return Vec3::ZERO;
        };
        let world_com = from_bx_vec3(pose.p + pose.q.rotate(to_bx_vec3(entry.cached_local_com)));
        if entry.motion == RigidBodyMode::KinematicPosition {
            entry.kinematic_vel.0 + entry.kinematic_vel.1.cross(point - world_com)
        } else {
            let (lin, ang) = self
                .world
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
        let qf = QueryFilter3d {
            sensor_mode: SensorMode::Exclude,
            ..self.query_filter(filter)
        };
        let dt = if seconds > 1.0e-6 {
            seconds
        } else {
            1.0 / 60.0
        };
        let query_view = self
            .world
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
            let mut char_settings = CharacterSettings3d::new(bx_char.shape.shape.clone())
                .with_up(to_bx_vec3(up))
                .map_err(|_| PhysicsError3d::InvalidCharacterUp)?;
            char_settings.max_slope_angle = config.max_slope_climb_angle.min(FRAC_PI_2 - 1.0e-4);
            char_settings.mass = push.map_or(70.0, |p| p.character_mass.max(1.0e-3));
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
            char_settings.filter = seg_qf;

            let mut virtual_char = CharacterVirtual3d::new(char_settings, seg_tf.p)
                .map_err(|_| PhysicsError3d::InvalidPose)?;
            virtual_char
                .set_rotation(seg_tf.q)
                .map_err(|_| PhysicsError3d::InvalidPose)?;
            let desired_vel = seg_disp / dt;
            virtual_char
                .set_relative_velocity(to_bx_vec3(desired_vel))
                .map_err(|_| PhysicsError3d::InvalidDisplacement)?;

            let mut listener = EntityFilterListener {
                body_entities: &self.body_entities,
                include: &seg_include,
            };
            let mut commands = CommandBuffer3d::default();
            let update_settings = UpdateSettings {
                walk_stairs: allow_autostep && config.autostep.is_some(),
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
                            .world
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
            self.probe_character_ground(&bx_char.shape, pose, up, config, qf, &include, None);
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
            self.probe_character_ground(&bx_char.shape, end, up, config, qf, &include, None)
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
                if let Some(support_entry) = self.bodies.get(&support_entity) {
                    if obstacles_qf.exclude_body.is_none() {
                        obstacles_qf.exclude_body = Some(support_entry.body_id);
                    } else if let Some(slot) = obstacles_qf
                        .excluded_bodies
                        .iter_mut()
                        .find(|slot| slot.is_none())
                    {
                        *slot = Some(support_entry.body_id);
                    }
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
                );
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
                    ) {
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
            let Some(entry) = self.bodies.get(&push.target_entity) else {
                continue;
            };
            if entry.motion != RigidBodyMode::Dynamic || entry.cached_mass <= 0.0 {
                continue;
            }
            if push
                .push
                .max_push_mass
                .is_some_and(|max| entry.cached_mass > max)
            {
                continue;
            }
            let Some(pose) = self.world.body_transform(entry.body_id) else {
                continue;
            };
            let (lin, ang) = self
                .world
                .body_velocity(entry.body_id)
                .unwrap_or((BxVec3::ZERO, BxVec3::ZERO));
            let world_point = from_bx_vec3(pose.p + pose.q.rotate(to_bx_vec3(push.local_point)));
            let world_com =
                from_bx_vec3(pose.p + pose.q.rotate(to_bx_vec3(entry.cached_local_com)));
            let r = world_point - world_com;
            let point_vel = from_bx_vec3(lin) + from_bx_vec3(ang).cross(r);
            let rel_speed = (push.velocity - point_vel).dot(push.direction);
            if rel_speed <= 0.0 {
                continue;
            }
            let denom = 1.0 / push.push.character_mass.max(1.0e-3) + 1.0 / entry.cached_mass;
            let impulse_mag = (rel_speed / denom) * push.push.push_impulse_scale;
            if impulse_mag > 0.0 && impulse_mag.is_finite() {
                let impulse = push.direction * impulse_mag;
                let _ = self.world.apply_impulse_at_point(
                    entry.body_id,
                    to_bx_vec3(impulse),
                    to_bx_vec3(world_point),
                );
            }
        }
    }

    fn retire_body(&mut self, entity: Entity) {
        self.posture_residuals.remove(&entity);
        self.velocity_kinematics.remove(&entity);
        // Close any active contact/sensor pairs involving this entity so Exited/Stopped fire cleanly.
        let to_close: Vec<ContactPair<Vec3>> = self
            .active_contacts
            .values()
            .copied()
            .filter(|pair| pair.a == entity || pair.b == entity)
            .collect();
        for pair in to_close {
            self.pending_rebase_contacts
                .extend(self.active_contacts.transition(pair, false));
        }
        if let Some(entry) = self.bodies.remove(&entity) {
            self.retired_order.insert(entity, entry.order);
            if let Some(col) = entry.collider {
                for sid in col.shapes {
                    self.shape_entities.remove(&sid);
                }
            }
            self.body_entities.remove(&entry.body_id);
            let _ = self.world.destroy_body(entry.body_id);
        }
        self.errors.remove(&entity);
    }

    fn synchronize_body(
        &mut self,
        input: crate::simulation::BodyInputItem<'_, '_>,
        ancestors: &SpatialAncestors,
        visited: &mut EntityHashSet,
        default_mode: PhysicsInterpolation,
    ) -> Result<ConsumedImpulses, PhysicsError3d> {
        let entity = input.entity;
        let motion = input.kind.copied().unwrap_or_default().mode;
        if input.parent.is_some() && motion.requires_root() {
            return Err(if motion == RigidBodyMode::Dynamic {
                PhysicsError3d::ParentedDynamic
            } else {
                PhysicsError3d::ParentedVelocityKinematic
            });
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
            return Err(PhysicsError3d::ConcaveDynamicCollider);
        }
        if input.collider.is_some() && input.compound.is_some() {
            return Err(PhysicsError3d::ConflictingColliders);
        }
        let generated = input
            .mesh_collider
            .as_ref()
            .filter(|_| input.collider.is_none() && input.compound.is_none());
        if body_type == BodyType::Dynamic && generated.is_some() {
            return Err(PhysicsError3d::DynamicMeshCollider);
        }
        input.dynamics.validate()?;
        let mass = input.mass.copied();
        if let Some(mass) = mass {
            mass.validate()?;
        }
        let offset = to_bx_tf3(input.offset.copied().unwrap_or_default().0)?;
        let material = input.material.copied().unwrap_or_default();
        if !material.is_valid() {
            return Err(PhysicsError3d::InvalidMaterial);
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
                    .world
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

        type ColliderReplacement3d = (
            ColliderSpec,
            Vec<(Transform3, Shape3d)>,
            Transform3,
            Option<Mat3>,
            Option<MeshCollider3d>,
        );
        let replacement: Option<ColliderReplacement3d> = if let Some(spec) = input.collider.as_ref()
        {
            let unchanged = !self.reconcile_ecs && !spec.is_changed();
            if prior_collider.is_some_and(|c| {
                c.mesh_residual.is_none()
                    && matches!(&c.spec, ColliderSpec::Primitive(prev) if unchanged || prev == &**spec)
            }) {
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
            let unchanged = !self.reconcile_ecs && !spec.is_changed();
            if prior_collider.is_some_and(
                |c| matches!(&c.spec, ColliderSpec::Compound(prev) if unchanged || prev == &**spec),
            ) {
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
            let unchanged = prior_collider.is_some_and(|c| {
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
                    return Err(PhysicsError3d::InvalidCollider);
                }
            }
        }

        let order = EntityOrderKey::new(entity, input.identity);
        let created = !self.bodies.contains_key(&entity);
        if created {
            let mut desc = BodyDesc3d::default();
            desc.body_type = body_type;
            desc.position = pose_tf.p;
            desc.rotation = pose_tf.q;
            desc.locked_axes = to_bx_locked_axes(locks);
            desc.linear_damping = damping.linear;
            desc.angular_damping = damping.angular;
            desc.gravity_scale = gravity_scale;
            desc.is_bullet = ccd_enabled;
            desc.user_data = entity.to_bits();
            if velocity_driven {
                let vel = input.dynamics.velocity_or_default();
                desc.linear_velocity = to_bx_vec3(vel.linear);
                desc.angular_velocity = to_bx_vec3(vel.angular);
            }
            let body_id = self
                .world
                .create_body(desc)
                .map_err(|_| PhysicsError3d::InvalidPose)?;
            self.body_entities.insert(body_id, entity);
            self.bodies.insert(
                entity,
                BaryxBodyEntry {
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
                    locked_axes: locks,
                    ccd: ccd_enabled,
                    damping: (damping.linear, damping.angular),
                    gravity_scale,
                    user_force: Vec3::ZERO,
                    user_torque: Vec3::ZERO,
                    cached_mass: 0.0,
                    cached_local_com: Vec3::ZERO,
                    cached_local_inertia: SymMat3::default(),
                    pending_kinematic_target: None,
                    kinematic_vel: (Vec3::ZERO, Vec3::ZERO),
                    vehicle_quiet_time: 0.0,
                },
            );
        }

        let entry = self.bodies.get_mut(&entity).unwrap();
        let body_id = entry.body_id;
        entry.order = order;
        entry.parented_position = parented_position;
        let old_motion = entry.motion;
        let type_changed = old_motion != motion;
        entry.motion = motion;
        entry.pose.snap |= edited || type_changed || input.teleport;
        entry.pose.character_target = None;
        if velocity_driven {
            self.velocity_kinematics.insert(entity);
        } else {
            self.velocity_kinematics.remove(&entity);
        }

        if !created {
            if type_changed {
                let _ = self.world.set_body_type(body_id, body_type);
                entry.kinematic_vel = (Vec3::ZERO, Vec3::ZERO);
            }
            if type_changed || reposition {
                let _ = self.world.set_body_transform(body_id, pose_tf.p, pose_tf.q);
                entry.pending_kinematic_target = None;
                entry.kinematic_vel = (Vec3::ZERO, Vec3::ZERO);
            } else if motion == RigidBodyMode::KinematicPosition {
                let _ = self
                    .world
                    .set_kinematic_target(body_id, pose_tf.p, pose_tf.q);
                entry.pending_kinematic_target = Some(from_bx_tf3(pose_tf));
            } else if motion == RigidBodyMode::Static {
                let current = self.world.body_transform(body_id);
                let target = BodyPose3d::new(pose_tf.p, pose_tf.q);
                if current != Some(target) {
                    let _ = self.world.set_body_transform(body_id, pose_tf.p, pose_tf.q);
                }
            }
            if entry.ccd != ccd_enabled && body_type == BodyType::Dynamic {
                let _ = self.world.set_body_bullet(body_id, ccd_enabled);
                entry.ccd = ccd_enabled;
            }
        }

        let shape_changed = replacement.is_some();
        let mut mass_changed = created || type_changed || shape_changed;
        let density_for_shape = match mass {
            Some(MassProperties3d {
                mass: ColliderMass3d::Density(d),
                ..
            }) => d,
            _ => 1.0,
        };

        if let Some((spec, parts, new_base_offset, mesh_residual, mesh_source)) = replacement {
            if let Some(old) = entry.collider.take() {
                for sid in old.shapes {
                    let _ = self.world.detach_shape(sid);
                    self.shape_entities.remove(&sid);
                }
            }
            let mut shape_ids = Vec::with_capacity(parts.len());
            for (part_tf, sh) in parts {
                let mut desc = ShapeDesc3d::new(sh);
                desc.local_transform = compose_tf3(local_pose, part_tf);
                desc.density = density_for_shape;
                desc.friction = material.friction;
                desc.restitution = material.restitution.min(1.0);
                desc.filter = to_bx_filter(groups);
                desc.is_sensor = input.sensor;
                desc.enable_hit_events = true;
                desc.user_data = entity.to_bits();
                let sid = self
                    .world
                    .attach_shape(body_id, desc)
                    .map_err(|_| PhysicsError3d::InvalidCollider)?;
                self.shape_entities.insert(sid, entity);
                shape_ids.push(sid);
            }
            entry.collider = Some(BaryxBodyCollider {
                spec,
                shapes: shape_ids,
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
                    let _ = self.world.detach_shape(sid);
                    self.shape_entities.remove(&sid);
                }
                entry.cached_mass = 0.0;
                entry.cached_local_com = Vec3::ZERO;
                entry.cached_local_inertia = SymMat3::default();
                mass_changed = true;
            }
        } else if let Some(col) = &mut entry.collider {
            if col.sensor != input.sensor {
                for &sid in &col.shapes {
                    let _ = self.world.set_shape_sensor(sid, input.sensor);
                }
                col.sensor = input.sensor;
                mass_changed = true;
            }
            if col.groups != groups {
                let f = to_bx_filter(groups);
                for &sid in &col.shapes {
                    let _ = self.world.set_shape_filter(sid, f);
                }
                col.groups = groups;
            }
            if col.material != material {
                for &sid in &col.shapes {
                    let _ = self.world.set_shape_material(
                        sid,
                        material.friction,
                        material.restitution.min(1.0),
                        0.0,
                        0.0,
                    );
                }
                col.material = material;
            }
            if col.offset != offset {
                let new_local = compose_tf3(offset, col.base_offset);
                match &col.spec {
                    ColliderSpec::Primitive(p) => {
                        let extra = BaryxShape3d::from_collider_for_static(p)
                            .map(|b| b.local_offset)
                            .unwrap_or(Transform3::IDENTITY);
                        let combined = compose_tf3(new_local, extra);
                        for &sid in &col.shapes {
                            let _ = self.world.set_shape_local_transform(sid, combined);
                        }
                    }
                    ColliderSpec::Compound(c) => {
                        if let Ok(bx) = c.inner.baryx_compound(c.parts()) {
                            for (&sid, (part_tf, _)) in col.shapes.iter().zip(&bx.parts) {
                                let _ = self.world.set_shape_local_transform(
                                    sid,
                                    compose_tf3(new_local, *part_tf),
                                );
                            }
                        }
                    }
                }
                col.offset = offset;
                mass_changed = true;
            }
            mass_changed |= col.mass != mass;
        }

        if mass_changed
            && body_type == BodyType::Dynamic
            && let Some(col) = &mut entry.collider
        {
            let col_local = compose_tf3(col.offset, col.base_offset);
            let (unit_mass, unit_com, unit_inertia) = if col.sensor {
                (0.0, Vec3::ZERO, SymMat3::default())
            } else {
                match &col.spec {
                    ColliderSpec::Primitive(p) => BaryxShape3d::from_collider(p)
                        .map(|b| b.unit_mass_properties(col_local))
                        .unwrap_or((0.0, Vec3::ZERO, SymMat3::default())),
                    ColliderSpec::Compound(c) => c
                        .inner
                        .baryx_compound(c.parts())
                        .map(|b| b.unit_mass_properties(col_local))
                        .unwrap_or((0.0, Vec3::ZERO, SymMat3::default())),
                }
            };
            if unit_mass > 0.0 {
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
                if !positive_finite(m)
                    || !com.is_finite()
                    || !positive_finite(inertia.xx)
                    || !positive_finite(inertia.yy)
                    || !positive_finite(inertia.zz)
                {
                    return Err(PhysicsError3d::InvalidMassProperties);
                }
                entry.cached_mass = m;
                entry.cached_local_com = com;
                entry.cached_local_inertia = inertia;
                let _ = self
                    .world
                    .set_body_mass_properties(body_id, m, to_bx_vec3(com), inertia);
            } else {
                entry.cached_mass = 0.0;
                entry.cached_local_com = Vec3::ZERO;
                entry.cached_local_inertia = SymMat3::default();
            }
            col.mass = mass;
        }

        // Synchronize sleeping state without needlessly calling `set_body_can_sleep` (which
        // wakes the connected island in baryx-3d even when the flag is unchanged).
        let sleeping = input.sleeping.copied();
        if body_type == BodyType::Dynamic && (sleeping.is_some() || entry.sleeping.is_some()) {
            let desired = sleeping.unwrap_or_default();
            let prev_can_sleep = entry.sleeping.is_none_or(|s| s.can_sleep);
            if created || type_changed || prev_can_sleep != desired.can_sleep {
                let _ = self.world.set_body_can_sleep(body_id, desired.can_sleep);
            }
            let request = sleeping
                .filter(|_| type_changed || sleeping != entry.sleeping)
                .map(|s| s.sleeping);
            if !desired.can_sleep || request == Some(false) {
                let _ = self.world.set_body_sleeping(body_id, false);
                entry.vehicle_quiet_time = 0.0;
            } else if request == Some(true) {
                let _ = self.world.set_body_sleeping(body_id, true);
            }
        }
        entry.sleeping = sleeping;

        // Synchronize dynamics.
        if velocity_driven {
            let velocity = input.dynamics.velocity_or_default();
            let current = self
                .world
                .body_velocity(body_id)
                .map(|(l, a)| Velocity3d {
                    linear: from_bx_vec3(l),
                    angular: from_bx_vec3(a),
                })
                .unwrap_or_default();
            if velocity != current {
                let _ = self.world.set_body_velocity(
                    body_id,
                    to_bx_vec3(velocity.linear),
                    to_bx_vec3(velocity.angular),
                );
            }
            return Ok(ConsumedImpulses::default());
        }
        if body_type != BodyType::Dynamic {
            return Ok(ConsumedImpulses::default());
        }

        if entry.locked_axes != locks {
            let _ = self
                .world
                .set_body_locked_axes(body_id, to_bx_locked_axes(locks));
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
            .world
            .body_velocity(body_id)
            .map(|(l, a)| Velocity3d {
                linear: from_bx_vec3(l),
                angular: from_bx_vec3(a),
            })
            .unwrap_or_default();
        let mut desired_vel = authored_vel.unwrap_or(current_vel);
        locks.constrain_velocity(&mut desired_vel);
        if desired_vel != current_vel {
            let _ = self.world.set_body_velocity(
                body_id,
                to_bx_vec3(desired_vel.linear),
                to_bx_vec3(desired_vel.angular),
            );
        }
        if entry.damping != (damping.linear, damping.angular) {
            let _ = self
                .world
                .set_body_damping(body_id, damping.linear, damping.angular);
            entry.damping = (damping.linear, damping.angular);
        }
        if entry.gravity_scale != gravity_scale {
            let _ = self.world.set_body_gravity_scale(body_id, gravity_scale);
            entry.gravity_scale = gravity_scale;
        }

        let force = input.dynamics.force_or_default();
        let step_force = input.dynamics.step_force_or_default();
        let force_at_point = input.dynamics.force_at_point_or_default();
        let body_pose = self
            .world
            .body_transform(body_id)
            .unwrap_or(BodyPose3d::new(pose_tf.p, pose_tf.q));
        let world_com =
            from_bx_vec3(body_pose.p + body_pose.q.rotate(to_bx_vec3(entry.cached_local_com)));
        let total_force = force.force + step_force.force + force_at_point.force;
        let lever = force_at_point.point - world_com;
        let total_torque = force.torque + step_force.torque + lever.cross(force_at_point.force);
        if !total_force.is_finite() || !total_torque.is_finite() {
            return Err(PhysicsError3d::InvalidForce);
        }
        entry.user_force = total_force;
        entry.user_torque = total_torque;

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
                return Err(PhysicsError3d::InvalidImpulse);
            }
            let _ = self.world.apply_impulse_at_point(
                body_id,
                to_bx_vec3(imp.impulse),
                to_bx_vec3(imp.point),
            );
        }
        if let Some(imp) = impulse {
            if imp.impulse != Vec3::ZERO {
                let _ = self.world.apply_impulse(body_id, to_bx_vec3(imp.impulse));
            }
            if imp.torque_impulse != Vec3::ZERO {
                let _ = self
                    .world
                    .apply_angular_impulse(body_id, to_bx_vec3(imp.torque_impulse));
            }
        }
        Ok(ConsumedImpulses {
            center: impulse.is_some(),
            at_point: impulse_at_point.is_some(),
            step_force: step_force_consumed,
        })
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
                let _ = self.world.destroy_joint(entry.joint_id);
            }
        }

        let mut ordered: Vec<(EntityOrderKey, Entity)> = joints
            .iter()
            .map(|(owner, _, _, id)| (EntityOrderKey::new(owner, id), owner))
            .collect();
        ordered.sort_unstable_by_key(|&(order, _)| registration_order(order));

        for (order, owner) in ordered {
            let Ok((_, &joint, motor, _)) = joints.get(owner) else {
                continue;
            };
            let motor = motor.copied();
            let needs_recreate = if let Some(entry) = self.joints.get_mut(&owner) {
                let endpoints_ok = self.bodies.contains_key(&joint.first)
                    && self.bodies.contains_key(&joint.second);
                if endpoints_ok
                    && entry.spec == joint
                    && entry.motor == motor
                    && motor.is_none_or(|m| m.stiffness == 0.0)
                {
                    entry.order = order;
                    false
                } else {
                    true
                }
            } else {
                true
            };
            if !needs_recreate {
                continue;
            }
            if let Some(old) = self.joints.remove(&owner) {
                let _ = self.world.destroy_joint(old.joint_id);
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
        let body_a = self
            .bodies
            .get(&spec.first)
            .map(|b| b.body_id)
            .ok_or(PhysicsError3d::JointBodyUnavailable(spec.first))?;
        let body_b = self
            .bodies
            .get(&spec.second)
            .map(|b| b.body_id)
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
                    let speed = if m.stiffness > 0.0 {
                        let qa = self
                            .world
                            .body_transform(body_a)
                            .map_or(Quat::IDENTITY, |p| from_bx_quat(p.q))
                            * from_bx_quat(rot_a);
                        let qb = self
                            .world
                            .body_transform(body_b)
                            .map_or(Quat::IDENTITY, |p| from_bx_quat(p.q))
                            * from_bx_quat(rot_b);
                        let rel = qa.conjugate() * qb;
                        let current = 2.0 * rel.x.atan2(rel.w);
                        let err = ((f64::from(m.target_pos) - f64::from(current)
                            + std::f64::consts::PI)
                            .rem_euclid(std::f64::consts::TAU)
                            - std::f64::consts::PI) as f32;
                        m.target_vel + err * (m.stiffness / m.damping.max(1.0)).min(60.0)
                    } else {
                        m.target_vel
                    };
                    JointDrive3d {
                        speed,
                        max_effort: m.max_force,
                    }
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
                    let speed = if m.stiffness > 0.0 {
                        let pa_tf = self
                            .world
                            .body_transform(body_a)
                            .unwrap_or(BodyPose3d::new(BxVec3::ZERO, BxQuat::IDENTITY));
                        let pb_tf = self
                            .world
                            .body_transform(body_b)
                            .unwrap_or(BodyPose3d::new(BxVec3::ZERO, BxQuat::IDENTITY));
                        let wa = from_bx_vec3(pa_tf.p + pa_tf.q.rotate(anchor_a));
                        let wb = from_bx_vec3(pb_tf.p + pb_tf.q.rotate(anchor_b));
                        let axis = from_bx_quat(pa_tf.q) * from_bx_quat(rot_a) * Vec3::X;
                        let current = (wb - wa).dot(axis);
                        let err = m.target_pos - current;
                        m.target_vel + err * (m.stiffness / m.damping.max(1.0)).min(60.0)
                    } else {
                        m.target_vel
                    };
                    JointDrive3d {
                        speed,
                        max_effort: m.max_force,
                    }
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
                let ma = self.bodies[&spec.first].cached_mass;
                let mb = self.bodies[&spec.second].cached_mass;
                let eff_mass = match (ma > 0.0, mb > 0.0) {
                    (true, true) => (ma * mb) / (ma + mb),
                    (true, false) => ma,
                    (false, true) => mb,
                    (false, false) => 1.0,
                }
                .max(1.0e-3);
                let omega = (stiffness / eff_mass).sqrt();
                hertz = (omega / TAU).clamp(0.01, 120.0);
                damping_ratio = (damping / (2.0 * (stiffness * eff_mass).sqrt())).clamp(0.0, 10.0);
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
            .world
            .create_joint(desc)
            .map_err(|_| PhysicsError3d::InvalidJoint)?;
        Ok(BaryxJointEntry {
            joint_id,
            order,
            spec,
            motor,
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
        let body_pose = self.world.body_transform(entry.body_id)?;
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

    fn collide_entity_pair(&self, a: Entity, b: Entity) -> Option<(Vec3, Vec3, f32)> {
        let entry_a = self.bodies.get(&a)?;
        let entry_b = self.bodies.get(&b)?;
        let col_a = entry_a.collider.as_ref()?;
        let col_b = entry_b.collider.as_ref()?;
        let pose_a = self.world.body_transform(entry_a.body_id)?;
        let pose_b = self.world.body_transform(entry_b.body_id)?;
        let tf_body_a = Transform3 {
            p: pose_a.p,
            q: pose_a.q,
        };
        let tf_body_b = Transform3 {
            p: pose_b.p,
            q: pose_b.q,
        };
        let mut best: Option<(Vec3, Vec3, f32)> = None;
        for &sa in &col_a.shapes {
            let Some(desc_a) = self.world.shape(sa) else {
                continue;
            };
            let tf_a = compose_tf3(tf_body_a, desc_a.local_transform);
            for &sb in &col_b.shapes {
                let Some(desc_b) = self.world.shape(sb) else {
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
                for p in m.points() {
                    if p.separation <= 0.0 {
                        let pen = (-p.separation).max(0.0);
                        let pt = from_bx_vec3(p.point);
                        if best.is_none_or(|(_, _, prev_pen)| pen > prev_pen) {
                            best = Some((pt, normal, pen));
                        }
                    }
                }
            }
        }
        best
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

    fn collect_kinematic_solid_contacts(&self) -> HashMap<(Entity, Entity), ContactPair<Vec3>> {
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
            let _ = self.world.query_aabb(bounds, qf, &mut candidates);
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
                if let Some((point, normal, penetration)) = self.collide_entity_pair(a, b) {
                    pairs.insert(
                        (a, b),
                        ContactPair {
                            a,
                            b,
                            point,
                            normal,
                            penetration,
                            is_sensor: false,
                        },
                    );
                }
            }
        }
        pairs
    }

    fn collect_sensor_overlaps(&self) -> HashMap<(Entity, Entity), ContactPair<Vec3>> {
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
            let _ = self.world.query_aabb(bounds, qf, &mut candidates);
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
                if let Some((point, normal, penetration)) = self.collide_entity_pair(a, b) {
                    pairs.insert(
                        (a, b),
                        ContactPair {
                            a,
                            b,
                            point,
                            normal,
                            penetration,
                            is_sensor: true,
                        },
                    );
                }
            }
        }
        pairs
    }

    fn refresh_rebase_contacts(&mut self) {
        let current_kinematic = self.collect_kinematic_solid_contacts();
        let current_sensors = self.collect_sensor_overlaps();
        for pair in current_kinematic.values().copied() {
            self.pending_rebase_contacts
                .extend(self.active_contacts.transition(pair, true));
        }
        for pair in current_sensors.values().copied() {
            self.pending_rebase_contacts
                .extend(self.active_contacts.transition(pair, true));
        }
        let stale: Vec<ContactPair<Vec3>> = self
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
        for pair in stale {
            self.pending_rebase_contacts
                .extend(self.active_contacts.transition(pair, false));
        }
    }

    #[allow(clippy::type_complexity)]
    fn sample_areas<'a>(
        &mut self,
        active: &[(Entity, &'a PhysicsArea3d)],
        messages: &mut Messages<PhysicsAreaEvent3d>,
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
            let Some(area_pose) = self.world.body_transform(area_entry.body_id) else {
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
                let Some(desc) = self.world.shape(sid) else {
                    continue;
                };
                let world_tf = compose_tf3(area_body_tf, desc.local_transform);
                if desc.shape.is_concave() {
                    needs_exact_check = true;
                    let bounds = desc.shape.world_aabb(world_tf);
                    let mut part_hits = Vec::new();
                    let _ = self.world.query_aabb(bounds, qf, &mut part_hits);
                    candidates.extend(part_hits);
                } else {
                    let mut part_hits = Vec::new();
                    let _ = self.world.overlap_shape(
                        &desc.shape,
                        BodyPose3d::new(world_tf.p, world_tf.q),
                        qf,
                        &mut part_hits,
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
                messages.write(if entered {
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
        dt: f32,
        messages: &mut Messages<PhysicsAreaEvent3d>,
    ) -> (Vec<(BodyId, Entity, f32, f32, f32)>, EntityHashMap<Vec3>) {
        let mut overlapping = BTreeMap::new();
        self.sample_areas(active, messages, Some(&mut overlapping));
        let mut restore = Vec::new();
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
                .world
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
                            .and_then(|e| self.world.body_transform(e.body_id))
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
                let _ = self.world.apply_force(body_id, to_bx_vec3(force_vec));
                let _ = self.world.set_body_sleeping(body_id, false);
                area_forces.insert(entity, force_vec);
            }
            let eff_lin = baryx_equivalent_damping(new_lin, dt, DEFAULT_BARYX_SUBSTEPS);
            let eff_ang = baryx_equivalent_damping(new_ang, dt, DEFAULT_BARYX_SUBSTEPS);
            if new_grav != orig_grav || eff_lin != orig_lin || eff_ang != orig_ang {
                if new_grav != orig_grav {
                    let _ = self.world.set_body_gravity_scale(body_id, new_grav);
                }
                if eff_lin != orig_lin || eff_ang != orig_ang {
                    let _ = self.world.set_body_damping(body_id, eff_lin, eff_ang);
                }
                if new_grav != orig_grav || new_lin != orig_lin || new_ang != orig_ang {
                    let _ = self.world.set_body_sleeping(body_id, false);
                }
                restore.push((body_id, entity, orig_grav, orig_lin, orig_ang));
            }
        }
        (restore, area_forces)
    }

    fn publish_events(
        &mut self,
        dt: f32,
        pre_step_kinematic_contacts: HashMap<(Entity, Entity), ContactPair<Vec3>>,
        pre_step_dyn: &EntityHashMap<(Vec3, Vec3, f32)>,
        messages: &mut PhysicsMessages3d<'_>,
    ) {
        let mut transitions = std::mem::take(&mut self.pending_rebase_contacts);

        // Snapshot solid manifold geometry & impulses by ordered (a, b) pair.
        type ManifoldGeom3d = (Vec3, Vec3, f32, f32, f32, f32);
        let mut manifold_geom: HashMap<(Entity, Entity), ManifoldGeom3d> = HashMap::new();
        self.world.visit_contact_manifolds(|sa, sb, m| {
            let (Some(&ea), Some(&eb)) =
                (self.shape_entities.get(&sa), self.shape_entities.get(&sb))
            else {
                return;
            };
            if ea == eb || self.is_sensor_entity(ea) || self.is_sensor_entity(eb) {
                return;
            }
            let (a, b, sign) = if self.entity_order(ea) <= self.entity_order(eb) {
                (ea, eb, 1.0)
            } else {
                (eb, ea, -1.0)
            };
            let normal = from_bx_vec3(m.normal) * sign;
            let mut total_n = 0.0f32;
            let mut max_n = 0.0f32;
            let mut best_point = Vec3::ZERO;
            let mut best_pen = 0.0f32;
            for p in m.points() {
                let pen = (-p.separation).max(0.0);
                total_n += p.normal_impulse;
                if p.normal_impulse >= max_n {
                    max_n = p.normal_impulse;
                    best_point = from_bx_vec3(p.point);
                    best_pen = best_pen.max(pen);
                }
            }
            if !m.points().is_empty() && best_point == Vec3::ZERO {
                best_point = from_bx_vec3(m.points()[0].point);
            }
            let total_t = m.friction_impulse.length();
            let entry = manifold_geom
                .entry((a, b))
                .or_insert((best_point, normal, best_pen, 0.0, 0.0, 0.0));
            if max_n > entry.4 {
                entry.0 = best_point;
                entry.1 = normal;
                entry.2 = entry.2.max(best_pen);
                entry.4 = max_n;
            }
            entry.3 += total_n;
            entry.5 += total_t;
        });

        let events = self.world.events();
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
            let (point, normal, penetration) = manifold_geom
                .get(&(a, b))
                .map(|&(p, n, pen, ..)| (p, n, pen))
                .or_else(|| self.collide_entity_pair(a, b))
                .unwrap_or_else(|| {
                    let pa = self
                        .world
                        .body_transform(ev.body_a)
                        .map_or(Vec3::ZERO, |t| from_bx_vec3(t.p));
                    let pb = self
                        .world
                        .body_transform(ev.body_b)
                        .map_or(Vec3::ZERO, |t| from_bx_vec3(t.p));
                    ((pa + pb) * 0.5, Vec3::ZERO, 0.0)
                });
            match ev.kind {
                ContactEventKind::Begin => {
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
                ContactEventKind::End => {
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
                ContactEventKind::Hit { normal_impulse, .. } => {
                    if normal_impulse > 0.0 {
                        let entry = manifold_geom.entry((a, b)).or_insert((
                            point,
                            normal,
                            penetration,
                            0.0,
                            0.0,
                            0.0,
                        ));
                        if normal_impulse > entry.3 {
                            if entry.3 > 0.0 && (entry.3 - entry.4).abs() > 1.0e-6 {
                                let ratio = normal_impulse / entry.3;
                                entry.4 *= ratio;
                            } else {
                                entry.4 = normal_impulse;
                            }
                            entry.3 = normal_impulse;
                        }
                    }
                }
            }
        }

        // Reconcile Static-Kinematic and Kinematic-Kinematic solid pairs (skipped by baryx-3d solver).
        for pair in pre_step_kinematic_contacts.values().copied() {
            transitions.extend(self.active_contacts.transition(pair, true));
        }
        let ended_kinematic: Vec<ContactPair<Vec3>> = self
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
        for pair in ended_kinematic {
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
            let (point, normal, penetration) = if ev.entered {
                self.collide_entity_pair(a, b).unwrap_or_else(|| {
                    let pa = self
                        .world
                        .body_transform(ev.sensor_body)
                        .map_or(Vec3::ZERO, |t| from_bx_vec3(t.p));
                    let pb = self
                        .world
                        .body_transform(ev.visitor_body)
                        .map_or(Vec3::ZERO, |t| from_bx_vec3(t.p));
                    ((pa + pb) * 0.5, Vec3::ZERO, 0.0)
                })
            } else {
                let pa = self
                    .world
                    .body_transform(ev.sensor_body)
                    .map_or(Vec3::ZERO, |t| from_bx_vec3(t.p));
                let pb = self
                    .world
                    .body_transform(ev.visitor_body)
                    .map_or(Vec3::ZERO, |t| from_bx_vec3(t.p));
                ((pa + pb) * 0.5, Vec3::ZERO, 0.0)
            };
            let pair = ContactPair {
                a,
                b,
                point,
                normal,
                penetration,
                is_sensor: true,
            };
            transitions.extend(self.active_contacts.transition(pair, ev.entered));
        }

        let ordered_transitions =
            nara_physics::drain_contact_transitions(&mut transitions, |entity| {
                self.entity_order(entity)
            });
        messages.write_contacts(ordered_transitions);

        if dt > 0.0 {
            let mut contact_counts: EntityHashMap<usize> = EntityHashMap::default();
            for &(a, b) in manifold_geom.keys() {
                *contact_counts.entry(a).or_default() += 1;
                *contact_counts.entry(b).or_default() += 1;
            }
            let mut force_pairs: Vec<_> = manifold_geom.into_iter().collect();
            force_pairs
                .sort_unstable_by_key(|&((a, b), _)| (self.entity_order(a), self.entity_order(b)));
            for ((a, b), (point, normal, _pen, total_n, max_n, mut total_t)) in force_pairs {
                if total_n > 0.0 && total_t == 0.0 && self.per_contact_friction {
                    for &entity in &[a, b] {
                        if contact_counts.get(&entity).copied() == Some(1)
                            && !self
                                .joints
                                .values()
                                .any(|j| j.spec.first == entity || j.spec.second == entity)
                            && let Some(&(v0, free_accel, lin_damp)) = pre_step_dyn.get(&entity)
                            && let Some(entry) = self.bodies.get(&entity)
                            && entry.motion == RigidBodyMode::Dynamic
                            && entry.cached_mass > 0.0
                            && let Some((v1_bx, _)) = self.world.body_velocity(entry.body_id)
                        {
                            let v1 = from_bx_vec3(v1_bx);
                            let damp_scale = 1.0 / (1.0 + lin_damp * dt);
                            let expected_v = (v0 + free_accel * dt) * damp_scale;
                            let dv = v1 - expected_v;
                            let dv_t = dv - normal * dv.dot(normal);
                            let jt = (dv_t * entry.cached_mass).length();
                            if jt.is_finite() {
                                total_t = total_t.max(jt);
                            }
                        }
                    }
                }
                if max_n > 0.0 {
                    messages.impacts.write(ImpactEvent3d {
                        a,
                        b,
                        point,
                        normal,
                        total_normal_impulse: total_n,
                        max_normal_impulse: max_n,
                        total_tangent_impulse: total_t,
                        tangent_impulse_is_accumulated: self.per_contact_friction,
                    });
                }
                if total_n > 0.0 {
                    let total_mag = total_n / dt;
                    let max_mag = max_n / dt;
                    messages.forces.write(ContactForceEvent3d {
                        a,
                        b,
                        total_force: normal * total_mag,
                        total_force_magnitude: total_mag,
                        max_force_direction: normal,
                        max_force_magnitude: max_mag,
                    });
                }
            }
        }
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
            if !bodies.contains(entity) {
                self.retire_body(entity);
            }
        }
        for &entity in &dirty.ordered {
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
                Err(error) => {
                    self.retire_body(entity);
                    self.errors.insert(entity, error);
                }
            }
        }
        self.apply_character_pushes();
        self.reconcile_ecs = false;
        self.synchronize_joints(joints);

        // Apply persistent user forces/torques before stepping (Baryx clears them per step).
        for entry in self.bodies.values() {
            if entry.motion == RigidBodyMode::Dynamic {
                if entry.user_force != Vec3::ZERO {
                    let _ = self
                        .world
                        .apply_force(entry.body_id, to_bx_vec3(entry.user_force));
                }
                if entry.user_torque != Vec3::ZERO {
                    let _ = self
                        .world
                        .apply_torque(entry.body_id, to_bx_vec3(entry.user_torque));
                }
            }
        }

        let _ = self.world.sync_queries();
        let pre_step_kinematic_contacts = self.collect_kinematic_solid_contacts();
        let pre_kinematic_poses: Vec<(Entity, PhysicsPose3d)> = self
            .bodies
            .iter()
            .filter_map(|(&entity, entry)| {
                (entry.motion == RigidBodyMode::KinematicPosition)
                    .then(|| self.world.body_transform(entry.body_id).map(from_bx_pose3))
                    .flatten()
                    .map(|pose| (entity, pose))
            })
            .collect();

        let dt = time.delta().as_secs_f32();
        let active_areas = self.collect_active_areas(area_inputs);
        let (restored_areas, area_forces) = self.apply_areas(
            &active_areas,
            area_inputs.origin_y(),
            dt,
            &mut messages.areas,
        );
        let area_bodies: EntityHashSet = restored_areas.iter().map(|&(_, e, ..)| e).collect();
        let mut restored_damping: Vec<(BodyId, f32, f32)> = Vec::new();
        if dt > 0.0 && dt.is_finite() {
            for (&entity, entry) in &self.bodies {
                if entry.motion == RigidBodyMode::Dynamic
                    && !area_bodies.contains(&entity)
                    && (entry.damping.0 > 0.0 || entry.damping.1 > 0.0)
                    && self.world.is_body_awake(entry.body_id).unwrap_or(false)
                {
                    let eff_lin =
                        baryx_equivalent_damping(entry.damping.0, dt, DEFAULT_BARYX_SUBSTEPS);
                    let eff_ang =
                        baryx_equivalent_damping(entry.damping.1, dt, DEFAULT_BARYX_SUBSTEPS);
                    if eff_lin != entry.damping.0 || eff_ang != entry.damping.1 {
                        let _ = self.world.set_body_damping(entry.body_id, eff_lin, eff_ang);
                        restored_damping.push((entry.body_id, entry.damping.0, entry.damping.1));
                    }
                }
            }
        }
        self.vehicle_wrenched_this_step.clear();
        self.vehicle_woken_this_step.clear();
        if dt > 0.0 && dt.is_finite() && vehicles.collect(self, vehicle_inputs) {
            vehicles.apply(self, vehicle_inputs, dt);
        }

        let mut pre_step_dyn: EntityHashMap<(Vec3, Vec3, f32)> = EntityHashMap::default();
        if self.per_contact_friction && dt > 0.0 && dt.is_finite() {
            for (&entity, entry) in &self.bodies {
                if entry.motion == RigidBodyMode::Dynamic
                    && entry.cached_mass > 0.0
                    && self.world.is_body_awake(entry.body_id).unwrap_or(false)
                    && let Some((v0, _)) = self.world.body_velocity(entry.body_id)
                {
                    let g_scale = self
                        .world
                        .body_gravity_scale(entry.body_id)
                        .unwrap_or(entry.gravity_scale);
                    let extra_f =
                        entry.user_force + area_forces.get(&entity).copied().unwrap_or(Vec3::ZERO);
                    let free_accel = self.gravity * g_scale + extra_f / entry.cached_mass;
                    pre_step_dyn.insert(entity, (from_bx_vec3(v0), free_accel, entry.damping.0));
                }
            }
        }

        if dt > 0.0 && dt.is_finite() {
            let _ = self.world.step(dt);
        }
        vehicles.restore(self);
        // `apply_force` in baryx-3d resets `sim.sleep = 0` each tick, so track parked vehicle
        // quiet time here and sleep chassis that remain below sleep thresholds without input/support
        // changes.
        if dt > 0.0 && dt.is_finite() {
            let wrenched: Vec<Entity> = self.vehicle_wrenched_this_step.drain().collect();
            for entity in wrenched {
                let woken = self.vehicle_woken_this_step.contains(&entity);
                let Some(entry) = self.bodies.get_mut(&entity) else {
                    continue;
                };
                let can_sleep = entry.sleeping.is_none_or(|s| s.can_sleep);
                let awake = self.world.is_body_awake(entry.body_id).unwrap_or(false);
                if !woken
                    && can_sleep
                    && awake
                    && entry.user_force == Vec3::ZERO
                    && entry.user_torque == Vec3::ZERO
                    && let Some((lin, ang)) = self.world.body_velocity(entry.body_id)
                    && lin.length() <= 0.05
                    && ang.length() <= 0.05
                {
                    entry.vehicle_quiet_time += dt;
                    if entry.vehicle_quiet_time >= 0.5 {
                        let _ = self.world.set_body_sleeping(entry.body_id, true);
                    }
                } else {
                    entry.vehicle_quiet_time = 0.0;
                }
            }
            self.vehicle_woken_this_step.clear();
        }
        for (body_id, _, grav, lin_damp, ang_damp) in restored_areas {
            let _ = self.world.set_body_gravity_scale(body_id, grav);
            let _ = self.world.set_body_damping(body_id, lin_damp, ang_damp);
        }
        for (body_id, lin_damp, ang_damp) in restored_damping {
            let _ = self.world.set_body_damping(body_id, lin_damp, ang_damp);
        }
        let _ = self.world.sync_queries();

        if dt > 0.0 && dt.is_finite() {
            let inv_dt = dt.recip();
            for (entity, old_pose) in pre_kinematic_poses {
                if let Some(entry) = self.bodies.get_mut(&entity) {
                    entry.pending_kinematic_target = None;
                    if let Some(new_pose) =
                        self.world.body_transform(entry.body_id).map(from_bx_pose3)
                    {
                        let lin = (new_pose.translation - old_pose.translation) * inv_dt;
                        let delta_q = new_pose.rotation * old_pose.rotation.conjugate();
                        let delta_q = if delta_q.w < 0.0 { -delta_q } else { delta_q };
                        let ang = delta_q.to_scaled_axis() * inv_dt;
                        entry.kinematic_vel = (lin, ang);
                    }
                }
            }
        }
        if !active_areas.is_empty() {
            self.sample_areas(&active_areas, &mut messages.areas, None);
        }
        self.publish_events(dt, pre_step_kinematic_contacts, &pre_step_dyn, messages);
        self.retired_order.clear();
    }

    pub(crate) fn write_back_dynamic_state(
        &mut self,
        time: &FixedTime,
        state: &mut Query<BodyOutput, With<RigidBody3d>>,
    ) {
        for entity in self.moving_bodies.drain(..) {
            if let Some(entry) = self.bodies.get_mut(&entity) {
                entry.pose.previous = entry.pose.current;
                entry.pose.tick = 0;
            }
        }
        let mut candidates: Vec<Entity> = std::mem::take(&mut self.writeback);
        for (&entity, entry) in &self.bodies {
            if entry.motion == RigidBodyMode::Dynamic {
                let awake = self.world.is_body_awake(entry.body_id).unwrap_or(false);
                if awake || entry.pose.snap || entry.sleeping.is_some_and(|s| s.sleeping != !awake)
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
                let Some(bx_pose) = self.world.body_transform(entry.body_id) else {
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
                        .world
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
                    let sleeping = !self.world.is_body_awake(entry.body_id).unwrap_or(false);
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
                let pose = self.world.body_transform(entry.body_id)?;
                let awake = self.world.is_body_awake(entry.body_id).unwrap_or(false);
                Some((entity, (pose, awake)))
            })
            .collect();

        // Shift the Baryx world by event.delta (preserves sleeping islands and contact warm starts).
        let _ = self.world.shift_origin(to_bx_vec3(event.delta));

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
                let shift = if let Some(root) = position.translation_root
                    && let Ok((Some(local), Some(parent), _)) = inputs.ancestors.get(entity)
                    && let Ok((_, committed)) = composed_pose(
                        entity,
                        local,
                        Some(parent),
                        &inputs.ancestors,
                        &mut inputs.visited,
                    )
                    && committed.translation_root == Some(root)
                {
                    delta.as_dvec3()
                        + rebased
                            .root_translation_rounding(root, event.delta)
                            .as_dvec3()
                } else {
                    translate_point(entity, previous).as_dvec3() - previous.as_dvec3()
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
            if let Some(&(old_pose, was_awake)) = pre_poses.get(&entity) {
                let desired_p = to_bx_vec3(translate(from_bx_vec3(old_pose.p)));
                let current_pose = self.world.body_transform(entry.body_id);
                if current_pose.is_none_or(|p| p.p != desired_p || p.q != old_pose.q) {
                    let _ = self
                        .world
                        .set_body_transform(entry.body_id, desired_p, old_pose.q);
                    if entry.motion == RigidBodyMode::KinematicPosition
                        && let Some(target) = entry.pending_kinematic_target
                    {
                        let target_p = to_bx_vec3(target.translation);
                        let target_q = to_bx_quat(target.rotation);
                        if target_p != desired_p || target_q != old_pose.q {
                            let _ =
                                self.world
                                    .set_kinematic_target(entry.body_id, target_p, target_q);
                        }
                    }
                    if entry.motion == RigidBodyMode::Dynamic && !was_awake {
                        let _ = self.world.set_body_sleeping(entry.body_id, true);
                    }
                }
            }
        }
        let _ = self.world.sync_queries();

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
        struct Sink<'a> {
            draw: &'a mut nara_render_frame::DebugDraw3d,
            default_color: Color,
        }
        impl BxDebugDraw3d for Sink<'_> {
            fn line(&mut self, a: BxVec3, b: BxVec3, color: u32) {
                if self.draw.remaining_lines() == 0 {
                    return;
                }
                let r = ((color >> 24) & 0xff) as f32 / 255.0;
                let g = ((color >> 16) & 0xff) as f32 / 255.0;
                let bl = ((color >> 8) & 0xff) as f32 / 255.0;
                let c = if color == 0 {
                    self.default_color
                } else {
                    Color::rgb(r, g, bl)
                };
                self.draw.line(from_bx_vec3(a), from_bx_vec3(b), c);
            }
            fn point(&mut self, _p: BxVec3, _size: f32, _color: u32) {}
        }
        let flags = DebugDrawFlags {
            bodies: true,
            sensors: true,
            joints: true,
            ..DebugDrawFlags::default()
        };
        let mut sink = Sink {
            draw,
            default_color: config.dynamic_color,
        };
        self.world.debug_draw(flags, &mut sink);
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
            .then(|| self.make_vehicle_snapshot(entry))
            .flatten()
    }

    fn body_snapshot(&self, entity: Entity) -> Option<VehicleBodySnapshot> {
        let entry = self.bodies.get(&entity)?;
        self.make_vehicle_snapshot(entry)
    }

    fn body_velocity_at_contact(&self, entity: Entity, point: Vec3, dt: f32) -> Vec3 {
        let Some(entry) = self.bodies.get(&entity) else {
            return Vec3::ZERO;
        };
        let Some(pose) = self.world.body_transform(entry.body_id) else {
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
                let delta_q = target.rotation * cur_pose.rotation.conjugate();
                let delta_q = if delta_q.w < 0.0 { -delta_q } else { delta_q };
                let ang = delta_q.to_scaled_axis() * inv_dt;
                return lin + ang.cross(point - world_com);
            }
            Vec3::ZERO
        } else {
            let (lin, ang) = self
                .world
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
            && !self.world.is_body_awake(entry.body_id).unwrap_or(true)
        {
            let _ = self.world.set_body_sleeping(entry.body_id, false);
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
        if !(entry.user_force + force).is_finite() || !(entry.user_torque + torque).is_finite() {
            return None;
        }
        // Keep sleeping parked bodies asleep unless `wake_dynamic_body` explicitly woke them.
        if self.world.is_body_awake(entry.body_id).unwrap_or(false) {
            self.vehicle_wrenched_this_step.insert(entity);
            let _ = self.world.apply_force(entry.body_id, to_bx_vec3(force));
            let _ = self.world.apply_torque(entry.body_id, to_bx_vec3(torque));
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
    fn make_vehicle_snapshot(&self, entry: &BaryxBodyEntry) -> Option<VehicleBodySnapshot> {
        let bx_pose = self.world.body_transform(entry.body_id)?;
        let pose = from_bx_pose3(bx_pose);
        let is_dynamic = entry.motion == RigidBodyMode::Dynamic;
        let is_sleeping = is_dynamic && !self.world.is_body_awake(entry.body_id).unwrap_or(false);
        let center_of_mass = pose.translation + pose.rotation * entry.cached_local_com;
        let (lin, ang) = self
            .world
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
            let i = entry.cached_local_inertia;
            let local_i = Mat3::from_cols(
                Vec3::new(i.xx, i.xy, i.xz),
                Vec3::new(i.xy, i.yy, i.yz),
                Vec3::new(i.xz, i.yz, i.zz),
            );
            if local_i.determinant().abs() > 1.0e-12 {
                let r = Mat3::from_quat(pose.rotation);
                let world_inv = r * local_i.inverse() * r.transpose();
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
            .world
            .body_gravity_scale(entry.body_id)
            .unwrap_or(entry.gravity_scale);
        Some(VehicleBodySnapshot {
            pose,
            is_dynamic,
            is_sleeping,
            center_of_mass,
            linear_velocity: from_bx_vec3(lin),
            angular_velocity: from_bx_vec3(ang),
            effective_inv_mass,
            effective_world_inv_inertia,
            user_force: entry.user_force,
            user_torque: entry.user_torque,
            gravity_scale,
        })
    }
}

/// Static-only `baryx-3d` scene backing [`crate::stateless::StaticCollisionScene`].
pub(crate) struct BaryxStaticScene3d {
    world: World3d,
    body_ids: HashMap<BodyId, StaticColliderId>,
    body_sensors: HashMap<BodyId, bool>,
    total_count: usize,
}

impl BaryxStaticScene3d {
    pub(crate) fn build(
        colliders: Vec<(StaticColliderId, StaticCollider3d)>,
    ) -> Result<Self, CollisionError> {
        let mut world = World3d::new();
        let mut body_ids = HashMap::new();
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
                world
                    .attach_shape(body_id, sd)
                    .map_err(|_| PhysicsError3d::InvalidCollider)?;
            }
            body_ids.insert(body_id, id);
            body_sensors.insert(body_id, collider.is_sensor());
        }
        let _ = world.sync_queries();
        Ok(Self {
            world,
            body_ids,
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
            if matches!(sh, Shape3d::TriMesh(_) | Shape3d::HeightField(_)) {
                let bounds = sh.world_aabb(compose_tf3(tf, *local_tf));
                let pad = BxVec3::splat(max_clearance);
                let search = Aabb3::new(bounds.min - pad, bounds.max + pad);
                let mut candidates = Vec::new();
                let _ = self.world.query_aabb(search, qf, &mut candidates);
                for sid in candidates {
                    if let Some(bid) = self.body_ids.keys().copied().find(|_| true) {
                        let _ = bid;
                    }
                    let _ = sid;
                }
                for (&bid, &id) in &self.body_ids {
                    let is_sensor = self.body_sensors.get(&bid).copied().unwrap_or(false);
                    if filter.includes(id, is_sensor) && !results.unsupported_ids.contains(&id) {
                        results.unsupported_ids.push(id);
                    }
                }
                continue;
            }
            let query_tf = compose_tf3(tf, *local_tf);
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
        Ok(contacts.contacts.iter().any(|c| c.surface_clearance <= 0.0))
    }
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

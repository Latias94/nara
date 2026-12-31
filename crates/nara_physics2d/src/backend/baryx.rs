//! Native `baryx-2d` backend for `nara_physics2d`.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap},
    f32::consts::{FRAC_1_SQRT_2, PI, TAU},
    sync::Arc,
    time::Duration,
};

use baryx_2d::{
    Aabb2, BodyDesc2d, BodyId, BodyType, Box2d, Capsule2d, Circle2d, CollisionFilter,
    ContactContext2d, ContactEventKind, ConvexPolygon2d, DigestMode, InlineScheduler,
    JointDesc2d as BxJointDesc2d, JointDrive2d, JointId, JointKind2d as BxJointKind2d,
    PhysicsHooks2d, QueryFilter2d, Ray2d, Rot2, Segment2d, SensorMode, Shape2d, ShapeCastStatus2d,
    ShapeDesc2d, ShapeId, SimdMode, SolverConfig, SolverContact2d, Transform2, Vec2 as BxVec2,
    World2d, World2dSnapshot, WorldShapeCastHit2d,
    geom::{
        cast_shape_2d, collide_shapes_2d, point_in_shape_2d, project_point_2d, raycast_shape_2d,
    },
};
use nara_app::{FixedBytes, FixedTime, RenderTime};
use nara_core::{Affine2, Vec2};
use nara_ecs::{
    Commands, DetectChanges, DetectChangesMut, Entity, MessageCursor, Messages, Query, World,
    bevy_ecs::{
        change_detection::Tick,
        entity::{EntityHashMap, EntityHashSet},
    },
};
use nara_physics::{
    AreaOverlaps, AreaProperty, CharacterPush, ContactManifold, ContactPair, ContactPoint,
    FluidEffects, GRAVITY_METERS_PER_SECOND_SQUARED, GROUND_DOT, GROUND_PREDICTION,
    PhysicsBodySample, PhysicsInterpolation, PhysicsInterpolationSettings, PhysicsMaterial,
    RigidBodyMode, baryx_equivalent_damping, parented_collider_rotation_2d, point_acceleration,
    submerged_fraction,
};
use nara_scene::{
    EntityOrderKey,
    spatial::{SpatialRoots, Transform, WorldOriginRebaseEvent, WorldOriginRebasePoses3d},
};

#[cfg(not(feature = "rapier"))]
use crate::stateless::StaticAabb2d;
use crate::{
    CharacterMovement, Collider2d, ColliderMass2d, CollisionGroups2d, CompoundPart2d,
    ContactEvent2d, ContactForceEvent2d, ExternalImpulse2d, ExternalImpulseAtPoint2d,
    ImpactEvent2d, Joint2d, JointKind2d, JointMotor2d, LockedAxes2d, MassProperties2d,
    OneWayCollider2d, OneWayPassThrough2d, Physics2dConfig, PhysicsArea2d, PhysicsAreaEvent2d,
    PhysicsDisablePolicy2d, PhysicsError2d, PhysicsPose2d, PhysicsQueryFilter2d,
    PlatformerCharacter, PlatformerConfig, PlatformerMovement, PointProjection2d, PreparedShape2d,
    RayHit2d, ShapeHit2d, Teleport2d, TopDownCharacter, Velocity2d,
    events::PhysicsMessages2d,
    nonnegative_finite, positive_finite,
    simulation::{
        BodyFilter, BodyInput, BodyInputItem, BodyOrder, ColliderGeometry2d, ColliderSpec,
        CompoundColliderGeometry2d, DisabledBodies, DropThroughs, JointInputs, MotorTarget,
        PreviousPhysicsPose2d, RebaseInputs, RejectionWarnings, TransformWrite, WorldConfigWatch,
        reserves_pose_3d, same_planar_pose, same_rotation, warn_config,
    },
    stateless::{
        CollisionError, StaticColliderId, StaticQueryFilter, StaticRayHit, StaticShapeContact,
        StaticShapeContacts,
    },
};

use crate::platformer::{
    MAX_SWEEP_ITERS, NORMAL_NUDGE, ONE_WAY_EPSILON, SLOPE_EPSILON, SWEEP_MIN_STEP,
};

const MAX_POLYGON_VERTICES: usize = 8;
const SEGMENT_CAST_SKIN: f32 = 0.0025;

fn scale_shape_2d(shape: &Shape2d, factor: f32) -> Shape2d {
    if factor == 1.0 {
        return shape.clone();
    }
    match shape {
        Shape2d::Circle(c) => Shape2d::Circle(Circle2d {
            center: c.center * factor,
            radius: c.radius * factor,
        }),
        Shape2d::Box(b) => Shape2d::Box(Box2d {
            half_extents: b.half_extents * factor,
        }),
        Shape2d::Capsule(c) => Shape2d::Capsule(Capsule2d {
            a: c.a * factor,
            b: c.b * factor,
            radius: c.radius * factor,
        }),
        Shape2d::Segment(s) => Shape2d::Segment(Segment2d {
            a: s.a * factor,
            b: s.b * factor,
        }),
        Shape2d::ChainSegment(c) => {
            let mut scaled = *c;
            scaled.ghost1 = scaled.ghost1 * factor;
            scaled.a = scaled.a * factor;
            scaled.b = scaled.b * factor;
            scaled.ghost2 = scaled.ghost2 * factor;
            Shape2d::ChainSegment(scaled)
        }
        Shape2d::Polygon(p) => {
            let mut scaled = *p;
            let count = (scaled.count as usize).min(scaled.vertices.len());
            for v in &mut scaled.vertices[..count] {
                *v = *v * factor;
            }
            scaled.radius *= factor;
            Shape2d::Polygon(scaled)
        }
        Shape2d::Scaled(_) => shape.clone(),
    }
}

fn scale_platformer_config(config: PlatformerConfig, factor: f32) -> PlatformerConfig {
    if factor == 1.0 {
        return config;
    }
    PlatformerConfig {
        margin: config.margin * factor,
        snap_to_ground: config.snap_to_ground.map(|d| d * factor),
        autostep: config.autostep.map(|a| crate::PlatformerAutostep {
            max_height: a.max_height * factor,
            min_width: a.min_width * factor,
            include_dynamic_bodies: a.include_dynamic_bodies,
        }),
        ..config
    }
}

#[inline]
fn shortest_angle_diff(from: Rot2, to: Rot2) -> f32 {
    let rel_sin = to.sin * from.cos - to.cos * from.sin;
    let rel_cos = to.cos * from.cos + to.sin * from.sin;
    rel_sin.atan2(rel_cos)
}

#[inline]
fn one_way_world_outward(body_tf: Transform2, ow: OneWayCollider2d) -> Vec2 {
    from_bx_vec2(body_tf.q.rotate(to_bx_vec2(ow.normal.normalize_or_zero()))).normalize_or_zero()
}

type ShapeKey2d = (u32, u32);
type ShapePairKey2d = (ShapeKey2d, ShapeKey2d);

#[inline]
fn shape_key_2d(id: ShapeId) -> ShapeKey2d {
    (id.index, id.generation)
}

#[inline]
fn canonical_shape_pair_2d(a: ShapeId, b: ShapeId) -> ShapePairKey2d {
    let ka = shape_key_2d(a);
    let kb = shape_key_2d(b);
    if ka <= kb { (ka, kb) } else { (kb, ka) }
}

#[inline]
fn is_zero_mask_groups(groups: CollisionGroups2d) -> bool {
    groups.memberships.0 == 0 || groups.filters.0 == 0
}

// Owner, body transform, shape transform, geometry, platform policy.
type OneWayShape = (
    Entity,
    Transform2,
    Transform2,
    Shape2d,
    Option<OneWayCollider2d>,
);

#[derive(Clone, Copy, PartialEq, Eq)]
enum ContactSource {
    Sensor,
    Solver,
    Kinematic,
}

fn contact_source(a: RigidBodyMode, b: RigidBodyMode, sensor: bool) -> Option<ContactSource> {
    use RigidBodyMode::{Dynamic, Static};
    match (a, b) {
        (Static, Static) => None,
        _ if sensor => Some(ContactSource::Sensor),
        (Dynamic, _) | (_, Dynamic) => Some(ContactSource::Solver),
        _ => Some(ContactSource::Kinematic),
    }
}

struct BaryxOneWayHooks {
    shapes: HashMap<ShapeId, OneWayShape>,
    body_vels: HashMap<BodyId, (Vec2, f32, Vec2)>,
    explicit_ignored: BTreeSet<(Entity, Entity)>,
    inv_ppm: f32,
}

impl BaryxOneWayHooks {
    fn velocity_at(&self, body: BodyId, point: Vec2) -> Vec2 {
        let Some(&(lin, ang, pos)) = self.body_vels.get(&body) else {
            return Vec2::ZERO;
        };
        let r = point - pos;
        lin + Vec2::new(-ang * r.y, ang * r.x)
    }

    fn evaluate_pair(
        &self,
        pair: ContactContext2d,
        out: &mut SolverContact2d,
        latch: &mut u64,
        allow_latch: bool,
    ) {
        let (Some(info_a), Some(info_b)) = (self.shapes.get(&pair.a.0), self.shapes.get(&pair.b.0))
        else {
            return;
        };
        if Self::suppresses(
            pair,
            [info_a, info_b],
            latch,
            allow_latch,
            self.inv_ppm,
            &self.explicit_ignored,
            |body, point| self.velocity_at(body, point),
        ) {
            out.enabled = false;
        }
    }

    fn suppresses(
        pair: ContactContext2d,
        [info_a, info_b]: [&OneWayShape; 2],
        latch: &mut u64,
        allow_latch: bool,
        inv_ppm: f32,
        ignored: &BTreeSet<(Entity, Entity)>,
        velocity_at: impl Fn(BodyId, Vec2) -> Vec2,
    ) -> bool {
        let mut suppress = false;
        for (plat_info, plat_body, mov_info, mov_body, sign) in [
            (info_a, pair.a.1, info_b, pair.b.1, 1.0_f32),
            (info_b, pair.b.1, info_a, pair.a.1, -1.0_f32),
        ] {
            let Some(ow) = plat_info.4 else {
                continue;
            };
            let plat_ent = plat_info.0;
            let mov_ent = mov_info.0;
            if ignored.contains(&(mov_ent, plat_ent)) || *latch == 2 {
                if allow_latch {
                    *latch = 2;
                }
                suppress = true;
                continue;
            }
            if *latch == 1 {
                suppress = true;
                continue;
            }
            let outward = one_way_world_outward(plat_info.1, ow);
            if outward == Vec2::ZERO {
                continue;
            }
            let contact_n = from_bx_vec2(pair.normal) * sign;
            let faces = contact_n.dot(outward) >= FRAC_1_SQRT_2;

            if pair.continuous {
                if !faces {
                    suppress = true;
                }
                continue;
            }

            let m = collide_shapes_2d(&plat_info.3, plat_info.2, &mov_info.3, mov_info.2, 0.1);
            let touching = m.points().iter().any(|p| p.separation <= 0.0);

            if *latch == 3 {
                // Already supported from above on a prior tick; preserve support through
                // platform rotations unless actively separating upward.
                let pt = m
                    .points()
                    .first()
                    .map_or(from_bx_vec2(mov_info.2.p), |p| from_bx_vec2(p.point));
                let rel_speed =
                    (velocity_at(mov_body, pt) - velocity_at(plat_body, pt)).dot(outward);
                if rel_speed > 1.0e-5 {
                    if allow_latch {
                        *latch = 0;
                    }
                    suppress = true;
                }
                continue;
            }

            let mov_bounds = mov_info.3.compute_aabb(mov_info.2);
            let mov_center = from_bx_vec2((mov_bounds.min + mov_bounds.max) * 0.5);
            let surf_tol = ow.surface_tolerance * inv_ppm;
            let mut front = false;
            let mut approaching = false;
            if faces {
                if m.points().is_empty() {
                    let plat_top = shape_support_point_2d(&plat_info.3, plat_info.2, outward);
                    if (mov_center - plat_top).dot(outward) >= -surf_tol {
                        front = true;
                        let rel_speed = (velocity_at(mov_body, plat_top)
                            - velocity_at(plat_body, plat_top))
                        .dot(outward);
                        approaching = rel_speed <= 1.0e-5;
                    }
                } else {
                    for p in m.points() {
                        let plat_pt =
                            from_bx_vec2(plat_info.2.p + plat_info.2.q.rotate(p.local_anchor_a));
                        if (mov_center - plat_pt).dot(outward) >= -surf_tol
                            || p.separation >= -surf_tol
                        {
                            front = true;
                            let rel_speed = (velocity_at(mov_body, plat_pt)
                                - velocity_at(plat_body, plat_pt))
                            .dot(outward);
                            approaching |= rel_speed <= 1.0e-5;
                        }
                    }
                }
            }
            if !front {
                if allow_latch && touching {
                    *latch = 1;
                }
                suppress = true;
            } else if approaching {
                if allow_latch && touching {
                    *latch = 3;
                }
            } else {
                suppress = true;
            }
        }
        suppress
    }
}

impl PhysicsHooks2d for BaryxOneWayHooks {
    fn modify_solver_contacts(&self, pair: ContactContext2d, out: &mut SolverContact2d) {
        if pair.continuous {
            let mut latch = out.latch_state;
            self.evaluate_pair(pair, out, &mut latch, false);
        }
    }

    fn ordered_pre_solve(
        &self,
        pair: ContactContext2d,
        out: &mut SolverContact2d,
        latch: &mut u64,
    ) {
        self.evaluate_pair(pair, out, latch, true);
    }
}

fn segment_endpoints_survive(seg: &Segment2d, tf: Transform2) -> bool {
    let a = tf.p + tf.q.rotate(seg.a);
    let b = tf.p + tf.q.rotate(seg.b);
    let d = b - a;
    a.is_finite()
        && b.is_finite()
        && d.x.is_finite()
        && d.y.is_finite()
        && (d.x * d.x + d.y * d.y) > 0.0
}

fn castable_shape_2d(part: &Shape2d) -> (Shape2d, f32) {
    match part {
        Shape2d::Segment(seg) => {
            if let Ok(cap) = Capsule2d::try_from_segment(seg.a, seg.b, SEGMENT_CAST_SKIN) {
                (Shape2d::Capsule(cap), SEGMENT_CAST_SKIN)
            } else {
                (part.clone(), 0.0)
            }
        }
        Shape2d::ChainSegment(c) => {
            if let Ok(cap) = Capsule2d::try_from_segment(c.a, c.b, SEGMENT_CAST_SKIN) {
                (Shape2d::Capsule(cap), SEGMENT_CAST_SKIN)
            } else {
                (part.clone(), 0.0)
            }
        }
        _ => (part.clone(), 0.0),
    }
}

fn shape_support_point_2d(shape: &Shape2d, tf: Transform2, world_dir: Vec2) -> Vec2 {
    let dir = world_dir.normalize_or_zero();
    if dir == Vec2::ZERO {
        return from_bx_vec2(tf.p);
    }
    let local_dir = from_bx_vec2(tf.q.inv_rotate(to_bx_vec2(dir)));
    let local_pt = match shape {
        Shape2d::Circle(c) => from_bx_vec2(c.center) + local_dir * c.radius,
        Shape2d::Box(b) => Vec2::new(
            if local_dir.x >= 0.0 {
                b.half_extents.x
            } else {
                -b.half_extents.x
            },
            if local_dir.y >= 0.0 {
                b.half_extents.y
            } else {
                -b.half_extents.y
            },
        ),
        Shape2d::Capsule(c) => {
            let a = from_bx_vec2(c.a);
            let b = from_bx_vec2(c.b);
            let end = if a.dot(local_dir) >= b.dot(local_dir) {
                a
            } else {
                b
            };
            end + local_dir * c.radius
        }
        Shape2d::Segment(s) => {
            let a = from_bx_vec2(s.a);
            let b = from_bx_vec2(s.b);
            if a.dot(local_dir) >= b.dot(local_dir) {
                a
            } else {
                b
            }
        }
        Shape2d::ChainSegment(c) => {
            let a = from_bx_vec2(c.a);
            let b = from_bx_vec2(c.b);
            if a.dot(local_dir) >= b.dot(local_dir) {
                a
            } else {
                b
            }
        }
        Shape2d::Polygon(p) => {
            let count = (p.count as usize).min(p.vertices.len());
            let mut best = Vec2::ZERO;
            let mut best_dot = f32::NEG_INFINITY;
            for v in &p.vertices[..count] {
                let pt = from_bx_vec2(*v);
                let d = pt.dot(local_dir);
                if d > best_dot {
                    best_dot = d;
                    best = pt;
                }
            }
            best + local_dir * p.radius
        }
        Shape2d::Scaled(_) => {
            let b = shape.compute_aabb(Transform2::default());
            Vec2::new(
                if local_dir.x >= 0.0 { b.max.x } else { b.min.x },
                if local_dir.y >= 0.0 { b.max.y } else { b.min.y },
            )
        }
    };
    from_bx_vec2(tf.p + tf.q.rotate(to_bx_vec2(local_pt)))
}

fn shape_extrema_support_2d(shape: &BaryxShape2d, tf: Transform2, world_dir: Vec2) -> Vec2 {
    let dir = world_dir.normalize_or_zero();
    let mut best = from_bx_vec2(tf.p);
    let mut best_dot = f32::NEG_INFINITY;
    for part in &shape.parts {
        let pt = shape_support_point_2d(part, tf, dir);
        let d = pt.dot(dir);
        if d > best_dot {
            best_dot = d;
            best = pt;
        }
    }
    best
}

fn project_tangent_2d(vector: Vec2, normal: Vec2) -> Vec2 {
    let (vx, vy) = (f64::from(vector.x), f64::from(vector.y));
    let (nx, ny) = (f64::from(normal.x), f64::from(normal.y));
    let n2 = nx * nx + ny * ny;
    if n2 <= f64::EPSILON {
        return vector;
    }
    let dot = (vx * nx + vy * ny) / n2;
    if dot < 0.0 {
        Vec2::new((vx - dot * nx) as f32, (vy - dot * ny) as f32)
    } else {
        vector
    }
}

fn slide_along_surface_2d(
    desired: Vec2,
    remaining: Vec2,
    normal: Vec2,
    up: Vec2,
    is_wall: bool,
    is_nonslip_slope: bool,
    length_unit: f32,
) -> Vec2 {
    let slide = project_tangent_2d(remaining, normal);
    let horiz_input = desired - up * desired.dot(up);
    let horiz_slide = project_tangent_2d(horiz_input, normal);
    let eps = SLOPE_EPSILON * remaining.length().max(length_unit);
    let horiz_eps = SLOPE_EPSILON * horiz_input.length().max(length_unit);
    let climbing = slide.dot(up) > eps;
    let climbing_intent = desired.dot(up) > SLOPE_EPSILON * length_unit;
    let slipping = slide.dot(up) < -eps;
    let slipping_intent = horiz_slide.dot(up) < -horiz_eps;

    let allowed = if (is_wall && climbing && !climbing_intent)
        || (is_nonslip_slope && slipping && !slipping_intent)
    {
        normal * remaining.dot(normal).max(0.0)
    } else {
        slide
    };
    allowed + normal * (NORMAL_NUDGE * length_unit)
}

#[inline]
pub(crate) fn to_bx_vec2(v: Vec2) -> BxVec2 {
    BxVec2::new(v.x, v.y)
}

#[inline]
pub(crate) fn from_bx_vec2(v: BxVec2) -> Vec2 {
    Vec2::new(v.x, v.y)
}

#[inline]
pub(crate) fn to_bx_rot2(angle: f32) -> Rot2 {
    let (sin, cos) = angle.sin_cos();
    Rot2 { cos, sin }
}

#[inline]
pub(crate) fn from_bx_rot2(rot: Rot2) -> f32 {
    rot.sin.atan2(rot.cos)
}

#[inline]
pub(crate) fn to_bx_tf2(pose: PhysicsPose2d) -> Result<Transform2, PhysicsError2d> {
    if !pose.translation.is_finite() || !pose.rotation.is_finite() {
        return Err(PhysicsError2d::InvalidPose);
    }
    Ok(Transform2 {
        p: to_bx_vec2(pose.translation),
        q: to_bx_rot2(pose.rotation),
    })
}

#[inline]
pub(crate) fn from_bx_tf2(tf: Transform2) -> PhysicsPose2d {
    PhysicsPose2d::new(from_bx_vec2(tf.p), from_bx_rot2(tf.q))
}

#[inline]
fn to_bx_filter(groups: CollisionGroups2d) -> CollisionFilter {
    CollisionFilter::new(groups.memberships.0, groups.filters.0)
}

/// Validated `baryx-2d` representation of a single [`Collider2d`].
///
/// Polylines and convex polygons with more than 8 hull vertices decompose into multiple
/// `baryx-2d` shapes attached to the same body.
#[derive(Clone, Debug)]
pub(crate) struct BaryxShape2d {
    pub(crate) parts: Vec<Shape2d>,
    #[cfg(not(feature = "rapier"))]
    pub(crate) hull_points: Option<Arc<[Vec2]>>,
}

impl BaryxShape2d {
    pub(crate) fn from_collider(collider: &Collider2d) -> Result<Self, PhysicsError2d> {
        let valid_edge = |a: Vec2, b: Vec2| positive_finite((b - a).length_squared());
        #[cfg(not(feature = "rapier"))]
        let mut hull_points = None;
        let parts = match collider {
            Collider2d::Box { half_extents } => {
                if !half_extents.is_finite() || half_extents.min_element() <= 0.0 {
                    return Err(PhysicsError2d::InvalidCollider);
                }
                let shape = Box2d::try_new(to_bx_vec2(*half_extents))
                    .map_err(|_| PhysicsError2d::InvalidCollider)?;
                vec![Shape2d::Box(shape)]
            }
            Collider2d::Circle { radius } => {
                if !positive_finite(*radius) {
                    return Err(PhysicsError2d::InvalidCollider);
                }
                let shape =
                    Circle2d::try_new(*radius).map_err(|_| PhysicsError2d::InvalidCollider)?;
                vec![Shape2d::Circle(shape)]
            }
            Collider2d::CapsuleY {
                half_height,
                radius,
            } => {
                if !positive_finite(*half_height) || !positive_finite(*radius) {
                    return Err(PhysicsError2d::InvalidCollider);
                }
                let shape = Capsule2d::try_vertical(*half_height, *radius)
                    .map_err(|_| PhysicsError2d::InvalidCollider)?;
                vec![Shape2d::Capsule(shape)]
            }
            Collider2d::CapsuleX {
                half_height,
                radius,
            } => {
                if !positive_finite(*half_height) || !positive_finite(*radius) {
                    return Err(PhysicsError2d::InvalidCollider);
                }
                let shape = Capsule2d::try_from_segment(
                    BxVec2::new(-*half_height, 0.0),
                    BxVec2::new(*half_height, 0.0),
                    *radius,
                )
                .map_err(|_| PhysicsError2d::InvalidCollider)?;
                vec![Shape2d::Capsule(shape)]
            }
            Collider2d::Segment { a, b } => {
                if !valid_edge(*a, *b) {
                    return Err(PhysicsError2d::InvalidCollider);
                }
                let shape = Segment2d::try_new(to_bx_vec2(*a), to_bx_vec2(*b))
                    .map_err(|_| PhysicsError2d::InvalidCollider)?;
                vec![Shape2d::Segment(shape)]
            }
            Collider2d::Polyline { vertices } => {
                if vertices.len() < 2
                    || u32::try_from(vertices.len()).is_err()
                    || !vertices.windows(2).all(|edge| valid_edge(edge[0], edge[1]))
                {
                    return Err(PhysicsError2d::InvalidCollider);
                }
                let mut segments = Vec::with_capacity(vertices.len() - 1);
                for edge in vertices.windows(2) {
                    let seg = Segment2d::try_new(to_bx_vec2(edge[0]), to_bx_vec2(edge[1]))
                        .map_err(|_| PhysicsError2d::InvalidCollider)?;
                    segments.push(Shape2d::Segment(seg));
                }
                segments
            }
            Collider2d::ConvexPolygon { points } => {
                if points.len() < 3 || !points.iter().all(|p| p.is_finite()) {
                    return Err(PhysicsError2d::InvalidCollider);
                }
                let hull = convex_hull_2d(points).ok_or(PhysicsError2d::InvalidCollider)?;
                #[cfg(not(feature = "rapier"))]
                {
                    hull_points = Some(Arc::from(hull.as_slice()));
                }
                if hull.len() <= MAX_POLYGON_VERTICES {
                    let bx_pts: Vec<BxVec2> = hull.into_iter().map(to_bx_vec2).collect();
                    let poly = ConvexPolygon2d::try_from_points(&bx_pts, 0.0)
                        .map_err(|_| PhysicsError2d::InvalidCollider)?;
                    vec![Shape2d::Polygon(poly)]
                } else {
                    // Fan-partition convex hulls with > 8 vertices into <= 8-vertex convex pieces.
                    let mut pieces = Vec::new();
                    let anchor = hull[0];
                    let mut idx = 1;
                    while idx + 1 < hull.len() {
                        let end = (idx + MAX_POLYGON_VERTICES - 1).min(hull.len());
                        let mut chunk = Vec::with_capacity(1 + (end - idx));
                        chunk.push(to_bx_vec2(anchor));
                        for &p in &hull[idx..end] {
                            chunk.push(to_bx_vec2(p));
                        }
                        if chunk.len() >= 3 {
                            let poly = ConvexPolygon2d::try_from_points(&chunk, 0.0)
                                .map_err(|_| PhysicsError2d::InvalidCollider)?;
                            pieces.push(Shape2d::Polygon(poly));
                        }
                        if end >= hull.len() {
                            break;
                        }
                        idx = end - 1;
                    }
                    if pieces.is_empty() {
                        return Err(PhysicsError2d::InvalidCollider);
                    }
                    pieces
                }
            }
        };
        let shape = Self {
            parts,
            #[cfg(not(feature = "rapier"))]
            hull_points,
        };
        shape.validate_pose(Transform2::default())?;
        Ok(shape)
    }

    pub(crate) fn compute_aabb(&self, tf: Transform2) -> Aabb2 {
        let mut min = BxVec2::new(f32::INFINITY, f32::INFINITY);
        let mut max = BxVec2::new(f32::NEG_INFINITY, f32::NEG_INFINITY);
        for part in &self.parts {
            let b = part.compute_aabb(tf);
            min = BxVec2::new(min.x.min(b.min.x), min.y.min(b.min.y));
            max = BxVec2::new(max.x.max(b.max.x), max.y.max(b.max.y));
        }
        Aabb2 { min, max }
    }

    pub(crate) fn validate_pose(&self, tf: Transform2) -> Result<(), PhysicsError2d> {
        let bounds = self.compute_aabb(tf);
        let extents = bounds.max - bounds.min;
        for part in &self.parts {
            match part {
                Shape2d::Segment(seg) if !segment_endpoints_survive(seg, tf) => {
                    return Err(PhysicsError2d::InvalidCollider);
                }
                Shape2d::ChainSegment(c)
                    if !segment_endpoints_survive(&Segment2d { a: c.a, b: c.b }, tf) =>
                {
                    return Err(PhysicsError2d::InvalidCollider);
                }
                _ => {}
            }
        }
        let line = self
            .parts
            .iter()
            .all(|part| matches!(part, Shape2d::Segment(_) | Shape2d::ChainSegment(_)));
        let center = (bounds.min + bounds.max) * 0.5;
        if bounds.min.is_finite()
            && bounds.max.is_finite()
            && center.is_finite()
            && nara_physics::has_finite_squared_length([extents.x, extents.y])
            && (extents.x.min(extents.y) > 0.0 || (line && extents.x.max(extents.y) > 0.0))
        {
            Ok(())
        } else {
            Err(PhysicsError2d::InvalidCollider)
        }
    }

    pub(crate) fn unit_mass_properties(&self) -> (f32, Vec2, f32) {
        let mut total_mass = 0.0f64;
        let mut weighted_com = Vec2::ZERO.as_dvec2();
        let mut total_inertia = 0.0f64;
        for part in &self.parts {
            if matches!(part, Shape2d::Segment(_) | Shape2d::ChainSegment(_)) {
                continue;
            }
            let mp = part.mass_properties(1.0);
            let m = f64::from(mp.mass);
            if m > 0.0 {
                let c = from_bx_vec2(mp.center).as_dvec2();
                total_mass += m;
                weighted_com += c * m;
                total_inertia += f64::from(mp.inertia) + m * c.length_squared();
            }
        }
        if total_mass <= 0.0 {
            return (0.0, Vec2::ZERO, 0.0);
        }
        let com = weighted_com / total_mass;
        let inertia = (total_inertia - total_mass * com.length_squared()).max(0.0);
        (total_mass as f32, com.as_vec2(), inertia as f32)
    }
}

/// Validated `baryx-2d` representation of a [`crate::CompoundCollider2d`].
#[derive(Clone, Debug)]
pub(crate) struct BaryxCompound2d {
    pub(crate) parts: Vec<(Transform2, Shape2d)>,
}

impl BaryxCompound2d {
    pub(crate) fn from_parts(parts: &[CompoundPart2d]) -> Result<Self, PhysicsError2d> {
        if parts.is_empty() || u32::try_from(parts.len()).is_err() {
            return Err(PhysicsError2d::InvalidCollider);
        }
        let mut expanded = Vec::with_capacity(parts.len());
        for part in parts {
            let tf = to_bx_tf2(part.pose)?;
            let shape = BaryxShape2d::from_collider(&part.shape)?;
            shape.validate_pose(tf)?;
            for sub in shape.parts {
                expanded.push((tf, sub));
            }
        }
        if u32::try_from(expanded.len()).is_err() {
            return Err(PhysicsError2d::InvalidCollider);
        }
        Ok(Self { parts: expanded })
    }

    pub(crate) fn validate_pose(&self, world: Transform2) -> Result<(), PhysicsError2d> {
        let mut min = BxVec2::new(f32::INFINITY, f32::INFINITY);
        let mut max = BxVec2::new(f32::NEG_INFINITY, f32::NEG_INFINITY);
        let mut all_lines = true;
        for (local, part) in &self.parts {
            let tf = compose_tf2(world, *local);
            let is_line = matches!(part, Shape2d::Segment(_) | Shape2d::ChainSegment(_));
            all_lines &= is_line;
            match part {
                Shape2d::Segment(seg) if !segment_endpoints_survive(seg, tf) => {
                    return Err(PhysicsError2d::InvalidCollider);
                }
                Shape2d::ChainSegment(c)
                    if !segment_endpoints_survive(&Segment2d { a: c.a, b: c.b }, tf) =>
                {
                    return Err(PhysicsError2d::InvalidCollider);
                }
                _ => {}
            }
            let b = part.compute_aabb(tf);
            let ext = b.max - b.min;
            let center = (b.min + b.max) * 0.5;
            if !b.min.is_finite()
                || !b.max.is_finite()
                || !center.is_finite()
                || !nara_physics::has_finite_squared_length([ext.x, ext.y])
                || (!is_line && ext.x.min(ext.y) <= 0.0)
                || (is_line && ext.x.max(ext.y) <= 0.0)
            {
                return Err(PhysicsError2d::InvalidCollider);
            }
            min = BxVec2::new(min.x.min(b.min.x), min.y.min(b.min.y));
            max = BxVec2::new(max.x.max(b.max.x), max.y.max(b.max.y));
        }
        let extents = max - min;
        let center = (min + max) * 0.5;
        if min.is_finite()
            && max.is_finite()
            && center.is_finite()
            && nara_physics::has_finite_squared_length([extents.x, extents.y])
            && (extents.x.min(extents.y) > 0.0 || (all_lines && extents.x.max(extents.y) > 0.0))
        {
            Ok(())
        } else {
            Err(PhysicsError2d::InvalidCollider)
        }
    }

    #[allow(dead_code)]
    pub(crate) fn compute_aabb(&self, world: Transform2) -> Aabb2 {
        let mut min = BxVec2::new(f32::INFINITY, f32::INFINITY);
        let mut max = BxVec2::new(f32::NEG_INFINITY, f32::NEG_INFINITY);
        for (local, part) in &self.parts {
            let tf = compose_tf2(world, *local);
            let b = part.compute_aabb(tf);
            min = BxVec2::new(min.x.min(b.min.x), min.y.min(b.min.y));
            max = BxVec2::new(max.x.max(b.max.x), max.y.max(b.max.y));
        }
        Aabb2 { min, max }
    }

    pub(crate) fn unit_mass_properties(&self) -> (f32, Vec2, f32) {
        let mut total_mass = 0.0f64;
        let mut weighted_com = Vec2::ZERO.as_dvec2();
        let mut total_inertia = 0.0f64;
        for (local, part) in &self.parts {
            if matches!(part, Shape2d::Segment(_) | Shape2d::ChainSegment(_)) {
                continue;
            }
            let mp = part.mass_properties(1.0);
            let m = f64::from(mp.mass);
            if m > 0.0 {
                let local_c = local.p + local.q.rotate(mp.center);
                let c = from_bx_vec2(local_c).as_dvec2();
                total_mass += m;
                weighted_com += c * m;
                total_inertia += f64::from(mp.inertia) + m * c.length_squared();
            }
        }
        if total_mass <= 0.0 {
            return (0.0, Vec2::ZERO, 0.0);
        }
        let com = weighted_com / total_mass;
        let inertia = (total_inertia - total_mass * com.length_squared()).max(0.0);
        (total_mass as f32, com.as_vec2(), inertia as f32)
    }
}

#[inline]
fn compose_tf2(parent: Transform2, local: Transform2) -> Transform2 {
    Transform2 {
        p: parent.p + parent.q.rotate(local.p),
        q: parent.q * local.q,
    }
}

/// Andrew's monotone chain 2D CCW convex hull in `f64`.
fn convex_hull_2d(points: &[Vec2]) -> Option<Vec<Vec2>> {
    let mut pts: Vec<[f64; 2]> = points
        .iter()
        .map(|p| [f64::from(p.x), f64::from(p.y)])
        .collect();
    pts.sort_unstable_by(|a, b| a[0].total_cmp(&b[0]).then_with(|| a[1].total_cmp(&b[1])));
    pts.dedup();
    if pts.len() < 3 {
        return None;
    }
    let cross = |o: [f64; 2], a: [f64; 2], b: [f64; 2]| {
        (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0])
    };
    let mut lower = Vec::with_capacity(pts.len());
    for &p in &pts {
        while lower.len() >= 2 && cross(lower[lower.len() - 2], lower[lower.len() - 1], p) <= 0.0 {
            lower.pop();
        }
        lower.push(p);
    }
    let mut upper = Vec::with_capacity(pts.len());
    for &p in pts.iter().rev() {
        while upper.len() >= 2 && cross(upper[upper.len() - 2], upper[upper.len() - 1], p) <= 0.0 {
            upper.pop();
        }
        upper.push(p);
    }
    lower.pop();
    upper.pop();
    lower.extend(upper);
    if lower.len() < 3 {
        return None;
    }
    let mut area2 = 0.0;
    for i in 1..lower.len() - 1 {
        area2 += cross(lower[0], lower[i], lower[i + 1]);
    }
    if !area2.is_finite() || area2.abs() <= 1.0e-9 {
        return None;
    }
    Some(
        lower
            .into_iter()
            .map(|[x, y]| Vec2::new(x as f32, y as f32))
            .collect(),
    )
}

#[derive(Clone, Copy)]
struct BaryxMountedShape {
    id: ShapeId,
    part_index: usize,
    zero_density: bool,
}

#[derive(Clone)]
struct BaryxBodyCollider {
    spec: ColliderSpec,
    shapes: Vec<BaryxMountedShape>,
    sensor: bool,
    groups: CollisionGroups2d,
    material: PhysicsMaterial,
    one_way: Option<OneWayCollider2d>,
    mass: Option<MassProperties2d>,
}

#[derive(Clone)]
struct BaryxBodyEntry {
    body_id: BodyId,
    motion: RigidBodyMode,
    parked: bool,
    sync_rolled_back: bool,
    explicit_body: bool,
    collider: Option<BaryxBodyCollider>,
    pose: PreviousPhysicsPose2d,
    accepted: Transform,
    written: Option<TransformWrite>,
    local_target: PhysicsPose2d,
    world_target: PhysicsPose2d,
    parent_axes: Option<Affine2>,
    order: BodyOrder,
    locked_axes: LockedAxes2d,
    ccd: bool,
    damping: (f32, f32),
    active_damping: (f32, f32),
    gravity_scale: f32,
    active_gravity_scale: f32,
    user_force: Vec2,
    user_torque: f32,
    last_velocity: Option<Velocity2d>,
    cached_mass: f32,
    cached_local_com: Vec2,
    cached_inertia: f32,
    mass_version: u64,
    kinematic_vel: (Vec2, f32),
}

#[derive(Clone, Copy)]
struct BaryxGroundHit2d {
    #[allow(dead_code)]
    entity: Entity,
    body_id: BodyId,
    #[allow(dead_code)]
    shape_id: ShapeId,
    toi: f32,
    normal: Vec2,
    point: Vec2,
    rise_to_top: f32,
    outward: Vec2,
}

enum BaryxSweepResult2d {
    Complete {
        translation: Vec2,
        solid_grounded: bool,
    },
    Landed {
        translation: Vec2,
        remaining: Vec2,
        seconds_left: f32,
        hit: BaryxGroundHit2d,
    },
}

impl BaryxSweepResult2d {
    fn translation(&self) -> Vec2 {
        match *self {
            Self::Complete { translation, .. } | Self::Landed { translation, .. } => translation,
        }
    }
}

#[derive(Clone, Default)]
struct BaryxCharPassage {
    explicit: bool,
    natural: BTreeSet<usize>,
}

#[derive(Clone)]
struct BaryxJointEntry {
    order: EntityOrderKey,
    spec: Joint2d,
    motor: Option<JointMotor2d>,
    joint_id: JointId,
    body_a: BodyId,
    body_b: BodyId,
    mass_ver_a: u64,
    mass_ver_b: u64,
}

#[derive(Clone)]
pub(crate) struct BaryxPendingPush {
    target_entity: Entity,
    local_point: Vec2,
    direction: Vec2,
    velocity: Vec2,
    push: CharacterPush,
}

#[derive(Clone, Default)]
struct BaryxAreaState {
    overlaps: AreaOverlaps,
    applied: BTreeMap<Entity, (f32, f32, f32, Vec2)>,
    errors: BTreeMap<Entity, PhysicsError2d>,
}

/// Verified in-memory checkpoint for [`BaryxWorld2d`].
pub(crate) struct BaryxCheckpoint2d {
    snapshot: World2dSnapshot,
    expected_digest: [u8; 32],
    posture_residuals: EntityHashMap<[f64; 2]>,
    pending_pushes: Vec<BaryxPendingPush>,
    identity: Arc<()>,
    configured: bool,
    custom_gravity: bool,
    pixels_per_meter: f32,
    gravity: Vec2,
    areas: BaryxAreaState,
    bodies: EntityHashMap<BaryxBodyEntry>,
    retired_order: EntityHashMap<BodyOrder>,
    shape_entities: HashMap<ShapeId, Entity>,
    body_entities: HashMap<BodyId, Entity>,
    zero_mask_entities: EntityHashSet,
    active_contacts: nara_physics::ContactLifecycle<Vec2>,
    active_shape_pairs: BTreeMap<(Entity, Entity, bool), BTreeSet<ShapePairKey2d>>,
    pending_rebase_contacts: Vec<(ContactPair<Vec2>, bool)>,
    visual_bodies: Vec<Entity>,
    moving_bodies: Vec<Entity>,
    committed_tick: u64,
    errors: EntityHashMap<PhysicsError2d>,
    joints: EntityHashMap<BaryxJointEntry>,
    joint_errors: EntityHashMap<PhysicsError2d>,
    one_way_passages: BTreeMap<Entity, BTreeMap<Entity, BaryxCharPassage>>,
    one_way_exits: BTreeSet<(Entity, Entity)>,
    solver_passages: BTreeSet<(Entity, Entity)>,
}

fn canonical_contact_feature(id: u16, swap: bool) -> u16 {
    // Match baryx-geom2d Manifold2d::flip, including constant features.
    if swap { id ^ 0x8000 } else { id }
}

type CanonicalContactPoint2d = ([f32; 2], [f32; 2], [f32; 3], u16);
fn encode_contact_points(pts: &mut [CanonicalContactPoint2d], out: &mut FixedBytes<'_>) {
    pts.sort_unstable_by(|x, y| {
        x.0[0]
            .to_bits()
            .cmp(&y.0[0].to_bits())
            .then_with(|| x.0[1].to_bits().cmp(&y.0[1].to_bits()))
            .then_with(|| x.1[0].to_bits().cmp(&y.1[0].to_bits()))
            .then_with(|| x.1[1].to_bits().cmp(&y.1[1].to_bits()))
            .then_with(|| x.3.cmp(&y.3))
    });
    out.len_prefix(pts.len());
    for &(la, lb, scalars, feature_id) in pts.iter() {
        out.floats(la);
        out.floats(lb);
        out.floats(scalars);
        out.u64(u64::from(feature_id));
    }
}

// Invalid ECS input retires the body. A rejected native edit preserves the committed body.
enum BodySyncError {
    Invalid(PhysicsError2d),
    RolledBack(PhysicsError2d),
}
impl From<PhysicsError2d> for BodySyncError {
    fn from(error: PhysicsError2d) -> Self {
        Self::Invalid(error)
    }
}

fn edit_body<T>(
    world: &mut World2d,
    scratch: &mut baryx_2d::CoreCheckpoint2d,
    transactional: bool,
    edit: impl FnOnce(&mut World2d) -> Result<T, PhysicsError2d>,
) -> Result<T, BodySyncError> {
    if !transactional {
        return edit(world).map_err(BodySyncError::Invalid);
    }
    let mut reason = PhysicsError2d::InvalidCollider;
    world
        .try_core_transaction(scratch, |world| {
            edit(world).map_err(|err| {
                reason = err;
                baryx_2d::PhysicsError::InvalidHandle
            })
        })
        .map_err(|_| BodySyncError::RolledBack(reason))
}

/// Complete `baryx-2d` simulation world owned by [`crate::PhysicsWorld2d`].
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
                .get_or_insert(PhysicsError2d::NetworkNative(error));
        }
        #[cfg(not(feature = "reelback"))]
        let _ = result;
    }};
}
#[cfg(feature = "reelback")]
pub mod network;
#[allow(clippy::large_enum_variant)]
pub(crate) enum BaryxStorage {
    Standalone(World2d),
    #[cfg(feature = "reelback")]
    Networked(Box<network::NaraBaryxHost2d>),
}
impl BaryxStorage {
    pub(crate) fn world(&self) -> &World2d {
        match self {
            Self::Standalone(w) => w,
            #[cfg(feature = "reelback")]
            Self::Networked(h) => h.world(),
        }
    }
    fn world_mut(&mut self) -> &mut World2d {
        match self {
            Self::Standalone(w) => w,
            #[cfg(feature = "reelback")]
            Self::Networked(h) => h.world_mut(),
        }
    }
}

pub(crate) struct BaryxWorld2d {
    pub(crate) storage: BaryxStorage,
    #[cfg(feature = "reelback")]
    network: network::Bindings,
    #[cfg(feature = "reelback")]
    failure: Option<PhysicsError2d>,
    edit_scratch: baryx_2d::CoreCheckpoint2d,
    #[cfg(test)]
    fail_attach_at: Option<usize>,
    posture_residuals: EntityHashMap<[f64; 2]>,
    pending_pushes: Vec<BaryxPendingPush>,
    identity: Arc<()>,
    synchronized: bool,
    configured: bool,
    custom_gravity: bool,
    pixels_per_meter: f32,
    gravity: Vec2,
    areas: BaryxAreaState,
    bodies: EntityHashMap<BaryxBodyEntry>,
    retired_order: EntityHashMap<BodyOrder>,
    shape_entities: HashMap<ShapeId, Entity>,
    body_entities: HashMap<BodyId, Entity>,
    zero_mask_entities: EntityHashSet,
    active_contacts: nara_physics::ContactLifecycle<Vec2>,
    active_shape_pairs: BTreeMap<(Entity, Entity, bool), BTreeSet<ShapePairKey2d>>,
    pending_rebase_contacts: Vec<(ContactPair<Vec2>, bool)>,
    visual_bodies: Vec<Entity>,
    moving_bodies: Vec<Entity>,
    committed_tick: u64,
    errors: EntityHashMap<PhysicsError2d>,
    joints: EntityHashMap<BaryxJointEntry>,
    joint_errors: EntityHashMap<PhysicsError2d>,
    one_way_passages: BTreeMap<Entity, BTreeMap<Entity, BaryxCharPassage>>,
    one_way_exits: BTreeSet<(Entity, Entity)>,
    solver_passages: BTreeSet<(Entity, Entity)>,
}

impl BaryxJointEntry {
    fn encode_spec(&self, out: &mut FixedBytes<'_>) {
        out.entity(self.spec.first);
        out.entity(self.spec.second);
        out.floats(self.spec.first_frame.translation.to_array());
        out.f32(self.spec.first_frame.rotation);
        out.floats(self.spec.second_frame.translation.to_array());
        out.f32(self.spec.second_frame.rotation);
        out.flag(self.spec.contacts_enabled);
        match self.spec.kind {
            JointKind2d::Fixed => out.tag(0),
            JointKind2d::Revolute { limits } => {
                out.tag(1);
                out.option(limits, |out, lim| out.floats(lim));
            }
            JointKind2d::Prismatic { limits } => {
                out.tag(2);
                out.option(limits, |out, lim| out.floats(lim));
            }
            JointKind2d::Spring {
                rest_length,
                stiffness,
                damping,
            } => {
                out.tag(3);
                out.floats([rest_length, stiffness, damping]);
            }
        }
        out.option(self.motor, |out, motor| motor.encode_motor(out));
    }
}
impl BaryxWorld2d {
    pub(crate) fn new() -> Self {
        let mut world = World2d::new();
        let gravity = Vec2::new(0.0, -GRAVITY_METERS_PER_SECOND_SQUARED);
        let _ = world.set_gravity(to_bx_vec2(gravity));
        world
            .sync_queries()
            .expect("empty world has a valid query epoch");
        Self {
            storage: BaryxStorage::Standalone(world),
            #[cfg(feature = "reelback")]
            network: Default::default(),
            #[cfg(feature = "reelback")]
            failure: None,
            edit_scratch: Default::default(),
            #[cfg(test)]
            fail_attach_at: None,
            posture_residuals: EntityHashMap::default(),
            pending_pushes: Vec::new(),
            identity: Arc::new(()),
            synchronized: false,
            configured: false,
            custom_gravity: false,
            pixels_per_meter: 1.0,
            gravity,
            areas: BaryxAreaState::default(),
            bodies: EntityHashMap::default(),
            retired_order: EntityHashMap::default(),
            shape_entities: HashMap::new(),
            body_entities: HashMap::new(),
            zero_mask_entities: EntityHashSet::default(),
            active_contacts: nara_physics::ContactLifecycle::default(),
            active_shape_pairs: BTreeMap::new(),
            pending_rebase_contacts: Vec::new(),
            visual_bodies: Vec::new(),
            moving_bodies: Vec::new(),
            committed_tick: 0,
            errors: EntityHashMap::default(),
            joints: EntityHashMap::default(),
            joint_errors: EntityHashMap::default(),
            one_way_passages: BTreeMap::new(),
            one_way_exits: BTreeSet::new(),
            solver_passages: BTreeSet::new(),
        }
    }

    #[inline]
    fn inv_ppm(&self) -> f32 {
        1.0 / self.pixels_per_meter
    }

    #[inline]
    fn to_world_vec(&self, v: Vec2) -> BxVec2 {
        to_bx_vec2(v * self.inv_ppm())
    }

    #[inline]
    #[allow(clippy::wrong_self_convention)]
    fn from_world_vec(&self, v: BxVec2) -> Vec2 {
        from_bx_vec2(v) * self.pixels_per_meter
    }

    #[inline]
    fn to_world_tf(&self, pose: PhysicsPose2d) -> Result<Transform2, PhysicsError2d> {
        if !pose.translation.is_finite() || !pose.rotation.is_finite() {
            return Err(PhysicsError2d::InvalidPose);
        }
        Ok(Transform2 {
            p: self.to_world_vec(pose.translation),
            q: to_bx_rot2(pose.rotation),
        })
    }

    #[inline]
    #[allow(clippy::wrong_self_convention)]
    fn from_world_tf(&self, tf: Transform2) -> PhysicsPose2d {
        PhysicsPose2d::new(self.from_world_vec(tf.p), from_bx_rot2(tf.q))
    }

    #[inline]
    fn to_world_baryx_shape(&self, shape: &BaryxShape2d) -> BaryxShape2d {
        let factor = self.inv_ppm();
        if factor == 1.0 {
            shape.clone()
        } else {
            BaryxShape2d {
                parts: shape
                    .parts
                    .iter()
                    .map(|p| scale_shape_2d(p, factor))
                    .collect(),
                #[cfg(not(feature = "rapier"))]
                hull_points: shape.hull_points.clone(),
            }
        }
    }

    pub(crate) fn pixels_per_meter(&self) -> f32 {
        self.pixels_per_meter
    }

    pub(crate) fn gravity(&self) -> Vec2 {
        self.gravity
    }

    pub(crate) fn set_gravity(&mut self, gravity: Vec2) -> Result<(), PhysicsError2d> {
        if !gravity.is_finite() {
            return Err(PhysicsError2d::InvalidGravity);
        }
        self.custom_gravity = true;
        if self.gravity != gravity {
            self.gravity = gravity;
            self.storage
                .world_mut()
                .set_gravity(to_bx_vec2(gravity * self.pixels_per_meter.recip()))
                .map_err(|_| PhysicsError2d::InvalidGravity)?;
            let ids: Vec<BodyId> = self
                .bodies
                .values()
                .filter(|entry| !entry.parked)
                .map(|entry| entry.body_id)
                .collect();
            for id in ids {
                checked_native!(self, self.storage.world_mut().wake_body(id));
            }
        }
        Ok(())
    }

    #[cfg(feature = "reelback")]
    pub(crate) fn configure_before_rebase(&mut self, config: Physics2dConfig) {
        if !self.configured && self.storage.host().is_some() {
            self.configure(config, &mut WorldConfigWatch::default());
        }
    }

    pub(crate) fn configure(&mut self, config: Physics2dConfig, watch: &mut WorldConfigWatch) {
        let same_world = std::ptr::eq(watch.world.as_ptr(), Arc::as_ptr(&self.identity));
        if self.configured {
            watch.active = Some(
                Physics2dConfig::with_pixels_per_meter(self.pixels_per_meter).unwrap_or_default(),
            );
        } else if same_world {
            watch.active = None;
        }
        let running = watch.active.is_some();
        let active = *watch.active.get_or_insert(config);
        if active != config && !watch.warned_scale {
            watch.warned_scale = true;
            warn_config(
                "physics2d.scale-changed",
                "Ignored a 2D physics scale change after simulation started",
            );
        }
        if !self.configured || !same_world {
            if running && !same_world && !watch.warned_replacement {
                watch.warned_replacement = true;
                warn_config(
                    "physics2d.world-replaced",
                    "The 2D physics world was replaced after simulation started; live solver state was lost",
                );
            }
            watch.world = Arc::downgrade(&self.identity);
            self.configured = true;
            let ppm = active.pixels_per_meter();
            let scale_changed = self.pixels_per_meter != ppm;
            self.pixels_per_meter = ppm;
            if !self.custom_gravity {
                self.gravity = Vec2::NEG_Y * (GRAVITY_METERS_PER_SECOND_SQUARED * ppm);
            }
            let world_gravity = self.to_world_vec(self.gravity);
            #[cfg(feature = "reelback")]
            if self.storage.host().is_some() {
                // The Host owns this world even before the first registration.
                checked_native!(self, self.storage.world_mut().set_gravity(world_gravity));
                return;
            }
            if scale_changed && self.bodies.is_empty() {
                if let Ok(mut scaled) =
                    World2d::try_with_config(world_gravity, SolverConfig::default())
                {
                    scaled
                        .sync_queries()
                        .expect("empty world has a valid query epoch");
                    *self.storage.world_mut() = scaled;
                }
            } else {
                checked_native!(self, self.storage.world_mut().set_gravity(world_gravity));
            }
        }
    }

    pub(crate) fn body_error(&self, entity: Entity) -> Option<PhysicsError2d> {
        self.errors
            .get(&entity)
            .or_else(|| self.areas.errors.get(&entity))
            .copied()
    }

    pub(crate) fn joint_error(&self, owner: Entity) -> Option<PhysicsError2d> {
        self.joint_errors.get(&owner).copied()
    }

    pub(crate) fn contains_joint(&self, owner: Entity) -> bool {
        self.joints.contains_key(&owner)
    }

    pub(crate) fn body_order_key(&self, entity: Entity) -> BodyOrder {
        self.bodies
            .get(&entity)
            .map(|entry| entry.order)
            .or_else(|| self.retired_order.get(&entity).copied())
            .unwrap_or((EntityOrderKey::Runtime(entity), None))
    }

    pub(crate) fn body_pose(&self, entity: Entity) -> Option<PhysicsPose2d> {
        let entry = self.bodies.get(&entity)?;
        self.storage
            .world()
            .body_transform(entry.body_id)
            .map(|tf| self.from_world_tf(tf))
    }

    pub(crate) fn colliders(&self) -> Vec<ColliderGeometry2d<'_>> {
        self.bodies
            .iter()
            .filter_map(|(&entity, entry)| {
                if entry.parked {
                    return None;
                }
                let collider = entry.collider.as_ref()?;
                let ColliderSpec::Primitive(shape) = &collider.spec else {
                    return None;
                };
                let pose = self.from_world_tf(self.storage.world().body_transform(entry.body_id)?);
                Some(ColliderGeometry2d {
                    entity,
                    shape,
                    pose,
                    sensor: collider.sensor,
                })
            })
            .collect()
    }

    pub(crate) fn compound_colliders(&self) -> Vec<CompoundColliderGeometry2d<'_>> {
        self.bodies
            .iter()
            .filter_map(|(&entity, entry)| {
                if entry.parked {
                    return None;
                }
                let collider = entry.collider.as_ref()?;
                let ColliderSpec::Compound(spec) = &collider.spec else {
                    return None;
                };
                let pose = self.from_world_tf(self.storage.world().body_transform(entry.body_id)?);
                Some(CompoundColliderGeometry2d::new(
                    entity,
                    pose,
                    collider.sensor,
                    spec,
                ))
            })
            .collect()
    }

    pub(crate) fn committed_collider_spec(
        &self,
        entity: Entity,
    ) -> Option<(&ColliderSpec, Option<MassProperties2d>)> {
        self.bodies
            .get(&entity)?
            .collider
            .as_ref()
            .map(|c| (&c.spec, c.mass))
    }

    pub(crate) fn committed_joint(&self, entity: Entity) -> Option<Joint2d> {
        self.joints.get(&entity).map(|j| j.spec)
    }

    pub(crate) fn committed_bodies(&self) -> Vec<PhysicsBodySample<PhysicsPose2d, Velocity2d>> {
        let mut samples: Vec<_> = self
            .bodies
            .iter()
            .filter_map(|(&entity, entry)| {
                let pose = self.from_world_tf(self.storage.world().body_transform(entry.body_id)?);
                let velocity = if entry.motion == RigidBodyMode::KinematicPosition {
                    Velocity2d {
                        linear: entry.kinematic_vel.0 * self.pixels_per_meter,
                        angular: entry.kinematic_vel.1,
                    }
                } else {
                    let (lin, ang) = self.storage.world().body_velocity(entry.body_id)?;
                    Velocity2d {
                        linear: self.from_world_vec(lin),
                        angular: ang,
                    }
                };
                let sleeping = !self
                    .storage
                    .world()
                    .is_body_awake(entry.body_id)
                    .unwrap_or(false);
                Some(PhysicsBodySample {
                    entity,
                    pose,
                    velocity,
                    sleeping,
                })
            })
            .collect();
        samples.sort_unstable_by_key(|sample| self.body_order_key(sample.entity));
        samples
    }

    pub(crate) fn committed_contacts(&self) -> Vec<ContactPair<Vec2>> {
        let mut contacts: Vec<_> = self.active_contacts.values().copied().collect();
        contacts.sort_unstable_by_key(|pair| {
            (
                self.body_order_key(pair.a),
                self.body_order_key(pair.b),
                pair.is_sensor,
            )
        });
        contacts
    }

    fn is_sensor_entity(&self, entity: Entity) -> bool {
        self.bodies
            .get(&entity)
            .and_then(|entry| entry.collider.as_ref())
            .is_some_and(|col| col.sensor)
    }

    pub(crate) fn contact_manifolds(
        &self,
        first: Entity,
        second: Entity,
    ) -> Vec<ContactManifold<Vec2>> {
        if self.is_sensor_entity(first) || self.is_sensor_entity(second) {
            return Vec::new();
        }
        let (a, b) = if self.body_order_key(first) <= self.body_order_key(second) {
            (first, second)
        } else {
            (second, first)
        };
        let mut result = Vec::new();
        let mut collect = |shape_a, shape_b, m: &baryx_2d::geom::Manifold2d| {
            let (Some(&ent_a), Some(&ent_b)) = (
                self.shape_entities.get(&shape_a),
                self.shape_entities.get(&shape_b),
            ) else {
                return;
            };
            if self.is_sensor_entity(ent_a) || self.is_sensor_entity(ent_b) {
                return;
            }
            let forward = ent_a == a && ent_b == b;
            let reverse = ent_a == b && ent_b == a;
            if !forward && !reverse {
                return;
            }
            let (Some(entry_a), Some(entry_b)) = (self.bodies.get(&ent_a), self.bodies.get(&ent_b))
            else {
                return;
            };
            let (Some(tf_a), Some(tf_b)) = (
                self.storage.world().body_transform(entry_a.body_id),
                self.storage.world().body_transform(entry_b.body_id),
            ) else {
                return;
            };
            let raw_normal = from_bx_vec2(m.normal);
            let ppm = self.pixels_per_meter;
            // `baryx-2d` already lifts `local_anchor_a/b` into body-local (= collider-local) space.
            let points = m
                .points()
                .iter()
                .map(|p| {
                    let world_a = from_bx_vec2(tf_a.p + tf_a.q.rotate(p.local_anchor_a)) * ppm;
                    let world_b = from_bx_vec2(tf_b.p + tf_b.q.rotate(p.local_anchor_b)) * ppm;
                    let distance = (world_b - world_a).dot(raw_normal);
                    let mut cp = ContactPoint {
                        local_a: from_bx_vec2(p.local_anchor_a) * ppm,
                        local_b: from_bx_vec2(p.local_anchor_b) * ppm,
                        world_a,
                        world_b,
                        distance,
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
                normal: if reverse { -raw_normal } else { raw_normal },
                points,
            });
        };
        if self.kinematic_solid_pair(a, b) {
            if let Some(active) = self.active_shape_pairs.get(&(a, b, false)) {
                self.visit_pair_geometry(
                    a,
                    b,
                    self.storage.world().config().linear_slop,
                    |sa, sb, manifold| {
                        if active.contains(&canonical_shape_pair_2d(sa, sb)) {
                            collect(sa, sb, manifold);
                        }
                    },
                );
            }
        } else {
            self.storage.world().visit_contact_manifolds(collect);
        }
        result
    }

    pub(crate) fn contacts_with_into(&self, entity: Entity, contacts: &mut Vec<ContactPair<Vec2>>) {
        contacts.clear();
        for pair in self.active_contacts.values() {
            if pair.a == entity || pair.b == entity {
                contacts.push(*pair);
            }
        }
        contacts.sort_unstable_by_key(|pair| {
            (
                self.body_order_key(pair.a),
                self.body_order_key(pair.b),
                pair.is_sensor,
            )
        });
    }

    pub(crate) fn try_capture_checkpoint(&self) -> Result<BaryxCheckpoint2d, PhysicsError2d> {
        #[cfg(feature = "reelback")]
        if self.storage.host().is_some() {
            return Err(PhysicsError2d::CheckpointFailed);
        }
        let mut snapshot = World2dSnapshot::default();
        self.storage
            .world()
            .capture_snapshot_read_only(&mut snapshot)
            .map_err(|_| PhysicsError2d::CheckpointFailed)?;
        let expected_digest = self
            .storage
            .world()
            .state_digest(DigestMode::ExactInternal)
            .map_err(|_| PhysicsError2d::CheckpointFailed)?;
        Ok(BaryxCheckpoint2d {
            snapshot,
            expected_digest,
            posture_residuals: self.posture_residuals.clone(),
            pending_pushes: self.pending_pushes.clone(),
            identity: self.identity.clone(),
            configured: self.configured,
            custom_gravity: self.custom_gravity,
            pixels_per_meter: self.pixels_per_meter,
            gravity: self.gravity,
            areas: self.areas.clone(),
            bodies: self.bodies.clone(),
            retired_order: self.retired_order.clone(),
            shape_entities: self.shape_entities.clone(),
            body_entities: self.body_entities.clone(),
            zero_mask_entities: self.zero_mask_entities.clone(),
            active_contacts: self.active_contacts.clone(),
            active_shape_pairs: self.active_shape_pairs.clone(),
            pending_rebase_contacts: self.pending_rebase_contacts.clone(),
            visual_bodies: self.visual_bodies.clone(),
            moving_bodies: self.moving_bodies.clone(),
            committed_tick: self.committed_tick,
            errors: self.errors.clone(),
            joints: self.joints.clone(),
            joint_errors: self.joint_errors.clone(),
            one_way_passages: self.one_way_passages.clone(),
            one_way_exits: self.one_way_exits.clone(),
            solver_passages: self.solver_passages.clone(),
        })
    }

    pub(crate) fn try_restore_checkpoint(
        &mut self,
        cp: &BaryxCheckpoint2d,
    ) -> Result<(), PhysicsError2d> {
        #[cfg(feature = "reelback")]
        if self.storage.host().is_some() {
            return Err(PhysicsError2d::CheckpointFailed);
        }
        if !positive_finite(cp.pixels_per_meter) || !cp.gravity.is_finite() {
            return Err(PhysicsError2d::CheckpointFailed);
        }
        let world_gravity = to_bx_vec2(cp.gravity * (1.0 / cp.pixels_per_meter));
        let mut staged = World2d::try_with_config(world_gravity, SolverConfig::default())
            .map_err(|_| PhysicsError2d::CheckpointFailed)?;
        staged
            .restore_snapshot(&cp.snapshot)
            .map_err(|_| PhysicsError2d::CheckpointFailed)?;
        staged
            .sync_queries()
            .map_err(|_| PhysicsError2d::CheckpointFailed)?;
        let restored_digest = staged
            .state_digest(DigestMode::ExactInternal)
            .map_err(|_| PhysicsError2d::CheckpointFailed)?;
        if restored_digest != cp.expected_digest {
            return Err(PhysicsError2d::CheckpointFailed);
        }
        for entry in cp.bodies.values() {
            if staged.body_transform(entry.body_id).is_none() {
                return Err(PhysicsError2d::CheckpointFailed);
            }
        }
        for &sid in cp.shape_entities.keys() {
            if staged.shape(sid).is_none() {
                return Err(PhysicsError2d::CheckpointFailed);
            }
        }
        for entry in cp.joints.values() {
            if staged.joint_desc(entry.joint_id).is_none() {
                return Err(PhysicsError2d::CheckpointFailed);
            }
        }

        // All verification checks passed: commit atomically.
        *self.storage.world_mut() = staged;
        self.posture_residuals = cp.posture_residuals.clone();
        self.pending_pushes = cp.pending_pushes.clone();
        self.identity = cp.identity.clone();
        self.synchronized = false;
        self.configured = cp.configured;
        self.custom_gravity = cp.custom_gravity;
        self.pixels_per_meter = cp.pixels_per_meter;
        self.gravity = cp.gravity;
        self.areas = cp.areas.clone();
        self.bodies = cp.bodies.clone();
        self.retired_order = cp.retired_order.clone();
        self.shape_entities = cp.shape_entities.clone();
        self.body_entities = cp.body_entities.clone();
        self.zero_mask_entities = cp.zero_mask_entities.clone();
        self.active_contacts = cp.active_contacts.clone();
        self.active_shape_pairs = cp.active_shape_pairs.clone();
        self.pending_rebase_contacts = cp.pending_rebase_contacts.clone();
        self.visual_bodies = cp.visual_bodies.clone();
        self.moving_bodies = cp.moving_bodies.clone();
        self.committed_tick = cp.committed_tick;
        self.errors = cp.errors.clone();
        self.joints = cp.joints.clone();
        self.joint_errors = cp.joint_errors.clone();
        self.one_way_passages = cp.one_way_passages.clone();
        self.one_way_exits = cp.one_way_exits.clone();
        self.solver_passages = cp.solver_passages.clone();
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn corrupt_checkpoint_for_test(cp: &mut BaryxCheckpoint2d) {
        cp.expected_digest[0] ^= 0xFF;
    }

    pub(crate) fn state_digest(&self) -> Result<[u8; 32], PhysicsError2d> {
        self.storage
            .world()
            .state_digest(DigestMode::ExactInternal)
            .map_err(|_| PhysicsError2d::InvalidPose)
    }

    pub(crate) fn encode_binary_state(&self) -> Result<Vec<u8>, PhysicsError2d> {
        let mut out = Vec::new();
        self.storage
            .world()
            .encode_binary_state(&mut out)
            .map_err(|_| PhysicsError2d::InvalidPose)?;
        Ok(out)
    }

    fn shape_part_index(&self, sid: ShapeId) -> u32 {
        self.shape_entities
            .get(&sid)
            .and_then(|e| self.bodies.get(e))
            .and_then(|entry| entry.collider.as_ref())
            .and_then(|col| col.shapes.iter().find(|s| s.id == sid))
            .map_or(0, |s| s.part_index as u32)
    }

    pub(crate) fn encode_solver_state(&self, entities: &[Entity], out: &mut FixedBytes<'_>) {
        let raw = match self.encode_binary_state() {
            Ok(bytes) => bytes,
            Err(err) => {
                out.fail(nara_app::FixedDigestError::Encoding(Box::new(err)));
                return;
            }
        };
        self.encode_native_state(entities, out, &raw);
    }

    fn encode_native_state(&self, entities: &[Entity], out: &mut FixedBytes<'_>, raw: &[u8]) {
        let internals = match solver_cache::parse(raw) {
            Ok(caches) => caches,
            Err(err) => {
                out.fail(nara_app::FixedDigestError::Encoding(Box::new(err)));
                return;
            }
        };
        self.encode_components(entities, out, Some(internals));
    }
    fn encode_components(
        &self,
        entities: &[Entity],
        out: &mut FixedBytes<'_>,
        caches: Option<solver_cache::Caches>,
    ) {
        let include_native = caches.is_some();
        let internals = caches.unwrap_or_default();

        let encode_pose = |out: &mut FixedBytes<'_>, p: PhysicsPose2d| {
            out.floats(p.translation.to_array());
            out.f32(p.rotation);
        };
        let ppm = self.pixels_per_meter;

        out.tag(0xB3);
        out.f32(internals.prev_h);
        out.f32(ppm);
        out.floats(self.gravity.to_array());
        out.flag(self.configured);
        out.flag(self.custom_gravity);

        let canon_f32 = |v: f32| {
            if v == 0.0 {
                0.0_f32.to_bits()
            } else {
                v.to_bits()
            }
        };
        let canon_vec2 = |v: Vec2| [canon_f32(v.x), canon_f32(v.y)];

        // Pending character pushes (filtered to tracked entities, sorted canonically with full tie-break).
        let mut pushes: Vec<_> = self
            .pending_pushes
            .iter()
            .filter_map(|p| {
                let ord = out.order(p.target_entity);
                (ord != u64::MAX).then_some((
                    (
                        ord,
                        canon_vec2(p.local_point),
                        canon_vec2(p.direction),
                        canon_vec2(p.velocity),
                        p.push.push_dynamic_bodies,
                        canon_f32(p.push.character_mass),
                        p.push.max_push_mass.map(canon_f32),
                        canon_f32(p.push.push_impulse_scale),
                    ),
                    ord,
                    p,
                ))
            })
            .collect();
        pushes.sort_unstable_by_key(|(key, ..)| *key);
        out.len_prefix(pushes.len());
        for (_, ord, pending) in pushes {
            out.u64(ord);
            out.floats(pending.local_point.to_array());
            out.floats(pending.direction.to_array());
            out.floats(pending.velocity.to_array());
            pending.push.encode_settings(out);
        }

        // Pending rebase contacts (filtered to tracked entities, canonically sorted while preserving
        // per-(a, b, is_sensor) enter/exit sequence).
        let mut rebase_contacts: Vec<_> = self
            .pending_rebase_contacts
            .iter()
            .filter(|(pair, _)| out.order(pair.a) != u64::MAX && out.order(pair.b) != u64::MAX)
            .collect();
        rebase_contacts
            .sort_by_key(|(pair, _)| (out.order(pair.a), out.order(pair.b), pair.is_sensor));
        out.len_prefix(rebase_contacts.len());
        for (pair, started) in rebase_contacts {
            out.entity(pair.a);
            out.entity(pair.b);
            out.flag(*started);
            out.flag(pair.is_sensor);
            out.floats(pair.point.to_array());
            out.floats(pair.normal.to_array());
            out.f32(pair.penetration);
        }

        // Active entity-level contacts (canonical entity order).
        let mut active_contacts: Vec<_> = self
            .active_contacts
            .values()
            .filter_map(|pair| {
                let oa = out.order(pair.a);
                let ob = out.order(pair.b);
                if oa == u64::MAX || ob == u64::MAX {
                    return None;
                }
                let (lo, hi, sign) = if oa <= ob {
                    (oa, ob, 1.0_f32)
                } else {
                    (ob, oa, -1.0_f32)
                };
                Some(((lo, hi, pair.is_sensor), *pair, sign))
            })
            .collect();
        active_contacts.sort_unstable_by_key(|(key, ..)| *key);
        out.len_prefix(active_contacts.len());
        for ((lo, hi, is_sensor), pair, sign) in active_contacts {
            out.u64(lo);
            out.u64(hi);
            out.flag(is_sensor);
            out.floats(pair.point.to_array());
            out.floats((pair.normal * sign).to_array());
            out.f32(pair.penetration);
        }

        // Active shape-pair refcount state mapped to canonical (entity_order, part_index) pairs.
        let mut shape_key_map: HashMap<ShapeKey2d, (u64, u32)> = HashMap::new();
        for (&sid, &ent) in &self.shape_entities {
            let ord = out.order(ent);
            if ord != u64::MAX {
                shape_key_map.insert(shape_key_2d(sid), (ord, self.shape_part_index(sid)));
            }
        }
        let mut active_shape_pairs: Vec<(u64, u32, u64, u32, bool)> = Vec::new();
        for (&(_, _, is_sensor), pairs) in &self.active_shape_pairs {
            for &(sa, sb) in pairs {
                let (Some(&ka), Some(&kb)) = (shape_key_map.get(&sa), shape_key_map.get(&sb))
                else {
                    continue;
                };
                let (lo, hi) = if ka <= kb { (ka, kb) } else { (kb, ka) };
                active_shape_pairs.push((lo.0, lo.1, hi.0, hi.1, is_sensor));
            }
        }
        active_shape_pairs.sort_unstable();
        out.len_prefix(active_shape_pairs.len());
        for (ea, pa, eb, pb, is_sensor) in active_shape_pairs {
            out.u64(ea);
            out.u64(u64::from(pa));
            out.u64(eb);
            out.u64(u64::from(pb));
            out.flag(is_sensor);
        }

        // Native solver contact latches (explicit & natural one-way states), mapped canonically.
        let mut latches: Vec<(u64, u32, u64, u32, u64)> = Vec::new();
        for &(sa, sb, value) in &internals.latches {
            let (Some(&ka), Some(&kb)) = (shape_key_map.get(&sa), shape_key_map.get(&sb)) else {
                continue;
            };
            let (lo, hi) = if ka <= kb { (ka, kb) } else { (kb, ka) };
            latches.push((lo.0, lo.1, hi.0, hi.1, value));
        }
        latches.sort_unstable();
        out.len_prefix(latches.len());
        for (ea, pa, eb, pb, value) in latches {
            out.u64(ea);
            out.u64(u64::from(pa));
            out.u64(eb);
            out.u64(u64::from(pb));
            out.u64(value);
        }

        // Wrapper-side one-way passages (solver & character explicit + natural part indices).
        let mut solver_passages: Vec<(u64, u64)> = self
            .solver_passages
            .iter()
            .filter_map(|&(owner, plat)| {
                let oo = out.order(owner);
                let op = out.order(plat);
                (oo != u64::MAX && op != u64::MAX).then_some((oo, op))
            })
            .collect();
        solver_passages.sort_unstable();
        out.len_prefix(solver_passages.len());
        for (oo, op) in solver_passages {
            out.u64(oo);
            out.u64(op);
        }

        let mut one_way_exits: Vec<(u64, u64)> = self
            .one_way_exits
            .iter()
            .filter_map(|&(owner, plat)| {
                let oo = out.order(owner);
                let op = out.order(plat);
                (oo != u64::MAX && op != u64::MAX).then_some((oo, op))
            })
            .collect();
        one_way_exits.sort_unstable();
        out.len_prefix(one_way_exits.len());
        for (oo, op) in one_way_exits {
            out.u64(oo);
            out.u64(op);
        }

        let mut char_passages: Vec<(u64, u64, &BaryxCharPassage)> = Vec::new();
        for (&owner, platforms) in &self.one_way_passages {
            let oo = out.order(owner);
            if oo == u64::MAX {
                continue;
            }
            for (&plat, passage) in platforms {
                let op = out.order(plat);
                if op != u64::MAX {
                    char_passages.push((oo, op, passage));
                }
            }
        }
        char_passages.sort_unstable_by_key(|&(oo, op, _)| (oo, op));
        out.len_prefix(char_passages.len());
        for (oo, op, passage) in char_passages {
            out.u64(oo);
            out.u64(op);
            out.flag(passage.explicit);
            out.len_prefix(passage.natural.len());
            for &part_idx in &passage.natural {
                out.u64(part_idx as u64);
            }
        }

        // Physics area overlaps and applied overrides.
        let mut area_overlaps: Vec<(u64, u64)> = self
            .areas
            .overlaps
            .pairs()
            .filter_map(|(area, body)| {
                let oa = out.order(area);
                let ob = out.order(body);
                (oa != u64::MAX && ob != u64::MAX).then_some((oa, ob))
            })
            .collect();
        area_overlaps.sort_unstable();
        out.len_prefix(area_overlaps.len());
        for (oa, ob) in area_overlaps {
            out.u64(oa);
            out.u64(ob);
        }

        let mut area_applied: Vec<(u64, (f32, f32, f32, Vec2))> = self
            .areas
            .applied
            .iter()
            .filter_map(|(&ent, &eff)| {
                let oe = out.order(ent);
                (oe != u64::MAX).then_some((oe, eff))
            })
            .collect();
        area_applied.sort_unstable_by_key(|&(oe, _)| oe);
        out.len_prefix(area_applied.len());
        for (oe, (scale, lin, ang, force)) in area_applied {
            out.u64(oe);
            out.floats([scale, lin, ang, force.x, force.y]);
        }

        // Per-entity joints and bodies in canonical caller-provided `entities` order.
        for &entity in entities {
            out.option(self.joints.get(&entity), |out, joint| {
                joint.encode_spec(out);
                if !include_native {
                    return;
                }
                let Some(cache) = internals
                    .joints
                    .get(joint.joint_id.index as usize)
                    .filter(|c| c.alive)
                else {
                    out.fail(nara_app::FixedDigestError::Encoding(
                        "missing Baryx 2D joint".into(),
                    ));
                    return;
                };
                out.floats(cache.impulses);
                out.option(cache.spring, |out, (params, effort)| {
                    out.floats(params);
                    out.option(effort, |out, v| out.f32(v));
                });
                out.f32(cache.spring_impulse);
                out.f32(cache.last_h);
            });

            let body = self.bodies.get(&entity);
            #[cfg(feature = "reelback")]
            let body = body.or_else(|| self.network.parked.get(&entity));
            out.option(body, |out, entry| {
                out.tag(entry.motion as u8 | (u8::from(entry.parked) << 7));
                if entry.parked {
                    out.flag(entry.explicit_body);
                }
                out.flag(entry.locked_axes.lock_translation_x);
                out.flag(entry.locked_axes.lock_translation_y);
                out.flag(entry.locked_axes.lock_rotation);
                out.flag(entry.ccd);
                out.flag(
                    self.storage
                        .world()
                        .is_body_awake(entry.body_id)
                        .unwrap_or(false),
                );
                out.floats([
                    entry.gravity_scale,
                    entry.active_gravity_scale,
                    entry.damping.0,
                    entry.damping.1,
                    entry.active_damping.0,
                    entry.active_damping.1,
                    entry.cached_mass,
                    entry.cached_local_com.x,
                    entry.cached_local_com.y,
                    entry.cached_inertia,
                    entry.user_force.x,
                    entry.user_force.y,
                    entry.user_torque,
                    entry.kinematic_vel.0.x * ppm,
                    entry.kinematic_vel.0.y * ppm,
                    entry.kinematic_vel.1,
                ]);
                if include_native {
                    if let Some(body_internal) = internals.bodies.get(entry.body_id.index as usize)
                    {
                        out.f32(body_internal.sleep_time);
                        out.tag(body_internal.motion_flags);
                        out.floats(body_internal.sleep_drift);
                        out.flag(body_internal.unstepped_start_asleep);
                        let prev_pose = self.from_world_tf(body_internal.prev_transform);
                        encode_pose(out, prev_pose);
                    } else {
                        out.fail(nara_app::FixedDigestError::Encoding(
                            "missing Baryx 2D body".into(),
                        ));
                        return;
                    }
                }
                if let Some(tf) = self.storage.world().body_transform(entry.body_id) {
                    encode_pose(out, self.from_world_tf(tf));
                }
                if let Some((lin, ang)) = self.storage.world().body_velocity(entry.body_id) {
                    out.floats(self.from_world_vec(lin).to_array());
                    out.f32(ang);
                }
                encode_pose(out, entry.local_target);
                encode_pose(out, entry.world_target);
                out.option(entry.parent_axes, |out, axes| {
                    out.floats(axes.matrix2.x_axis.to_array());
                    out.floats(axes.matrix2.y_axis.to_array());
                    out.floats(axes.translation.to_array());
                });
                encode_pose(out, entry.pose.previous);
                encode_pose(out, entry.pose.current);
                out.option(entry.pose.character_target, |out, motor| {
                    encode_pose(out, motor.target);
                    for snapshot in [motor.before, motor.written] {
                        out.floats(snapshot.translation.to_array());
                        let rotation = snapshot.rotation;
                        if !rotation.is_finite() {
                            out.fail(nara_app::FixedDigestError::NonFinite);
                            return;
                        }
                        let [x, y, z, w] = rotation.to_array();
                        let flip = w < 0.0
                            || w == 0.0
                                && (x < 0.0 || x == 0.0 && (y < 0.0 || y == 0.0 && z < 0.0));
                        out.floats((if flip { -rotation } else { rotation }).to_array());
                        out.floats(snapshot.scale.to_array());
                    }
                });
                out.option(self.posture_residuals.get(&entity), |out, residual| {
                    for &axis in residual {
                        out.f64(axis);
                    }
                });
                out.flag(entry.pose.snap);
                out.u64(if entry.motion == RigidBodyMode::Static {
                    entry.pose.tick
                } else {
                    self.committed_tick
                });
                out.option(entry.collider.as_ref(), |out, col| {
                    out.flag(col.sensor);
                    out.floats([col.material.friction, col.material.restitution]);
                    out.u64(u64::from(col.groups.memberships.0));
                    out.u64(u64::from(col.groups.filters.0));
                    out.option(col.one_way, |out, ow| {
                        out.floats(ow.normal.to_array());
                        out.f32(ow.surface_tolerance);
                    });
                });
            });
        }

        if !include_native {
            return;
        }
        // Contact manifold warm-start impulses & witness anchors in canonical entity+part order.
        type CanonicalManifold2d = (
            (u64, u32, u64, u32),
            [f32; 2],
            f32,
            (bool, f32),
            Vec<CanonicalContactPoint2d>,
        );
        let mut manifolds: Vec<CanonicalManifold2d> = Vec::new();
        // The native visitor follows CNST order, including sleeping non-retired contacts.
        let mut steps = internals
            .active
            .into_iter()
            .map(|h| (false, h))
            .chain(internals.sleeping.into_iter().map(|h| (true, h)));
        self.storage.world().visit_contact_manifolds(|sa, sb, m| {
            let Some(step) = steps.next() else {
                out.fail(nara_app::FixedDigestError::Encoding(
                    "missing Baryx 2D contact".into(),
                ));
                return;
            };
            let (Some(&ea), Some(&eb)) =
                (self.shape_entities.get(&sa), self.shape_entities.get(&sb))
            else {
                return;
            };
            let oa = out.order(ea);
            let ob = out.order(eb);
            if oa == u64::MAX || ob == u64::MAX {
                return;
            }
            let pa = self.shape_part_index(sa);
            let pb = self.shape_part_index(sb);
            let swap = (oa, pa) > (ob, pb);
            let key = if swap {
                (ob, pb, oa, pa)
            } else {
                (oa, pa, ob, pb)
            };
            let normal = if swap {
                [-m.normal.x + 0.0, -m.normal.y + 0.0]
            } else {
                [m.normal.x + 0.0, m.normal.y + 0.0]
            };
            let rolling = if swap {
                -m.rolling_impulse + 0.0
            } else {
                m.rolling_impulse + 0.0
            };
            let pts: Vec<_> = m
                .points()
                .iter()
                .map(|p| {
                    let la = [p.local_anchor_a.x + 0.0, p.local_anchor_a.y + 0.0];
                    let lb = [p.local_anchor_b.x + 0.0, p.local_anchor_b.y + 0.0];
                    let (a_loc, b_loc) = if swap { (lb, la) } else { (la, lb) };
                    (
                        a_loc,
                        b_loc,
                        [
                            p.separation + 0.0,
                            p.normal_impulse + 0.0,
                            p.tangent_impulse + 0.0,
                        ],
                        canonical_contact_feature(p.feature_id.0, swap),
                    )
                })
                .collect();
            manifolds.push((key, normal, rolling, step, pts));
        });
        if steps.next().is_some() {
            out.fail(nara_app::FixedDigestError::Encoding(
                "extra Baryx 2D contact".into(),
            ));
            return;
        }
        manifolds.sort_unstable_by_key(|(key, ..)| *key);
        out.len_prefix(manifolds.len());
        for ((ea, pa, eb, pb), normal, rolling, (sleeping, h), mut pts) in manifolds {
            out.u64(ea);
            out.u64(u64::from(pa));
            out.u64(eb);
            out.u64(u64::from(pb));
            out.floats(normal);
            out.f32(rolling);
            out.flag(sleeping);
            out.f32(h);
            encode_contact_points(&mut pts, out);
        }
    }

    pub(crate) fn is_synchronized(&self) -> bool {
        self.synchronized
    }

    pub(crate) fn contains_body(&self, entity: Entity) -> bool {
        self.bodies.contains_key(&entity)
    }

    pub(crate) fn body_transform_changed(
        &self,
        entity: Entity,
        local: &Transform,
        tick: Tick,
    ) -> bool {
        let Some(entry) = self.bodies.get(&entity) else {
            return true;
        };
        !entry
            .written
            .is_some_and(|write| write.tick == tick && write.snapshot == *local)
            || !same_planar_pose(local, &entry.accepted)
    }

    pub(crate) fn body_entities(&self) -> Vec<Entity> {
        self.bodies.keys().copied().collect()
    }

    pub(crate) fn error_entities(&self) -> Vec<Entity> {
        self.errors.keys().copied().collect()
    }

    pub(crate) fn has_body(&self, entity: Entity) -> bool {
        self.bodies.contains_key(&entity)
    }

    pub(crate) fn motor_base(&self, entity: Entity, local: &Transform) -> PhysicsPose2d {
        if let Some(entry) = self.bodies.get(&entity)
            && same_rotation(local.rotation, entry.accepted.rotation)
        {
            PhysicsPose2d::new(local.xy(), entry.pose.current.rotation)
        } else {
            PhysicsPose2d::from_transform(local)
        }
    }

    pub(crate) fn record_character_target(
        &mut self,
        entity: Entity,
        before: Transform,
        target: PhysicsPose2d,
        written: Transform,
    ) {
        if let Some(entry) = self.bodies.get_mut(&entity) {
            entry.pose.character_target = Some(MotorTarget {
                before,
                target,
                written,
            });
        }
    }

    pub(crate) fn set_character_pose_immediate(
        &mut self,
        entity: Entity,
        pose: PhysicsPose2d,
    ) -> Result<(), PhysicsError2d> {
        if let Some(entry) = self.bodies.get(&entity) {
            let tf = self.to_world_tf(pose)?;
            checked_native!(
                self,
                self.storage
                    .world_mut()
                    .set_body_transform(entry.body_id, tf)
            );
            self.storage
                .world_mut()
                .sync_queries()
                .map_err(|_| PhysicsError2d::InvalidPose)?;
        }
        Ok(())
    }

    pub(crate) fn retain_posture_residuals(&mut self, mut keep: impl FnMut(Entity) -> bool) {
        self.posture_residuals.retain(|&entity, _| keep(entity));
    }

    pub(crate) fn posture_residual(&self, entity: Entity) -> [f64; 2] {
        self.posture_residuals
            .get(&entity)
            .copied()
            .unwrap_or_default()
    }

    pub(crate) fn set_posture_residual(&mut self, entity: Entity, residual: [f64; 2]) {
        self.posture_residuals.insert(entity, residual);
    }

    pub(crate) fn remove_posture_residual(&mut self, entity: Entity) {
        self.posture_residuals.remove(&entity);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn step_physics(
        &mut self,
        changes: impl Iterator<Item = (bool, Entity)>,
        bodies: &Query<BodyInput, BodyFilter>,
        disabled: &DisabledBodies,
        area_inputs: &Query<(Entity, &PhysicsArea2d)>,
        drop_throughs: &mut DropThroughs,
        joints: &JointInputs,
        messages: &mut PhysicsMessages2d<'_>,
        commands: &mut Commands,
        warnings: &mut RejectionWarnings,
        default_mode: PhysicsInterpolation,
        dt: f32,
        #[cfg(feature = "reelback")] tick: u64,
    ) {
        #[cfg(feature = "reelback")]
        let backup = match self.begin_step(tick, dt) {
            Ok(b) => b,
            Err(e) => {
                self.failure = Some(e);
                return;
            }
        };
        let mut consumed_inputs = Vec::new();
        let mut area_events = Vec::new();

        let advance = || {
            self.synchronized = true;
            self.errors.clear();
            for (present, entity) in changes {
                #[cfg(feature = "reelback")]
                if self.network.parked.contains_key(&entity) {
                    if !present || !self.network.ecs_parked.contains(&entity) {
                        continue;
                    }
                    if let Err(err) = self.reenter(entity) {
                        self.failure = Some(err);
                        return;
                    }
                }
                if !present {
                    let entry = &self.bodies[&entity];
                    let park = disabled
                        .get(entity)
                        .is_ok_and(|(policy, kind, shape, compound)| {
                            *policy == PhysicsDisablePolicy2d::Sleep
                                && (!entry.explicit_body || kind)
                                && entry.collider.as_ref().is_none_or(|collider| {
                                    match &collider.spec {
                                        ColliderSpec::Primitive(_) => shape,
                                        ColliderSpec::Compound(_) => compound,
                                    }
                                })
                        });
                    if !park {
                        self.retire_body(entity);
                    } else if !entry.parked {
                        self.park_body(entity);
                    }
                    continue;
                }
                let Ok(input) = bodies.get(entity) else {
                    continue;
                };
                if let Some(entry) = self.bodies.get_mut(&entity) {
                    entry.sync_rolled_back = false;
                }
                let teleport = input.teleport;
                match self.synchronize_body(input, default_mode) {
                    Ok(consumed) => {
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
                        if let Some(entry) = self.bodies.get_mut(&entity) {
                            entry.sync_rolled_back = true;
                        }
                        self.errors.insert(entity, error);
                    }
                }
            }

            // Apply character pushes before stepping.
            self.apply_character_pushes();

            // Synchronize joints.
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

            // Apply persistent user forces/torques each tick (Baryx clears them at end of step).
            let inv_ppm = self.inv_ppm();
            let inv_ppm2 = inv_ppm * inv_ppm;
            for entry in self.bodies.values() {
                if !entry.parked && entry.motion == RigidBodyMode::Dynamic {
                    if entry.user_force != Vec2::ZERO {
                        checked_native!(
                            self,
                            self.storage
                                .world_mut()
                                .apply_force(entry.body_id, to_bx_vec2(entry.user_force * inv_ppm))
                        );
                    }
                    if entry.user_torque != 0.0 {
                        checked_native!(
                            self,
                            self.storage
                                .world_mut()
                                .apply_torque(entry.body_id, entry.user_torque * inv_ppm2)
                        );
                    }
                }
            }

            // Ensure query BVH is synced before areas & drop-throughs.
            checked_native!(self, self.storage.world_mut().sync_queries().map(|_| ()));

            // Apply physics areas and sync substep-equivalent damping/gravity only when changed
            // (avoids calling `set_body_damping` every tick, which would reset Baryx sleep timers).
            let substeps = self.storage.world().config().substeps.max(1);
            #[cfg(feature = "reelback")]
            area_events.extend(
                self.network
                    .area_exits
                    .drain(..)
                    .map(|(area, body)| PhysicsAreaEvent2d::Exited { area, body }),
            );
            let active_areas = self.collect_active_areas(area_inputs);
            let area_overrides = self.apply_areas(&active_areas, dt, substeps, &mut area_events);
            for (&entity, entry) in &mut self.bodies {
                if entry.parked || entry.motion != RigidBodyMode::Dynamic {
                    continue;
                }
                let (target_grav, target_lin, target_ang) = area_overrides
                    .get(&entity)
                    .copied()
                    .unwrap_or((entry.gravity_scale, entry.damping.0, entry.damping.1));
                let target_eq_lin = baryx_equivalent_damping(target_lin, dt, substeps);
                let target_eq_ang = baryx_equivalent_damping(target_ang, dt, substeps);
                if entry.active_gravity_scale != target_grav {
                    checked_native!(
                        self,
                        self.storage
                            .world_mut()
                            .set_body_gravity_scale(entry.body_id, target_grav)
                    );
                    entry.active_gravity_scale = target_grav;
                }
                if entry.active_damping != (target_eq_lin, target_eq_ang) {
                    checked_native!(
                        self,
                        self.storage.world_mut().set_body_damping(
                            entry.body_id,
                            target_eq_lin,
                            target_eq_ang
                        )
                    );
                    entry.active_damping = (target_eq_lin, target_eq_ang);
                }
            }

            // Snapshot pre-step poses for KinematicPosition velocity derivation and explicit drop-throughs.
            let kin_pre_poses: Vec<(Entity, BodyId, Transform2)> = self
                .bodies
                .iter()
                .filter(|(_, entry)| {
                    !entry.parked && entry.motion == RigidBodyMode::KinematicPosition
                })
                .filter_map(|(&ent, entry)| {
                    let tf = self.storage.world().body_transform(entry.body_id)?;
                    Some((ent, entry.body_id, tf))
                })
                .collect();

            // Snapshot explicit drop-through pre-step poses for passage completion.
            let mut explicit_pre_poses: Vec<(Entity, Entity, Transform2)> = Vec::new();
            let mut explicit_ignored: BTreeSet<(Entity, Entity)> = self.solver_passages.clone();
            for (entity, pass) in drop_throughs.iter() {
                if !pass.requested() {
                    continue;
                }
                let Some(entry) = self.bodies.get(&entity) else {
                    continue;
                };
                if entry.parked {
                    continue;
                }
                checked_native!(self, self.storage.world_mut().wake_body(entry.body_id));
                let pre_tf = self
                    .storage
                    .world()
                    .body_transform(entry.body_id)
                    .unwrap_or_default();
                for (&plat_entity, plat_entry) in &self.bodies {
                    if !plat_entry.parked
                        && plat_entry
                            .collider
                            .as_ref()
                            .is_some_and(|c| c.one_way.is_some())
                        && pass.ignores(plat_entity)
                    {
                        explicit_ignored.insert((entity, plat_entity));
                    }
                }
                for &platform in &pass.ignored_platforms {
                    if self.bodies.contains_key(&platform) {
                        explicit_pre_poses.push((entity, platform, pre_tf));
                        if self.entities_overlap_2d(entity, platform) {
                            self.solver_passages.insert((entity, platform));
                        }
                    }
                }
            }

            // Enforce locked translation axes pre-step snapshot.
            let locked_positions: Vec<(BodyId, LockedAxes2d, BxVec2)> = self
                .bodies
                .values()
                .filter(|entry| {
                    !entry.parked
                        && entry.motion == RigidBodyMode::Dynamic
                        && (entry.locked_axes.lock_translation_x
                            || entry.locked_axes.lock_translation_y)
                })
                .filter_map(|entry| {
                    let tf = self.storage.world().body_transform(entry.body_id)?;
                    Some((entry.body_id, entry.locked_axes, tf.p))
                })
                .collect();

            // Step Baryx 2D world (with exact Nara one-way hooks whenever one-way surfaces exist).
            if dt > 0.0 && dt.is_finite() {
                if self.has_one_way_surfaces() {
                    let mut hook_shapes = HashMap::new();
                    let mut body_vels = HashMap::new();
                    for (&ent, entry) in &self.bodies {
                        if entry.parked {
                            continue;
                        }
                        let Some(tf) = self.storage.world().body_transform(entry.body_id) else {
                            continue;
                        };
                        let (lin, ang, ref_pos) =
                            if entry.motion == RigidBodyMode::KinematicPosition {
                                let target = self.to_world_tf(entry.world_target).unwrap_or(tf);
                                (
                                    from_bx_vec2(target.p - tf.p) / dt,
                                    shortest_angle_diff(tf.q, target.q) / dt,
                                    from_bx_vec2(tf.p),
                                )
                            } else {
                                let (l, a) = self
                                    .storage
                                    .world()
                                    .body_velocity(entry.body_id)
                                    .map_or((Vec2::ZERO, 0.0), |(l, a)| (from_bx_vec2(l), a));
                                let com = if entry.motion == RigidBodyMode::Dynamic {
                                    from_bx_vec2(
                                        tf.p + tf
                                            .q
                                            .rotate(to_bx_vec2(entry.cached_local_com * inv_ppm)),
                                    )
                                } else {
                                    from_bx_vec2(tf.p)
                                };
                                (l, a, com)
                            };
                        body_vels.insert(entry.body_id, (lin, ang, ref_pos));
                        if let Some(col) = &entry.collider {
                            for mounted in &col.shapes {
                                if let Some(desc) = self.storage.world().shape(mounted.id) {
                                    hook_shapes.insert(
                                        mounted.id,
                                        (
                                            ent,
                                            tf,
                                            compose_tf2(tf, desc.local_transform),
                                            desc.shape,
                                            col.one_way,
                                        ),
                                    );
                                }
                            }
                        }
                    }
                    let hooks = BaryxOneWayHooks {
                        shapes: hook_shapes,
                        body_vels,
                        explicit_ignored: explicit_ignored.clone(),
                        inv_ppm: self.inv_ppm(),
                    };
                    match &mut self.storage {
                        BaryxStorage::Standalone(w) => {
                            let _ = w.step_with_hooks(dt, &InlineScheduler, &hooks);
                        }
                        #[cfg(feature = "reelback")]
                        BaryxStorage::Networked(h) => {
                            h.driver_mut().hooks = Some(hooks);
                            let result = network::step_host(h);
                            h.driver_mut().hooks = None;
                            if let Err(e) = result {
                                self.failure = Some(network::network_error(e));
                                return;
                            }
                        }
                    }
                } else {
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
            }
            checked_native!(self, self.storage.world_mut().sync_queries().map(|_| ()));

            // Compute post-step KinematicPosition finite-difference velocity for character platform carry,
            // and project closing normal velocity for dynamic riders carried by rotating kinematic supports
            // (baryx-2d's post-substep `limit_carried_pairs` corrects position without updating velocity).
            let mut rotated_kinematics = Vec::new();
            if dt > 0.0 && dt.is_finite() {
                for (ent, body_id, pre_tf) in kin_pre_poses {
                    if let Some(post_tf) = self.storage.world().body_transform(body_id)
                        && let Some(entry) = self.bodies.get_mut(&ent)
                    {
                        let lin = from_bx_vec2(post_tf.p - pre_tf.p) / dt;
                        let ang = shortest_angle_diff(pre_tf.q, post_tf.q) / dt;
                        entry.kinematic_vel = (lin, ang);
                        if ang.abs() > 1.0e-4 {
                            rotated_kinematics.push((ent, body_id, post_tf));
                        }
                    }
                }
            }
            if !rotated_kinematics.is_empty() {
                let slop = self.storage.world().config().linear_slop;
                for (plat_ent, plat_body, plat_tf) in rotated_kinematics {
                    let Some(plat_entry) = self.bodies.get(&plat_ent) else {
                        continue;
                    };
                    let Some(plat_col) = &plat_entry.collider else {
                        continue;
                    };
                    if plat_col.sensor {
                        continue;
                    }
                    let one_way_outward = plat_col
                        .one_way
                        .map(|ow| one_way_world_outward(plat_tf, ow));
                    let (plat_lin, plat_ang) = plat_entry.kinematic_vel;
                    let plat_pos = from_bx_vec2(plat_tf.p);
                    let qf = QueryFilter2d {
                        collision: to_bx_filter(plat_col.groups),
                        exclude_body: Some(plat_body),
                        sensor_mode: SensorMode::Exclude,
                        body_types: 1 << (BodyType::Dynamic as u8),
                        ..QueryFilter2d::ALL
                    };
                    let mut contacts = Vec::new();
                    for mounted in &plat_col.shapes {
                        let Some(desc) = self.storage.world().shape(mounted.id) else {
                            continue;
                        };
                        let world_tf = compose_tf2(plat_tf, desc.local_transform);
                        contacts.clear();
                        let query = self.storage.world().collide_shape(
                            &desc.shape,
                            world_tf,
                            slop,
                            qf,
                            &mut contacts,
                        );
                        checked_native!(self, query);
                        if query.is_err() {
                            continue;
                        }
                        for hit in &contacts {
                            if hit.separation > slop {
                                continue;
                            }
                            let Some(&dyn_ent) = self.body_entities.get(&hit.body) else {
                                continue;
                            };
                            if explicit_ignored.contains(&(dyn_ent, plat_ent)) {
                                continue;
                            }
                            let normal = (-from_bx_vec2(hit.contact_normal)).normalize_or_zero();
                            if normal == Vec2::ZERO {
                                continue;
                            }
                            if let Some(outward) = one_way_outward
                                && (outward == Vec2::ZERO || normal.dot(outward) < FRAC_1_SQRT_2)
                            {
                                continue;
                            }
                            let Some(dyn_entry) = self.bodies.get(&dyn_ent) else {
                                continue;
                            };
                            if let (Some(dyn_tf), Some((lin, ang))) = (
                                self.storage.world().body_transform(hit.body),
                                self.storage.world().body_velocity(hit.body),
                            ) {
                                let contact_pt = from_bx_vec2(hit.witness_target);
                                let r_plat = contact_pt - plat_pos;
                                let plat_vel_at_pt =
                                    plat_lin + Vec2::new(-plat_ang * r_plat.y, plat_ang * r_plat.x);
                                let dyn_com = from_bx_vec2(
                                    dyn_tf.p
                                        + dyn_tf.q.rotate(to_bx_vec2(
                                            dyn_entry.cached_local_com * inv_ppm,
                                        )),
                                );
                                let r_dyn = contact_pt - dyn_com;
                                let dyn_lin = from_bx_vec2(lin);
                                let rider_vel_at_pt =
                                    dyn_lin + Vec2::new(-ang * r_dyn.y, ang * r_dyn.x);
                                let rel_vn = (rider_vel_at_pt - plat_vel_at_pt).dot(normal);
                                if rel_vn < 0.0 {
                                    let mut v = dyn_lin - normal * rel_vn;
                                    if dyn_entry.locked_axes.lock_translation_x {
                                        v.x = 0.0;
                                    }
                                    if dyn_entry.locked_axes.lock_translation_y {
                                        v.y = 0.0;
                                    }
                                    checked_native!(
                                        self,
                                        self.storage.world_mut().set_body_velocity(
                                            hit.body,
                                            to_bx_vec2(v),
                                            ang
                                        )
                                    );
                                }
                            }
                        }
                    }
                }
            }

            // Enforce locked translation axes post-step without waking sleeping bodies unnecessarily.
            for (body_id, locks, prev_p) in locked_positions {
                if let (Some(mut tf), Some((mut lin, ang))) = (
                    self.storage.world().body_transform(body_id),
                    self.storage.world().body_velocity(body_id),
                ) {
                    let orig_p = tf.p;
                    let orig_lin = lin;
                    if locks.lock_translation_x {
                        tf.p.x = prev_p.x;
                        lin.x = 0.0;
                    }
                    if locks.lock_translation_y {
                        tf.p.y = prev_p.y;
                        lin.y = 0.0;
                    }
                    if tf.p != orig_p {
                        checked_native!(
                            self,
                            self.storage.world_mut().set_body_transform(body_id, tf)
                        );
                    }
                    if lin != orig_lin {
                        checked_native!(
                            self,
                            self.storage
                                .world_mut()
                                .set_body_velocity(body_id, lin, ang)
                        );
                    }
                }
            }
            if !self.bodies.is_empty() {
                checked_native!(self, self.storage.world_mut().sync_queries().map(|_| ()));
            }

            if !active_areas.is_empty() {
                self.sample_areas(&active_areas, &mut area_events, None);
            }

            // No more fallible native writes before ECS publication.
            #[cfg(feature = "reelback")]
            if self.failure.is_some() {
                return;
            }
            // Track solver drop-through passage exits and decrement timers.
            let mut exited_passages = std::mem::take(&mut self.one_way_exits);
            let mut active_passages = BTreeSet::new();
            let prev_solver = std::mem::take(&mut self.solver_passages);
            for (entity, platform) in prev_solver {
                if self.entities_overlap_2d(entity, platform) {
                    self.solver_passages.insert((entity, platform));
                    active_passages.insert((entity, platform));
                } else {
                    exited_passages.insert((entity, platform));
                }
            }
            for (entity, platform, pre_tf) in explicit_pre_poses {
                if self.entities_overlap_2d(entity, platform) {
                    self.solver_passages.insert((entity, platform));
                    active_passages.insert((entity, platform));
                } else if !self.solver_passages.contains(&(entity, platform))
                    && self.entity_crossed_platform_2d(entity, platform, pre_tf)
                {
                    exited_passages.insert((entity, platform));
                }
            }
            for (&entity, platforms) in &self.one_way_passages {
                for (&platform, passage) in platforms {
                    if passage.explicit {
                        active_passages.insert((entity, platform));
                    }
                }
            }
            for (entity, mut pass) in drop_throughs.iter_mut() {
                if !pass.remaining_seconds.is_finite() {
                    self.errors
                        .entry(entity)
                        .or_insert(PhysicsError2d::InvalidOneWayPassThrough);
                    pass.remaining_seconds = 0.0;
                }
                let remaining = (pass.remaining_seconds - dt).max(0.0);
                if pass.remaining_seconds != remaining {
                    pass.remaining_seconds = remaining;
                }
                if !pass.ignored_platforms.is_empty() {
                    let any_ended = pass.ignored_platforms.iter().any(|&platform| {
                        exited_passages.contains(&(entity, platform))
                            && !active_passages.contains(&(entity, platform))
                    });
                    if any_ended {
                        pass.ignored_platforms.retain(|&platform| {
                            !(exited_passages.contains(&(entity, platform))
                                && !active_passages.contains(&(entity, platform)))
                        });
                    }
                }
            }

            warnings
                .0
                .retain(|entity| self.body_error(*entity).is_some());
            for (&entity, &error) in &self.errors {
                warnings.report(entity, "body input", error);
            }
            for (&entity, &error) in &self.areas.errors {
                if !self.errors.contains_key(&entity) {
                    warnings.report(entity, "area input", error);
                }
            }

            #[cfg(feature = "reelback")]
            if self.failure.is_some() {
                return;
            }
            self.refresh_contacts(None, &explicit_ignored);
            #[cfg(feature = "reelback")]
            if self.failure.is_some() {
                return;
            }
            self.publish_events(dt, messages);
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
        messages.areas.write_batch(area_events);
        for (entity, teleport, consumed) in consumed_inputs {
            if teleport {
                commands.entity(entity).remove::<Teleport2d>();
            }
            if consumed.center {
                commands.entity(entity).insert(ExternalImpulse2d::default());
            }
            if consumed.at_point {
                commands
                    .entity(entity)
                    .insert(ExternalImpulseAtPoint2d::default());
            }
        }
    }

    fn synchronize_body(
        &mut self,
        input: BodyInputItem<'_, '_>,
        default_mode: PhysicsInterpolation,
    ) -> Result<crate::dynamics::ConsumedImpulses, BodySyncError> {
        let entity = input.entity;
        let local = input.local.ok_or(PhysicsError2d::MissingBodyTransform)?;
        let motion = input.kind.copied().unwrap_or_default().mode;
        if (motion.requires_root() || input.motor) && reserves_pose_3d(input.body_3d) {
            return Err(BodySyncError::Invalid(
                PhysicsError2d::ConflictingPoseWriters,
            ));
        }
        if !local.xy().is_finite() || !local.rotation.is_finite() {
            return Err(BodySyncError::Invalid(PhysicsError2d::InvalidPose));
        }
        if input.parented && motion.requires_root() {
            return Err(BodySyncError::Invalid(
                if motion == RigidBodyMode::Dynamic {
                    PhysicsError2d::ParentedDynamic
                } else {
                    PhysicsError2d::ParentedVelocityKinematic
                },
            ));
        }
        let body_type = match motion {
            RigidBodyMode::Static => BodyType::Static,
            RigidBodyMode::KinematicPosition | RigidBodyMode::KinematicVelocity => {
                BodyType::Kinematic
            }
            RigidBodyMode::Dynamic => BodyType::Dynamic,
        };
        input.dynamics.validate()?;
        let dominance = input.dynamics.dominance_or_default().0;
        if dominance != 0 {
            return Err(BodySyncError::Invalid(
                PhysicsError2d::UnsupportedDominance(dominance),
            ));
        }
        let mass = input.mass.copied();
        if let Some(mass) = mass {
            mass.validate()?;
        }
        if body_type == BodyType::Dynamic
            && (input.collider.is_some_and(Collider2d::is_line)
                || input.compound.is_some_and(|spec| spec.massless))
        {
            return Err(BodySyncError::Invalid(
                PhysicsError2d::MasslessDynamicCollider,
            ));
        }
        let material = input.material.copied().unwrap_or_default();
        if !material.is_valid() {
            return Err(BodySyncError::Invalid(PhysicsError2d::InvalidMaterial));
        }
        if material.restitution > 1.0 {
            return Err(BodySyncError::Invalid(
                PhysicsError2d::UnsupportedRestitution,
            ));
        }
        let one_way = input.one_way.copied();
        if let Some(ow) = one_way {
            let scale = ow.normal.abs().max_element();
            if !ow.normal.is_finite() || scale == 0.0 || !nonnegative_finite(ow.surface_tolerance) {
                return Err(BodySyncError::Invalid(
                    PhysicsError2d::InvalidOneWayCollider,
                ));
            }
        }
        if input.collider.is_some() && input.compound.is_some() {
            return Err(BodySyncError::Invalid(PhysicsError2d::ConflictingColliders));
        }

        let prior = self.bodies.get(&entity);
        let motor = prior
            .and_then(|entry| entry.pose.character_target.as_ref())
            .filter(|target| !input.teleport && same_planar_pose(local, &target.written));
        let edited_input = motor.map_or(local, |motor| &motor.before);
        let edited = prior.is_some_and(|entry| !same_planar_pose(edited_input, &entry.accepted));
        let mode = input.interpolation.copied().unwrap_or(default_mode);
        let resumed = prior.is_some_and(|entry| entry.parked);
        let reposition = resumed || motion.should_reposition(edited, input.teleport, mode);
        let parent_axes = if input.parented {
            let (origin, x, y, _) = input
                .global
                .ok_or(PhysicsError2d::MissingBodyTransform)?
                .affine_2d_axes();
            Some(Affine2::from_cols(x, y, origin))
        } else {
            None
        };
        let parent_changed = prior.is_some_and(|entry| {
            entry.parent_axes != parent_axes
                || input.parented && entry.accepted.scale.truncate() != local.scale.truncate()
        });
        let prior_motion = prior.map(|e| e.motion);
        let update_pose = prior_motion != Some(motion)
            || reposition
            || !(motion.requires_root() || !edited && motor.is_none() && !parent_changed);
        let local_target = if let Some(motor) = motor {
            motor.target
        } else if update_pose
            && prior.is_none_or(|entry| {
                input.teleport || resumed || !same_rotation(local.rotation, entry.accepted.rotation)
            })
        {
            PhysicsPose2d::from_transform(local)
        } else {
            PhysicsPose2d::new(
                local.xy(),
                prior.map_or(0.0, |entry| entry.local_target.rotation),
            )
        };
        let (pose_tf, scene_pose_tf) = match prior {
            Some(entry) if !update_pose => {
                let world_tf = self
                    .storage
                    .world()
                    .body_transform(entry.body_id)
                    .unwrap_or(self.to_world_tf(local_target)?);
                let scene_tf = to_bx_tf2(self.from_world_tf(world_tf))?;
                (world_tf, scene_tf)
            }
            _ => {
                let pose = if let Some(axes) = parent_axes {
                    let angle = parented_collider_rotation_2d(axes, local.scale.truncate())
                        .ok_or(PhysicsError2d::InvalidPose)?;
                    PhysicsPose2d::new(axes.translation, angle)
                } else {
                    local_target
                };
                (self.to_world_tf(pose)?, to_bx_tf2(pose)?)
            }
        };

        let groups = input.groups.copied().unwrap_or_default();
        let locks = input.dynamics.locked_axes_or_default();
        let damping = input.dynamics.damping_or_default();
        let gravity_scale = input.dynamics.gravity_scale_or_default();
        let ccd_enabled = body_type == BodyType::Dynamic && input.ccd;
        let order = input.order_key();
        #[cfg(feature = "reelback")]
        let order = (self.network.order(entity, order.0), order.1);
        let world_target = self.from_world_tf(pose_tf);
        let initial_pose = if motion.requires_root() {
            world_target
        } else {
            local_target
        };

        // Recreate body if `fixed_rotation` changed (World2d sets it in BodyDesc2d).
        let needs_recreate = self
            .bodies
            .get(&entity)
            .is_some_and(|e| e.locked_axes.lock_rotation != locks.lock_rotation);

        // Validate replacement collider (or re-validate existing collider after pose edit) before mutating world.
        let prior_spec = if needs_recreate {
            None
        } else {
            self.bodies
                .get(&entity)
                .and_then(|e| e.collider.as_ref())
                .map(|c| &c.spec)
        };
        type NewColliderData2d = (ColliderSpec, Vec<(Transform2, Shape2d)>, (f32, Vec2, f32));
        let new_collider_data: Option<NewColliderData2d> = match (input.collider, input.compound) {
            (Some(spec), None) if !matches!(prior_spec, Some(ColliderSpec::Primitive(prev)) if prev == spec) =>
            {
                let bx = BaryxShape2d::from_collider(spec)?;
                bx.validate_pose(scene_pose_tf)?;
                let unit_mass = bx.unit_mass_properties();
                let parts = bx
                    .parts
                    .into_iter()
                    .map(|s| (Transform2::default(), s))
                    .collect();
                Some((ColliderSpec::Primitive(spec.clone()), parts, unit_mass))
            }
            (None, Some(spec)) if !matches!(prior_spec, Some(ColliderSpec::Compound(prev)) if prev == spec) =>
            {
                let bx = spec.inner.baryx_compound(spec.parts())?;
                bx.validate_pose(scene_pose_tf)?;
                let unit_mass = bx.unit_mass_properties();
                Some((
                    ColliderSpec::Compound(spec.clone()),
                    bx.parts.clone(),
                    unit_mass,
                ))
            }
            _ => {
                if update_pose {
                    if let Some(spec) = input.collider {
                        BaryxShape2d::from_collider(spec)?.validate_pose(scene_pose_tf)?;
                    } else if let Some(spec) = input.compound {
                        spec.inner
                            .baryx_compound(spec.parts())?
                            .validate_pose(scene_pose_tf)?;
                    }
                }
                None
            }
        };

        // Pre-validate dynamic mass properties before mutating native state.
        let inv_ppm = 1.0 / self.pixels_per_meter;
        if body_type == BodyType::Dynamic {
            let unit_opt = if let Some((_, _, unit)) = &new_collider_data {
                Some(*unit)
            } else if let Some(spec) = input.collider {
                Some(BaryxShape2d::from_collider(spec)?.unit_mass_properties())
            } else if let Some(spec) = input.compound {
                Some(
                    spec.inner
                        .baryx_compound(spec.parts())?
                        .unit_mass_properties(),
                )
            } else {
                None
            };
            if let Some(unit) = unit_opt
                && unit.0 > 0.0
            {
                let _ = Self::resolve_dynamic_mass_2d(unit, mass, inv_ppm)?;
            }
        }

        // Preserve valid velocity/sleep/pose metadata across body recreation (e.g. `lock_rotation` toggle).
        let recreated_state = if needs_recreate {
            self.bodies.get(&entity).map(|old| {
                (
                    self.storage.world().body_velocity(old.body_id),
                    self.storage
                        .world()
                        .is_body_awake(old.body_id)
                        .unwrap_or(true),
                    old.pose.clone(),
                    old.last_velocity,
                    old.kinematic_vel,
                    old.mass_version.wrapping_add(1),
                    old.active_damping,
                    old.active_gravity_scale,
                )
            })
        } else {
            None
        };

        let recreated_awake = recreated_state.as_ref().map(|s| s.1);
        let was_recreated = recreated_state.is_some();
        let created = needs_recreate || prior.is_none();
        let has_collider = input.collider.is_some() || input.compound.is_some();
        let shape_changed = new_collider_data.is_some();
        let prior_collider = prior.and_then(|e| e.collider.as_ref());
        let type_changed = !created && prior.is_some_and(|e| e.motion != motion);
        let old_sensor = prior_collider.map(|c| c.sensor);
        let remount = shape_changed || (!has_collider && prior_collider.is_some());
        let edit = remount
            || needs_recreate
            || resumed
            || type_changed
            || prior_collider.is_some_and(|c| {
                c.groups != groups
                    || c.sensor != input.sensor
                    || c.material != material
                    || c.mass != mass
            });
        #[cfg(feature = "reelback")]
        let networked = self.storage.host().is_some();
        #[cfg(feature = "reelback")]
        let user_data = if networked {
            if needs_recreate {
                return Err(BodySyncError::RolledBack(PhysicsError2d::NetworkRebuild));
            }
            self.network
                .keys
                .get(&entity)
                .ok_or(PhysicsError2d::NetworkIdentity)?
                .network_id
                .get()
        } else {
            entity.to_bits()
        };
        #[cfg(not(feature = "reelback"))]
        let user_data = entity.to_bits();
        let prior = self.bodies.get_mut(&entity);
        let (staged, retired_one_way_platform) = edit_body(
            self.storage.world_mut(),
            &mut self.edit_scratch,
            edit,
            |world| {
                let mut staged =
                    if created {
                        if let Some(old) = &prior {
                            world
                                .destroy_body(old.body_id)
                                .map_err(|_| PhysicsError2d::InvalidCollider)?;
                        }
                        let (init_active_damp, init_active_grav) =
                            if let Some((_, _, _, _, _, _, ad, ag)) = &recreated_state
                                && !reposition
                                && damping.linear == ad.0
                                && damping.angular == ad.1
                            {
                                (*ad, *ag)
                            } else {
                                ((damping.linear, damping.angular), gravity_scale)
                            };
                        let mut desc = BodyDesc2d {
                            body_type,
                            position: pose_tf.p,
                            rotation: pose_tf.q,
                            linear_damping: init_active_damp.0,
                            angular_damping: init_active_damp.1,
                            gravity_scale: init_active_grav,
                            fixed_rotation: locks.lock_rotation,
                            is_bullet: ccd_enabled,
                            user_data,
                            ..BodyDesc2d::default()
                        };
                        if motion == RigidBodyMode::KinematicVelocity {
                            let vel = input.dynamics.velocity_or_default();
                            desc.linear_velocity = to_bx_vec2(vel.linear * inv_ppm);
                            desc.angular_velocity = vel.angular;
                        } else if let Some((Some(vel), ..)) = &recreated_state
                            && body_type == BodyType::Dynamic
                            && !reposition
                        {
                            let (mut lin, mut ang) = *vel;
                            if locks.lock_translation_x {
                                lin.x = 0.0;
                            }
                            if locks.lock_translation_y {
                                lin.y = 0.0;
                            }
                            if locks.lock_rotation {
                                ang = 0.0;
                            }
                            desc.linear_velocity = lin;
                            desc.angular_velocity = ang;
                        }
                        let body_id = world.create_body(desc).map_err(|_e| {
                            #[cfg(feature = "reelback")]
                            if networked {
                                return PhysicsError2d::NetworkNative(_e);
                            }
                            PhysicsError2d::InvalidPose
                        })?;
                        let (init_pose, init_last_vel, init_kin_vel, init_mass_ver) = if let Some(
                            (_, _, mut saved_pose, saved_last_vel, saved_kin_vel, saved_mv, ..),
                        ) =
                            recreated_state
                        {
                            saved_pose.snap = true;
                            (saved_pose, saved_last_vel, saved_kin_vel, saved_mv)
                        } else {
                            (
                                PreviousPhysicsPose2d::new(initial_pose),
                                None,
                                (Vec2::ZERO, 0.0),
                                0,
                            )
                        };
                        Some(BaryxBodyEntry {
                            body_id,
                            motion,
                            parked: false,
                            sync_rolled_back: false,
                            explicit_body: input.kind.is_some(),
                            collider: None,
                            pose: init_pose,
                            accepted: *local,
                            written: None,
                            local_target,
                            world_target,
                            parent_axes,
                            order,
                            locked_axes: locks,
                            ccd: ccd_enabled,
                            damping: (damping.linear, damping.angular),
                            active_damping: init_active_damp,
                            gravity_scale,
                            active_gravity_scale: init_active_grav,
                            user_force: Vec2::ZERO,
                            user_torque: 0.0,
                            last_velocity: init_last_vel,
                            cached_mass: 0.0,
                            cached_local_com: Vec2::ZERO,
                            cached_inertia: 0.0,
                            mass_version: init_mass_ver,
                            kinematic_vel: init_kin_vel,
                        })
                    } else if edit {
                        prior.as_deref().cloned()
                    } else {
                        None
                    };
                // Pose-only synchronization needs neither a checkpoint nor a collider clone.
                let entry = staged.as_mut().or(prior).expect("new or existing body");
                let old_mass = (
                    entry.cached_mass,
                    entry.cached_local_com,
                    entry.cached_inertia,
                );
                let removing_collider = !has_collider && entry.collider.is_some();
                let body_id = entry.body_id;
                // When changing body type AND changing/removing geometry in the same frame (e.g. Static+Segment
                // -> Dynamic+Circle), detach old incompatible shapes BEFORE calling `set_body_type`.
                let mut retired_one_way_platform = false;
                let mut detached_for_type_change = false;
                if !created
                    && type_changed
                    && (new_collider_data.is_some() || !has_collider)
                    && let Some(old) = entry.collider.take()
                {
                    if old.one_way.is_some() && !has_collider {
                        retired_one_way_platform = true;
                    }
                    Self::detach_body_shapes(world, &old.shapes)?;
                    detached_for_type_change = true;
                }

                if !created {
                    if type_changed {
                        world
                            .set_body_type(body_id, body_type)
                            .map_err(|_| PhysicsError2d::InvalidCollider)?;
                    }
                    if type_changed || reposition {
                        world
                            .set_body_transform(body_id, pose_tf)
                            .map_err(|_| PhysicsError2d::InvalidPose)?;
                    } else if motion == RigidBodyMode::KinematicPosition {
                        world
                            .set_kinematic_target(body_id, pose_tf.p, pose_tf.q)
                            .map_err(|_| PhysicsError2d::InvalidPose)?;
                    } else if motion == RigidBodyMode::Static
                        && world.body_transform(body_id) != Some(pose_tf)
                    {
                        world
                            .set_body_transform(body_id, pose_tf)
                            .map_err(|_| PhysicsError2d::InvalidPose)?;
                    }
                    let prev_ccd = entry.ccd;
                    if prev_ccd != ccd_enabled && body_type == BodyType::Dynamic {
                        world
                            .set_body_bullet(body_id, ccd_enabled)
                            .map_err(|_| PhysicsError2d::InvalidPose)?;
                        entry.ccd = ccd_enabled;
                    }
                }

                {
                    entry.order = order;
                    entry.explicit_body = input.kind.is_some();
                    entry.motion = motion;
                    entry.locked_axes = locks;

                    if resumed {
                        entry.parked = false;
                        entry.pose = PreviousPhysicsPose2d::new(initial_pose);
                        world
                            .set_body_enabled(body_id, true)
                            .map_err(|_| PhysicsError2d::InvalidPose)?;
                        if motion == RigidBodyMode::Dynamic {
                            world
                                .wake_body(body_id)
                                .map_err(|_| PhysicsError2d::InvalidPose)?;
                        }
                    }
                    if update_pose || !edited {
                        entry.accepted = *local;
                    }
                    if update_pose {
                        entry.local_target = local_target;
                        entry.world_target = world_target;
                    }
                    entry.parent_axes = parent_axes;
                    if type_changed && motion == RigidBodyMode::Static {
                        entry.pose.tick = self.committed_tick;
                    }
                    entry.pose.snap |=
                        reposition || type_changed || (edited && !motion.requires_root());
                    entry.pose.character_target = None;
                }

                // Synchronize shapes.
                let density_for_shape = match mass {
                    Some(MassProperties2d {
                        mass: ColliderMass2d::Density(d),
                        ..
                    }) => d,
                    _ => 1.0,
                };

                let mut mass_changed = resumed
                    || created
                    || type_changed
                    || shape_changed
                    || entry
                        .collider
                        .as_ref()
                        .is_some_and(|c| !has_collider || c.mass != mass);

                if let Some((spec, parts, unit_mass)) = new_collider_data {
                    if !detached_for_type_change && let Some(old) = entry.collider.take() {
                        Self::detach_body_shapes(world, &old.shapes)?;
                    }
                    // Attach mass-bearing shapes BEFORE zero-density line shapes on dynamic bodies so
                    // Baryx never sees a transiently massless dynamic compound. Stage mounted handles
                    // locally and publish to `shape_entities` only after every part succeeds.
                    let mut indexed_parts: Vec<(usize, Transform2, Shape2d, bool)> = parts
                        .into_iter()
                        .enumerate()
                        .map(|(part_index, (local_tf, shape))| {
                            let is_line =
                                matches!(shape, Shape2d::Segment(_) | Shape2d::ChainSegment(_));
                            (part_index, local_tf, shape, is_line)
                        })
                        .collect();
                    if body_type == BodyType::Dynamic {
                        indexed_parts.sort_by_key(|&(_, _, _, is_line)| is_line);
                    }
                    let ppm = self.pixels_per_meter;
                    let mut staged: Vec<BaryxMountedShape> =
                        Vec::with_capacity(indexed_parts.len());
                    for (part_index, local_tf, shape, is_line) in indexed_parts {
                        let scaled_shape = scale_shape_2d(&shape, inv_ppm);
                        let attach_shape = if is_line && body_type == BodyType::Dynamic {
                            castable_shape_2d(&scaled_shape).0
                        } else {
                            scaled_shape
                        };
                        let mut desc = ShapeDesc2d::new(attach_shape);
                        desc.local_transform = Transform2 {
                            p: local_tf.p * inv_ppm,
                            q: local_tf.q,
                        };
                        desc.density = if is_line {
                            0.0
                        } else {
                            density_for_shape * ppm * ppm
                        };
                        desc.friction = material.friction;
                        desc.restitution = material.restitution;
                        desc.filter = to_bx_filter(groups);
                        desc.is_sensor = input.sensor;
                        desc.enable_hit_events = true;
                        desc.user_data = user_data;
                        #[cfg(test)]
                        if self.fail_attach_at == Some(staged.len() + 1) {
                            return Err(PhysicsError2d::InvalidCollider);
                        }
                        let id = world
                            .attach_shape(body_id, desc)
                            .map_err(|_| PhysicsError2d::InvalidCollider)?;
                        staged.push(BaryxMountedShape {
                            id,
                            part_index,
                            zero_density: is_line,
                        });
                    }
                    entry.cached_mass = unit_mass.0 * density_for_shape;
                    entry.cached_local_com = unit_mass.1;
                    entry.cached_inertia = unit_mass.2 * density_for_shape;
                    entry.collider = Some(BaryxBodyCollider {
                        spec,
                        shapes: staged,
                        sensor: input.sensor,
                        groups,
                        material,
                        one_way,
                        mass,
                    });
                    mass_changed = true;
                } else if !has_collider && (detached_for_type_change || entry.collider.is_some()) {
                    if !detached_for_type_change && let Some(old) = entry.collider.take() {
                        if old.one_way.is_some() {
                            retired_one_way_platform = true;
                        }
                        Self::detach_body_shapes(world, &old.shapes)?;
                    }

                    entry.cached_mass = 0.0;
                    entry.cached_local_com = Vec2::ZERO;
                    entry.cached_inertia = 0.0;
                } else if let Some(col) = entry.collider.as_mut() {
                    if col.sensor != input.sensor {
                        for mounted in &col.shapes {
                            world
                                .set_shape_sensor(mounted.id, input.sensor)
                                .map_err(|_| PhysicsError2d::InvalidCollider)?;
                        }
                        mass_changed = true;
                    }
                    if col.groups != groups {
                        for mounted in &col.shapes {
                            world
                                .set_shape_filter(mounted.id, to_bx_filter(groups))
                                .map_err(|_| PhysicsError2d::InvalidCollider)?;
                        }
                    }
                    if col.material != material {
                        for mounted in &col.shapes {
                            world
                                .set_shape_material(
                                    mounted.id,
                                    material.friction,
                                    material.restitution,
                                    0.0,
                                )
                                .map_err(|_| PhysicsError2d::InvalidMaterial)?;
                        }
                    }
                    retired_one_way_platform = col.one_way.is_some() && one_way.is_none();
                    col.sensor = input.sensor;
                    col.groups = groups;
                    col.material = material;
                    col.one_way = one_way;
                    col.mass = mass;
                }
                // Apply custom mass properties for dynamic bodies.
                if mass_changed
                    && body_type == BodyType::Dynamic
                    && let Some(col) = entry.collider.as_ref()
                {
                    let unit = match &col.spec {
                        ColliderSpec::Primitive(p) => {
                            BaryxShape2d::from_collider(p)?.unit_mass_properties()
                        }
                        ColliderSpec::Compound(c) => {
                            c.inner.baryx_compound(c.parts())?.unit_mass_properties()
                        }
                    };
                    if unit.0 > 0.0 {
                        let (m, com, inertia, world_inertia) =
                            Self::resolve_dynamic_mass_2d(unit, mass, inv_ppm)?;
                        world
                            .set_body_mass_properties(
                                body_id,
                                m,
                                to_bx_vec2(com * inv_ppm),
                                world_inertia,
                            )
                            .map_err(|_| PhysicsError2d::InvalidMassProperties)?;

                        entry.cached_mass = m;
                        entry.cached_local_com = com;
                        entry.cached_inertia = inertia;
                    }
                }

                // Count the committed change once, including zero-mass shape removal.
                if removing_collider
                    || type_changed
                    || old_mass
                        != (
                            entry.cached_mass,
                            entry.cached_local_com,
                            entry.cached_inertia,
                        )
                {
                    entry.mass_version = entry.mass_version.wrapping_add(1);
                }
                Ok((staged, retired_one_way_platform))
            },
        )?;
        #[cfg(feature = "reelback")]
        if networked && created {
            let id = staged
                .as_ref()
                .ok_or(PhysicsError2d::NetworkIdentity)?
                .body_id;
            let key = self.network.keys[&entity];
            self.storage
                .host_mut()?
                .bind_existing_body(key, id)
                .map_err(|_| BodySyncError::RolledBack(PhysicsError2d::NetworkIdentity))?;
        }
        // Publish contact transitions and handle changes only after the native commit.
        if needs_recreate {
            self.retire_body_metadata(entity);
        } else if remount && old_sensor.is_some() {
            self.close_contacts_for(entity);
        } else if let Some(sensor) = old_sensor
            && (type_changed || sensor != input.sensor)
        {
            let old_motion = self.bodies[&entity].motion;
            self.close_contacts_matching(entity, |other, is_sensor| {
                let other_motion = other.motion;
                let new_sensor = input.sensor || other.collider.as_ref().is_some_and(|c| c.sensor);
                contact_source(old_motion, other_motion, is_sensor)
                    != contact_source(motion, other_motion, new_sensor)
            });
        }
        if shape_changed {
            for passages in self.one_way_passages.values_mut() {
                if let Some(p) = passages.get_mut(&entity) {
                    p.natural.clear();
                }
            }
        }
        let previous = staged.and_then(|body| self.bodies.insert(entity, body));
        let body_id = self.bodies[&entity].body_id;
        if created {
            self.body_entities.insert(body_id, entity);
        }
        if remount {
            if let Some(old) = previous.and_then(|e| e.collider) {
                for shape in old.shapes {
                    self.shape_entities.remove(&shape.id);
                }
            }
            if let Some(col) = &self.bodies[&entity].collider {
                for shape in &col.shapes {
                    self.shape_entities.insert(shape.id, entity);
                }
            }
        }
        self.sync_zero_mask(entity);
        if retired_one_way_platform {
            self.retire_one_way_platform(entity);
        }
        // Synchronize dynamics (velocities, damping, gravity scale, forces, impulses).
        let ppm = self.pixels_per_meter;
        let inv_ppm2 = inv_ppm * inv_ppm;
        if motion == RigidBodyMode::KinematicVelocity {
            let velocity = input.dynamics.velocity_or_default();
            checked_native!(
                self,
                self.storage.world_mut().set_body_velocity(
                    body_id,
                    to_bx_vec2(velocity.linear * inv_ppm),
                    velocity.angular,
                )
            );
            return Ok(crate::dynamics::ConsumedImpulses::default());
        }
        if body_type != BodyType::Dynamic {
            return Ok(crate::dynamics::ConsumedImpulses::default());
        }

        let current_vel = self
            .storage
            .world()
            .body_velocity(body_id)
            .map(|(l, a)| Velocity2d {
                linear: from_bx_vec2(l) * ppm,
                angular: a,
            })
            .unwrap_or_default();
        let last_vel = if (created && !was_recreated) || type_changed || resumed {
            None
        } else {
            self.bodies[&entity].last_velocity
        };
        let authored_vel = input
            .dynamics
            .velocity_opt()
            .filter(|v| Some(*v) != last_vel);
        let mut desired_vel = authored_vel.unwrap_or(current_vel);
        locks.constrain_velocity(&mut desired_vel);
        if locks.lock_translation_x {
            desired_vel.linear.x = 0.0;
        }
        if locks.lock_translation_y {
            desired_vel.linear.y = 0.0;
        }
        if locks.lock_rotation {
            desired_vel.angular = 0.0;
        }
        if desired_vel != current_vel {
            checked_native!(
                self,
                self.storage.world_mut().set_body_velocity(
                    body_id,
                    to_bx_vec2(desired_vel.linear * inv_ppm),
                    desired_vel.angular,
                )
            );
        }
        {
            let entry = self.bodies.get_mut(&entity).unwrap();
            entry.damping = (damping.linear, damping.angular);
            entry.gravity_scale = gravity_scale;
        }

        let force = input.dynamics.force_or_default();
        let force_at_point = input.dynamics.force_at_point_or_default();
        let tf = self
            .storage
            .world()
            .body_transform(body_id)
            .unwrap_or(pose_tf);
        let cached_local_com = self.bodies[&entity].cached_local_com;
        let world_com =
            from_bx_vec2(tf.p) * ppm + from_bx_vec2(tf.q.rotate(to_bx_vec2(cached_local_com)));
        let mut total_force = force.force + force_at_point.force;
        let lever = force_at_point.point - world_com;
        let mut total_torque = force.torque + lever.perp_dot(force_at_point.force);
        if !total_force.is_finite() || !total_torque.is_finite() {
            return Err(BodySyncError::Invalid(PhysicsError2d::InvalidForce));
        }
        if locks.lock_translation_x {
            total_force.x = 0.0;
        }
        if locks.lock_translation_y {
            total_force.y = 0.0;
        }
        if locks.lock_rotation {
            total_torque = 0.0;
        }
        {
            let entry = self.bodies.get_mut(&entity).unwrap();
            entry.user_force = total_force;
            entry.user_torque = total_torque;
        }

        let impulse = input
            .dynamics
            .impulse_opt()
            .filter(|i| *i != ExternalImpulse2d::default());
        let impulse_at_point = input
            .dynamics
            .impulse_at_point_opt()
            .filter(|i| i.impulse != Vec2::ZERO);
        if self.bodies[&entity].cached_mass <= 0.0 {
            return Ok(crate::dynamics::ConsumedImpulses::default());
        }
        if let Some(imp) = impulse_at_point {
            let lever = imp.point - world_com;
            let angular_imp = lever.perp_dot(imp.impulse);
            if !angular_imp.is_finite() {
                return Err(BodySyncError::Invalid(PhysicsError2d::InvalidImpulse));
            }
            let mut lin = imp.impulse;
            if locks.lock_translation_x {
                lin.x = 0.0;
            }
            if locks.lock_translation_y {
                lin.y = 0.0;
            }
            if lin != Vec2::ZERO {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .apply_impulse(body_id, to_bx_vec2(lin * inv_ppm))
                );
            }
            if !locks.lock_rotation && angular_imp != 0.0 {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .apply_angular_impulse(body_id, angular_imp * inv_ppm2)
                );
            }
        }
        if let Some(imp) = impulse {
            let mut lin = imp.impulse;
            if locks.lock_translation_x {
                lin.x = 0.0;
            }
            if locks.lock_translation_y {
                lin.y = 0.0;
            }
            if lin != Vec2::ZERO {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .apply_impulse(body_id, to_bx_vec2(lin * inv_ppm))
                );
            }
            if imp.torque_impulse != 0.0 && !locks.lock_rotation {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .apply_angular_impulse(body_id, imp.torque_impulse * inv_ppm2)
                );
            }
        }
        if recreated_awake == Some(false)
            && !reposition
            && desired_vel == Velocity2d::default()
            && total_force == Vec2::ZERO
            && total_torque == 0.0
            && impulse.is_none()
            && impulse_at_point.is_none()
        {
            checked_native!(
                self,
                self.storage.world_mut().set_body_sleeping(body_id, true)
            );
        }
        Ok(crate::dynamics::ConsumedImpulses {
            center: impulse.is_some(),
            at_point: impulse_at_point.is_some(),
        })
    }

    fn resolve_dynamic_mass_2d(
        unit: (f32, Vec2, f32),
        mass: Option<MassProperties2d>,
        inv_ppm: f32,
    ) -> Result<(f32, Vec2, f32, f32), PhysicsError2d> {
        let (m, com, inertia) = match mass {
            Some(MassProperties2d {
                mass: ColliderMass2d::Mass(explicit_mass),
                center_of_mass,
            }) => {
                let scale = explicit_mass / unit.0;
                (
                    explicit_mass,
                    center_of_mass.unwrap_or(unit.1),
                    unit.2 * scale,
                )
            }
            Some(MassProperties2d {
                mass: ColliderMass2d::Density(density),
                center_of_mass,
            }) => (
                unit.0 * density,
                center_of_mass.unwrap_or(unit.1),
                unit.2 * density,
            ),
            None => (unit.0, unit.1, unit.2),
        };
        let world_inertia = inertia * inv_ppm * inv_ppm;
        if !positive_finite(m)
            || !com.is_finite()
            || !positive_finite(inertia)
            || !positive_finite(world_inertia)
            || !(1.0 / m).is_finite()
            || !(1.0 / world_inertia).is_finite()
        {
            return Err(PhysicsError2d::InvalidMassProperties);
        }
        Ok((m, com, inertia, world_inertia))
    }

    fn detach_body_shapes(
        world: &mut World2d,
        shapes: &[BaryxMountedShape],
    ) -> Result<(), PhysicsError2d> {
        // Detach zero-density line shapes first so dynamic bodies never transiently drop to zero mass.
        for mounted in shapes.iter().filter(|m| m.zero_density) {
            world
                .detach_shape(mounted.id)
                .map_err(|_| PhysicsError2d::InvalidCollider)?;
        }
        for mounted in shapes.iter().filter(|m| !m.zero_density) {
            world
                .detach_shape(mounted.id)
                .map_err(|_| PhysicsError2d::InvalidCollider)?;
        }
        Ok(())
    }

    fn sync_zero_mask(&mut self, entity: Entity) {
        let is_zero = self.bodies.get(&entity).is_some_and(|e| {
            !e.parked
                && e.collider
                    .as_ref()
                    .is_some_and(|c| is_zero_mask_groups(c.groups))
        });
        if is_zero {
            self.zero_mask_entities.insert(entity);
        } else {
            self.zero_mask_entities.remove(&entity);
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
        to_remove.sort_unstable_by_key(|owner| self.joints[owner].order);
        for owner in to_remove {
            if let Some(entry) = self.joints.remove(&owner) {
                checked_native!(self, self.storage.world_mut().destroy_joint(entry.joint_id));
            }
        }

        let mut ordered: Vec<Entity> = joints.iter().map(|(owner, ..)| owner).collect();
        ordered.sort_unstable_by_key(|&owner| {
            let order = EntityOrderKey::new(owner, joints.get(owner).ok().and_then(|(.., id)| id));
            #[cfg(feature = "reelback")]
            let order = self.network.order(owner, order);
            order
        });

        for owner in ordered {
            let Ok((_, &joint, motor, identity)) = joints.get(owner) else {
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
                    self.failure = Some(PhysicsError2d::NetworkIdentity);
                    return;
                }
            }
            let motor = motor.copied();
            let order = EntityOrderKey::new(owner, identity);
            #[cfg(feature = "reelback")]
            let order = self.network.order(owner, order);

            // Update live joints in place when endpoints and geometry match (preserving solver
            // warm-start impulses across motor drive updates, spring mass changes, and contact toggles).
            let mut update_collide: Option<(JointId, bool)> = None;
            let mut update_spring: Option<(JointId, f32, f32, u64, u64)> = None;
            let mut update_drive: Option<(JointId, JointDrive2d)> = None;
            let needs_recreate = if let Some(entry) = self.joints.get(&owner) {
                let live_a = self.bodies.get(&joint.first).filter(|b| !b.parked);
                let live_b = self.bodies.get(&joint.second).filter(|b| !b.parked);
                if let (Some(ba), Some(bb)) = (live_a, live_b)
                    && entry.body_a == ba.body_id
                    && entry.body_b == bb.body_id
                    && entry.spec.first == joint.first
                    && entry.spec.second == joint.second
                    && entry.spec.first_frame == joint.first_frame
                    && entry.spec.second_frame == joint.second_frame
                    && entry.spec.kind == joint.kind
                    && entry.motor == motor
                {
                    if entry.spec.contacts_enabled != joint.contacts_enabled {
                        update_collide = Some((entry.joint_id, joint.contacts_enabled));
                    }
                    if let JointKind2d::Spring {
                        stiffness, damping, ..
                    } = joint.kind
                        && (entry.mass_ver_a != ba.mass_version
                            || entry.mass_ver_b != bb.mass_version)
                    {
                        let (hertz, damping_ratio) =
                            self.compute_spring_softness(ba, bb, stiffness, damping);
                        update_spring = Some((
                            entry.joint_id,
                            hertz,
                            damping_ratio,
                            ba.mass_version,
                            bb.mass_version,
                        ));
                    }
                    if let Some(m) = motor
                        && matches!(
                            joint.kind,
                            JointKind2d::Revolute { .. } | JointKind2d::Prismatic { .. }
                        )
                        && let Some(desc) = self.storage.world().joint_desc(entry.joint_id).copied()
                    {
                        let drive =
                            self.compute_axis_motor_drive(joint, desc.body_a, desc.body_b, m);
                        if let Some(drive) = drive {
                            let current = match desc.kind {
                                BxJointKind2d::Revolute {
                                    enable_motor: true,
                                    motor_speed,
                                    max_motor_torque,
                                    ..
                                } => Some(JointDrive2d {
                                    speed: motor_speed,
                                    max_effort: max_motor_torque,
                                }),
                                BxJointKind2d::Prismatic {
                                    enable_motor: true,
                                    motor_speed,
                                    max_motor_force,
                                    ..
                                } => Some(JointDrive2d {
                                    speed: motor_speed,
                                    max_effort: max_motor_force,
                                }),
                                _ => None,
                            };
                            if current != Some(drive) {
                                update_drive = Some((entry.joint_id, drive));
                            }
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
                if let Some((jid, contacts_enabled)) = update_collide {
                    checked_native!(
                        self,
                        self.storage
                            .world_mut()
                            .set_joint_collide_connected(jid, contacts_enabled)
                    );
                    if let Some(entry) = self.joints.get_mut(&owner) {
                        entry.spec.contacts_enabled = contacts_enabled;
                    }
                }
                if let Some((jid, hertz, damping_ratio, ver_a, ver_b)) = update_spring {
                    checked_native!(
                        self,
                        self.storage
                            .world_mut()
                            .set_joint_softness(jid, hertz, damping_ratio)
                    );
                    if let Some(entry) = self.joints.get_mut(&owner) {
                        entry.mass_ver_a = ver_a;
                        entry.mass_ver_b = ver_b;
                    }
                }
                if let Some((jid, drive)) = update_drive {
                    checked_native!(
                        self,
                        self.storage.world_mut().set_joint_drive(jid, Some(drive))
                    );
                }
                if let Some(entry) = self.joints.get_mut(&owner) {
                    entry.order = order;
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

    fn compute_spring_softness(
        &self,
        entry_a: &BaryxBodyEntry,
        entry_b: &BaryxBodyEntry,
        stiffness: f32,
        damping: f32,
    ) -> (f32, f32) {
        let inv_mass = |entry: &BaryxBodyEntry| {
            if entry.motion == RigidBodyMode::Dynamic && entry.cached_mass > 0.0 {
                1.0 / entry.cached_mass
            } else {
                0.0
            }
        };
        let inv_sum = inv_mass(entry_a) + inv_mass(entry_b);
        let eff_mass = if inv_sum > 0.0 {
            (1.0 / inv_sum).max(1.0e-3)
        } else {
            1.0
        };
        let omega = (stiffness / eff_mass).sqrt();
        let hertz = (omega / TAU).clamp(0.01, 120.0);
        let damping_ratio = (damping / (2.0 * (stiffness * eff_mass).sqrt())).clamp(0.0, 10.0);
        (hertz, damping_ratio)
    }

    fn compute_axis_motor_drive(
        &self,
        joint: Joint2d,
        body_a: BodyId,
        body_b: BodyId,
        m: JointMotor2d,
    ) -> Option<JointDrive2d> {
        let f1 = self.to_world_tf(joint.first_frame).ok()?;
        let f2 = self.to_world_tf(joint.second_frame).ok()?;
        let ref_angle = joint.first_frame.rotation - joint.second_frame.rotation;
        let inv_ppm = self.inv_ppm();
        let inv_ppm2 = inv_ppm * inv_ppm;
        match joint.kind {
            JointKind2d::Revolute { .. } => {
                let (speed, max_effort) = if m.stiffness > 0.0 {
                    let qa = self
                        .storage
                        .world()
                        .body_transform(body_a)
                        .map(|t| from_bx_rot2(t.q))
                        .unwrap_or(0.0);
                    let qb = self
                        .storage
                        .world()
                        .body_transform(body_b)
                        .map(|t| from_bx_rot2(t.q))
                        .unwrap_or(0.0);
                    let current = qb - qa - ref_angle;
                    let mut err = (m.target_pos - current) % TAU;
                    if err > PI {
                        err -= TAU;
                    } else if err < -PI {
                        err += TAU;
                    }
                    let speed = m.target_vel + err * (m.stiffness / m.damping.max(1.0)).min(60.0);
                    (speed, m.max_force * inv_ppm2)
                } else if m.damping > 0.0 {
                    let wa = self
                        .storage
                        .world()
                        .body_velocity(body_a)
                        .map_or(0.0, |(_, w)| w);
                    let wb = self
                        .storage
                        .world()
                        .body_velocity(body_b)
                        .map_or(0.0, |(_, w)| w);
                    let effort = (m.damping * (m.target_vel - (wb - wa)).abs()).min(m.max_force);
                    (m.target_vel, effort * inv_ppm2)
                } else {
                    (m.target_vel, m.max_force * inv_ppm2)
                };
                Some(JointDrive2d { speed, max_effort })
            }
            JointKind2d::Prismatic { .. } => {
                let axis_a = f1.q.rotate(BxVec2::X);
                let ta = self
                    .storage
                    .world()
                    .body_transform(body_a)
                    .unwrap_or_default();
                let tb = self
                    .storage
                    .world()
                    .body_transform(body_b)
                    .unwrap_or_default();
                let pa = ta.p + ta.q.rotate(f1.p);
                let pb = tb.p + tb.q.rotate(f2.p);
                let world_axis = ta.q.rotate(axis_a);
                let (speed, max_effort) = if m.stiffness > 0.0 {
                    let current = (pb - pa).dot(world_axis);
                    let err = m.target_pos * inv_ppm - current;
                    let speed =
                        m.target_vel * inv_ppm + err * (m.stiffness / m.damping.max(1.0)).min(60.0);
                    (speed, m.max_force * inv_ppm)
                } else if m.damping > 0.0 {
                    let va = self
                        .storage
                        .world()
                        .velocity_at_point(body_a, pa)
                        .unwrap_or(BxVec2::ZERO);
                    let vb = self
                        .storage
                        .world()
                        .velocity_at_point(body_b, pb)
                        .unwrap_or(BxVec2::ZERO);
                    let rel_vel_scene = (vb - va).dot(world_axis) * self.pixels_per_meter;
                    let effort =
                        (m.damping * (m.target_vel - rel_vel_scene).abs()).min(m.max_force);
                    (m.target_vel * inv_ppm, effort * inv_ppm)
                } else {
                    (m.target_vel * inv_ppm, m.max_force * inv_ppm)
                };
                Some(JointDrive2d { speed, max_effort })
            }
            _ => None,
        }
    }

    fn insert_joint(
        &mut self,
        joint: Joint2d,
        motor: Option<JointMotor2d>,
        order: EntityOrderKey,
    ) -> Result<BaryxJointEntry, PhysicsError2d> {
        if joint.first == joint.second {
            return Err(PhysicsError2d::JointSameBody);
        }
        let entry_a = self
            .bodies
            .get(&joint.first)
            .filter(|b| !b.parked)
            .ok_or(PhysicsError2d::JointBodyUnavailable(joint.first))?;
        let entry_b = self
            .bodies
            .get(&joint.second)
            .filter(|b| !b.parked)
            .ok_or(PhysicsError2d::JointBodyUnavailable(joint.second))?;
        let body_a = entry_a.body_id;
        let body_b = entry_b.body_id;
        let mass_ver_a = entry_a.mass_version;
        let mass_ver_b = entry_b.mass_version;

        let f1 = self
            .to_world_tf(joint.first_frame)
            .map_err(|_| PhysicsError2d::InvalidJoint)?;
        let f2 = self
            .to_world_tf(joint.second_frame)
            .map_err(|_| PhysicsError2d::InvalidJoint)?;
        // Align frames: `q_a * q_f1 == q_b * q_f2` => `angle_b - angle_a == f1.rot - f2.rot`.
        let ref_angle = joint.first_frame.rotation - joint.second_frame.rotation;
        let inv_ppm = self.inv_ppm();
        let inv_ppm2 = inv_ppm * inv_ppm;

        if let Some(m) = motor
            && (!m.target_pos.is_finite()
                || !m.target_vel.is_finite()
                || ![m.stiffness, m.damping, m.max_force]
                    .into_iter()
                    .all(nonnegative_finite))
        {
            return Err(PhysicsError2d::InvalidJoint);
        }

        let mut hertz = 0.0;
        let mut damping_ratio = 1.0;

        let kind = match joint.kind {
            JointKind2d::Fixed => {
                if motor.is_some() {
                    return Err(PhysicsError2d::InvalidJoint);
                }
                BxJointKind2d::Weld {
                    local_anchor_a: f1.p,
                    local_anchor_b: f2.p,
                    reference_angle: ref_angle,
                }
            }
            JointKind2d::Revolute { limits } => {
                let (enable_limit, lower_angle, upper_angle) = match limits {
                    Some([min, max]) => {
                        if !min.is_finite() || !max.is_finite() || min > max {
                            return Err(PhysicsError2d::InvalidJoint);
                        }
                        (true, min, max)
                    }
                    None => (false, 0.0, 0.0),
                };
                let (enable_motor, motor_speed, max_motor_torque) = if let Some(m) = motor {
                    if m.stiffness > 0.0 {
                        let qa = self
                            .storage
                            .world()
                            .body_transform(body_a)
                            .map(|t| from_bx_rot2(t.q))
                            .unwrap_or(0.0);
                        let qb = self
                            .storage
                            .world()
                            .body_transform(body_b)
                            .map(|t| from_bx_rot2(t.q))
                            .unwrap_or(0.0);
                        let current = qb - qa - ref_angle;
                        let mut err = (m.target_pos - current) % TAU;
                        if err > PI {
                            err -= TAU;
                        } else if err < -PI {
                            err += TAU;
                        }
                        let speed =
                            m.target_vel + err * (m.stiffness / m.damping.max(1.0)).min(60.0);
                        (true, speed, m.max_force * inv_ppm2)
                    } else if m.damping > 0.0 {
                        let wa = self
                            .storage
                            .world()
                            .body_velocity(body_a)
                            .map_or(0.0, |(_, w)| w);
                        let wb = self
                            .storage
                            .world()
                            .body_velocity(body_b)
                            .map_or(0.0, |(_, w)| w);
                        let effort =
                            (m.damping * (m.target_vel - (wb - wa)).abs()).min(m.max_force);
                        (true, m.target_vel, effort * inv_ppm2)
                    } else {
                        (true, m.target_vel, m.max_force * inv_ppm2)
                    }
                } else {
                    (false, 0.0, 0.0)
                };
                BxJointKind2d::Revolute {
                    local_anchor_a: f1.p,
                    local_anchor_b: f2.p,
                    reference_angle: ref_angle,
                    enable_limit,
                    lower_angle,
                    upper_angle,
                    enable_motor,
                    motor_speed,
                    max_motor_torque,
                }
            }
            JointKind2d::Prismatic { limits } => {
                let (enable_limit, lower_translation, upper_translation) = match limits {
                    Some([min, max]) => {
                        if !min.is_finite() || !max.is_finite() || min > max {
                            return Err(PhysicsError2d::InvalidJoint);
                        }
                        (true, min * inv_ppm, max * inv_ppm)
                    }
                    None => (false, 0.0, 0.0),
                };
                let axis_a = f1.q.rotate(BxVec2::X);
                let (enable_motor, motor_speed, max_motor_force) = if let Some(m) = motor {
                    let ta = self
                        .storage
                        .world()
                        .body_transform(body_a)
                        .unwrap_or_default();
                    let tb = self
                        .storage
                        .world()
                        .body_transform(body_b)
                        .unwrap_or_default();
                    let pa = ta.p + ta.q.rotate(f1.p);
                    let pb = tb.p + tb.q.rotate(f2.p);
                    let world_axis = ta.q.rotate(axis_a);
                    if m.stiffness > 0.0 {
                        let current = (pb - pa).dot(world_axis);
                        let err = m.target_pos * inv_ppm - current;
                        let speed = m.target_vel * inv_ppm
                            + err * (m.stiffness / m.damping.max(1.0)).min(60.0);
                        (true, speed, m.max_force * inv_ppm)
                    } else if m.damping > 0.0 {
                        let va = self
                            .storage
                            .world()
                            .velocity_at_point(body_a, pa)
                            .unwrap_or(BxVec2::ZERO);
                        let vb = self
                            .storage
                            .world()
                            .velocity_at_point(body_b, pb)
                            .unwrap_or(BxVec2::ZERO);
                        let rel_vel_scene = (vb - va).dot(world_axis) * self.pixels_per_meter;
                        let effort =
                            (m.damping * (m.target_vel - rel_vel_scene).abs()).min(m.max_force);
                        (true, m.target_vel * inv_ppm, effort * inv_ppm)
                    } else {
                        (true, m.target_vel * inv_ppm, m.max_force * inv_ppm)
                    }
                } else {
                    (false, 0.0, 0.0)
                };
                BxJointKind2d::Prismatic {
                    local_anchor_a: f1.p,
                    local_anchor_b: f2.p,
                    local_axis_a: axis_a,
                    reference_angle: ref_angle,
                    enable_limit,
                    lower_translation,
                    upper_translation,
                    enable_motor,
                    motor_speed,
                    max_motor_force,
                }
            }
            JointKind2d::Spring {
                rest_length,
                stiffness,
                damping,
            } => {
                if motor.is_some()
                    || !positive_finite(rest_length)
                    || !positive_finite(stiffness)
                    || !nonnegative_finite(damping)
                {
                    return Err(PhysicsError2d::InvalidJoint);
                }
                let inv_mass = |entry: &BaryxBodyEntry| {
                    if entry.motion == RigidBodyMode::Dynamic && entry.cached_mass > 0.0 {
                        1.0 / entry.cached_mass
                    } else {
                        0.0
                    }
                };
                let inv_sum =
                    inv_mass(&self.bodies[&joint.first]) + inv_mass(&self.bodies[&joint.second]);
                let eff_mass = if inv_sum > 0.0 {
                    (1.0 / inv_sum).max(1.0e-3)
                } else {
                    1.0
                };
                let omega = (stiffness / eff_mass).sqrt();
                hertz = (omega / TAU).clamp(0.01, 120.0);
                damping_ratio = (damping / (2.0 * (stiffness * eff_mass).sqrt())).clamp(0.0, 10.0);
                let scaled_rest = rest_length * inv_ppm;
                BxJointKind2d::Distance {
                    local_anchor_a: f1.p,
                    local_anchor_b: f2.p,
                    length: scaled_rest,
                    min_length: scaled_rest,
                    max_length: scaled_rest,
                }
            }
        };

        let desc = BxJointDesc2d {
            body_a,
            body_b,
            kind,
            hertz,
            damping_ratio,
            collide_connected: joint.contacts_enabled,
            break_force: None,
            break_torque: None,
            break_impulse: None,
            limit_spring: None,
            user_data: 0,
        };
        let joint_id = self
            .storage
            .world_mut()
            .create_joint(desc)
            .map_err(|_| PhysicsError2d::InvalidJoint)?;
        Ok(BaryxJointEntry {
            order,
            spec: joint,
            motor,
            joint_id,
            body_a,
            body_b,
            mass_ver_a,
            mass_ver_b,
        })
    }

    fn close_contacts_for(&mut self, entity: Entity) {
        self.close_contacts_matching(entity, |_, _| true);
    }

    fn close_contacts_matching(
        &mut self,
        entity: Entity,
        close: impl Fn(&BaryxBodyEntry, bool) -> bool,
    ) {
        let mut pairs: Vec<ContactPair<Vec2>> = self
            .active_contacts
            .values()
            .copied()
            .filter(|pair| {
                let other = if pair.a == entity {
                    pair.b
                } else if pair.b == entity {
                    pair.a
                } else {
                    return false;
                };
                self.bodies
                    .get(&other)
                    .is_none_or(|entry| close(entry, pair.is_sensor))
            })
            .collect();
        pairs.sort_unstable_by_key(|pair| {
            (
                self.body_order_key(pair.a),
                self.body_order_key(pair.b),
                pair.is_sensor,
            )
        });
        for pair in pairs {
            self.active_shape_pairs
                .remove(&(pair.a, pair.b, pair.is_sensor));
            self.pending_rebase_contacts
                .extend(self.active_contacts.transition(pair, false));
        }
    }

    fn park_body(&mut self, entity: Entity) {
        self.close_contacts_for(entity);
        self.zero_mask_entities.remove(&entity);
        self.one_way_passages.remove(&entity);
        self.solver_passages.retain(|&(owner, _)| owner != entity);
        self.retire_one_way_platform(entity);
        if let Some(entry) = self.bodies.get_mut(&entity) {
            entry.parked = true;
            entry.user_force = Vec2::ZERO;
            entry.user_torque = 0.0;
            entry.last_velocity = None;
            if entry.motion != RigidBodyMode::Static
                && self.storage.world().is_body_enabled(entry.body_id) == Some(true)
            {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .set_body_velocity(entry.body_id, BxVec2::ZERO, 0.0)
                );
            }
            // All dynamic bodies are created with Baryx's default sleep capability.
            if entry.motion == RigidBodyMode::Dynamic
                && self.storage.world().is_body_enabled(entry.body_id) == Some(true)
            {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .set_body_sleeping(entry.body_id, true)
                );
            }
            checked_native!(
                self,
                self.storage
                    .world_mut()
                    .set_body_enabled(entry.body_id, false)
            );
        }
    }

    fn retire_one_way_platform_state(
        solver_passages: &mut BTreeSet<(Entity, Entity)>,
        one_way_passages: &mut BTreeMap<Entity, BTreeMap<Entity, BaryxCharPassage>>,
        one_way_exits: &mut BTreeSet<(Entity, Entity)>,
        platform: Entity,
    ) {
        let mut solver_ended = Vec::new();
        solver_passages.retain(|&(owner, plat)| {
            if plat == platform {
                solver_ended.push((owner, plat));
                false
            } else {
                true
            }
        });
        one_way_exits.extend(solver_ended);
        for (&owner, platforms) in one_way_passages.iter_mut() {
            if let Some(p) = platforms.remove(&platform)
                && p.explicit
            {
                one_way_exits.insert((owner, platform));
            }
        }
        one_way_passages.retain(|_, m| !m.is_empty());
    }

    fn retire_one_way_platform(&mut self, platform: Entity) {
        Self::retire_one_way_platform_state(
            &mut self.solver_passages,
            &mut self.one_way_passages,
            &mut self.one_way_exits,
            platform,
        );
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
        if let Some(entry) = self.bodies.get(&entity) {
            checked_native!(self, self.storage.world_mut().destroy_body(entry.body_id));
        }
        self.retire_body_metadata(entity);
    }

    fn retire_body_metadata(&mut self, entity: Entity) {
        self.close_contacts_for(entity);
        self.zero_mask_entities.remove(&entity);
        self.posture_residuals.remove(&entity);
        self.one_way_passages.remove(&entity);
        self.solver_passages.retain(|&(owner, _)| owner != entity);
        self.retire_one_way_platform(entity);
        if let Some(entry) = self.bodies.remove(&entity) {
            self.retired_order.insert(entity, entry.order);
            self.body_entities.remove(&entry.body_id);
            if let Some(col) = &entry.collider {
                for mounted in &col.shapes {
                    self.shape_entities.remove(&mounted.id);
                }
            }
        }
    }

    fn collect_active_areas(
        &mut self,
        inputs: &Query<(Entity, &PhysicsArea2d)>,
    ) -> Vec<(Entity, PhysicsArea2d)> {
        self.areas.errors.clear();
        let mut active = Vec::new();
        for (entity, settings) in inputs.iter() {
            if !settings.is_valid() {
                self.areas
                    .errors
                    .insert(entity, PhysicsError2d::InvalidPhysicsArea);
                continue;
            }
            let has_sensor = self
                .bodies
                .get(&entity)
                .and_then(|b| b.collider.as_ref())
                .is_some_and(|c| c.sensor);
            if !has_sensor {
                self.areas
                    .errors
                    .insert(entity, PhysicsError2d::AreaRequiresSensor);
                continue;
            }
            if settings.enabled {
                active.push((entity, *settings));
            }
        }
        active.sort_unstable_by_key(|(entity, settings)| {
            (Reverse(settings.priority), self.body_order_key(*entity))
        });
        active
    }

    fn apply_areas(
        &mut self,
        active: &[(Entity, PhysicsArea2d)],
        _dt: f32,
        _substeps: u32,
        messages: &mut Vec<PhysicsAreaEvent2d>,
    ) -> EntityHashMap<(f32, f32, f32)> {
        let mut hits: Vec<(Entity, usize)> = Vec::new();
        self.sample_areas(active, messages, Some(&mut hits));
        hits.sort_unstable_by_key(|&(body, area_idx)| (self.body_order_key(body), body, area_idx));

        let mut overrides = EntityHashMap::default();
        let mut next_applied = BTreeMap::new();
        for group in hits.chunk_by(|a, b| a.0 == b.0) {
            let body_entity = group[0].0;
            let Some(entry) = self.bodies.get(&body_entity) else {
                continue;
            };
            if entry.parked || entry.motion != RigidBodyMode::Dynamic {
                continue;
            }
            let body_id = entry.body_id;
            let Some(body_tf) = self.storage.world().body_transform(body_id) else {
                continue;
            };
            let world_com = (self.from_world_vec(body_tf.p)
                + from_bx_vec2(body_tf.q.rotate(to_bx_vec2(entry.cached_local_com))))
            .as_dvec2();
            let body_bounds = self.body_world_aabb(entry, body_tf);
            let unit_area = entry.collider.as_ref().map_or(0.0, |c| match &c.spec {
                ColliderSpec::Primitive(p) => BaryxShape2d::from_collider(p)
                    .map(|s| s.unit_mass_properties().0)
                    .unwrap_or(0.0),
                ColliderSpec::Compound(c) => c
                    .inner
                    .baryx_compound(c.parts())
                    .map(|s| s.unit_mass_properties().0)
                    .unwrap_or(0.0),
            });

            let mut gravity = AreaProperty::default();
            let mut linear = AreaProperty::default();
            let mut angular = AreaProperty::default();
            let mut wind = Vec2::ZERO.as_dvec2();
            let mut fluid_effects = FluidEffects::default();

            for &(_, area_idx) in group {
                let (area_entity, settings) = active[area_idx];
                let Some(area_entry) = self.bodies.get(&area_entity) else {
                    continue;
                };
                let Some(area_tf) = self.storage.world().body_transform(area_entry.body_id) else {
                    continue;
                };
                if gravity.accepts(settings.gravity_mode)
                    && (settings.gravity.is_some() || settings.point_gravity.is_some())
                {
                    let mut accel = settings.gravity.unwrap_or_default().as_dvec2();
                    if let Some(point) = settings.point_gravity {
                        let right = from_bx_vec2(area_tf.q.rotate(BxVec2::X)).as_dvec2();
                        let offset = point.center_offset.as_dvec2();
                        let center = self.from_world_vec(area_tf.p).as_dvec2()
                            + right * offset.x
                            + right.perp() * offset.y;
                        let dir = center - world_com;
                        let dist = dir.length();
                        if dist > 0.0 {
                            accel += dir / dist
                                * point_acceleration(
                                    point.strength,
                                    point.unit_distance,
                                    point.min_distance,
                                    dist,
                                );
                        }
                    }
                    gravity.contribute(settings.gravity_mode, accel);
                }
                if let Some(d) = settings.linear_damping {
                    linear.contribute(settings.linear_damping_mode, f64::from(d));
                }
                if let Some(d) = settings.angular_damping {
                    angular.contribute(settings.angular_damping_mode, f64::from(d));
                }
                wind += settings.wind_acceleration.as_dvec2();
                if let Some(fluid) = settings.buoyancy {
                    let surface = fluid
                        .surface_y
                        .unwrap_or_else(|| self.body_world_aabb(area_entry, area_tf).max.y);
                    let fraction =
                        submerged_fraction(body_bounds.min.y, body_bounds.max.y, surface);
                    fluid_effects.contribute(
                        fraction,
                        fluid.fluid_density,
                        fluid.linear_drag,
                        fluid.angular_drag,
                    );
                }
            }

            let authored_scale = entry.gravity_scale;
            let (authored_lin, authored_ang) = entry.damping;
            let baseline = self.gravity.as_dvec2() * f64::from(authored_scale);
            let resolved = gravity.resolve(baseline);
            let body_mass = f64::from(entry.cached_mass);
            let mut extra_force = (resolved.unwrap_or_default() + wind) * body_mass;
            extra_force =
                fluid_effects.apply_buoyancy(extra_force, resolved.unwrap_or(baseline), || {
                    f64::from(unit_area)
                });
            let [lin_damp, ang_damp] =
                fluid_effects.resolve_damping(linear, angular, [authored_lin, authored_ang]);
            let next_scale = if resolved.is_some() {
                0.0
            } else {
                authored_scale
            };
            let force_vec = extra_force.as_vec2();
            if !force_vec.is_finite() || !lin_damp.is_finite() || !ang_damp.is_finite() {
                self.areas
                    .errors
                    .insert(body_entity, PhysicsError2d::InvalidAreaEffect);
                continue;
            }
            let effect = (next_scale, lin_damp, ang_damp, force_vec);
            if next_scale != authored_scale
                || lin_damp != authored_lin
                || ang_damp != authored_ang
                || force_vec != Vec2::ZERO
            {
                if force_vec != Vec2::ZERO {
                    checked_native!(
                        self,
                        self.storage.world_mut().apply_force(
                            body_id,
                            to_bx_vec2(force_vec * self.pixels_per_meter.recip())
                        )
                    );
                }
                overrides.insert(body_entity, (next_scale, lin_damp, ang_damp));
                next_applied.insert(body_entity, effect);
            }
        }

        // Wake bodies that left areas.
        for &entity in self.areas.applied.keys() {
            if !next_applied.contains_key(&entity)
                && let Some(entry) = self.bodies.get(&entity)
                && !entry.parked
                && entry.motion == RigidBodyMode::Dynamic
            {
                checked_native!(self, self.storage.world_mut().wake_body(entry.body_id));
            }
        }
        self.areas.applied = next_applied;
        overrides
    }

    fn sample_areas(
        &mut self,
        areas: &[(Entity, PhysicsArea2d)],
        messages: &mut Vec<PhysicsAreaEvent2d>,
        mut hits: Option<&mut Vec<(Entity, usize)>>,
    ) {
        let mut overlap_buf = Vec::new();
        for (idx, &(area_entity, settings)) in areas.iter().enumerate() {
            let Some(area_entry) = self.bodies.get(&area_entity) else {
                continue;
            };
            if area_entry.parked {
                continue;
            }
            let Some(area_col) = &area_entry.collider else {
                continue;
            };
            let Some(area_tf) = self.storage.world().body_transform(area_entry.body_id) else {
                continue;
            };
            let filter = QueryFilter2d {
                collision: to_bx_filter(area_col.groups),
                exclude_body: Some(area_entry.body_id),
                sensor_mode: SensorMode::Exclude,
                body_types: 1 << (BodyType::Dynamic as u8),
                ..QueryFilter2d::ALL
            };
            let mut seen_bodies = EntityHashSet::default();
            for mounted in &area_col.shapes {
                let Some(desc) = self.storage.world().shape(mounted.id) else {
                    continue;
                };
                let tf = compose_tf2(area_tf, desc.local_transform);
                overlap_buf.clear();
                let query =
                    self.storage
                        .world()
                        .overlap_shape(&desc.shape, tf, filter, &mut overlap_buf);
                checked_native!(self, query);
                if query.is_ok() {
                    for &hit_sid in &overlap_buf {
                        let Some(&body_entity) = self.shape_entities.get(&hit_sid) else {
                            continue;
                        };
                        let Some(body_entry) = self.bodies.get(&body_entity) else {
                            continue;
                        };
                        let body_layers = body_entry
                            .collider
                            .as_ref()
                            .map_or(CollisionGroups2d::default(), |c| c.groups);
                        if body_layers.memberships.0 & settings.affected_layers.0 == 0 {
                            continue;
                        }
                        if seen_bodies.insert(body_entity) {
                            self.areas.overlaps.sample(area_entity, body_entity);
                            if let Some(out) = hits.as_deref_mut() {
                                out.push((body_entity, idx));
                            }
                        }
                    }
                }
            }
        }
        let bodies = &self.bodies;
        let retired = &self.retired_order;
        let order = |entity| {
            bodies
                .get(&entity)
                .map(|entry| entry.order)
                .or_else(|| retired.get(&entity).copied())
                .unwrap_or((EntityOrderKey::Runtime(entity), None))
        };
        self.areas.overlaps.finish_sample(
            |area, body| (order(area), order(body)),
            |area, body, entered| {
                messages.push(if entered {
                    PhysicsAreaEvent2d::Entered { area, body }
                } else {
                    PhysicsAreaEvent2d::Exited { area, body }
                });
            },
        );
    }

    fn body_world_aabb(&self, entry: &BaryxBodyEntry, tf: Transform2) -> Aabb2 {
        let mut min = BxVec2::new(f32::INFINITY, f32::INFINITY);
        let mut max = BxVec2::new(f32::NEG_INFINITY, f32::NEG_INFINITY);
        if let Some(col) = &entry.collider {
            for mounted in &col.shapes {
                if let Some(desc) = self.storage.world().shape(mounted.id) {
                    let b = desc
                        .shape
                        .compute_aabb(compose_tf2(tf, desc.local_transform));
                    min = BxVec2::new(min.x.min(b.min.x), min.y.min(b.min.y));
                    max = BxVec2::new(max.x.max(b.max.x), max.y.max(b.max.y));
                }
            }
        }
        let ppm = self.pixels_per_meter;
        if !min.is_finite() {
            Aabb2 {
                min: tf.p * ppm,
                max: tf.p * ppm,
            }
        } else {
            Aabb2 {
                min: min * ppm,
                max: max * ppm,
            }
        }
    }

    fn publish_events(&mut self, dt: f32, messages: &mut PhysicsMessages2d<'_>) {
        let mut transitions = std::mem::take(&mut self.pending_rebase_contacts);
        let ppm = self.pixels_per_meter;

        // Snapshot contact geometry (all non-sensor manifolds) for ContactEvent2d, and accumulate
        // awake-only solved impulses/vector forces for ImpactEvent2d / ContactForceEvent2d.
        #[derive(Clone, Copy)]
        struct PairForceAccum2d {
            point: Vec2,
            strongest_normal: Vec2,
            force_vec: Vec2,
            total_n: f32,
            max_n: f32,
            total_t: f32,
        }
        let mut manifold_geom: HashMap<(Entity, Entity), (Vec2, Vec2, f32)> = HashMap::new();
        let mut active_forces: HashMap<(Entity, Entity), PairForceAccum2d> = HashMap::new();
        self.storage.world().visit_contact_manifolds(|sa, sb, m| {
            let (Some(&ea), Some(&eb)) =
                (self.shape_entities.get(&sa), self.shape_entities.get(&sb))
            else {
                return;
            };
            if self.is_sensor_entity(ea) || self.is_sensor_entity(eb) {
                return;
            }
            let (a, b, sign) = if self.body_order_key(ea) <= self.body_order_key(eb) {
                (ea, eb, 1.0)
            } else {
                (eb, ea, -1.0)
            };
            let normal = from_bx_vec2(m.normal) * sign;
            let mut manifold_n = 0.0f32;
            let mut manifold_max_n = 0.0f32;
            let mut manifold_t = 0.0f32;
            let mut best_point = Vec2::ZERO;
            let mut best_pen = 0.0f32;
            for p in m.points() {
                let pen = (-p.separation).max(0.0) * ppm;
                let n_imp = p.normal_impulse * ppm;
                let t_imp = p.tangent_impulse.abs() * ppm;
                manifold_n += n_imp;
                manifold_t += t_imp;
                if n_imp >= manifold_max_n {
                    manifold_max_n = n_imp;
                    best_point = from_bx_vec2(p.point) * ppm;
                    best_pen = best_pen.max(pen);
                }
            }
            if !m.points().is_empty() && best_point == Vec2::ZERO {
                best_point = from_bx_vec2(m.points()[0].point) * ppm;
            }
            manifold_geom
                .entry((a, b))
                .and_modify(|geom| {
                    if best_pen > geom.2 {
                        geom.0 = best_point;
                        geom.1 = normal;
                        geom.2 = best_pen;
                    }
                })
                .or_insert((best_point, normal, best_pen));

            // Exclude sleeping / non-participating cached manifolds from current-step forces.
            let awake_a = self.bodies.get(&ea).is_some_and(|e| {
                e.motion != RigidBodyMode::Static
                    && self
                        .storage
                        .world()
                        .is_body_awake(e.body_id)
                        .unwrap_or(false)
            });
            let awake_b = self.bodies.get(&eb).is_some_and(|e| {
                e.motion != RigidBodyMode::Static
                    && self
                        .storage
                        .world()
                        .is_body_awake(e.body_id)
                        .unwrap_or(false)
            });
            if !(awake_a || awake_b) {
                return;
            }
            let entry = active_forces.entry((a, b)).or_insert(PairForceAccum2d {
                point: best_point,
                strongest_normal: normal,
                force_vec: Vec2::ZERO,
                total_n: 0.0,
                max_n: 0.0,
                total_t: 0.0,
            });
            if manifold_max_n > entry.max_n {
                entry.point = best_point;
                entry.strongest_normal = normal;
                entry.max_n = manifold_max_n;
            }
            entry.force_vec += normal * manifold_n;
            entry.total_n += manifold_n;
            entry.total_t += manifold_t;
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
            let (a, b) = if self.body_order_key(ea) <= self.body_order_key(eb) {
                (ea, eb)
            } else {
                (eb, ea)
            };
            let shape_pair = canonical_shape_pair_2d(ev.shape_a, ev.shape_b);
            let (point, normal, penetration) =
                manifold_geom.get(&(a, b)).copied().unwrap_or_else(|| {
                    let pa = self
                        .storage
                        .world()
                        .body_transform(ev.body_a)
                        .map_or(Vec2::ZERO, |t| self.from_world_vec(t.p));
                    let pb = self
                        .storage
                        .world()
                        .body_transform(ev.body_b)
                        .map_or(Vec2::ZERO, |t| self.from_world_vec(t.p));
                    ((pa + pb) * 0.5, Vec2::ZERO, 0.0)
                });
            match ev.kind {
                ContactEventKind::Begin => {
                    if self.is_sensor_entity(ea) || self.is_sensor_entity(eb) {
                        continue;
                    }
                    let set = self.active_shape_pairs.entry((a, b, false)).or_default();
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
                    // A pending solver End must not retire the newly probed kinematic pair.
                    if self.kinematic_solid_pair(a, b) {
                        continue;
                    }
                    // Track End by recorded active solid shape-pair rather than current sensor flag
                    // so solid-to-sensor switches never lose their closing transition, and partial
                    // compound sub-shape separation never prematurely ends the entity contact.
                    let mut ended = false;
                    if let Some(set) = self.active_shape_pairs.get_mut(&(a, b, false)) {
                        set.remove(&shape_pair);
                        if set.is_empty() {
                            self.active_shape_pairs.remove(&(a, b, false));
                            ended = true;
                        }
                    }
                    if ended {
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
                    if self.is_sensor_entity(ea) || self.is_sensor_entity(eb) {
                        continue;
                    }
                    // `baryx-2d` reports `Hit.normal_impulse` as the peak substep-summed impact
                    // impulse while `visit_contact_manifolds` retains the final substep's impulse;
                    // promote the pair's vector impulse when a high-speed bounce exceeds it.
                    let scaled_imp = normal_impulse * ppm;
                    if scaled_imp > 0.0
                        && let Some(entry) = active_forces.get_mut(&(a, b))
                        && scaled_imp > entry.total_n
                    {
                        if entry.total_n > 0.0 {
                            let ratio = scaled_imp / entry.total_n;
                            entry.force_vec *= ratio;
                            if (entry.total_n - entry.max_n).abs() > 1.0e-6 {
                                entry.max_n *= ratio;
                            } else {
                                entry.max_n = scaled_imp;
                            }
                        } else {
                            entry.force_vec = entry.strongest_normal * scaled_imp;
                            entry.max_n = scaled_imp;
                        }
                        entry.total_n = scaled_imp;
                    }
                }
            }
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
            let (a, b) = if self.body_order_key(ea) <= self.body_order_key(eb) {
                (ea, eb)
            } else {
                (eb, ea)
            };
            let shape_pair = canonical_shape_pair_2d(ev.sensor_shape, ev.visitor_shape);
            if ev.entered {
                let set = self.active_shape_pairs.entry((a, b, true)).or_default();
                let was_empty = set.is_empty();
                set.insert(shape_pair);
                if !was_empty {
                    continue;
                }
                let (mut point, mut normal, mut penetration) = {
                    let pa = self
                        .storage
                        .world()
                        .body_transform(ev.sensor_body)
                        .map_or(Vec2::ZERO, |t| self.from_world_vec(t.p));
                    let pb = self
                        .storage
                        .world()
                        .body_transform(ev.visitor_body)
                        .map_or(Vec2::ZERO, |t| self.from_world_vec(t.p));
                    ((pa + pb) * 0.5, Vec2::ZERO, 0.0)
                };
                if let (Some(sa_desc), Some(sb_desc), Some(tfa), Some(tfb)) = (
                    self.storage.world().shape(ev.sensor_shape),
                    self.storage.world().shape(ev.visitor_shape),
                    self.storage.world().body_transform(ev.sensor_body),
                    self.storage.world().body_transform(ev.visitor_body),
                ) {
                    let m = collide_shapes_2d(
                        &sa_desc.shape,
                        compose_tf2(tfa, sa_desc.local_transform),
                        &sb_desc.shape,
                        compose_tf2(tfb, sb_desc.local_transform),
                        0.0,
                    );
                    if let Some(best) = m
                        .points()
                        .iter()
                        .min_by(|x, y| x.separation.total_cmp(&y.separation))
                    {
                        let sign = if a == ea { 1.0 } else { -1.0 };
                        point = from_bx_vec2(best.point) * ppm;
                        normal = from_bx_vec2(m.normal) * sign;
                        penetration = (-best.separation).max(0.0) * ppm;
                    }
                }
                let pair = ContactPair {
                    a,
                    b,
                    point,
                    normal,
                    penetration,
                    is_sensor: true,
                };
                transitions.extend(self.active_contacts.transition(pair, true));
            } else {
                let mut exited = false;
                if let Some(set) = self.active_shape_pairs.get_mut(&(a, b, true)) {
                    set.remove(&shape_pair);
                    if set.is_empty() {
                        self.active_shape_pairs.remove(&(a, b, true));
                        exited = true;
                    }
                }
                if exited {
                    let pa = self
                        .storage
                        .world()
                        .body_transform(ev.sensor_body)
                        .map_or(Vec2::ZERO, |t| self.from_world_vec(t.p));
                    let pb = self
                        .storage
                        .world()
                        .body_transform(ev.visitor_body)
                        .map_or(Vec2::ZERO, |t| self.from_world_vec(t.p));
                    let pair = ContactPair {
                        a,
                        b,
                        point: (pa + pb) * 0.5,
                        normal: Vec2::ZERO,
                        penetration: 0.0,
                        is_sensor: true,
                    };
                    transitions.extend(self.active_contacts.transition(pair, false));
                }
            }
        }

        let ordered_transitions =
            nara_physics::drain_contact_transitions(&mut transitions, |entity| {
                self.body_order_key(entity)
            });
        messages.write_contacts(ordered_transitions);

        // Emit ImpactEvent2d & ContactForceEvent2d for active awake solved solid manifolds.
        if dt > 0.0 {
            let mut force_pairs: Vec<_> = active_forces.into_iter().collect();
            force_pairs.sort_unstable_by_key(|&((a, b), _)| {
                (self.body_order_key(a), self.body_order_key(b))
            });
            for ((a, b), accum) in force_pairs {
                if accum.max_n > 0.0 {
                    messages.impacts.write(ImpactEvent2d {
                        a,
                        b,
                        point: accum.point,
                        normal: accum.strongest_normal,
                        total_normal_impulse: accum.total_n,
                        max_normal_impulse: accum.max_n,
                        total_tangent_impulse: accum.total_t,
                    });
                }
                if accum.total_n > 0.0 {
                    let total_force = accum.force_vec / dt;
                    let total_mag = accum.total_n / dt;
                    let max_mag = accum.max_n / dt;
                    messages.forces.write(ContactForceEvent2d {
                        a,
                        b,
                        total_force,
                        total_force_magnitude: total_mag,
                        max_force_direction: accum.strongest_normal,
                        max_force_magnitude: max_mag,
                    });
                }
            }
        }
    }

    pub(crate) fn write_back_dynamic_state(
        &mut self,
        time: &FixedTime,
        state: &mut Query<
            (&mut Transform, Option<&mut Velocity2d>),
            nara_ecs::With<crate::RigidBody2d>,
        >,
    ) {
        #[cfg(feature = "reelback")]
        if self.failure.is_some() {
            return;
        }
        self.committed_tick = time.tick();
        for entity in self.moving_bodies.drain(..) {
            if let Some(entry) = self.bodies.get_mut(&entity)
                && !entry.parked
                && entry.motion != RigidBodyMode::Static
            {
                entry.pose.previous = entry.pose.current;
            }
        }

        let mut candidates: Vec<Entity> = self
            .bodies
            .iter()
            .filter_map(|(&entity, entry)| {
                (!entry.parked && !entry.sync_rolled_back && entry.motion != RigidBodyMode::Static)
                    .then_some(entity)
            })
            .collect();
        candidates.sort_unstable_by_key(|&entity| (self.body_order_key(entity), entity));

        let ppm = self.pixels_per_meter;
        for entity in candidates {
            let Some(entry) = self.bodies.get_mut(&entity) else {
                continue;
            };
            let Ok((mut transform, velocity)) = state.get_mut(entity) else {
                continue;
            };
            let pose = if entry.motion != RigidBodyMode::KinematicPosition {
                let Some(tf) = self.storage.world().body_transform(entry.body_id) else {
                    continue;
                };
                let pose = PhysicsPose2d::new(from_bx_vec2(tf.p) * ppm, from_bx_rot2(tf.q));
                if entry.pose.snap
                    || pose != entry.pose.current
                    || !same_planar_pose(&transform, &entry.accepted)
                {
                    let mut snapshot = *transform;
                    pose.write_transform(&mut snapshot);
                    if transform.set_if_neq(snapshot) {
                        entry.written = Some(TransformWrite {
                            snapshot,
                            tick: transform.last_changed(),
                        });
                    }
                }
                entry.accepted = *transform;
                entry.local_target = pose;
                entry.world_target = pose;
                entry.last_velocity = None;
                if entry.motion == RigidBodyMode::Dynamic
                    && let Some((lin, ang)) = self.storage.world().body_velocity(entry.body_id)
                {
                    let result = Velocity2d {
                        linear: from_bx_vec2(lin) * ppm,
                        angular: ang,
                    };
                    entry.last_velocity = Some(result);
                    if let Some(mut vel_comp) = velocity
                        && *vel_comp != result
                    {
                        *vel_comp = result;
                    }
                }
                pose
            } else {
                entry.local_target
            };
            if entry.pose.commit(pose, time.tick()) {
                self.moving_bodies.push(entity);
            }
        }
    }

    pub(crate) fn restore_physics_transforms(&mut self, world: &mut World) {
        if self.visual_bodies.is_empty() {
            return;
        }
        for entity in self.visual_bodies.drain(..) {
            let Some(entry) = self.bodies.get_mut(&entity) else {
                continue;
            };
            let (Some(visual), Ok(mut actor)) =
                (entry.pose.visual.take(), world.get_entity_mut(entity))
            else {
                continue;
            };
            if actor.contains::<Teleport2d>() {
                continue;
            }
            let Some(mut transform) = actor.get_mut::<Transform>() else {
                continue;
            };
            let mut restored = *transform;
            if restored.translation.x == visual.translation.x {
                restored.translation.x = entry.accepted.translation.x;
            }
            if restored.translation.y == visual.translation.y {
                restored.translation.y = entry.accepted.translation.y;
            }
            if same_rotation(restored.rotation, visual.rotation) {
                restored.rotation = entry.accepted.rotation;
            }
            let wrote = transform.set_if_neq(restored);
            if same_planar_pose(&restored, &entry.accepted) {
                entry.accepted = restored;
                if wrote {
                    entry.written = Some(TransformWrite {
                        snapshot: restored,
                        tick: transform.last_changed(),
                    });
                }
            }
        }
    }

    pub(crate) fn interpolate_physics_transforms(
        &mut self,
        time: &RenderTime,
        fixed: &FixedTime,
        settings: &PhysicsInterpolationSettings,
        transforms: &mut Query<(
            &mut Transform,
            Option<&PhysicsInterpolation>,
            nara_ecs::Has<Teleport2d>,
        )>,
    ) {
        self.visual_bodies.clear();
        for &entity in &self.moving_bodies {
            let Some(entry) = self.bodies.get_mut(&entity) else {
                continue;
            };
            if let Ok((mut transform, mode, teleported)) = transforms.get_mut(entity) {
                let last = entry.pose.visual.unwrap_or(entry.accepted);
                if teleported {
                    entry.pose.visual = None;
                } else if same_planar_pose(&transform, &last) {
                    let mode = mode.copied().unwrap_or(settings.default_mode);
                    let visual = entry
                        .pose
                        .sample(mode, time.interpolation_alpha(), fixed.tick());
                    let mut snapshot = *transform;
                    visual.write_transform(&mut snapshot);
                    if visual.rotation == entry.pose.current.rotation {
                        snapshot.rotation = entry.accepted.rotation;
                    }
                    if visual.translation == entry.pose.current.translation {
                        snapshot.set_xy(entry.accepted.xy());
                    }
                    transform.set_if_neq(snapshot);
                    entry.pose.visual =
                        (!same_planar_pose(&snapshot, &entry.accepted)).then_some(snapshot);
                }
            }
            if entry.pose.visual.is_some() {
                self.visual_bodies.push(entity);
            }
        }
    }

    pub(crate) fn rebase_physics(
        &mut self,
        event: &WorldOriginRebaseEvent,
        poses: &WorldOriginRebasePoses3d,
        roots: &mut SpatialRoots,
        inputs: &mut RebaseInputs,
        contacts: &mut Messages<ContactEvent2d>,
        impacts: &mut Messages<ImpactEvent2d>,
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
        let translate = |entity, point: Vec2| {
            poses
                .translate_position(entity, point.extend(0.0), delta)
                .truncate()
        };
        let translate_snapshot = |entity, snapshot: &mut Transform| {
            snapshot.set_xy(translate(entity, snapshot.xy()));
            snapshot.translation.z += delta.z;
        };
        let translate_contact = |first_entity, second_entity, point: Vec2| {
            let first = translate(first_entity, point);
            let second = translate(second_entity, point);
            if first == second {
                first
            } else {
                first * 0.5 + second * 0.5
            }
        };

        // Save exact pre-rebase poses and sleep state BEFORE `shift_origin` so origin-exempt
        // entities keep bit-exact positions and sleeping bodies stay asleep across rounding.
        let ppm = self.pixels_per_meter;
        let inv_ppm = self.inv_ppm();
        let pre_poses: EntityHashMap<(Transform2, bool)> = self
            .bodies
            .iter()
            .filter_map(|(&entity, entry)| {
                let tf = self.storage.world().body_transform(entry.body_id)?;
                let awake = self
                    .storage
                    .world()
                    .is_body_awake(entry.body_id)
                    .unwrap_or(false);
                Some((entity, (tf, awake)))
            })
            .collect();
        let native_delta = self.to_world_vec(event.delta.truncate());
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

        let mut entities: Vec<Entity> = self.bodies.keys().copied().collect();
        entities.sort_unstable_by_key(|&e| (self.body_order_key(e), e));
        let mut adjusted = Vec::new();
        for entity in entities {
            let Some(entry) = self.bodies.get_mut(&entity) else {
                continue;
            };
            if roots.contains(entity) {
                translate_snapshot(entity, &mut entry.accepted);
                if let Some(write) = &mut entry.written {
                    translate_snapshot(entity, &mut write.snapshot);
                    if let Ok(local) = inputs.transforms.get(entity)
                        && *local == write.snapshot
                    {
                        write.tick = local.last_changed();
                    }
                }
                entry.pose.previous.translation =
                    translate(entity, entry.pose.previous.translation);
                entry.pose.current.translation = translate(entity, entry.pose.current.translation);
                entry.local_target.translation = translate(entity, entry.local_target.translation);
                if let Some(visual) = &mut entry.pose.visual {
                    translate_snapshot(entity, visual);
                }
                if let Some(motor) = &mut entry.pose.character_target {
                    translate_snapshot(entity, &mut motor.before);
                    translate_snapshot(entity, &mut motor.written);
                    motor.target.translation = translate(entity, motor.target.translation);
                }
                if let Some(residual) = self.posture_residuals.get_mut(&entity) {
                    let rounding = poses.root_translation_rounding(entity, event.delta);
                    for (axis, error) in residual.iter_mut().enumerate() {
                        *error -= f64::from(rounding[axis]);
                    }
                }
            }
            entry.world_target.translation = translate(entity, entry.world_target.translation);
            if let Some(axes) = &mut entry.parent_axes {
                axes.translation = translate(entity, axes.translation);
            }
            // Restore exact pre-rebase pose ONLY for bodies whose rebase differs from uniform
            // `shift_origin` (origin-exempt or custom-translated bodies), avoiding 1-ULP `ppm`
            // round-trip teleports on shifted bodies that would drop warm-starts and wake sleepers.
            if let Some(&(old_tf, _was_awake)) = pre_poses.get(&entity) {
                let old_scene = from_bx_vec2(old_tf.p) * ppm;
                let desired_scene = translate(entity, old_scene);
                let expected_shifted = old_scene - event.delta.truncate();
                if desired_scene != expected_shifted {
                    let target_p = if desired_scene == old_scene {
                        old_tf.p
                    } else {
                        to_bx_vec2(desired_scene * inv_ppm)
                    };
                    if self
                        .storage
                        .world()
                        .body_transform(entry.body_id)
                        .is_some_and(|cur_tf| target_p != cur_tf.p)
                    {
                        adjusted.push(entity);
                        checked_native!(
                            self,
                            self.storage.world_mut().set_body_transform(
                                entry.body_id,
                                Transform2 {
                                    p: target_p,
                                    q: old_tf.q,
                                },
                            )
                        );
                        if entry.motion == RigidBodyMode::KinematicPosition {
                            let target_p_kin = to_bx_vec2(entry.world_target.translation * inv_ppm);
                            let target_q_kin = to_bx_rot2(entry.world_target.rotation);
                            if target_p_kin != target_p || target_q_kin != old_tf.q {
                                checked_native!(
                                    self,
                                    self.storage.world_mut().set_kinematic_target(
                                        entry.body_id,
                                        target_p_kin,
                                        target_q_kin,
                                    )
                                );
                            }
                        }
                    }
                }
            }
        }
        // Restore pre-rebase sleep state AFTER all `set_body_transform` calls finish so later
        // adjustments cannot re-wake earlier sleeping neighbors.
        for (&entity, &(_, was_awake)) in &pre_poses {
            if !was_awake
                && let Some(entry) = self.bodies.get(&entity)
                && entry.motion == RigidBodyMode::Dynamic
                // Disabled bodies are already asleep and reject sleep edits.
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
        checked_native!(self, self.storage.world_mut().sync_queries().map(|_| ()));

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
        for (entity, mut force) in &mut inputs.forces {
            let point = translate(entity, force.point);
            if force.point != point {
                force.point = point;
            }
        }
        for (entity, mut impulse) in &mut inputs.impulses {
            let point = translate(entity, impulse.point);
            if impulse.point != point {
                impulse.point = point;
            }
        }
        self.refresh_contacts(Some(&adjusted), &BTreeSet::new());
    }

    fn body_native_aabb(&self, entry: &BaryxBodyEntry) -> Option<Aabb2> {
        let tf = self.storage.world().body_transform(entry.body_id)?;
        let col = entry.collider.as_ref()?;
        let mut min = BxVec2::new(f32::INFINITY, f32::INFINITY);
        let mut max = BxVec2::new(f32::NEG_INFINITY, f32::NEG_INFINITY);
        for mounted in &col.shapes {
            if let Some(desc) = self.storage.world().shape(mounted.id) {
                let b = desc
                    .shape
                    .compute_aabb(compose_tf2(tf, desc.local_transform));
                min = BxVec2::new(min.x.min(b.min.x), min.y.min(b.min.y));
                max = BxVec2::new(max.x.max(b.max.x), max.y.max(b.max.y));
            }
        }
        min.is_finite().then_some(Aabb2 { min, max })
    }

    fn pair_groups_and_joints_allow(&self, a: Entity, b: Entity) -> bool {
        let (Some(ea), Some(eb)) = (self.bodies.get(&a), self.bodies.get(&b)) else {
            return false;
        };
        if ea.parked || eb.parked {
            return false;
        }
        let (Some(ca), Some(cb)) = (ea.collider.as_ref(), eb.collider.as_ref()) else {
            return false;
        };
        if (ca.groups.memberships.0 & cb.groups.filters.0) == 0
            || (cb.groups.memberships.0 & ca.groups.filters.0) == 0
        {
            return false;
        }
        let is_sensor = ca.sensor || cb.sensor;
        if !is_sensor {
            let disabled_by_joint = self.joints.values().any(|j| {
                !j.spec.contacts_enabled
                    && ((j.spec.first == a && j.spec.second == b)
                        || (j.spec.first == b && j.spec.second == a))
            });
            if disabled_by_joint {
                return false;
            }
            if self.solver_passages.contains(&(a, b))
                || self.solver_passages.contains(&(b, a))
                || self
                    .one_way_passages
                    .get(&a)
                    .is_some_and(|m| m.contains_key(&b))
                || self
                    .one_way_passages
                    .get(&b)
                    .is_some_and(|m| m.contains_key(&a))
            {
                return false;
            }
        }
        true
    }

    // Baryx generates solid contacts only when at least one body is dynamic.
    fn kinematic_solid_pair(&self, a: Entity, b: Entity) -> bool {
        let (Some(a), Some(b)) = (self.bodies.get(&a), self.bodies.get(&b)) else {
            return false;
        };
        contact_source(a.motion, b.motion, false) == Some(ContactSource::Kinematic)
    }

    fn one_way_shape(&self, entity: Entity, id: ShapeId) -> Option<OneWayShape> {
        let entry = self.bodies.get(&entity)?;
        let world = self.storage.world();
        let tf = world.body_transform(entry.body_id)?;
        let desc = world.shape(id)?;
        Some((
            entity,
            tf,
            compose_tf2(tf, desc.local_transform),
            desc.shape,
            entry.collider.as_ref()?.one_way,
        ))
    }

    fn visit_pair_geometry(
        &self,
        a: Entity,
        b: Entity,
        slop: f32,
        mut visit: impl FnMut(ShapeId, ShapeId, &baryx_2d::geom::Manifold2d),
    ) {
        let (Some(ea), Some(eb)) = (self.bodies.get(&a), self.bodies.get(&b)) else {
            return;
        };
        let (Some(ca), Some(cb)) = (ea.collider.as_ref(), eb.collider.as_ref()) else {
            return;
        };
        let (Some(tfa), Some(tfb)) = (
            self.storage.world().body_transform(ea.body_id),
            self.storage.world().body_transform(eb.body_id),
        ) else {
            return;
        };
        for ma in &ca.shapes {
            let Some(da) = self.storage.world().shape(ma.id) else {
                continue;
            };
            let wa = compose_tf2(tfa, da.local_transform);
            for mb in &cb.shapes {
                let Some(db) = self.storage.world().shape(mb.id) else {
                    continue;
                };
                let wb = compose_tf2(tfb, db.local_transform);
                let mut m = collide_shapes_2d(&da.shape, wa, &db.shape, wb, slop);
                if m.points().is_empty() {
                    continue;
                }
                // Match the native visitor's body-local anchors for compound shapes.
                for point in m.points_mut() {
                    point.local_anchor_a =
                        da.local_transform.p + da.local_transform.q.rotate(point.local_anchor_a);
                    point.local_anchor_b =
                        db.local_transform.p + db.local_transform.q.rotate(point.local_anchor_b);
                }
                visit(ma.id, mb.id, &m);
            }
        }
    }

    fn collide_entity_pair(
        &self,
        a: Entity,
        b: Entity,
        is_sensor: bool,
        ignored: &BTreeSet<(Entity, Entity)>,
    ) -> Option<(ContactPair<Vec2>, Vec<ShapePairKey2d>)> {
        let slop = if is_sensor {
            0.0
        } else {
            self.storage.world().config().linear_slop
        };
        let ppm = self.pixels_per_meter;
        let mut shape_pairs = Vec::new();
        let mut best: Option<(Vec2, Vec2, f32)> = None;
        let one_way = !is_sensor && (self.is_one_way_entity(a) || self.is_one_way_entity(b));
        let active = self.active_shape_pairs.get(&(a, b, false));
        self.visit_pair_geometry(a, b, slop, |sa, sb, m| {
            if one_way {
                let (Some(first), Some(second)) =
                    (self.one_way_shape(a, sa), self.one_way_shape(b, sb))
                else {
                    return;
                };
                let pair = ContactContext2d {
                    a: (sa, self.bodies[&a].body_id),
                    b: (sb, self.bodies[&b].body_id),
                    normal: m.normal,
                    continuous: false,
                };
                // The active shape pair is the supplement's supported latch. Its lifetime
                // follows the contact through origin shifts and checkpoint restores.
                let supported =
                    active.is_some_and(|pairs| pairs.contains(&canonical_shape_pair_2d(sa, sb)));
                let mut latch = if supported { 3 } else { 0 };
                if BaryxOneWayHooks::suppresses(
                    pair,
                    [&first, &second],
                    &mut latch,
                    false,
                    self.inv_ppm(),
                    ignored,
                    |body, point| {
                        self.body_velocity_at_point_2d(body, point)
                            .unwrap_or_default()
                    },
                ) {
                    return;
                }
            }
            if let Some(deepest) = m
                .points()
                .iter()
                .filter(|p| p.separation <= slop)
                .min_by(|x, y| x.separation.total_cmp(&y.separation))
            {
                shape_pairs.push(canonical_shape_pair_2d(sa, sb));
                let point = from_bx_vec2(deepest.point) * ppm;
                let normal = from_bx_vec2(m.normal);
                let penetration = (-deepest.separation).max(0.0) * ppm;
                if best.is_none_or(|(_, _, prev)| penetration > prev) {
                    best = Some((point, normal, penetration));
                }
            }
        });
        best.map(|(point, normal, penetration)| {
            (
                ContactPair {
                    a,
                    b,
                    point,
                    normal,
                    penetration,
                    is_sensor,
                },
                shape_pairs,
            )
        })
    }

    fn sort_pending_rebase_contacts(&mut self) {
        let bodies = &self.bodies;
        let retired = &self.retired_order;
        let order = |e: Entity| {
            bodies
                .get(&e)
                .map(|b| b.order)
                .or_else(|| retired.get(&e).copied())
                .unwrap_or((EntityOrderKey::Runtime(e), None))
        };
        // Stable sort preserves per-(a, b, is_sensor) chronological enter/exit sequence.
        self.pending_rebase_contacts
            .sort_by_key(|(pair, _)| (order(pair.a), order(pair.b), pair.is_sensor));
    }

    fn refresh_contacts(
        &mut self,
        rebase: Option<&[Entity]>,
        ignored: &BTreeSet<(Entity, Entity)>,
    ) {
        let adjusted = rebase.unwrap_or_default();
        let adjusted_set: EntityHashSet = adjusted.iter().copied().collect();
        // Probe for overlaps involving adjusted/exempt bodies, sensors, or kinematics.
        let mut probe_entities: EntityHashSet = adjusted.iter().copied().collect();
        for (&entity, entry) in &self.bodies {
            if entry.parked
                || (rebase.is_none() && entry.collider.as_ref().is_none_or(|c| c.sensor))
            {
                continue;
            }
            if (rebase.is_some() && entry.collider.as_ref().is_some_and(|c| c.sensor))
                || matches!(
                    entry.motion,
                    RigidBodyMode::KinematicPosition | RigidBodyMode::KinematicVelocity
                )
            {
                probe_entities.insert(entity);
            }
        }
        if rebase.is_none() && probe_entities.is_empty() {
            return;
        }

        // Recheck kinematic solids each step. A rebase also invalidates sensor and
        // cross-domain contacts, but uniformly shifted solids retain their resting state.
        let mut stale = Vec::new();
        let mut updated_active = Vec::new();
        for &pair in self.active_contacts.values() {
            if rebase.is_none() {
                if pair.is_sensor || !self.kinematic_solid_pair(pair.a, pair.b) {
                    continue;
                }
            } else if !pair.is_sensor
                && !adjusted_set.contains(&pair.a)
                && !adjusted_set.contains(&pair.b)
            {
                continue;
            }
            let still_allowed = self.pair_groups_and_joints_allow(pair.a, pair.b);
            if let Some(contact) = still_allowed
                .then(|| self.collide_entity_pair(pair.a, pair.b, pair.is_sensor, ignored))
                .flatten()
            {
                updated_active.push(contact);
            } else {
                stale.push(pair);
            }
        }
        for (pair, shape_pairs) in updated_active {
            self.active_shape_pairs.insert(
                (pair.a, pair.b, pair.is_sensor),
                shape_pairs.into_iter().collect(),
            );
            self.pending_rebase_contacts
                .extend(self.active_contacts.transition(pair, true));
        }
        stale.sort_unstable_by_key(|pair| {
            (
                self.body_order_key(pair.a),
                self.body_order_key(pair.b),
                pair.is_sensor,
            )
        });
        for pair in stale {
            self.active_shape_pairs
                .remove(&(pair.a, pair.b, pair.is_sensor));
            self.pending_rebase_contacts
                .extend(self.active_contacts.transition(pair, false));
        }

        type RebaseOverlapMap =
            HashMap<(Entity, Entity, bool), (ContactPair<Vec2>, Vec<ShapePairKey2d>)>;
        let mut discovered: RebaseOverlapMap = HashMap::new();
        for entity in probe_entities {
            let Some(entry) = self.bodies.get(&entity) else {
                continue;
            };
            if entry.parked {
                continue;
            }
            let Some(col) = entry.collider.as_ref() else {
                continue;
            };
            let Some(bounds) = self.body_native_aabb(entry) else {
                continue;
            };
            let qf = QueryFilter2d {
                collision: to_bx_filter(col.groups),
                exclude_body: Some(entry.body_id),
                sensor_mode: SensorMode::Include,
                ..QueryFilter2d::ALL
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
                if other_entry.parked {
                    continue;
                }
                // Static-static pairs do not emit contact or sensor events.
                if entry.motion == RigidBodyMode::Static
                    && other_entry.motion == RigidBodyMode::Static
                {
                    continue;
                }
                let (a, b) = if self.body_order_key(entity) <= self.body_order_key(other) {
                    (entity, other)
                } else {
                    (other, entity)
                };
                let is_sensor = self.is_sensor_entity(a) || self.is_sensor_entity(b);
                if rebase.is_none()
                    && (is_sensor
                        || !self.kinematic_solid_pair(a, b)
                        || self.active_shape_pairs.contains_key(&(a, b, false)))
                {
                    continue;
                }
                if discovered.contains_key(&(a, b, is_sensor))
                    || !self.pair_groups_and_joints_allow(a, b)
                {
                    continue;
                }
                // Only the solver may establish a new dynamic one-way latch.
                if !is_sensor
                    && !self.kinematic_solid_pair(a, b)
                    && (self.is_one_way_entity(a) || self.is_one_way_entity(b))
                {
                    continue;
                }
                if let Some(contact) = self.collide_entity_pair(a, b, is_sensor, ignored) {
                    discovered.insert((a, b, is_sensor), contact);
                }
            }
        }
        let mut ordered_new: Vec<_> = discovered.into_values().collect();
        ordered_new.sort_unstable_by_key(|(pair, _)| {
            (
                self.body_order_key(pair.a),
                self.body_order_key(pair.b),
                pair.is_sensor,
            )
        });
        for (pair, shape_pairs) in ordered_new {
            self.active_shape_pairs.insert(
                (pair.a, pair.b, pair.is_sensor),
                shape_pairs.into_iter().collect(),
            );
            self.pending_rebase_contacts
                .extend(self.active_contacts.transition(pair, true));
        }
        self.sort_pending_rebase_contacts();
    }

    // ---- Queries ----

    fn query_filter<'a>(
        &self,
        filter: PhysicsQueryFilter2d,
        excluded: &'a mut [BodyId; 4],
    ) -> QueryFilter2d<'a> {
        let mut count = 0;
        for entity in filter.exclude_entities.into_iter().flatten() {
            if let Some(body) = self.bodies.get(&entity) {
                excluded[count] = body.body_id;
                count += 1;
            }
        }
        QueryFilter2d {
            collision: filter.groups.map_or(CollisionFilter::ALL, to_bx_filter),
            exclude_body: filter
                .exclude
                .and_then(|e| self.bodies.get(&e))
                .map(|b| b.body_id),
            sensor_mode: if filter.include_sensors {
                SensorMode::Include
            } else {
                SensorMode::Exclude
            },
            ..QueryFilter2d::ALL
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
            .then_with(|| self.body_order_key(a).cmp(&self.body_order_key(b)))
    }

    fn validate_ray_2d(
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
    ) -> Result<Ray2d, PhysicsError2d> {
        let dir = (direction / direction.abs().max_element())
            .try_normalize()
            .ok_or(PhysicsError2d::InvalidRay)?;
        if !origin.is_finite()
            || !nara_physics::valid_query_distance(max_distance)
            || !(origin + dir * max_distance).is_finite()
        {
            return Err(PhysicsError2d::InvalidRay);
        }
        Ok(Ray2d {
            origin: to_bx_vec2(origin),
            dir: to_bx_vec2(dir),
            max_t: max_distance,
        })
    }

    fn world_ray_2d(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
    ) -> Result<Ray2d, PhysicsError2d> {
        let mut ray = Self::validate_ray_2d(origin, direction, max_distance)?;
        let inv_ppm = self.inv_ppm();
        ray.origin = ray.origin * inv_ppm;
        ray.max_t *= inv_ppm;
        Ok(ray)
    }

    pub(crate) fn cast_ray_with_predicate(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
        filter: PhysicsQueryFilter2d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<Option<RayHit2d>, PhysicsError2d> {
        let ray = self.world_ray_2d(origin, direction, max_distance)?;
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let first = self
            .storage
            .world()
            .cast_ray_with_predicate(ray, qf, |_, body_id| {
                self.body_entities
                    .get(&body_id)
                    .is_some_and(|&e| filter.includes_entity(e) && include(e))
            })
            .map_err(|_| PhysicsError2d::InvalidRay)?;
        let check_zero_mask = filter.groups.is_none() && !self.zero_mask_entities.is_empty();
        if first.is_none() && !check_zero_mask {
            return Ok(None);
        }
        // Check for exact distance ties by collecting all hits at `<= first_scene`.
        let mut best: Option<RayHit2d> = None;
        let mut seen = HashMap::<Entity, RayHit2d>::new();
        if let Some(first) = first {
            let first_scene = ((first.t * f64::from(self.pixels_per_meter)) as f32).next_up();
            let all =
                self.collect_ray_hits(ray, qf, &|e| filter.includes_entity(e) && include(e))?;
            for hit in all {
                if hit.distance <= first_scene {
                    let entry = seen.entry(hit.entity).or_insert(hit);
                    if hit.distance < entry.distance {
                        *entry = hit;
                    }
                }
            }
        }
        if check_zero_mask {
            for hit in self.collect_zero_mask_ray_hits(ray, filter, &include) {
                let entry = seen.entry(hit.entity).or_insert(hit);
                if hit.distance < entry.distance {
                    *entry = hit;
                }
            }
        }
        for hit in seen.into_values() {
            if hit.distance <= max_distance {
                best = Some(match best {
                    Some(prev)
                        if !self
                            .compare_hits(prev.distance, prev.entity, hit.distance, hit.entity)
                            .is_gt() =>
                    {
                        prev
                    }
                    _ => hit,
                });
            }
        }
        Ok(best)
    }

    pub(crate) fn intersects_ray_with_predicate(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
        filter: PhysicsQueryFilter2d,
        include: impl Fn(Entity) -> bool,
    ) -> Result<bool, PhysicsError2d> {
        let ray = self.world_ray_2d(origin, direction, max_distance)?;
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        if self
            .storage
            .world()
            .cast_ray_with_predicate(ray, qf, |_, body_id| {
                self.body_entities
                    .get(&body_id)
                    .is_some_and(|&e| filter.includes_entity(e) && include(e))
            })
            .map_err(|_| PhysicsError2d::InvalidRay)?
            .is_some_and(|hit| hit.t <= f64::from(ray.max_t))
        {
            return Ok(true);
        }
        if filter.groups.is_none() && !self.zero_mask_entities.is_empty() {
            return Ok(!self
                .collect_zero_mask_ray_hits(ray, filter, &include)
                .is_empty());
        }
        Ok(false)
    }

    pub(crate) fn cast_ray_all(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
        filter: PhysicsQueryFilter2d,
    ) -> Result<Vec<RayHit2d>, PhysicsError2d> {
        let ray = self.world_ray_2d(origin, direction, max_distance)?;
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let mut per_entity = HashMap::<Entity, RayHit2d>::new();
        for hit in self.collect_ray_hits(ray, qf, &|e| filter.includes_entity(e))? {
            per_entity
                .entry(hit.entity)
                .and_modify(|prev| {
                    if hit.distance < prev.distance {
                        *prev = hit;
                    }
                })
                .or_insert(hit);
        }
        if filter.groups.is_none() && !self.zero_mask_entities.is_empty() {
            for hit in self.collect_zero_mask_ray_hits(ray, filter, &|_| true) {
                per_entity
                    .entry(hit.entity)
                    .and_modify(|prev| {
                        if hit.distance < prev.distance {
                            *prev = hit;
                        }
                    })
                    .or_insert(hit);
            }
        }
        let mut hits: Vec<RayHit2d> = per_entity.into_values().collect();
        hits.sort_unstable_by(|a, b| self.compare_hits(a.distance, a.entity, b.distance, b.entity));
        Ok(hits)
    }

    fn collect_zero_mask_ray_hits(
        &self,
        ray: Ray2d,
        filter: PhysicsQueryFilter2d,
        include: &dyn Fn(Entity) -> bool,
    ) -> Vec<RayHit2d> {
        let mut hits = Vec::new();
        let ppm = self.pixels_per_meter;
        for &entity in &self.zero_mask_entities {
            if !filter.includes_entity(entity) || !include(entity) {
                continue;
            }
            let Some(entry) = self.bodies.get(&entity) else {
                continue;
            };
            if entry.parked {
                continue;
            }
            let Some(col) = &entry.collider else {
                continue;
            };
            if col.sensor && !filter.include_sensors {
                continue;
            }
            let Some(body_tf) = self.storage.world().body_transform(entry.body_id) else {
                continue;
            };
            for mounted in &col.shapes {
                let Some(desc) = self.storage.world().shape(mounted.id) else {
                    continue;
                };
                let world_tf = compose_tf2(body_tf, desc.local_transform);
                if let Some(hit) = raycast_shape_2d(&desc.shape, world_tf, ray)
                    && hit.t <= ray.max_t
                {
                    hits.push(RayHit2d {
                        entity,
                        distance: hit.t * ppm,
                        point: from_bx_vec2(hit.point) * ppm,
                        normal: from_bx_vec2(hit.normal),
                    });
                }
            }
        }
        hits
    }

    fn collect_ray_hits(
        &self,
        ray: Ray2d,
        qf: QueryFilter2d,
        include: &dyn Fn(Entity) -> bool,
    ) -> Result<Vec<RayHit2d>, PhysicsError2d> {
        // Compute ray AABB to visit every candidate shape cleanly.
        let end = ray.origin + ray.dir * ray.max_t;
        let aabb = Aabb2 {
            min: BxVec2::new(ray.origin.x.min(end.x), ray.origin.y.min(end.y)),
            max: BxVec2::new(ray.origin.x.max(end.x), ray.origin.y.max(end.y)),
        };
        let mut candidates = Vec::new();
        self.storage
            .world()
            .query_aabb(aabb, qf, &mut candidates)
            .map_err(|_| PhysicsError2d::InvalidPose)?;
        let mut hits = Vec::new();
        let ppm = self.pixels_per_meter;
        for sid in candidates {
            let Some(&entity) = self.shape_entities.get(&sid) else {
                continue;
            };
            if !include(entity) {
                continue;
            }
            if let Some(hit) = self
                .storage
                .world()
                .cast_ray_with_predicate(ray, qf, |cand_sid, _| cand_sid == sid)
                .map_err(|_| PhysicsError2d::InvalidRay)?
                && hit.t <= f64::from(ray.max_t)
            {
                hits.push(RayHit2d {
                    entity,
                    distance: (hit.t * f64::from(ppm)) as f32,
                    point: from_bx_vec2(hit.point) * ppm,
                    normal: from_bx_vec2(hit.normal),
                });
            }
        }
        Ok(hits)
    }

    pub(crate) fn colliders_at_point(
        &self,
        point: Vec2,
        filter: PhysicsQueryFilter2d,
    ) -> Result<Vec<Entity>, PhysicsError2d> {
        if !point.is_finite() {
            return Err(PhysicsError2d::InvalidQueryPoint);
        }
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let bx_pt = self.to_world_vec(point);
        let mut shapes = Vec::new();
        self.storage
            .world()
            .overlap_point(bx_pt, qf, &mut shapes)
            .map_err(|_| PhysicsError2d::InvalidPose)?;
        let mut entities: Vec<Entity> = shapes
            .into_iter()
            .filter_map(|sid| self.shape_entities.get(&sid).copied())
            .filter(|&e| filter.includes_entity(e))
            .collect();
        if filter.groups.is_none() && !self.zero_mask_entities.is_empty() {
            for &entity in &self.zero_mask_entities {
                if !filter.includes_entity(entity) {
                    continue;
                }
                let Some(entry) = self.bodies.get(&entity) else {
                    continue;
                };
                if entry.parked {
                    continue;
                }
                let Some(col) = &entry.collider else {
                    continue;
                };
                if col.sensor && !filter.include_sensors {
                    continue;
                }
                let Some(body_tf) = self.storage.world().body_transform(entry.body_id) else {
                    continue;
                };
                for mounted in &col.shapes {
                    let Some(desc) = self.storage.world().shape(mounted.id) else {
                        continue;
                    };
                    if point_in_shape_2d(
                        &desc.shape,
                        compose_tf2(body_tf, desc.local_transform),
                        bx_pt,
                    ) {
                        entities.push(entity);
                        break;
                    }
                }
            }
        }
        entities.sort_unstable_by_key(|&e| (self.body_order_key(e), e));
        entities.dedup();
        Ok(entities)
    }

    pub(crate) fn project_point(
        &self,
        point: Vec2,
        solid: bool,
        filter: PhysicsQueryFilter2d,
    ) -> Result<Option<PointProjection2d>, PhysicsError2d> {
        if !point.is_finite() {
            return Err(PhysicsError2d::InvalidQueryPoint);
        }
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let bx_pt = self.to_world_vec(point);
        let first = self
            .storage
            .world()
            .project_point(bx_pt, f32::INFINITY, qf)
            .map_err(|_| PhysicsError2d::InvalidQueryPoint)?;
        let check_zero_mask = filter.groups.is_none() && !self.zero_mask_entities.is_empty();
        if first.is_none() && !check_zero_mask {
            return Ok(None);
        }
        let mut candidates = Vec::new();
        if let Some(first) = first {
            let search_r = if solid && first.inside {
                1.0e-3
            } else {
                first.distance + 1.0e-3
            };
            let bounds = Aabb2::new(
                BxVec2::new(bx_pt.x - search_r, bx_pt.y - search_r),
                BxVec2::new(bx_pt.x + search_r, bx_pt.y + search_r),
            );
            self.storage
                .world()
                .query_aabb(bounds, qf, &mut candidates)
                .map_err(|_| PhysicsError2d::InvalidPose)?;
            if !candidates.contains(&first.shape) {
                candidates.push(first.shape);
            }
        }
        if check_zero_mask {
            for &entity in &self.zero_mask_entities {
                if !filter.includes_entity(entity) {
                    continue;
                }
                let Some(entry) = self.bodies.get(&entity) else {
                    continue;
                };
                if entry.parked {
                    continue;
                }
                let Some(col) = &entry.collider else {
                    continue;
                };
                if col.sensor && !filter.include_sensors {
                    continue;
                }
                for mounted in &col.shapes {
                    candidates.push(mounted.id);
                }
            }
        }
        let mut best: Option<PointProjection2d> = None;
        for sid in candidates {
            let Some(&entity) = self.shape_entities.get(&sid) else {
                continue;
            };
            if !filter.includes_entity(entity) {
                continue;
            }
            let Some(entry) = self.bodies.get(&entity) else {
                continue;
            };
            let (Some(desc), Some(body_tf)) = (
                self.storage.world().shape(sid),
                self.storage.world().body_transform(entry.body_id),
            ) else {
                continue;
            };
            let world_tf = compose_tf2(body_tf, desc.local_transform);
            let h = project_point_2d(&desc.shape, world_tf, bx_pt, SimdMode::Auto);
            if !h.distance.is_finite() {
                continue;
            }
            let (projected, distance) = if solid && h.inside {
                (point, 0.0)
            } else {
                let p = self.from_world_vec(h.point);
                (p, point.distance(p))
            };
            let cand = PointProjection2d {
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

    pub(crate) fn cast_prepared(
        &self,
        shape: &PreparedShape2d,
        pose: PhysicsPose2d,
        displacement: Vec2,
        filter: PhysicsQueryFilter2d,
    ) -> Result<Option<ShapeHit2d>, PhysicsError2d> {
        let bx_shape = shape.inner.baryx_shape()?;
        let scene_tf = to_bx_tf2(pose)?;
        let destination = pose.translation + displacement;
        if !nara_physics::has_finite_squared_length(displacement.to_array())
            || !destination.is_finite()
        {
            return Err(PhysicsError2d::InvalidDisplacement);
        }
        bx_shape.validate_pose(scene_tf)?;
        bx_shape.validate_pose(Transform2 {
            p: to_bx_vec2(destination),
            q: scene_tf.q,
        })?;
        let world_shape = self.to_world_baryx_shape(bx_shape);
        let tf = self.to_world_tf(pose)?;
        let disp = self.to_world_vec(displacement);
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let mut best: Option<ShapeHit2d> = None;
        for part in &world_shape.parts {
            let (cast_part, _skin) = castable_shape_2d(part);
            let mut seen_bodies: Vec<BodyId> = Vec::new();
            let mut best_part_frac: Option<f32> = None;
            loop {
                let hit = self
                    .storage
                    .world()
                    .cast_shape_with_collector(&cast_part, tf, disp, qf, |h| {
                        matches!(
                            h.status,
                            ShapeCastStatus2d::Hit
                                | ShapeCastStatus2d::InitialOverlap
                                | ShapeCastStatus2d::ZeroMotion
                        ) && !seen_bodies.contains(&h.body)
                            && self
                                .body_entities
                                .get(&h.body)
                                .is_some_and(|&e| filter.includes_entity(e))
                    })
                    .map_err(|_| PhysicsError2d::InvalidDisplacement)?;
                let Some(h) = hit else {
                    break;
                };
                if h.fraction > 1.0 {
                    break;
                }
                if let Some(min_f) = best_part_frac
                    && h.fraction > min_f + 1.0e-6
                {
                    break;
                }
                best_part_frac = Some(best_part_frac.map_or(h.fraction, |f| f.min(h.fraction)));
                seen_bodies.push(h.body);
                if let Some(&entity) = self.body_entities.get(&h.body) {
                    let candidate = ShapeHit2d {
                        entity,
                        fraction: h.fraction,
                        point: self.from_world_vec(h.witness_target),
                        normal: from_bx_vec2(h.surface_normal),
                    };
                    best = Some(match best {
                        Some(prev)
                            if !self
                                .compare_hits(
                                    prev.fraction,
                                    prev.entity,
                                    candidate.fraction,
                                    candidate.entity,
                                )
                                .is_gt() =>
                        {
                            prev
                        }
                        _ => candidate,
                    });
                }
            }
            if filter.groups.is_none() && !self.zero_mask_entities.is_empty() {
                for &entity in &self.zero_mask_entities {
                    if !filter.includes_entity(entity) {
                        continue;
                    }
                    let Some(entry) = self.bodies.get(&entity) else {
                        continue;
                    };
                    if entry.parked {
                        continue;
                    }
                    let Some(col) = &entry.collider else {
                        continue;
                    };
                    if col.sensor && !filter.include_sensors {
                        continue;
                    }
                    let Some(body_tf) = self.storage.world().body_transform(entry.body_id) else {
                        continue;
                    };
                    for mounted in &col.shapes {
                        let Some(desc) = self.storage.world().shape(mounted.id) else {
                            continue;
                        };
                        let world_tf = compose_tf2(body_tf, desc.local_transform);
                        if let Some(h) = cast_shape_2d(
                            &cast_part,
                            tf,
                            disp,
                            &desc.shape,
                            world_tf,
                            1.0,
                            SimdMode::Auto,
                        ) && matches!(
                            h.status,
                            ShapeCastStatus2d::Hit
                                | ShapeCastStatus2d::InitialOverlap
                                | ShapeCastStatus2d::ZeroMotion
                        ) && h.fraction <= 1.0
                        {
                            let candidate = ShapeHit2d {
                                entity,
                                fraction: h.fraction,
                                point: self.from_world_vec(h.witness_target),
                                normal: from_bx_vec2(h.surface_normal),
                            };
                            best = Some(match best {
                                Some(prev)
                                    if !self
                                        .compare_hits(
                                            prev.fraction,
                                            prev.entity,
                                            candidate.fraction,
                                            candidate.entity,
                                        )
                                        .is_gt() =>
                                {
                                    prev
                                }
                                _ => candidate,
                            });
                        }
                    }
                }
            }
        }
        Ok(best)
    }

    pub(crate) fn overlap_aabb_into(
        &self,
        min: Vec2,
        max: Vec2,
        filter: PhysicsQueryFilter2d,
        hits: &mut Vec<Entity>,
    ) -> Result<(), PhysicsError2d> {
        if !min.is_finite() || !max.is_finite() || !min.cmple(max).all() {
            return Err(PhysicsError2d::InvalidQueryBounds);
        }
        hits.clear();
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let bounds = Aabb2 {
            min: self.to_world_vec(min),
            max: self.to_world_vec(max),
        };
        let mut shapes = Vec::new();
        self.storage
            .world()
            .query_aabb(bounds, qf, &mut shapes)
            .map_err(|_| PhysicsError2d::InvalidPose)?;
        for sid in shapes {
            let Some(&entity) = self.shape_entities.get(&sid) else {
                continue;
            };
            if filter.includes_entity(entity) {
                hits.push(entity);
            }
        }
        if filter.groups.is_none() && !self.zero_mask_entities.is_empty() {
            for &entity in &self.zero_mask_entities {
                if !filter.includes_entity(entity) {
                    continue;
                }
                let Some(entry) = self.bodies.get(&entity) else {
                    continue;
                };
                if entry.parked {
                    continue;
                }
                let Some(col) = &entry.collider else {
                    continue;
                };
                if col.sensor && !filter.include_sensors {
                    continue;
                }
                let Some(body_tf) = self.storage.world().body_transform(entry.body_id) else {
                    continue;
                };
                for mounted in &col.shapes {
                    let Some(desc) = self.storage.world().shape(mounted.id) else {
                        continue;
                    };
                    let b = desc
                        .shape
                        .compute_aabb(compose_tf2(body_tf, desc.local_transform));
                    if b.max.x >= bounds.min.x
                        && b.min.x <= bounds.max.x
                        && b.max.y >= bounds.min.y
                        && b.min.y <= bounds.max.y
                    {
                        hits.push(entity);
                        break;
                    }
                }
            }
        }
        hits.sort_unstable_by_key(|&e| (self.body_order_key(e), e));
        hits.dedup();
        Ok(())
    }

    pub(crate) fn overlap_prepared_into(
        &self,
        shape: &PreparedShape2d,
        pose: PhysicsPose2d,
        filter: PhysicsQueryFilter2d,
        hits: &mut Vec<Entity>,
    ) -> Result<(), PhysicsError2d> {
        let bx_shape = shape.inner.baryx_shape()?;
        bx_shape.validate_pose(to_bx_tf2(pose)?)?;
        let world_shape = self.to_world_baryx_shape(bx_shape);
        let tf = self.to_world_tf(pose)?;
        hits.clear();
        let mut excluded = [BodyId::default(); 4];
        let qf = self.query_filter(filter, &mut excluded);
        let mut shapes = Vec::new();
        for part in &world_shape.parts {
            shapes.clear();
            self.storage
                .world()
                .overlap_shape(part, tf, qf, &mut shapes)
                .map_err(|_| PhysicsError2d::InvalidCollider)?;
            for &sid in &shapes {
                if let Some(&entity) = self.shape_entities.get(&sid)
                    && filter.includes_entity(entity)
                {
                    hits.push(entity);
                }
            }
            if filter.groups.is_none() && !self.zero_mask_entities.is_empty() {
                for &entity in &self.zero_mask_entities {
                    if !filter.includes_entity(entity) {
                        continue;
                    }
                    let Some(entry) = self.bodies.get(&entity) else {
                        continue;
                    };
                    if entry.parked {
                        continue;
                    }
                    let Some(col) = &entry.collider else {
                        continue;
                    };
                    if col.sensor && !filter.include_sensors {
                        continue;
                    }
                    let Some(body_tf) = self.storage.world().body_transform(entry.body_id) else {
                        continue;
                    };
                    for mounted in &col.shapes {
                        let Some(desc) = self.storage.world().shape(mounted.id) else {
                            continue;
                        };
                        let world_tf = compose_tf2(body_tf, desc.local_transform);
                        let m = collide_shapes_2d(part, tf, &desc.shape, world_tf, 0.0);
                        if m.points().iter().any(|p| p.separation <= 0.0) {
                            hits.push(entity);
                            break;
                        }
                    }
                }
            }
        }
        hits.sort_unstable_by_key(|&e| self.body_order_key(e));
        hits.dedup();
        Ok(())
    }

    pub(crate) fn intersects_shape(
        &self,
        shape: Collider2d,
        pose: PhysicsPose2d,
        filter: PhysicsQueryFilter2d,
    ) -> Result<bool, PhysicsError2d> {
        let prepared = PreparedShape2d::new(shape)?;
        let mut hits = Vec::new();
        self.overlap_prepared_into(&prepared, pose, filter, &mut hits)?;
        Ok(!hits.is_empty())
    }

    // ---- One-Way Passage Helpers ----

    fn entities_overlap_2d(&self, a: Entity, b: Entity) -> bool {
        let (Some(ea), Some(eb)) = (self.bodies.get(&a), self.bodies.get(&b)) else {
            return false;
        };
        if ea.parked || eb.parked {
            return false;
        }
        let (Some(ca), Some(cb)) = (ea.collider.as_ref(), eb.collider.as_ref()) else {
            return false;
        };
        let Some(tf_a) = self.storage.world().body_transform(ea.body_id) else {
            return false;
        };
        let qf = QueryFilter2d {
            sensor_mode: SensorMode::Include,
            ..QueryFilter2d::ALL
        };
        let mut hits = Vec::new();
        for mounted_a in &ca.shapes {
            let Some(desc_a) = self.storage.world().shape(mounted_a.id) else {
                continue;
            };
            hits.clear();
            let world_a = compose_tf2(tf_a, desc_a.local_transform);
            let (query_shape, _) = castable_shape_2d(&desc_a.shape);
            if self
                .storage
                .world()
                .overlap_shape(&query_shape, world_a, qf, &mut hits)
                .is_ok()
                && hits
                    .iter()
                    .any(|sid| cb.shapes.iter().any(|m| m.id == *sid))
            {
                return true;
            }
        }
        false
    }

    fn entity_crossed_platform_2d(
        &self,
        body: Entity,
        platform: Entity,
        pre_tf: Transform2,
    ) -> bool {
        let (Some(eb), Some(ep)) = (self.bodies.get(&body), self.bodies.get(&platform)) else {
            return false;
        };
        if eb.parked || ep.parked {
            return false;
        }
        let Some(cb) = eb.collider.as_ref() else {
            return false;
        };
        let Some(post_tf) = self.storage.world().body_transform(eb.body_id) else {
            return false;
        };
        let delta = post_tf.p - pre_tf.p;
        if delta.x * delta.x + delta.y * delta.y <= 0.0 {
            return false;
        }
        let qf = QueryFilter2d {
            sensor_mode: SensorMode::Exclude,
            ..QueryFilter2d::ALL
        };
        for mounted in &cb.shapes {
            let Some(desc) = self.storage.world().shape(mounted.id) else {
                continue;
            };
            let (cast_shape, _) = castable_shape_2d(&desc.shape);
            let start = compose_tf2(pre_tf, desc.local_transform);
            if let Ok(Some(hit)) =
                self.storage
                    .world()
                    .cast_shape_with_collector(&cast_shape, start, delta, qf, |h| {
                        h.body == ep.body_id
                            && matches!(
                                h.status,
                                ShapeCastStatus2d::Hit | ShapeCastStatus2d::InitialOverlap
                            )
                    })
                && hit.fraction < 1.0 - 1.0e-3
            {
                // Verify we are actually past the platform and not merely arriving tangent at t≈1.
                let end = compose_tf2(post_tf, desc.local_transform);
                let mut end_contacts = Vec::new();
                let still_touching = self
                    .storage
                    .world()
                    .collide_shape(&cast_shape, end, 1.0e-3, qf, &mut end_contacts)
                    .is_ok()
                    && end_contacts.iter().any(|c| c.body == ep.body_id);
                if !still_touching {
                    return true;
                }
            }
        }
        false
    }

    // ---- Character Controllers (Top-Down & Platformer) ----

    fn is_one_way_entity(&self, entity: Entity) -> bool {
        self.bodies
            .get(&entity)
            .and_then(|e| e.collider.as_ref())
            .is_some_and(|c| c.one_way.is_some())
    }

    fn has_one_way_surfaces(&self) -> bool {
        self.bodies
            .values()
            .any(|e| !e.parked && e.collider.as_ref().is_some_and(|c| c.one_way.is_some()))
    }

    fn shape_overlaps_body_2d(
        &self,
        shape: &BaryxShape2d,
        tf: Transform2,
        target_body: BodyId,
        target_shape: Option<ShapeId>,
    ) -> bool {
        let qf = QueryFilter2d {
            sensor_mode: SensorMode::Exclude,
            ..QueryFilter2d::ALL
        };
        let mut hits = Vec::new();
        for part in &shape.parts {
            let (qpart, _) = castable_shape_2d(part);
            hits.clear();
            if self
                .storage
                .world()
                .overlap_shape(&qpart, tf, qf, &mut hits)
                .is_ok()
            {
                for &sid in &hits {
                    if let Some(ts) = target_shape {
                        if sid == ts {
                            return true;
                        }
                    } else if self
                        .shape_entities
                        .get(&sid)
                        .and_then(|e| self.bodies.get(e))
                        .is_some_and(|b| b.body_id == target_body)
                    {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn shape_ignores_one_way_sweep(
        &self,
        owner: Option<Entity>,
        pass: Option<&OneWayPassThrough2d>,
        platform: Entity,
        platform_body: BodyId,
        shape: &BaryxShape2d,
        pose: Transform2,
    ) -> bool {
        if pass.is_some_and(|p| p.ignores(platform)) {
            return true;
        }
        owner.is_some_and(|e| {
            self.one_way_passages
                .get(&e)
                .and_then(|m| m.get(&platform))
                .is_some_and(|p| {
                    p.explicit && self.shape_overlaps_body_2d(shape, pose, platform_body, None)
                })
        })
    }

    fn shape_ignores_one_way_part(
        &self,
        owner: Option<Entity>,
        platform: Entity,
        part_index: usize,
    ) -> bool {
        owner.is_some_and(|e| {
            self.one_way_passages
                .get(&e)
                .and_then(|m| m.get(&platform))
                .is_some_and(|p| p.natural.contains(&part_index))
        })
    }

    fn inflated_shape_2d(part: &Shape2d, margin: f32) -> Shape2d {
        if margin <= 0.0 {
            return castable_shape_2d(part).0;
        }
        match part {
            Shape2d::Circle(c) => Shape2d::Circle(Circle2d {
                center: c.center,
                radius: c.radius + margin,
            }),
            Shape2d::Capsule(c) => Shape2d::Capsule(Capsule2d {
                a: c.a,
                b: c.b,
                radius: c.radius + margin,
            }),
            Shape2d::Segment(s) => Capsule2d::try_from_segment(s.a, s.b, margin)
                .map(Shape2d::Capsule)
                .unwrap_or_else(|_| castable_shape_2d(part).0),
            Shape2d::ChainSegment(c) => Capsule2d::try_from_segment(c.a, c.b, margin)
                .map(Shape2d::Capsule)
                .unwrap_or_else(|_| castable_shape_2d(part).0),
            Shape2d::Box(b) => {
                let pts = [
                    BxVec2::new(-b.half_extents.x, -b.half_extents.y),
                    BxVec2::new(b.half_extents.x, -b.half_extents.y),
                    BxVec2::new(b.half_extents.x, b.half_extents.y),
                    BxVec2::new(-b.half_extents.x, b.half_extents.y),
                ];
                ConvexPolygon2d::try_from_points(&pts, margin)
                    .map(Shape2d::Polygon)
                    .unwrap_or_else(|_| part.clone())
            }
            Shape2d::Polygon(p) => {
                let count = (p.count as usize).min(p.vertices.len());
                ConvexPolygon2d::try_from_points(&p.vertices[..count], p.radius + margin)
                    .map(Shape2d::Polygon)
                    .unwrap_or_else(|_| part.clone())
            }
            Shape2d::Scaled(_) => part.clone(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn cast_solid_2d(
        &self,
        shape: &BaryxShape2d,
        tf: Transform2,
        dir: Vec2,
        distance: f32,
        margin: f32,
        qf: QueryFilter2d,
        filter: crate::query::SweepFilter,
        exclude_body: Option<BodyId>,
        exclude_dynamic: bool,
        only_body: Option<BodyId>,
    ) -> Result<Option<(WorldShapeCastHit2d<BxVec2>, f32, Vec2)>, PhysicsError2d> {
        if distance <= 0.0 {
            return Ok(None);
        }
        let disp = to_bx_vec2(dir * distance);
        let mut best: Option<(WorldShapeCastHit2d<BxVec2>, f32, Vec2)> = None;
        for part in &shape.parts {
            let inflated = Self::inflated_shape_2d(part, margin);
            let hit = self
                .storage
                .world()
                .cast_shape_with_collector(&inflated, tf, disp, qf, |h| {
                    if !matches!(
                        h.status,
                        ShapeCastStatus2d::Hit
                            | ShapeCastStatus2d::InitialOverlap
                            | ShapeCastStatus2d::ZeroMotion
                    ) {
                        return false;
                    }
                    if exclude_body == Some(h.body) {
                        return false;
                    }
                    if only_body.is_some_and(|b| b != h.body) {
                        return false;
                    }
                    let Some(&entity) = self.body_entities.get(&h.body) else {
                        return false;
                    };
                    if filter.owner == Some(entity)
                        || !filter.query.includes_entity(entity)
                        || self.is_one_way_entity(entity)
                    {
                        return false;
                    }
                    if exclude_dynamic
                        && self.storage.world().body_type(h.body) == Some(BodyType::Dynamic)
                    {
                        return false;
                    }
                    // Skip non-blocking grazing contacts at t == 0 when moving tangent or away.
                    if matches!(
                        h.status,
                        ShapeCastStatus2d::InitialOverlap | ShapeCastStatus2d::ZeroMotion
                    ) || h.fraction <= 1.0e-6
                    {
                        let mut n = from_bx_vec2(h.surface_normal).normalize_or_zero();
                        let (base_part, _) = castable_shape_2d(part);
                        let mut contacts = Vec::new();
                        if self
                            .storage
                            .world()
                            .collide_shape(&base_part, tf, margin + 2.0e-3, qf, &mut contacts)
                            .is_ok()
                            && let Some(c) = contacts.iter().find(|c| c.shape == h.shape)
                        {
                            let refined = from_bx_vec2(c.contact_normal).normalize_or_zero();
                            if refined != Vec2::ZERO {
                                n = refined;
                            }
                        }
                        if n != Vec2::ZERO && dir.dot(n) >= -1.0e-4 {
                            return false;
                        }
                    }
                    true
                })
                .map_err(|_| PhysicsError2d::InvalidDisplacement)?;
            if let Some(h) = hit {
                let toi = (h.fraction * distance).clamp(0.0, distance);
                let mut normal = from_bx_vec2(h.surface_normal).normalize_or_zero();
                let hit_tf = Transform2 {
                    p: tf.p + to_bx_vec2(dir * toi),
                    q: tf.q,
                };
                // Refine normal using exact separation query (critical on corners & initial overlap).
                let mut contacts = Vec::new();
                let (base_part, _) = castable_shape_2d(part);
                if self
                    .storage
                    .world()
                    .collide_shape(&base_part, hit_tf, margin + 2.0e-3, qf, &mut contacts)
                    .is_ok()
                    && let Some(c) = contacts.iter().find(|c| c.shape == h.shape)
                {
                    let refined = from_bx_vec2(c.contact_normal).normalize_or_zero();
                    if refined != Vec2::ZERO
                        && (normal == Vec2::ZERO
                            || (refined.dot(dir) < 0.0 && refined.dot(normal) >= 0.9))
                    {
                        normal = refined;
                    }
                }
                if normal == Vec2::ZERO {
                    normal = -dir;
                }
                if best.is_none_or(|(prev_h, prev_toi, _)| {
                    (toi, h.body.index) < (prev_toi, prev_h.body.index)
                }) {
                    best = Some((h, toi, normal));
                }
            }
        }
        Ok(best)
    }

    #[allow(clippy::too_many_arguments)]
    fn cast_one_way_2d(
        &self,
        shape: &BaryxShape2d,
        tf: Transform2,
        direction: Vec2,
        max_toi: f32,
        margin: f32,
        up: Vec2,
        qf: QueryFilter2d,
        filter: crate::query::SweepFilter,
        pass: Option<&OneWayPassThrough2d>,
        exclude_body: Option<BodyId>,
        exclude_dynamic: bool,
        only_body: Option<BodyId>,
        require_ground_normal: bool,
    ) -> Option<BaryxGroundHit2d> {
        if !self.has_one_way_surfaces() || max_toi <= 0.0 {
            return None;
        }
        let dir_len = direction.length();
        if dir_len <= 0.0 {
            return None;
        }
        let motion_eps = dir_len * ONE_WAY_EPSILON;
        let eps = margin.min(ONE_WAY_EPSILON);
        let end_tf = Transform2 {
            p: tf.p + to_bx_vec2(direction * max_toi),
            q: tf.q,
        };
        let b0 = shape.compute_aabb(tf);
        let b1 = shape.compute_aabb(end_tf);
        let pad = margin + eps + 1.0e-3;
        let inv_ppm = self.inv_ppm();
        let search = Aabb2 {
            min: BxVec2::new(b0.min.x.min(b1.min.x) - pad, b0.min.y.min(b1.min.y) - pad),
            max: BxVec2::new(b0.max.x.max(b1.max.x) + pad, b0.max.y.max(b1.max.y) + pad),
        };
        let mut candidates = Vec::new();
        self.storage
            .world()
            .query_aabb(search, qf, &mut candidates)
            .ok()?;
        let mut best: Option<BaryxGroundHit2d> = None;

        for sid in candidates {
            let Some(&entity) = self.shape_entities.get(&sid) else {
                continue;
            };
            if filter.owner == Some(entity) || !filter.query.includes_entity(entity) {
                continue;
            }
            let Some(entry) = self.bodies.get(&entity) else {
                continue;
            };
            if entry.parked || exclude_body == Some(entry.body_id) {
                continue;
            }
            if only_body.is_some_and(|b| b != entry.body_id) {
                continue;
            }
            if exclude_dynamic && entry.motion == RigidBodyMode::Dynamic {
                continue;
            }
            let Some(col) = entry.collider.as_ref() else {
                continue;
            };
            let Some(ow) = col.one_way else {
                continue;
            };
            if self.shape_ignores_one_way_sweep(
                filter.owner,
                pass,
                entity,
                entry.body_id,
                shape,
                tf,
            ) {
                continue;
            }
            let part_index = col
                .shapes
                .iter()
                .find(|m| m.id == sid)
                .map_or(0, |m| m.part_index);
            if self.shape_ignores_one_way_part(filter.owner, entity, part_index)
                && self.shape_overlaps_body_2d(shape, tf, entry.body_id, Some(sid))
            {
                continue;
            }
            let Some(body_tf) = self.storage.world().body_transform(entry.body_id) else {
                continue;
            };
            let Some(shape_desc) = self.storage.world().shape(sid) else {
                continue;
            };
            let part_world_tf = compose_tf2(body_tf, shape_desc.local_transform);
            let outward = one_way_world_outward(body_tf, ow);
            if outward == Vec2::ZERO || direction.dot(outward) > motion_eps {
                continue;
            }

            let feet = shape_extrema_support_2d(shape, tf, -outward);
            let part_top = shape_support_point_2d(&shape_desc.shape, part_world_tf, outward);
            let height = (feet - part_top).dot(outward);
            if height >= -eps && direction.dot(outward) >= -motion_eps {
                continue;
            }

            let surf_tol = ow.surface_tolerance * inv_ppm;
            // Check shallow initial overlap against this one-way part using surface_tolerance.
            let mut candidate_hit: Option<BaryxGroundHit2d> = None;
            let mut overlap_blocked = false;
            if height < -eps {
                let mut contacts = Vec::new();
                for char_part in &shape.parts {
                    let (base_part, _) = castable_shape_2d(char_part);
                    contacts.clear();
                    if self
                        .storage
                        .world()
                        .collide_shape(&base_part, tf, 0.0, qf, &mut contacts)
                        .is_ok()
                        && let Some(c) = contacts
                            .iter()
                            .find(|c| c.shape == sid && c.separation <= 0.0)
                    {
                        if c.separation < -surf_tol {
                            overlap_blocked = true;
                            break;
                        }
                        let n = from_bx_vec2(c.contact_normal).normalize_or_zero();
                        if n != Vec2::ZERO {
                            candidate_hit = Some(BaryxGroundHit2d {
                                entity,
                                body_id: entry.body_id,
                                shape_id: sid,
                                toi: 0.0,
                                normal: n,
                                point: from_bx_vec2(c.witness_target),
                                rise_to_top: (margin - height).max(0.0),
                                outward,
                            });
                        }
                    }
                }
            }
            if overlap_blocked {
                continue;
            }
            if candidate_hit.is_none() {
                let disp = to_bx_vec2(direction * max_toi);
                for char_part in &shape.parts {
                    let inflated = Self::inflated_shape_2d(char_part, margin);
                    if let Ok(Some(h)) = self.storage.world().cast_shape_with_collector(
                        &inflated,
                        tf,
                        disp,
                        qf,
                        |h| {
                            h.shape == sid
                                && matches!(
                                    h.status,
                                    ShapeCastStatus2d::Hit
                                        | ShapeCastStatus2d::InitialOverlap
                                        | ShapeCastStatus2d::ZeroMotion
                                )
                        },
                    ) {
                        let toi = (h.fraction * max_toi).clamp(0.0, max_toi);
                        let mut n = from_bx_vec2(h.surface_normal).normalize_or_zero();
                        if n == Vec2::ZERO {
                            let hit_tf = Transform2 {
                                p: tf.p + to_bx_vec2(direction * toi),
                                q: tf.q,
                            };
                            let (base_part, _) = castable_shape_2d(char_part);
                            let mut contacts = Vec::new();
                            if self
                                .storage
                                .world()
                                .collide_shape(
                                    &base_part,
                                    hit_tf,
                                    margin + 2.0e-3,
                                    qf,
                                    &mut contacts,
                                )
                                .is_ok()
                                && let Some(c) = contacts.iter().find(|c| c.shape == sid)
                            {
                                n = from_bx_vec2(c.contact_normal).normalize_or_zero();
                            }
                        }
                        // If inflated cast started overlapping (within margin), double check that raw
                        // shapes aren't penetrating deeper than surface_tolerance!
                        if matches!(h.status, ShapeCastStatus2d::InitialOverlap) {
                            let (base_part, _) = castable_shape_2d(char_part);
                            let mut contacts = Vec::new();
                            if self
                                .storage
                                .world()
                                .collide_shape(&base_part, tf, 0.0, qf, &mut contacts)
                                .is_ok()
                                && contacts
                                    .iter()
                                    .any(|c| c.shape == sid && c.separation < -surf_tol)
                            {
                                continue;
                            }
                        }
                        if n != Vec2::ZERO {
                            let rise = (margin - height - direction.dot(outward) * toi).max(0.0);
                            let hit = BaryxGroundHit2d {
                                entity,
                                body_id: entry.body_id,
                                shape_id: sid,
                                toi,
                                normal: n,
                                point: from_bx_vec2(h.witness_target),
                                rise_to_top: rise,
                                outward,
                            };
                            if candidate_hit.is_none_or(|prev| hit.toi < prev.toi) {
                                candidate_hit = Some(hit);
                            }
                        }
                    }
                }
            }
            if let Some(hit) = candidate_hit
                && hit.normal.dot(outward) >= FRAC_1_SQRT_2
                && hit.normal.dot(direction) < -motion_eps
                && (!require_ground_normal || hit.normal.dot(up) >= GROUND_DOT)
                && best
                    .is_none_or(|old| (hit.toi, hit.body_id.index) < (old.toi, old.body_id.index))
            {
                best = Some(hit);
            }
        }
        best
    }

    #[allow(clippy::too_many_arguments)]
    fn ground_hit_2d(
        &self,
        shape: &BaryxShape2d,
        tf: Transform2,
        up: Vec2,
        distance: f32,
        margin: f32,
        qf: QueryFilter2d,
        filter: crate::query::SweepFilter,
        pass: Option<&OneWayPassThrough2d>,
        exclude_body: Option<BodyId>,
        only_body: Option<BodyId>,
    ) -> Option<BaryxGroundHit2d> {
        let solid = self
            .cast_solid_2d(
                shape,
                tf,
                -up,
                distance,
                margin,
                qf,
                filter,
                exclude_body,
                false,
                only_body,
            )
            .ok()
            .flatten()
            .and_then(|(h, toi, normal)| {
                if normal.dot(up) < GROUND_DOT {
                    return None;
                }
                let &entity = self.body_entities.get(&h.body)?;
                Some(BaryxGroundHit2d {
                    entity,
                    body_id: h.body,
                    shape_id: h.shape,
                    toi,
                    normal,
                    point: from_bx_vec2(h.witness_target),
                    rise_to_top: 0.0,
                    outward: up,
                })
            });
        let one_way = self.cast_one_way_2d(
            shape,
            tf,
            -up,
            distance,
            margin,
            up,
            qf,
            filter,
            pass,
            exclude_body,
            false,
            only_body,
            true,
        );
        match (solid, one_way) {
            (Some(a), Some(b)) => Some(if a.toi <= b.toi { a } else { b }),
            (a, b) => a.or(b),
        }
    }

    pub(crate) fn posture_blocked(
        &self,
        shape: &Collider2d,
        origin: PhysicsPose2d,
        travel: Vec2,
        mut filter: crate::query::SweepFilter,
        pass: Option<&OneWayPassThrough2d>,
    ) -> Result<bool, PhysicsError2d> {
        filter.query.include_sensors = false;
        let bx_shape = self.to_world_baryx_shape(&BaryxShape2d::from_collider(shape)?);
        let tf = self.to_world_tf(origin)?;
        let travel_m = travel * self.inv_ppm();
        let mut excluded = [BodyId::default(); 4];
        let qf = QueryFilter2d {
            sensor_mode: SensorMode::Exclude,
            ..self.query_filter(filter.query, &mut excluded)
        };
        let dist = travel_m.length();
        if dist <= 0.0 {
            return Ok(false);
        }
        let dir = travel_m / dist;
        if self
            .cast_solid_2d(&bx_shape, tf, dir, dist, 0.0, qf, filter, None, false, None)?
            .is_some()
        {
            return Ok(true);
        }
        Ok(self
            .cast_one_way_2d(
                &bx_shape,
                tf,
                travel_m,
                1.0,
                0.0,
                Vec2::Y,
                qf,
                filter,
                pass,
                None,
                false,
                None,
                false,
            )
            .is_some())
    }

    pub(crate) fn move_top_down_character(
        &self,
        character: &TopDownCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: crate::query::SweepFilter,
        pass: Option<&OneWayPassThrough2d>,
    ) -> Result<(CharacterMovement, Vec<BaryxPendingPush>, Vec<Transform2>), PhysicsError2d> {
        let config = PlatformerConfig {
            margin: character.margin,
            max_slope_climb_angle: PI,
            min_slope_slide_angle: -PI,
            ..Default::default()
        };
        let (movement, pushes, path) = self.sweep_2d_character(
            character.inner.shape.baryx_shape()?,
            config,
            pose,
            displacement,
            delta,
            filter,
            pass,
            false,
        )?;
        Ok((
            CharacterMovement {
                translation: movement.translation,
                collision_count: movement.collision_count,
            },
            pushes,
            path,
        ))
    }

    pub(crate) fn sweep_top_down_with_pass(
        &mut self,
        character: &TopDownCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: crate::query::SweepFilter,
        pass: Option<&OneWayPassThrough2d>,
    ) -> Result<CharacterMovement, PhysicsError2d> {
        let shape = self.to_world_baryx_shape(character.inner.shape.baryx_shape()?);
        let (movement, pushes, path) =
            self.move_top_down_character(character, pose, displacement, delta, filter, pass)?;
        if !delta.is_zero() {
            self.pending_pushes.extend(pushes);
        }
        self.track_character_passages_2d(&shape, &path, filter, pass);
        Ok(movement)
    }

    pub(crate) fn move_platformer(
        &self,
        character: &PlatformerCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: crate::query::SweepFilter,
        pass: Option<&OneWayPassThrough2d>,
    ) -> Result<(PlatformerMovement, Vec<BaryxPendingPush>, Vec<Transform2>), PhysicsError2d> {
        self.sweep_2d_character(
            character.inner.shape.baryx_shape()?,
            character.config,
            pose,
            displacement,
            delta,
            filter,
            pass,
            true,
        )
    }

    pub(crate) fn sweep_platformer_with_pass(
        &mut self,
        character: &PlatformerCharacter,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: crate::query::SweepFilter,
        pass: Option<&OneWayPassThrough2d>,
    ) -> Result<PlatformerMovement, PhysicsError2d> {
        let shape = self.to_world_baryx_shape(character.inner.shape.baryx_shape()?);
        let (movement, pushes, path) =
            self.move_platformer(character, pose, displacement, delta, filter, pass)?;
        if !delta.is_zero() {
            self.pending_pushes.extend(pushes);
        }
        self.track_character_passages_2d(&shape, &path, filter, pass);
        Ok(movement)
    }

    fn track_character_passages_2d(
        &mut self,
        shape: &BaryxShape2d,
        path: &[Transform2],
        filter: crate::query::SweepFilter,
        pass: Option<&OneWayPassThrough2d>,
    ) {
        let (Some(owner), Some(&start), Some(&end)) = (filter.owner, path.first(), path.last())
        else {
            return;
        };
        if !self.has_one_way_surfaces() {
            self.one_way_passages.remove(&owner);
            return;
        }
        let mut excluded = [BodyId::default(); 4];
        let qf = QueryFilter2d {
            sensor_mode: SensorMode::Exclude,
            ..self.query_filter(filter.query, &mut excluded)
        };
        let mut active: BTreeMap<Entity, BaryxCharPassage> = BTreeMap::new();
        let mut exited: BTreeSet<(Entity, Entity)> = BTreeSet::new();

        // Check all one-way platforms overlapping `end`.
        let mut overlap_shapes = Vec::new();
        for part in &shape.parts {
            let (qpart, _) = castable_shape_2d(part);
            let mut buf = Vec::new();
            if self
                .storage
                .world()
                .overlap_shape(&qpart, end, qf, &mut buf)
                .is_ok()
            {
                overlap_shapes.extend(buf);
            }
        }
        overlap_shapes.sort_unstable_by_key(|s| (s.index, s.generation));
        overlap_shapes.dedup();
        for sid in overlap_shapes {
            let Some(&platform) = self.shape_entities.get(&sid) else {
                continue;
            };
            if platform == owner || !filter.query.includes_entity(platform) {
                continue;
            }
            let Some(entry) = self.bodies.get(&platform) else {
                continue;
            };
            let Some(col) = entry.collider.as_ref() else {
                continue;
            };
            let Some(ow) = col.one_way else {
                continue;
            };
            let explicit = self.shape_ignores_one_way_sweep(
                Some(owner),
                pass,
                platform,
                entry.body_id,
                shape,
                start,
            );
            let part_idx = col
                .shapes
                .iter()
                .find(|m| m.id == sid)
                .map_or(0, |m| m.part_index);
            let passage = active.entry(platform).or_default();
            if explicit {
                passage.explicit = true;
            } else {
                let latched = self.shape_ignores_one_way_part(Some(owner), platform, part_idx)
                    && self.shape_overlaps_body_2d(shape, start, entry.body_id, Some(sid));
                let body_tf = self
                    .storage
                    .world()
                    .body_transform(entry.body_id)
                    .unwrap_or_default();
                let outward = one_way_world_outward(body_tf, ow);
                let surf_tol = ow.surface_tolerance * self.inv_ppm();
                let mut started_supported = false;
                for char_part in &shape.parts {
                    let (qpart, _) = castable_shape_2d(char_part);
                    let mut contacts = Vec::new();
                    if self
                        .storage
                        .world()
                        .collide_shape(&qpart, start, surf_tol, qf, &mut contacts)
                        .is_ok()
                        && contacts.iter().any(|c| {
                            c.shape == sid
                                && from_bx_vec2(c.contact_normal)
                                    .normalize_or_zero()
                                    .dot(outward)
                                    >= FRAC_1_SQRT_2
                                && c.separation >= -surf_tol
                        })
                    {
                        started_supported = true;
                        break;
                    }
                }
                if latched || !started_supported {
                    passage.natural.insert(part_idx);
                }
            }
        }
        active.retain(|_, p| p.explicit || !p.natural.is_empty());

        if let Some(pass) = pass {
            for &platform in &pass.ignored_platforms {
                if active.contains_key(&platform) {
                    continue;
                }
                let Some(entry) = self.bodies.get(&platform) else {
                    continue;
                };
                if entry.collider.as_ref().is_none_or(|c| c.one_way.is_none()) {
                    continue;
                }
                let crossed = self.shape_overlaps_body_2d(shape, start, entry.body_id, None)
                    || path.windows(2).any(|w| {
                        let d = w[1].p - w[0].p;
                        if d.x * d.x + d.y * d.y <= 0.0 {
                            return false;
                        }
                        shape.parts.iter().any(|part| {
                            let (qpart, _) = castable_shape_2d(part);
                            self.storage
                                .world()
                                .cast_shape_with_collector(&qpart, w[0], d, qf, |h| {
                                    h.body == entry.body_id
                                })
                                .ok()
                                .flatten()
                                .is_some()
                        })
                    });
                if crossed {
                    exited.insert((owner, platform));
                }
            }
        }
        if let Some(previous) = self.one_way_passages.remove(&owner) {
            for (platform, passage) in previous {
                if passage.explicit && !active.get(&platform).is_some_and(|next| next.explicit) {
                    exited.insert((owner, platform));
                }
            }
        }
        self.one_way_exits.extend(exited);
        if !active.is_empty() {
            self.one_way_passages.insert(owner, active);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn sweep_movement_2d(
        &self,
        shape: &BaryxShape2d,
        config: PlatformerConfig,
        pose: Transform2,
        desired: Vec2,
        seconds: f32,
        qf: QueryFilter2d,
        filter: crate::query::SweepFilter,
        pass: Option<&OneWayPassThrough2d>,
        exclude_body: Option<BodyId>,
        is_platformer: bool,
        result: &mut PlatformerMovement,
        pushes: &mut Vec<BaryxPendingPush>,
        pushed_bodies: &mut EntityHashSet,
        path: &mut Vec<Transform2>,
    ) -> Result<(Vec2, bool), PhysicsError2d> {
        let up = config.up.normalize_or_zero();
        match self.sweep_solids_2d(
            shape,
            config,
            pose,
            desired,
            seconds,
            qf,
            filter,
            pass,
            exclude_body,
            is_platformer,
            result,
            pushes,
            pushed_bodies,
            path,
        )? {
            BaryxSweepResult2d::Complete {
                translation,
                solid_grounded,
            } => Ok((translation, solid_grounded)),
            BaryxSweepResult2d::Landed {
                translation,
                remaining,
                seconds_left,
                hit,
            } => {
                let normal = hit.normal;
                let outward = hit.outward;
                let rise_to_top = hit.rise_to_top;
                let lateral = remaining - outward * remaining.dot(outward);
                let tangent = lateral - normal * lateral.dot(normal).min(0.0);
                let rise = tangent.dot(outward);
                let fraction = if rise > rise_to_top {
                    rise_to_top / rise
                } else {
                    1.0
                };
                let climb = tangent * fraction;
                let landing_pose = Transform2 {
                    p: pose.p + to_bx_vec2(translation),
                    q: pose.q,
                };
                let climbed = self
                    .sweep_solids_2d(
                        shape,
                        config,
                        landing_pose,
                        climb,
                        seconds_left * fraction,
                        qf,
                        filter,
                        pass,
                        exclude_body,
                        is_platformer,
                        result,
                        pushes,
                        pushed_bodies,
                        path,
                    )?
                    .translation();
                let mut total = translation + climbed;
                if fraction < 1.0 && climbed.dot(outward) + ONE_WAY_EPSILON >= rise_to_top {
                    let top_pose = Transform2 {
                        p: pose.p + to_bx_vec2(total),
                        q: pose.q,
                    };
                    let across = lateral - (climb - outward * climb.dot(outward));
                    total += self
                        .sweep_solids_2d(
                            shape,
                            config,
                            top_pose,
                            across,
                            seconds_left * (1.0 - fraction),
                            qf,
                            filter,
                            pass,
                            exclude_body,
                            is_platformer,
                            result,
                            pushes,
                            pushed_bodies,
                            path,
                        )?
                        .translation();
                }
                Ok((total, normal.dot(up) >= GROUND_DOT))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn sweep_solids_2d(
        &self,
        shape: &BaryxShape2d,
        config: PlatformerConfig,
        pose: Transform2,
        desired: Vec2,
        seconds: f32,
        qf: QueryFilter2d,
        filter: crate::query::SweepFilter,
        pass: Option<&OneWayPassThrough2d>,
        exclude_body: Option<BodyId>,
        is_platformer: bool,
        result: &mut PlatformerMovement,
        pushes: &mut Vec<BaryxPendingPush>,
        pushed_bodies: &mut EntityHashSet,
        path: &mut Vec<Transform2>,
    ) -> Result<BaryxSweepResult2d, PhysicsError2d> {
        let up = config.up.normalize_or_zero();
        let margin = config.margin;
        let length_unit = 1.0;
        let mut translation = Vec2::ZERO;
        let mut remaining = desired;
        let mut previous = Vec2::ZERO;
        let mut solid_grounded = false;
        let mut seconds_left = seconds;
        let max_speed = if seconds > 0.0 {
            desired.length() / seconds
        } else {
            0.0
        };

        let check_one_way = |from: Vec2,
                             to: Vec2,
                             rem_after: Vec2,
                             sec_left: f32,
                             res: &mut PlatformerMovement|
         -> Option<BaryxSweepResult2d> {
            let seg = to - from;
            if seg == Vec2::ZERO {
                return None;
            }
            let seg_tf = Transform2 {
                p: pose.p + to_bx_vec2(from),
                q: pose.q,
            };
            let hit = self.cast_one_way_2d(
                shape,
                seg_tf,
                seg,
                1.0,
                margin,
                up,
                qf,
                filter,
                pass,
                exclude_body,
                false,
                None,
                false,
            )?;
            res.collision_count += 1;
            if is_platformer {
                let facing = hit.normal.dot(up);
                if facing < -GROUND_DOT {
                    res.hit_ceiling = true;
                } else {
                    let angle = facing.clamp(-1.0, 1.0).acos();
                    if res.wall_normal.is_none()
                        && angle > 0.0
                        && angle >= config.max_slope_climb_angle
                    {
                        res.wall_normal = Some(hit.normal);
                    }
                }
            }
            let travelled = seg * hit.toi;
            let total_len = seg.length() + rem_after.length();
            let frac_left = if total_len > 0.0 {
                (1.0 - travelled.length() / total_len).max(0.0)
            } else {
                0.0
            };
            Some(BaryxSweepResult2d::Landed {
                translation: from + travelled,
                remaining: seg - travelled + rem_after,
                seconds_left: sec_left * frac_left,
                hit,
            })
        };

        for _ in 0..MAX_SWEEP_ITERS {
            let dist = remaining.length();
            if dist <= SWEEP_MIN_STEP * length_unit {
                break;
            }
            let dir = remaining / dist;
            let current_tf = Transform2 {
                p: pose.p + to_bx_vec2(translation),
                q: pose.q,
            };
            let Some((hit, toi, normal)) = self.cast_solid_2d(
                shape,
                current_tf,
                dir,
                dist,
                margin,
                qf,
                filter,
                exclude_body,
                false,
                None,
            )?
            else {
                translation += remaining;
                break;
            };

            let allowed = dir * toi;
            translation += allowed;
            remaining -= allowed;
            if let Some(landing) =
                check_one_way(previous, translation, remaining, seconds_left, result)
            {
                path.push(Transform2 {
                    p: pose.p + to_bx_vec2(landing.translation()),
                    q: pose.q,
                });
                return Ok(landing);
            }
            previous = translation;

            let speed = if seconds_left > 0.0 {
                (dist / seconds_left).min(max_speed)
            } else {
                0.0
            };
            seconds_left *= (1.0 - toi / dist).max(0.0);
            let hit_tf = Transform2 {
                p: pose.p + to_bx_vec2(translation),
                q: pose.q,
            };
            path.push(hit_tf);

            let facing = normal.dot(up);
            solid_grounded |= facing >= GROUND_DOT;
            result.collision_count += 1;
            let angle = facing.clamp(-1.0, 1.0).acos();
            let is_ceiling = facing < -GROUND_DOT;
            let is_wall = is_platformer && angle >= config.max_slope_climb_angle && !is_ceiling;
            let is_nonslip_slope = is_platformer && angle <= config.min_slope_slide_angle;
            if is_platformer {
                if is_ceiling {
                    result.hit_ceiling = true;
                } else if result.wall_normal.is_none()
                    && angle > 0.0
                    && angle >= config.max_slope_climb_angle
                {
                    result.wall_normal = Some(normal);
                }
            }

            // Autostep for platformers hitting a wall.
            if is_wall
                && let Some(step) = config.autostep
                && self.try_autostep_2d(
                    shape,
                    config,
                    step,
                    hit.body,
                    hit_tf,
                    up,
                    qf,
                    filter,
                    pass,
                    exclude_body,
                    &mut translation,
                    &mut remaining,
                    path,
                )
            {
                previous = translation;
                continue;
            }

            // Record dynamic push if configured.
            if let Some(push) = filter.push
                && seconds > 0.0
                && let Some(&target_entity) = self.body_entities.get(&hit.body)
                && let Some(target_entry) = self.bodies.get(&target_entity)
                && target_entry.motion == RigidBodyMode::Dynamic
                && pushed_bodies.insert(target_entity)
            {
                let push_dir = -normal;
                let incoming = dir * speed;
                if incoming.dot(push_dir) > 0.0 {
                    let target_tf = self
                        .storage
                        .world()
                        .body_transform(hit.body)
                        .unwrap_or_default();
                    let local_point =
                        from_bx_vec2(target_tf.q.inv_rotate(hit.witness_target - target_tf.p));
                    pushes.push(BaryxPendingPush {
                        target_entity,
                        local_point,
                        direction: push_dir,
                        velocity: incoming,
                        push,
                    });
                }
            }

            if is_platformer {
                remaining = slide_along_surface_2d(
                    desired,
                    remaining,
                    normal,
                    up,
                    is_wall,
                    is_nonslip_slope,
                    length_unit,
                );
            } else {
                let into = remaining.dot(normal);
                if into < 0.0 {
                    remaining = project_tangent_2d(remaining, normal)
                        + normal * (NORMAL_NUDGE * length_unit);
                } else {
                    break;
                }
            }
        }

        if let Some(landing) =
            check_one_way(previous, translation, Vec2::ZERO, seconds_left, result)
        {
            path.push(Transform2 {
                p: pose.p + to_bx_vec2(landing.translation()),
                q: pose.q,
            });
            Ok(landing)
        } else {
            path.push(Transform2 {
                p: pose.p + to_bx_vec2(translation),
                q: pose.q,
            });
            Ok(BaryxSweepResult2d::Complete {
                translation,
                solid_grounded,
            })
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn try_autostep_2d(
        &self,
        shape: &BaryxShape2d,
        config: PlatformerConfig,
        autostep: crate::PlatformerAutostep,
        stair_body: BodyId,
        character_tf: Transform2,
        up: Vec2,
        qf: QueryFilter2d,
        filter: crate::query::SweepFilter,
        pass: Option<&OneWayPassThrough2d>,
        exclude_body: Option<BodyId>,
        translation: &mut Vec2,
        remaining: &mut Vec2,
        path: &mut Vec<Transform2>,
    ) -> bool {
        let margin = config.margin;
        let max_height = autostep.max_height + margin;
        let min_width = autostep.min_width + margin;
        let exclude_dyn = !autostep.include_dynamic_bodies;
        if exclude_dyn && self.storage.world().body_type(stair_body) == Some(BodyType::Dynamic) {
            return false;
        }
        let Some(horiz_dir) = (*remaining - up * remaining.dot(up)).try_normalize() else {
            return false;
        };
        let cast_obs = |tf: Transform2, dir: Vec2, dist: f32| -> Option<(f32, Vec2)> {
            let solid = self
                .cast_solid_2d(
                    shape,
                    tf,
                    dir,
                    dist,
                    margin,
                    qf,
                    filter,
                    exclude_body,
                    exclude_dyn,
                    None,
                )
                .ok()
                .flatten()
                .map(|(_, toi, n)| (toi, n));
            let ow = self
                .cast_one_way_2d(
                    shape,
                    tf,
                    dir,
                    dist,
                    margin,
                    up,
                    qf,
                    filter,
                    pass,
                    exclude_body,
                    exclude_dyn,
                    None,
                    false,
                )
                .map(|h| (h.toi, h.normal));
            match (solid, ow) {
                (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
                (a, b) => a.or(b),
            }
        };
        if cast_obs(character_tf, up, max_height).is_some() {
            return false;
        }
        let shifted = Transform2 {
            p: character_tf.p + to_bx_vec2(up * max_height),
            q: character_tf.q,
        };
        if cast_obs(shifted, horiz_dir, min_width).is_some() {
            return false;
        }
        let landing_probe = Transform2 {
            p: shifted.p + to_bx_vec2(horiz_dir * min_width),
            q: shifted.q,
        };
        let Some((drop_toi, hit_normal)) = cast_obs(landing_probe, -up, max_height) else {
            return false;
        };
        let step_height = max_height - drop_toi;
        if step_height <= SWEEP_MIN_STEP {
            return false;
        }
        let vertical_rem = up * remaining.dot(up);
        let horizontal_rem = *remaining - vertical_rem;
        let slope_motion = project_tangent_2d(horizontal_rem, hit_normal)
            + project_tangent_2d(vertical_rem, hit_normal);
        let angle = hit_normal.dot(up).clamp(-1.0, 1.0).acos();
        if slope_motion.dot(up) >= 0.0 && angle > config.max_slope_climb_angle {
            return false;
        }
        let step = up * step_height;
        let horizontal_nudge = horiz_dir * horiz_dir.dot(*remaining).min(min_width);
        let raised = Transform2 {
            p: character_tf.p + to_bx_vec2(step),
            q: character_tf.q,
        };
        let nudge_dist = horizontal_nudge.length();
        if nudge_dist > SWEEP_MIN_STEP
            && self
                .cast_one_way_2d(
                    shape,
                    raised,
                    horizontal_nudge / nudge_dist,
                    nudge_dist,
                    margin,
                    up,
                    qf,
                    filter,
                    pass,
                    exclude_body,
                    exclude_dyn,
                    None,
                    false,
                )
                .is_some()
        {
            return false;
        }
        *remaining -= step + horizontal_nudge;
        *translation += step + horizontal_nudge;
        path.push(raised);
        path.push(Transform2 {
            p: raised.p + to_bx_vec2(horizontal_nudge),
            q: raised.q,
        });
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn sweep_2d_character(
        &self,
        shape: &BaryxShape2d,
        config: PlatformerConfig,
        pose: PhysicsPose2d,
        displacement: Vec2,
        delta: Duration,
        filter: crate::query::SweepFilter,
        pass: Option<&OneWayPassThrough2d>,
        is_platformer: bool,
    ) -> Result<(PlatformerMovement, Vec<BaryxPendingPush>, Vec<Transform2>), PhysicsError2d> {
        let scene_tf = to_bx_tf2(pose)?;
        let destination = pose.translation + displacement;
        if !nara_physics::has_finite_squared_length(displacement.to_array())
            || !destination.is_finite()
        {
            return Err(PhysicsError2d::InvalidDisplacement);
        }
        shape.validate_pose(scene_tf)?;
        shape.validate_pose(Transform2 {
            p: to_bx_vec2(destination),
            q: scene_tf.q,
        })?;

        let ppm = self.pixels_per_meter;
        let inv_ppm = self.inv_ppm();
        let world_shape = self.to_world_baryx_shape(shape);
        let shape = &world_shape;
        let tf = self.to_world_tf(pose)?;
        let displacement = displacement * inv_ppm;
        let config = scale_platformer_config(config, inv_ppm);

        let up = config.up.normalize_or_zero();
        let margin = config.margin;
        let length_unit = 1.0;
        let seconds = delta.as_secs_f32();
        let mut excluded = [BodyId::default(); 4];
        let qf = QueryFilter2d {
            sensor_mode: SensorMode::Exclude,
            ..self.query_filter(filter.query, &mut excluded)
        };
        let mut result = PlatformerMovement::default();
        let mut pushes = Vec::new();
        let mut pushed_bodies = EntityHashSet::default();
        let mut path = vec![tf];

        // Resolve initial solid penetration before sweeping (critical for TopDown zero-displacement
        // depenetration and overlapping obstacles).
        let mut depen = Vec2::ZERO;
        let depen_threshold = if is_platformer {
            -1.0e-5 * length_unit
        } else {
            margin - 1.0e-5 * length_unit
        };
        let mut depen_contacts = Vec::new();
        for _ in 0..4 {
            let cur_tf = Transform2 {
                p: tf.p + to_bx_vec2(depen),
                q: tf.q,
            };
            let mut best_push = Vec2::ZERO;
            let mut best_depth = 0.0_f32;
            for part in &shape.parts {
                let (base_part, _) = castable_shape_2d(part);
                depen_contacts.clear();
                if self
                    .storage
                    .world()
                    .collide_shape(&base_part, cur_tf, margin, qf, &mut depen_contacts)
                    .is_ok()
                {
                    for c in &depen_contacts {
                        if c.separation >= depen_threshold {
                            continue;
                        }
                        let Some(&entity) = self.body_entities.get(&c.body) else {
                            continue;
                        };
                        if filter.owner == Some(entity)
                            || !filter.query.includes_entity(entity)
                            || self.is_one_way_entity(entity)
                        {
                            continue;
                        }
                        let n = from_bx_vec2(c.contact_normal).normalize_or_zero();
                        let depth = margin - c.separation;
                        if n != Vec2::ZERO && depth > best_depth {
                            best_depth = depth;
                            best_push = n * depth;
                        }
                    }
                }
            }
            if best_depth <= SWEEP_MIN_STEP * length_unit {
                break;
            }
            depen += best_push;
            result.collision_count += 1;
        }
        let sweep_tf = Transform2 {
            p: tf.p + to_bx_vec2(depen),
            q: tf.q,
        };
        if depen != Vec2::ZERO {
            path.push(sweep_tf);
        }

        let probe_margin = margin + NORMAL_NUDGE * length_unit;
        let probe_dist = GROUND_PREDICTION * length_unit;
        let starting_ground = if is_platformer {
            self.ground_hit_2d(
                shape,
                sweep_tf,
                up,
                probe_dist,
                probe_margin,
                qf,
                filter,
                pass,
                None,
                None,
            )
        } else {
            None
        };

        let (sweep_translation, landed) = self.sweep_movement_2d(
            shape,
            config,
            sweep_tf,
            displacement,
            seconds,
            qf,
            filter,
            pass,
            None,
            is_platformer,
            &mut result,
            &mut pushes,
            &mut pushed_bodies,
            &mut path,
        )?;
        let mut translation = depen + sweep_translation;

        if is_platformer {
            let desired_up = displacement.dot(up);
            let moved_up = translation.dot(up);
            let taking_off = !landed && desired_up > 0.0 && moved_up > 0.0;
            let mut ground = None;
            if desired_up <= 0.0
                && moved_up <= (NORMAL_NUDGE + SWEEP_MIN_STEP) * length_unit
                && let Some(snap) = config.snap_to_ground
                && starting_ground.is_some()
                && let Some(hit) = self.ground_hit_2d(
                    shape,
                    Transform2 {
                        p: tf.p + to_bx_vec2(translation),
                        q: tf.q,
                    },
                    up,
                    snap,
                    margin,
                    qf,
                    filter,
                    pass,
                    None,
                    None,
                )
            {
                translation -= up * hit.toi;
                ground = Some(hit);
            }

            let end = Transform2 {
                p: tf.p + to_bx_vec2(translation),
                q: tf.q,
            };
            path.push(end);
            if !taking_off && ground.is_none() {
                ground = if translation == Vec2::ZERO {
                    starting_ground
                } else {
                    self.ground_hit_2d(
                        shape,
                        end,
                        up,
                        probe_dist,
                        probe_margin,
                        qf,
                        filter,
                        pass,
                        None,
                        None,
                    )
                };
            }

            // Sweep moving-platform carry against other obstacles, excluding the support body.
            if let Some(support) = starting_ground
                && seconds > 0.0
                && ground.is_none_or(|hit| hit.body_id == support.body_id)
                && self.storage.world().body_type(support.body_id) != Some(BodyType::Static)
                && let Some(vel) = self.body_velocity_at_point_2d(support.body_id, support.point)
            {
                let carry = vel * seconds;
                if carry != Vec2::ZERO {
                    let end_pose = from_bx_tf2(end);
                    let carry_dest = end_pose.translation + carry;
                    if !nara_physics::has_finite_squared_length(carry.to_array())
                        || !carry_dest.is_finite()
                    {
                        return Err(PhysicsError2d::InvalidDisplacement);
                    }
                    shape.validate_pose(Transform2 {
                        p: to_bx_vec2(carry_dest),
                        q: end.q,
                    })?;
                    let (carried, carried_landed) = self.sweep_movement_2d(
                        shape,
                        config,
                        end,
                        carry,
                        seconds,
                        qf,
                        filter,
                        pass,
                        Some(support.body_id),
                        true,
                        &mut result,
                        &mut pushes,
                        &mut pushed_bodies,
                        &mut path,
                    )?;
                    translation += carried;
                    if !taking_off || carried_landed {
                        let carried_end = Transform2 {
                            p: end.p + to_bx_vec2(carried),
                            q: end.q,
                        };
                        let obstacle_ground = self.ground_hit_2d(
                            shape,
                            carried_end,
                            up,
                            probe_dist,
                            probe_margin,
                            qf,
                            filter,
                            pass,
                            Some(support.body_id),
                            None,
                        );
                        ground = if taking_off {
                            obstacle_ground
                        } else {
                            let relative_end = Transform2 {
                                p: end.p + to_bx_vec2(carried - carry),
                                q: end.q,
                            };
                            shape.validate_pose(relative_end)?;
                            let support_ground = self.ground_hit_2d(
                                shape,
                                relative_end,
                                up,
                                probe_dist,
                                probe_margin,
                                qf,
                                filter,
                                pass,
                                None,
                                Some(support.body_id),
                            );
                            match (obstacle_ground, support_ground) {
                                (Some(a), Some(b)) => Some(if a.toi <= b.toi { a } else { b }),
                                (a, b) => a.or(b),
                            }
                        };
                    }
                }
            }

            result.grounded = ground.is_some();
            result.slope_angle = ground.map(|h| h.normal.dot(up).clamp(0.0, 1.0).acos());
        }

        result.translation = translation * ppm;
        for p in &mut pushes {
            p.local_point *= ppm;
            p.velocity *= ppm;
        }
        Ok((result, pushes, path))
    }

    fn body_velocity_at_point_2d(&self, body_id: BodyId, world_point: Vec2) -> Option<Vec2> {
        if let Some(&entity) = self.body_entities.get(&body_id)
            && let Some(entry) = self.bodies.get(&entity)
            && entry.motion == RigidBodyMode::KinematicPosition
        {
            let tf = self.storage.world().body_transform(body_id)?;
            let (lin, ang) = entry.kinematic_vel;
            let r = world_point - from_bx_vec2(tf.p);
            return Some(lin + Vec2::new(-ang * r.y, ang * r.x));
        }
        self.storage
            .world()
            .velocity_at_point(body_id, to_bx_vec2(world_point))
            .map(from_bx_vec2)
    }

    fn apply_character_pushes(&mut self) {
        let ppm = self.pixels_per_meter;
        let inv_ppm = 1.0 / ppm;
        for BaryxPendingPush {
            target_entity,
            local_point,
            direction,
            velocity,
            push,
        } in self.pending_pushes.drain(..)
        {
            let Some(entry) = self.bodies.get(&target_entity) else {
                continue;
            };
            if entry.parked || entry.motion != RigidBodyMode::Dynamic || entry.cached_mass <= 0.0 {
                continue;
            }
            let Some(tf) = self.storage.world().body_transform(entry.body_id) else {
                continue;
            };
            let world_point = tf.p + tf.q.rotate(to_bx_vec2(local_point * inv_ppm));
            let target_vel = self
                .storage
                .world()
                .velocity_at_point(entry.body_id, world_point)
                .map_or(Vec2::ZERO, |v| from_bx_vec2(v) * ppm);
            let closing = (velocity - target_vel).dot(direction);
            let impulse = push.impulse(entry.cached_mass, closing);
            if impulse > 0.0 {
                checked_native!(
                    self,
                    self.storage
                        .world_mut()
                        .apply_impulse(entry.body_id, to_bx_vec2(direction * (impulse * inv_ppm)))
                );
            }
        }
    }

    // ---- Debug Draw ----

    #[cfg(feature = "debug-draw")]
    pub(crate) fn draw_debug(
        &self,
        config: &crate::PhysicsDebugDraw2dConfig,
        draw: &mut nara_render_frame::DebugDraw2d,
    ) {
        let ppm = self.pixels_per_meter;
        let inv_ppm = self.inv_ppm();

        let mut joint_owners: Vec<Entity> = self.joints.keys().copied().collect();
        joint_owners.sort_unstable_by_key(|&owner| (self.joints[&owner].order, owner));
        for owner in joint_owners {
            if draw.remaining_lines() == 0 {
                return;
            }
            let joint = &self.joints[&owner];
            let (Some(ta), Some(tb)) = (
                self.storage.world().body_transform(joint.body_a),
                self.storage.world().body_transform(joint.body_b),
            ) else {
                continue;
            };
            let pa = from_bx_vec2(ta.p) * ppm;
            let pb = from_bx_vec2(tb.p) * ppm;
            let from = from_bx_vec2(
                ta.p + ta
                    .q
                    .rotate(to_bx_vec2(joint.spec.first_frame.translation * inv_ppm)),
            ) * ppm;
            let to = from_bx_vec2(
                tb.p + tb
                    .q
                    .rotate(to_bx_vec2(joint.spec.second_frame.translation * inv_ppm)),
            ) * ppm;
            draw.line(pa, from, config.joint_color);
            draw.line(from, to, config.joint_color);
            draw.line(to, pb, config.joint_color);
        }

        let mut body_entities: Vec<Entity> = self.bodies.keys().copied().collect();
        body_entities.sort_unstable_by_key(|&e| (self.body_order_key(e), e));
        for entity in body_entities {
            if draw.remaining_lines() == 0 {
                return;
            }
            let entry = &self.bodies[&entity];
            if entry.parked {
                continue;
            }
            let Some(col) = &entry.collider else {
                continue;
            };
            let color = if col.sensor {
                config.sensor_color
            } else {
                match entry.motion {
                    RigidBodyMode::KinematicPosition | RigidBodyMode::KinematicVelocity => {
                        config.kinematic_color
                    }
                    RigidBodyMode::Dynamic => {
                        if self
                            .storage
                            .world()
                            .is_body_awake(entry.body_id)
                            .unwrap_or(true)
                        {
                            config.dynamic_color
                        } else {
                            config.sleeping_color
                        }
                    }
                    RigidBodyMode::Static => config.static_color,
                }
            };
            self.draw_entity_collider(entity, draw, color);
        }
    }

    #[cfg(feature = "debug-draw")]
    pub(crate) fn draw_entity_collider(
        &self,
        entity: Entity,
        draw: &mut nara_render_frame::DebugDraw2d,
        color: nara_core::Color,
    ) {
        let Some(entry) = self.bodies.get(&entity) else {
            return;
        };
        if entry.parked {
            return;
        }
        let Some(col) = &entry.collider else {
            return;
        };
        let Some(tf) = self.storage.world().body_transform(entry.body_id) else {
            return;
        };
        let ppm = self.pixels_per_meter;
        for mounted in &col.shapes {
            if draw.remaining_lines() == 0 {
                break;
            }
            if let Some(desc) = self.storage.world().shape(mounted.id) {
                let stf = compose_tf2(tf, desc.local_transform);
                draw_bx_shape_2d(draw, stf, &desc.shape, ppm, color);
            }
        }
    }
}

#[cfg(feature = "debug-draw")]
fn draw_bx_shape_2d(
    draw: &mut nara_render_frame::DebugDraw2d,
    pose: Transform2,
    shape: &Shape2d,
    ppm: f32,
    color: nara_core::Color,
) {
    const CIRCLE_SEGMENTS: usize = 24;
    const CAP_SEGMENTS: usize = CIRCLE_SEGMENTS / 2;

    let world_pt = |local: BxVec2| from_bx_vec2(pose.p + pose.q.rotate(local)) * ppm;
    let draw_loop = |draw: &mut nara_render_frame::DebugDraw2d,
                     mut pts: Box<dyn Iterator<Item = BxVec2> + '_>| {
        let Some(first) = pts.next() else {
            return;
        };
        let first = world_pt(first);
        let mut prev = first;
        for pt in pts {
            if draw.remaining_lines() == 0 {
                return;
            }
            let next = world_pt(pt);
            draw.line(prev, next, color);
            prev = next;
        }
        if draw.remaining_lines() > 0 {
            draw.line(prev, first, color);
        }
    };

    match shape {
        Shape2d::Box(b) => {
            let hx = b.half_extents.x;
            let hy = b.half_extents.y;
            draw.box_outline(
                [
                    world_pt(BxVec2::new(-hx, -hy)),
                    world_pt(BxVec2::new(hx, -hy)),
                    world_pt(BxVec2::new(hx, hy)),
                    world_pt(BxVec2::new(-hx, hy)),
                ],
                color,
            );
        }
        Shape2d::Circle(c) => {
            let center = c.center;
            let r = c.radius;
            draw_loop(
                draw,
                Box::new((0..CIRCLE_SEGMENTS).map(move |i| {
                    let (sin, cos) = (TAU * i as f32 / CIRCLE_SEGMENTS as f32).sin_cos();
                    BxVec2::new(center.x + cos * r, center.y + sin * r)
                })),
            );
        }
        Shape2d::Capsule(c) => {
            let axis = c.b - c.a;
            let len = axis.length();
            let dir = if len > 1.0e-6 {
                axis * (1.0 / len)
            } else {
                BxVec2::new(0.0, 1.0)
            };
            let perp = BxVec2::new(dir.y, -dir.x);
            let r = c.radius;
            let cap_b = (0..=CAP_SEGMENTS).map(move |i| {
                let (sin, cos) = (PI * i as f32 / CAP_SEGMENTS as f32).sin_cos();
                c.b + perp * (cos * r) + dir * (sin * r)
            });
            let cap_a = (0..=CAP_SEGMENTS).map(move |i| {
                let (sin, cos) = (PI * i as f32 / CAP_SEGMENTS as f32).sin_cos();
                c.a - perp * (cos * r) - dir * (sin * r)
            });
            draw_loop(draw, Box::new(cap_b.chain(cap_a)));
        }
        Shape2d::Segment(s) => {
            draw.line(world_pt(s.a), world_pt(s.b), color);
        }
        Shape2d::ChainSegment(c) => {
            draw.line(world_pt(c.a), world_pt(c.b), color);
        }
        Shape2d::Polygon(p) => {
            let count = (p.count as usize).min(p.vertices.len());
            draw_loop(draw, Box::new(p.vertices[..count].iter().copied()));
        }
        Shape2d::Scaled(s) => {
            draw_bx_shape_2d(draw, pose, s.shape(), ppm, color);
        }
    }
}

// ---- Stateless 2D Baryx Scene ----

pub(crate) struct BaryxStaticScene2d {
    world: World2d,
    shape_ids: HashMap<ShapeId, StaticColliderId>,
    id_shapes: HashMap<StaticColliderId, (Vec<ShapeId>, bool, bool)>,
    total_colliders: usize,
}

impl BaryxStaticScene2d {
    pub(crate) fn build<'a>(
        colliders: impl IntoIterator<Item = (StaticColliderId, &'a crate::stateless::StaticCollider2d)>,
    ) -> Result<Self, CollisionError> {
        let mut world = World2d::new();
        let mut shape_ids = HashMap::new();
        let mut id_shapes = HashMap::new();
        let mut total_colliders = 0;

        for (id, collider) in colliders {
            total_colliders += 1;
            let tf = to_bx_tf2(*collider.position())?;
            let bx_shape = collider.shape().baryx_shape()?;
            bx_shape.validate_pose(tf)?;

            let mut desc = BodyDesc2d::static_at(tf.p);
            desc.rotation = tf.q;
            desc.user_data = id as u64;
            let body_id = world
                .create_body(desc)
                .map_err(|_| CollisionError::InvalidGeometry("Invalid static collider pose"))?;
            if !collider.is_enabled() {
                let _ = world.set_body_enabled(body_id, false);
            }

            let mut attached = Vec::with_capacity(bx_shape.parts.len());
            for part in &bx_shape.parts {
                let mut sdesc = ShapeDesc2d::new(part.clone());
                sdesc.is_sensor = collider.is_sensor();
                sdesc.user_data = id as u64;
                let sid = world.attach_shape(body_id, sdesc).map_err(|_| {
                    CollisionError::InvalidGeometry("Invalid static collider shape")
                })?;
                shape_ids.insert(sid, id);
                attached.push(sid);
            }
            id_shapes.insert(id, (attached, collider.is_sensor(), collider.is_enabled()));
        }
        world
            .sync_queries()
            .map_err(|_| CollisionError::InvalidGeometry("invalid query state"))?;
        Ok(Self {
            world,
            shape_ids,
            id_shapes,
            total_colliders,
        })
    }

    pub(crate) fn collider_count(&self) -> usize {
        self.total_colliders
    }

    fn static_filter(filter: StaticQueryFilter<'_>) -> QueryFilter2d<'static> {
        QueryFilter2d {
            sensor_mode: if filter.include_sensors {
                SensorMode::Include
            } else {
                SensorMode::Exclude
            },
            ..QueryFilter2d::ALL
        }
    }

    fn surface_ray_hit_for_shape(
        &self,
        sid: ShapeId,
        id: StaticColliderId,
        ray: Ray2d,
        qf: QueryFilter2d,
        solid: bool,
    ) -> Result<Option<StaticRayHit<Vec2>>, CollisionError> {
        let Some(hit) = self
            .world
            .cast_ray_with_predicate(ray, qf, |cand, _| cand == sid)
            .map_err(|_| CollisionError::InvalidRayHit(id))?
        else {
            return Ok(None);
        };
        if !hit.started_inside || solid {
            if hit.t > f64::from(ray.max_t) {
                return Ok(None);
            }
            let normal = from_bx_vec2(hit.normal)
                .try_normalize()
                .ok_or(CollisionError::InvalidRayHit(id))?;
            let point = from_bx_vec2(hit.point);
            if !point.is_finite() {
                return Err(CollisionError::InvalidRayHit(id));
            }
            return Ok(Some(StaticRayHit {
                id,
                distance: hit.t as f32 + 0.0,
                point,
                normal,
            }));
        }
        // Surface ray starting inside solid: cast backward from strictly outside the shape's AABB
        // along -dir to find the exact exit surface and outward normal.
        let Some(desc) = self.world.shape(sid) else {
            return Ok(None);
        };
        let Some(body_tf) = self.world.body_transform(hit.body_id) else {
            return Ok(None);
        };
        let bounds = desc
            .shape
            .compute_aabb(compose_tf2(body_tf, desc.local_transform));
        let center = (bounds.min + bounds.max) * 0.5;
        let span = (bounds.max - bounds.min).length() + (ray.origin - center).length() + 1.0;
        let rev_ray = Ray2d {
            origin: ray.origin + ray.dir * span,
            dir: -ray.dir,
            max_t: span,
        };
        let Some(back_hit) = self
            .world
            .cast_ray_with_predicate(rev_ray, qf, |cand, _| cand == sid)
            .map_err(|_| CollisionError::InvalidRayHit(id))?
        else {
            return Ok(None);
        };
        let exit_t = (f64::from(span) - back_hit.t) as f32;
        if exit_t < 0.0 || exit_t > ray.max_t {
            return Ok(None);
        }
        let point = from_bx_vec2(ray.origin + ray.dir * exit_t);
        let normal = from_bx_vec2(back_hit.normal)
            .try_normalize()
            .ok_or(CollisionError::InvalidRayHit(id))?;
        Ok(Some(StaticRayHit {
            id,
            distance: exit_t + 0.0,
            point,
            normal,
        }))
    }

    pub(crate) fn cast_ray(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
        filter: StaticQueryFilter<'_>,
        solid: bool,
        include: impl Fn(StaticColliderId) -> bool,
    ) -> Result<Option<StaticRayHit<Vec2>>, CollisionError> {
        let hits =
            self.cast_ray_all_impl(origin, direction, max_distance, filter, solid, include)?;
        Ok(hits.into_iter().next())
    }

    pub(crate) fn cast_ray_all(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
        filter: StaticQueryFilter<'_>,
    ) -> Result<Vec<StaticRayHit<Vec2>>, CollisionError> {
        self.cast_ray_all_impl(origin, direction, max_distance, filter, false, |_| true)
    }

    fn cast_ray_all_impl(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
        filter: StaticQueryFilter<'_>,
        solid: bool,
        include: impl Fn(StaticColliderId) -> bool,
    ) -> Result<Vec<StaticRayHit<Vec2>>, CollisionError> {
        let ray = BaryxWorld2d::validate_ray_2d(origin, direction, max_distance)?;
        let qf = Self::static_filter(filter);
        let end = ray.origin + ray.dir * ray.max_t;
        let aabb = Aabb2 {
            min: BxVec2::new(ray.origin.x.min(end.x), ray.origin.y.min(end.y)),
            max: BxVec2::new(ray.origin.x.max(end.x), ray.origin.y.max(end.y)),
        };
        let mut candidates = Vec::new();
        self.world
            .query_aabb(aabb, qf, &mut candidates)
            .map_err(|_| CollisionError::InvalidGeometry("invalid query state"))?;
        let mut per_id = HashMap::<StaticColliderId, StaticRayHit<Vec2>>::new();
        for sid in candidates {
            let Some(&id) = self.shape_entities_id(sid) else {
                continue;
            };
            let Some(&(_, is_sensor, is_enabled)) = self.id_shapes.get(&id) else {
                continue;
            };
            if !is_enabled || !filter.includes(id, is_sensor) || !include(id) {
                continue;
            }
            if let Some(hit) = self.surface_ray_hit_for_shape(sid, id, ray, qf, solid)? {
                per_id
                    .entry(id)
                    .and_modify(|prev| {
                        if StaticRayHit::compare(prev, &hit).is_gt() {
                            *prev = hit;
                        }
                    })
                    .or_insert(hit);
            }
        }
        let mut hits: Vec<_> = per_id.into_values().collect();
        hits.sort_unstable_by(StaticRayHit::compare);
        Ok(hits)
    }

    fn shape_entities_id(&self, sid: ShapeId) -> Option<&StaticColliderId> {
        self.shape_ids.get(&sid)
    }

    pub(crate) fn shape_contacts(
        &self,
        shape: &BaryxShape2d,
        pose: PhysicsPose2d,
        max_clearance: f32,
        filter: StaticQueryFilter<'_>,
    ) -> Result<StaticShapeContacts<Vec2>, CollisionError> {
        if !nara_physics::valid_query_distance(max_clearance) {
            return Err(CollisionError::InvalidClearance);
        }
        let tf = to_bx_tf2(pose)?;
        shape.validate_pose(tf)?;
        let bounds = shape.compute_aabb(tf);
        let search = Aabb2 {
            min: bounds.min - BxVec2::splat(max_clearance),
            max: bounds.max + BxVec2::splat(max_clearance),
        };
        if !search.min.is_finite() || !search.max.is_finite() {
            return Err(CollisionError::InvalidClearance);
        }
        let qf = Self::static_filter(filter);
        let mut raw_hits = Vec::new();
        let mut per_id = HashMap::<StaticColliderId, StaticShapeContact<Vec2>>::new();
        for part in &shape.parts {
            raw_hits.clear();
            self.world
                .collide_shape(part, tf, max_clearance + 1.0e-4, qf, &mut raw_hits)
                .map_err(|_| CollisionError::InvalidClearance)?;
            for hit in &raw_hits {
                let Some(&id) = self.shape_ids.get(&hit.shape) else {
                    continue;
                };
                let Some(&(_, is_sensor, is_enabled)) = self.id_shapes.get(&id) else {
                    continue;
                };
                if !is_enabled || !filter.includes(id, is_sensor) {
                    continue;
                }
                if hit.separation > max_clearance {
                    continue;
                }
                let normal = from_bx_vec2(hit.contact_normal)
                    .try_normalize()
                    .unwrap_or(Vec2::Y);
                let contact = StaticShapeContact::new(
                    id,
                    from_bx_vec2(hit.witness_target),
                    from_bx_vec2(hit.witness_query),
                    normal,
                    hit.separation,
                );
                per_id
                    .entry(id)
                    .and_modify(|prev| {
                        if contact.surface_clearance < prev.surface_clearance {
                            *prev = contact;
                        }
                    })
                    .or_insert(contact);
            }
        }
        let mut contacts: Vec<_> = per_id.into_values().collect();
        contacts.sort_unstable_by_key(|c| c.id);
        Ok(StaticShapeContacts {
            contacts,
            unsupported_ids: Vec::new(),
        })
    }

    pub(crate) fn overlaps_shape(
        &self,
        shape: &BaryxShape2d,
        pose: PhysicsPose2d,
        filter: StaticQueryFilter<'_>,
    ) -> Result<bool, CollisionError> {
        let tf = to_bx_tf2(pose)?;
        shape.validate_pose(tf)?;
        let qf = Self::static_filter(filter);
        let mut buf = Vec::new();
        for part in &shape.parts {
            buf.clear();
            self.world
                .overlap_shape(part, tf, qf, &mut buf)
                .map_err(|_| CollisionError::InvalidGeometry("Invalid overlap shape"))?;
            for &sid in &buf {
                if let Some(&id) = self.shape_ids.get(&sid)
                    && let Some(&(_, is_sensor, is_enabled)) = self.id_shapes.get(&id)
                    && is_enabled
                    && filter.includes(id, is_sensor)
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    pub(crate) fn move_top_down(
        &self,
        shape: &BaryxShape2d,
        margin: f32,
        pose: PhysicsPose2d,
        desired: Vec2,
    ) -> Result<CharacterMovement, CollisionError> {
        let tf = to_bx_tf2(pose).map_err(|_| CollisionError::InvalidPose)?;
        if !desired.is_finite() {
            return Err(CollisionError::InvalidMovement);
        }
        let qf = QueryFilter2d {
            sensor_mode: SensorMode::Exclude,
            ..QueryFilter2d::ALL
        };
        let part = &shape.parts[0];
        let mut translation = Vec2::ZERO;
        let mut remaining = desired;
        let mut collision_count = 0u32;
        for _ in 0..MAX_SWEEP_ITERS {
            let dist = remaining.length();
            if dist <= SWEEP_MIN_STEP {
                break;
            }
            let dir = remaining / dist;
            let current_tf = Transform2 {
                p: tf.p + to_bx_vec2(translation),
                q: tf.q,
            };
            let cast_len = dist + margin;
            let hit = self
                .world
                .cast_shape_with_collector(part, current_tf, to_bx_vec2(dir * cast_len), qf, |h| {
                    matches!(
                        h.status,
                        ShapeCastStatus2d::Hit
                            | ShapeCastStatus2d::InitialOverlap
                            | ShapeCastStatus2d::ZeroMotion
                    )
                })
                .map_err(|_| CollisionError::InvalidMovement)?;
            let Some(hit) = hit else {
                translation += remaining;
                break;
            };
            let travel = (hit.fraction * cast_len - margin).max(0.0).min(dist);
            translation += dir * travel;
            remaining -= dir * travel;
            collision_count += 1;
            let normal = from_bx_vec2(hit.surface_normal).normalize_or_zero();
            let into = remaining.dot(normal);
            if normal != Vec2::ZERO && into < 0.0 {
                remaining -= normal * into;
            } else {
                break;
            }
        }
        Ok(CharacterMovement {
            translation,
            collision_count,
        })
    }
}

#[cfg(not(feature = "rapier"))]
pub(crate) fn compute_static_aabb_2d(shape: &BaryxShape2d, pose: PhysicsPose2d) -> StaticAabb2d {
    let tf = to_bx_tf2(pose).unwrap_or_default();
    let b = shape.compute_aabb(tf);
    StaticAabb2d {
        mins: from_bx_vec2(b.min),
        maxs: from_bx_vec2(b.max),
    }
}

mod solver_cache;

#[cfg(test)]
mod w107b_debt_tests {
    use super::*;
    use crate::{
        CollisionEvent2d, Physics2dPlugin, PhysicsWorld2d, RigidBody2d, Sensor2d, SensorEvent2d,
    };
    use nara_app::App;
    use nara_ecs::Disabled;
    use nara_scene::spatial::{
        FloatingOrigin3d, FloatingOriginSettings3d, OriginExempt, SpatialPlugin,
    };

    const STEP: Duration = Duration::from_nanos(16_666_667);

    fn baryx_app() -> App {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, Physics2dPlugin::baryx()))
            .unwrap();
        app
    }

    fn baryx_ref(world: &PhysicsWorld2d) -> &BaryxWorld2d {
        match &world.inner {
            crate::backend::WorldInner2d::Baryx(b) => b,
            #[cfg(feature = "rapier")]
            _ => panic!("expected Baryx 2D backend"),
        }
    }

    fn baryx_mut(world: &mut PhysicsWorld2d) -> &mut BaryxWorld2d {
        match &mut world.inner {
            crate::backend::WorldInner2d::Baryx(b) => b,
            #[cfg(feature = "rapier")]
            _ => panic!("expected Baryx 2D backend"),
        }
    }

    fn canonical(
        b: &BaryxWorld2d,
        entities: &[Entity],
        raw: &[u8],
    ) -> Result<Vec<u8>, nara_app::FixedDigestError> {
        let order = |e| entities.iter().position(|&x| x == e).map(|i| i as u64);
        let mut out = FixedBytes::new(&order);
        b.encode_native_state(entities, &mut out, raw);
        out.try_finish()
    }

    // Reframe a native snapshot after changing only the cache field under test.
    fn edit_constraints(bytes: &[u8], edit: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
        use baryx_2d::foundation::binary::{
            BinaryLimits, BinaryReader, WorldKind, append_section, decode_frame, encode_frame,
        };
        let frame = decode_frame(bytes, WorldKind::World2d, BinaryLimits::default()).unwrap();
        let mut r = BinaryReader::new(frame.payload);
        let mut payload = Vec::new();
        let mut edit = Some(edit);
        while r.remaining() > 0 {
            let tag = r.u32().unwrap();
            let version = r.u16().unwrap();
            assert_eq!(r.u16().unwrap(), 0);
            let len = r.u64().unwrap() as usize;
            let mut data = r.bytes(len).unwrap().to_vec();
            if tag == u32::from_le_bytes(*b"CNST") {
                edit.take().unwrap()(&mut data);
            }
            append_section(&mut payload, tag, version, &data).unwrap();
        }
        let mut result = Vec::new();
        encode_frame(
            &mut result,
            WorldKind::World2d,
            frame.required_capabilities,
            &payload,
        )
        .unwrap();
        result
    }

    #[test]
    fn canonical_digest_includes_second_joint_and_spring_trailer() {
        let mut app = baryx_app();
        let ecs = app.world_mut().unwrap();
        let anchor = ecs.spawn((RigidBody2d::Static, Transform::IDENTITY)).id();
        let mut entities = vec![anchor];
        for x in [-2., 2.] {
            let bob = ecs
                .spawn((
                    RigidBody2d::Dynamic,
                    Collider2d::Circle { radius: 0.25 },
                    Transform::from_xyz(x, 0., 0.),
                ))
                .id();
            let joint = ecs
                .spawn(
                    Joint2d::new(anchor, bob, JointKind2d::Revolute { limits: None })
                        .with_anchors(Vec2::ZERO, Vec2::X * (-x)),
                )
                .id();
            entities.extend([bob, joint]);
        }
        app.step_fixed(STEP).unwrap();
        let b = baryx_mut(
            app.world_mut()
                .unwrap()
                .resource_mut::<PhysicsWorld2d>()
                .into_inner(),
        );
        let digest =
            |b: &BaryxWorld2d| canonical(b, &entities, &b.encode_binary_state().unwrap()).unwrap();
        let before = digest(b);
        let jid = b.joints[&entities[4]].joint_id;
        b.storage
            .world_mut()
            .set_joint_spring(jid, Some(baryx_2d::JointSpring2d::new(3., 0.7, 0.25)))
            .unwrap();
        let spring = digest(b);
        assert_ne!(before, spring);
        b.storage
            .world_mut()
            .set_joint_spring_limits(jid, Some(12.))
            .unwrap();
        let capped = digest(b);
        assert_ne!(spring, capped);
        let raw = b.encode_binary_state().unwrap();
        let changed = edit_constraints(&raw, |data| {
            let offset = 8 + (64 + 38) + (55 + 38);
            data[offset..offset + 4].copy_from_slice(&0.003f32.to_le_bytes());
        });
        assert_ne!(capped, canonical(b, &entities, &changed).unwrap());
        // A capped revolute joint has an extra 17 bytes before its spring impulse.
        let changed = edit_constraints(&raw, |data| {
            let offset = 8 + 2 * (64 + 38) + 17 - 4;
            data[offset..offset + 4].copy_from_slice(&0.125f32.to_le_bytes());
        });
        assert_ne!(capped, canonical(b, &entities, &changed).unwrap());
    }

    #[test]
    fn canonical_digest_includes_active_sleeping_durations_and_one_way_latches() {
        let mut app = baryx_app();
        let ecs = app.world_mut().unwrap();
        let floor = ecs
            .spawn((
                RigidBody2d::Static,
                Collider2d::Box {
                    half_extents: Vec2::new(5., 0.5),
                },
                Transform::IDENTITY,
            ))
            .id();
        let ball = ecs
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::Circle { radius: 0.5 },
                Transform::from_xyz(0., 1., 0.),
            ))
            .id();
        for step in 0..180 {
            app.step_fixed(STEP).unwrap();
            if step != 1 && step != 179 {
                continue;
            }
            let b = baryx_ref(app.world().resource::<PhysicsWorld2d>());
            let raw = b.encode_binary_state().unwrap();
            let encode = |bytes: &[u8]| canonical(b, &[floor, ball], bytes).unwrap();
            let before = encode(&raw);
            let changed = edit_constraints(&raw, |data| {
                let at = 8 + 8 * usize::from(step == 179);
                assert_eq!(&data[at..at + 8], &1u64.to_le_bytes());
                let duration = at + 8 + 160;
                data[duration..duration + 4].copy_from_slice(&0.003f32.to_le_bytes());
            });
            assert_ne!(before, encode(&changed));
            let mut ids: Vec<_> = b.shape_entities.keys().map(|s| s.raw()).collect();
            ids.sort_unstable();
            let latched = edit_constraints(&raw, |data| {
                // Zero joints, one active or sleeping contact, then the latch count.
                let at = 8 + 8 + 164 + 8;
                assert_eq!(&data[at..at + 8], &[0; 8]);
                data[at] = 1;
                let mut latch = Vec::from(ids[0].to_le_bytes());
                latch.extend(ids[1].to_le_bytes());
                latch.extend(1u32.to_le_bytes());
                data.splice(at + 8..at + 8, latch);
            });
            assert_ne!(before, encode(&latched));
        }
    }

    #[test]
    fn malformed_native_state_fails_the_canonical_digest() {
        let b = BaryxWorld2d::new();
        let raw = b.encode_binary_state().unwrap();
        for bad in [
            edit_constraints(&raw, |d| d.push(0)),
            edit_constraints(&raw, |d| d[..8].fill(255)),
            edit_constraints(&raw, |d| d.extend_from_slice(b"EXT2\0\0\0\0\0\0\0\0")),
        ] {
            assert!(matches!(
                canonical(&b, &[], &bad),
                Err(nara_app::FixedDigestError::Encoding(_))
            ));
        }
    }

    #[test]
    fn rollback_keeps_teleport_and_velocity_until_primitive_retry() {
        let mut app = baryx_app();
        let id = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::Circle { radius: 1. },
                Transform::IDENTITY,
                Velocity2d::default(),
            ))
            .id();
        app.step_fixed(STEP).unwrap();
        let ecs = app.world_mut().unwrap();
        let target = Transform::from_xyz(32., 4., 0.);
        let velocity = Velocity2d {
            linear: Vec2::X * 12.,
            ..Default::default()
        };
        let updated = Collider2d::Circle { radius: 2. };
        baryx_mut(ecs.resource_mut::<PhysicsWorld2d>().into_inner()).fail_attach_at = Some(1);
        ecs.entity_mut(id)
            .insert((updated.clone(), target, Teleport2d, velocity));
        app.step_fixed(STEP).unwrap();
        let ecs = app.world_mut().unwrap();
        assert!(ecs.resource::<PhysicsWorld2d>().body_error(id).is_some());
        assert_eq!(ecs.get::<Transform>(id), Some(&target));
        assert_eq!(ecs.get::<Velocity2d>(id), Some(&velocity));
        assert!(ecs.get::<Teleport2d>(id).is_some());
        baryx_mut(ecs.resource_mut::<PhysicsWorld2d>().into_inner()).fail_attach_at = None;
        app.step_fixed(STEP).unwrap();
        let ecs = app.world();
        let physics = ecs.resource::<PhysicsWorld2d>();
        assert!(physics.body_error(id).is_none());
        assert!(
            matches!(baryx_ref(physics).committed_collider_spec(id),Some((ColliderSpec::Primitive(spec),_)) if *spec == updated)
        );
        assert!(ecs.get::<Teleport2d>(id).is_none());
        assert!(ecs.get::<Transform>(id).unwrap().translation.x > 32.);
        assert!((ecs.get::<Velocity2d>(id).unwrap().linear.x - 12.).abs() < 0.001);
    }

    #[test]
    fn canonical_contact_feature_preserves_identity_across_orientation() {
        let encode = |features: [u16; 2], swap| {
            let mut points = features.map(|id| {
                (
                    [0.; 2],
                    [0.; 2],
                    [0.; 3],
                    canonical_contact_feature(id, swap),
                )
            });
            let mut out = FixedBytes::new(&|_| None);
            encode_contact_points(&mut points, &mut out);
            out.try_finish().unwrap()
        };
        assert_eq!(encode([1, 2], false), encode([0x8002, 0x8001], true));
        assert_ne!(encode([1, 2], false), encode([1, 3], false));
        for id in [0, 1, 0x7234, 0xffff] {
            assert_eq!(canonical_contact_feature(id, false), id);
            assert_eq!(canonical_contact_feature(id ^ 0x8000, true), id);
            assert_ne!(canonical_contact_feature(id ^ 1, false), id);
        }
    }

    #[test]
    fn second_attach_failure_preserves_native_and_wrapper_contact_state() {
        fn fixture(reject: bool) -> App {
            let mut app = baryx_app();
            let ecs = app.world_mut().unwrap();
            let floor = ecs
                .spawn((
                    RigidBody2d::Static,
                    Collider2d::Circle { radius: 1. },
                    Transform::IDENTITY,
                ))
                .id();
            ecs.spawn((
                RigidBody2d::Dynamic,
                Collider2d::Circle { radius: 1. },
                Transform::from_xyz(0., 1.9, 0.),
            ));
            app.step_fixed(STEP).unwrap();
            let physics = app.world().resource::<PhysicsWorld2d>();
            assert!(!baryx_ref(physics).active_shape_pairs.is_empty());
            if reject {
                let ecs = app.world_mut().unwrap();
                baryx_mut(ecs.resource_mut::<PhysicsWorld2d>().into_inner()).fail_attach_at =
                    Some(2);
                ecs.entity_mut(floor).remove::<Collider2d>().insert(
                    crate::CompoundCollider2d::new([0., 3.].map(|x| crate::CompoundBox2d {
                        center: Vec2::X * x,
                        half_extents: Vec2::splat(0.5),
                    }))
                    .unwrap(),
                );
            }
            app.step_fixed(STEP).unwrap();
            if reject {
                assert!(
                    app.world()
                        .resource::<PhysicsWorld2d>()
                        .body_error(floor)
                        .is_some()
                );
            }
            app
        }
        let control = fixture(false);
        let failed = fixture(true);
        let a = baryx_ref(control.world().resource::<PhysicsWorld2d>());
        let b = baryx_ref(failed.world().resource::<PhysicsWorld2d>());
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
    fn baryx_2d_rebase_refreshes_contacts_preserves_sleep_and_resyncs_kinematic_target() {
        let mut app = baryx_app();
        {
            let world = app.world_mut().unwrap();
            world.insert_resource(Physics2dConfig::with_pixels_per_meter(32.0).unwrap());
            world.insert_resource(FloatingOriginSettings3d {
                enabled: true,
                rebase_threshold: 500.0,
                ..FloatingOriginSettings3d::default()
            });
            world
                .resource_mut::<PhysicsWorld2d>()
                .set_gravity(Vec2::ZERO)
                .unwrap();
        }

        let world = app.world_mut().unwrap();
        let anchor = world
            .spawn((FloatingOrigin3d, Transform::from_xyz(0.0, 0.0, 0.0)))
            .id();

        // 1. Exempt sensor overlapping a shifted body at origin (will SEPARATE on rebase),
        //    and a second shifted body at x=+1000 (will NEWLY OVERLAP exempt sensor on rebase).
        let exempt_sensor = world
            .spawn((
                OriginExempt,
                RigidBody2d::Static,
                Collider2d::Box {
                    half_extents: Vec2::splat(20.0),
                },
                Sensor2d,
                Transform::from_xyz(0.0, 0.0, 0.0),
            ))
            .id();
        let separating_visitor = world
            .spawn((
                RigidBody2d::KinematicPosition,
                Collider2d::Box {
                    half_extents: Vec2::splat(16.0),
                },
                Transform::from_xyz(0.0, 0.0, 0.0),
            ))
            .id();
        let entering_visitor = world
            .spawn((
                RigidBody2d::KinematicPosition,
                Collider2d::Box {
                    half_extents: Vec2::splat(16.0),
                },
                Transform::from_xyz(1000.0, 0.0, 0.0),
            ))
            .id();

        // 2. Sleeping dynamic body far from origin (ppm = 32.0 introduces non-trivial scaling).
        let sleeper = world
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::Circle { radius: 8.0 },
                Transform::from_xyz(333.3, 444.7, 0.0),
            ))
            .id();

        // 3. Exempt KinematicPosition body with an active target.
        let exempt_kin = world
            .spawn((
                OriginExempt,
                RigidBody2d::KinematicPosition,
                Collider2d::Box {
                    half_extents: Vec2::splat(8.0),
                },
                Transform::from_xyz(200.0, 200.0, 0.0),
            ))
            .id();

        app.step_fixed(STEP).unwrap();
        {
            let world = app.world_mut().unwrap();
            let mut physics = world.resource_mut::<PhysicsWorld2d>();
            let b = baryx_mut(&mut physics);
            let sleeper_id = b.bodies[&sleeper].body_id;
            b.storage
                .world_mut()
                .set_body_sleeping(sleeper_id, true)
                .unwrap();
            assert!(!b.storage.world().is_body_awake(sleeper_id).unwrap());
            let committed = physics.committed_contacts();
            assert!(
                committed.iter().any(|p| p.is_sensor
                    && ((p.a == exempt_sensor && p.b == separating_visitor)
                        || (p.b == exempt_sensor && p.a == separating_visitor))),
                "expected initial overlap with separating_visitor: {committed:?}"
            );
            assert!(
                !committed
                    .iter()
                    .any(|p| (p.a == exempt_sensor && p.b == entering_visitor)
                        || (p.b == exempt_sensor && p.a == entering_visitor))
            );
            world.resource_mut::<Messages<SensorEvent2d>>().clear();
            world.resource_mut::<Messages<CollisionEvent2d>>().clear();
        }

        // Move exempt_kin so it has an active kinematic target, and move anchor to trigger +1000 X rebase.
        {
            let world = app.world_mut().unwrap();
            world
                .get_mut::<Transform>(exempt_kin)
                .unwrap()
                .translation
                .x = 210.0;
            world.get_mut::<Transform>(anchor).unwrap().translation.x = 1000.0;
        }
        app.step_fixed(STEP).unwrap();

        let world = app.world();
        let physics = world.resource::<PhysicsWorld2d>();
        let b = baryx_ref(physics);
        // Sleeping dynamic body must remain asleep across rebase even with ppm != 1.0.
        let sleeper_id = b.bodies[&sleeper].body_id;
        assert!(
            !b.storage.world().is_body_awake(sleeper_id).unwrap(),
            "sleeping dynamic body must not wake on WorldOriginRebase"
        );
        // Committed contacts must reflect the separated pair exiting and the newly overlapping pair entering!
        let committed = physics.committed_contacts();
        assert!(
            !committed
                .iter()
                .any(|p| (p.a == exempt_sensor && p.b == separating_visitor)
                    || (p.b == exempt_sensor && p.a == separating_visitor)),
            "separated exempt/shifted sensor contact should have exited: {committed:?}"
        );
        assert!(
            committed.iter().any(|p| p.is_sensor
                && ((p.a == exempt_sensor && p.b == entering_visitor)
                    || (p.b == exempt_sensor && p.a == entering_visitor))),
            "newly overlapping exempt/shifted sensor contact should have entered: {committed:?}"
        );
        // Exempt kinematic body must reach its target (210, 200) cleanly without jumping.
        let kin_pose = physics.body_pose(exempt_kin).unwrap();
        assert!(
            (kin_pose.translation - Vec2::new(210.0, 200.0)).length() < 1e-2,
            "exempt kinematic body should keep moving to target: {:?}",
            kin_pose.translation
        );
        // Next step publishes the queued rebase transitions cleanly.
        app.step_fixed(STEP).unwrap();
        let events: Vec<_> = app
            .world_mut()
            .unwrap()
            .resource_mut::<Messages<SensorEvent2d>>()
            .drain()
            .collect();
        assert!(events.iter().any(|e| matches!(
            e,
            SensorEvent2d::Exited { a, b }
                if (*a == exempt_sensor && *b == separating_visitor)
                    || (*b == exempt_sensor && *a == separating_visitor)
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            SensorEvent2d::Entered { a, b }
                if (*a == exempt_sensor && *b == entering_visitor)
                    || (*b == exempt_sensor && *a == entering_visitor)
        )));
    }

    #[test]
    fn baryx_2d_corrupted_checkpoint_fails_cleanly_leaving_world_intact() {
        let mut app = baryx_app();
        let ball = app
            .world_mut()
            .unwrap()
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::Circle { radius: 0.5 },
                Transform::from_xyz(1.0, 2.0, 0.0),
                Velocity2d {
                    linear: Vec2::new(2.0, -1.0),
                    angular: 0.5,
                },
            ))
            .id();
        for _ in 0..4 {
            app.step_fixed(STEP).unwrap();
        }
        let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
        let before_pose = physics.body_pose(ball).unwrap();
        let before_digest = baryx_ref(&physics).state_digest().unwrap();
        let mut cp = baryx_ref(&physics).try_capture_checkpoint().unwrap();
        BaryxWorld2d::corrupt_checkpoint_for_test(&mut cp);
        assert_eq!(
            baryx_mut(&mut physics).try_restore_checkpoint(&cp),
            Err(PhysicsError2d::CheckpointFailed)
        );
        assert_eq!(baryx_ref(&physics).state_digest(), Ok(before_digest));
        assert_eq!(physics.body_pose(ball), Some(before_pose));
    }

    #[test]
    #[should_panic(expected = "restore_checkpoint")]
    fn baryx_2d_restore_checkpoint_panics_on_corrupted_checkpoint() {
        let mut app = baryx_app();
        app.world_mut().unwrap().spawn((
            RigidBody2d::Dynamic,
            Collider2d::Circle { radius: 0.5 },
            Transform::IDENTITY,
        ));
        app.step_fixed(STEP).unwrap();
        let mut physics = app.world_mut().unwrap().resource_mut::<PhysicsWorld2d>();
        let mut cp = baryx_ref(&physics).try_capture_checkpoint().unwrap();
        BaryxWorld2d::corrupt_checkpoint_for_test(&mut cp);
        // Verify PhysicsWorld2d::restore_checkpoint panics instead of swallowing CheckpointFailed.
        let wrapped = crate::PhysicsCheckpoint2d::from_baryx_for_test(cp);
        physics.restore_checkpoint(&wrapped);
    }

    #[test]
    fn baryx_2d_encode_solver_state_is_deterministic_for_same_target_pushes_and_rebase_contacts() {
        let mut world = World::new();
        let e1 = world.spawn_empty().id();
        let e2 = world.spawn_empty().id();
        let untracked = world.spawn_empty().id();
        let tracked = [e1, e2];

        let push_a = BaryxPendingPush {
            target_entity: e1,
            local_point: Vec2::new(1.0, 2.0),
            direction: Vec2::X,
            velocity: Vec2::new(3.0, 0.0),
            push: CharacterPush::default(),
        };
        let push_b = BaryxPendingPush {
            target_entity: e1,
            local_point: Vec2::new(-1.0, 0.5),
            direction: Vec2::Y,
            velocity: Vec2::new(0.0, 4.0),
            push: CharacterPush::default(),
        };
        let push_untracked = BaryxPendingPush {
            target_entity: untracked,
            local_point: Vec2::ZERO,
            direction: Vec2::X,
            velocity: Vec2::ONE,
            push: CharacterPush::default(),
        };
        let pair_1 = ContactPair {
            a: e1,
            b: e2,
            point: Vec2::ZERO,
            normal: Vec2::Y,
            penetration: 0.1,
            is_sensor: false,
        };
        let pair_2 = ContactPair {
            a: e1,
            b: e2,
            point: Vec2::ONE,
            normal: Vec2::X,
            penetration: 0.2,
            is_sensor: true,
        };
        let pair_untracked = ContactPair {
            a: e1,
            b: untracked,
            point: Vec2::ZERO,
            normal: Vec2::Y,
            penetration: 0.3,
            is_sensor: false,
        };

        let encode = |pushes: Vec<BaryxPendingPush>, contacts: Vec<(ContactPair<Vec2>, bool)>| {
            let mut b = BaryxWorld2d::new();
            b.pending_pushes = pushes;
            b.pending_rebase_contacts = contacts;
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

    #[test]
    fn baryx_2d_park_and_retire_clean_one_way_passages_and_match_rapier_sleep_velocity() {
        let mut app = baryx_app();
        app.world_mut()
            .unwrap()
            .resource_mut::<PhysicsWorld2d>()
            .set_gravity(Vec2::ZERO)
            .unwrap();
        let world = app.world_mut().unwrap();
        let mover = world
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::Circle { radius: 0.5 },
                Transform::from_xyz(0.0, 0.0, 0.0),
                PhysicsDisablePolicy2d::Sleep,
            ))
            .id();
        let platform = world
            .spawn((
                RigidBody2d::Static,
                Collider2d::Box {
                    half_extents: Vec2::new(5.0, 0.5),
                },
                OneWayCollider2d::default(),
                Transform::from_xyz(0.0, -2.0, 0.0),
            ))
            .id();
        app.step_fixed(STEP).unwrap();
        // Seed velocity and one-way passage caches before parking.
        {
            let world = app.world_mut().unwrap();
            let mut physics = world.resource_mut::<PhysicsWorld2d>();
            let b = baryx_mut(&mut physics);
            let body_id = b.bodies[&mover].body_id;
            b.storage
                .world_mut()
                .set_body_velocity(body_id, BxVec2::new(4.0, 0.0), 0.25)
                .unwrap();
            b.solver_passages.insert((mover, platform));
            b.one_way_passages.entry(mover).or_default().insert(
                platform,
                BaryxCharPassage {
                    explicit: true,
                    natural: BTreeSet::new(),
                },
            );
        }
        // Disable (park) mover -> clears passage caches and sleeps at zero velocity (matching Rapier).
        app.world_mut().unwrap().entity_mut(mover).insert(Disabled);
        app.step_fixed(STEP).unwrap();
        {
            let b = baryx_ref(app.world().resource::<PhysicsWorld2d>());
            assert!(!b.one_way_passages.contains_key(&mover));
            assert!(!b.solver_passages.contains(&(mover, platform)));
            let (lin, ang) = b
                .storage
                .world()
                .body_velocity(b.bodies[&mover].body_id)
                .unwrap();
            assert_eq!(lin, BxVec2::ZERO);
            assert_eq!(ang, 0.0);
        }
        // Re-enable mover, then retire passage owner -> removes (mover, platform) from solver_passages too.
        app.world_mut()
            .unwrap()
            .entity_mut(mover)
            .remove::<Disabled>();
        app.step_fixed(STEP).unwrap();
        {
            let world = app.world_mut().unwrap();
            let mut physics = world.resource_mut::<PhysicsWorld2d>();
            let b = baryx_mut(&mut physics);
            b.solver_passages.insert((mover, platform));
        }
        app.world_mut().unwrap().despawn(mover);
        app.step_fixed(STEP).unwrap();
        assert!(
            !baryx_ref(app.world().resource::<PhysicsWorld2d>())
                .solver_passages
                .contains(&(mover, platform))
        );
    }

    #[test]
    fn baryx_2d_motorized_joint_updates_in_place_without_recreation_including_contact_toggle() {
        let mut app = baryx_app();
        let world = app.world_mut().unwrap();
        let anchor = world
            .spawn((
                RigidBody2d::Static,
                Collider2d::Circle { radius: 0.2 },
                Transform::IDENTITY,
            ))
            .id();
        let arm = world
            .spawn((
                RigidBody2d::Dynamic,
                Collider2d::Box {
                    half_extents: Vec2::new(1.0, 0.1),
                },
                Transform::from_xyz(1.0, 0.0, 0.0),
            ))
            .id();
        let joint = world
            .spawn((
                Joint2d {
                    first: anchor,
                    second: arm,
                    first_frame: PhysicsPose2d::IDENTITY,
                    second_frame: PhysicsPose2d::new(Vec2::new(-1.0, 0.0), 0.0),
                    kind: JointKind2d::Revolute { limits: None },
                    contacts_enabled: false,
                },
                JointMotor2d {
                    target_pos: 1.0,
                    target_vel: 0.0,
                    stiffness: 20.0,
                    damping: 2.0,
                    max_force: 100.0,
                },
            ))
            .id();
        app.step_fixed(STEP).unwrap();
        let initial_jid =
            baryx_ref(app.world().resource::<PhysicsWorld2d>()).joints[&joint].joint_id;
        app.step_fixed(STEP).unwrap();
        assert_eq!(
            baryx_ref(app.world().resource::<PhysicsWorld2d>()).joints[&joint].joint_id,
            initial_jid,
            "motorized joint must update drive in place instead of recreating every tick"
        );
        // Toggling contacts_enabled on a motorized joint must ALSO update in place and keep drive synced.
        app.world_mut()
            .unwrap()
            .get_mut::<Joint2d>(joint)
            .unwrap()
            .contacts_enabled = true;
        app.step_fixed(STEP).unwrap();
        let b = baryx_ref(app.world().resource::<PhysicsWorld2d>());
        assert_eq!(b.joints[&joint].joint_id, initial_jid);
        assert!(
            b.storage
                .world()
                .joint_desc(initial_jid)
                .unwrap()
                .collide_connected
        );
    }
}

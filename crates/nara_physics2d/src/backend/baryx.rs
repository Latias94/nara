//! Native `baryx-2d` 0.3.0 backend for `nara_physics2d`.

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
    JointDesc2d as BxJointDesc2d, JointId, JointKind2d as BxJointKind2d, PhysicsHooks2d,
    QueryFilter2d, Ray2d, Rot2, Segment2d, SensorMode, Shape2d, ShapeCastStatus2d, ShapeDesc2d,
    ShapeId, SimdMode, SolverConfig, SolverContact2d, Transform2, Vec2 as BxVec2, World2d,
    World2dSnapshot, WorldShapeCastHit2d,
    geom::{collide_shapes_2d, project_point_2d},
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
    FluidEffects, PhysicsBodySample, PhysicsInterpolation, PhysicsInterpolationSettings,
    PhysicsMaterial, RigidBodyMode, parented_collider_rotation_2d, point_acceleration,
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

const GRAVITY_METERS_PER_SECOND_SQUARED: f32 = 9.81;
const GROUND_DOT: f32 = 1.0e-3;
const GROUND_PREDICTION: f32 = 0.05;
const ONE_WAY_EPSILON: f32 = 1.0e-5;
const NORMAL_NUDGE: f32 = 1.0e-4;
const SWEEP_MIN_STEP: f32 = 1.0e-5;
const SLOPE_EPSILON: f32 = 1.0e-5;
const MAX_SWEEP_ITERS: usize = 20;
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

#[inline]
fn shortest_angle_diff(from: Rot2, to: Rot2) -> f32 {
    let rel_sin = to.sin * from.cos - to.cos * from.sin;
    let rel_cos = to.cos * from.cos + to.sin * from.sin;
    rel_sin.atan2(rel_cos)
}

struct BaryxOneWayHooks {
    shapes: HashMap<ShapeId, (Entity, Transform2, Shape2d, Option<OneWayCollider2d>)>,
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
        latch: &mut u32,
        allow_latch: bool,
    ) {
        let (Some(info_a), Some(info_b)) = (self.shapes.get(&pair.a.0), self.shapes.get(&pair.b.0))
        else {
            return;
        };
        if info_a.3.is_none() && info_b.3.is_none() {
            return;
        }
        let mut suppress = false;
        for (plat_info, plat_body, mov_info, mov_body, sign) in [
            (info_a, pair.a.1, info_b, pair.b.1, 1.0_f32),
            (info_b, pair.b.1, info_a, pair.a.1, -1.0_f32),
        ] {
            let Some(ow) = plat_info.3 else {
                continue;
            };
            let plat_ent = plat_info.0;
            let mov_ent = mov_info.0;
            if self.explicit_ignored.contains(&(mov_ent, plat_ent)) || *latch == 2 {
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
            let outward = from_bx_vec2(
                plat_info
                    .1
                    .q
                    .rotate(to_bx_vec2(ow.normal.normalize_or_zero())),
            )
            .normalize_or_zero();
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

            let m = collide_shapes_2d(&plat_info.2, plat_info.1, &mov_info.2, mov_info.1, 0.1);
            let touching = m.points().iter().any(|p| p.separation <= 0.0);

            if *latch == 3 {
                // Already supported from above on a prior tick; preserve support through
                // platform rotations unless actively separating upward.
                let pt = m
                    .points()
                    .first()
                    .map_or(from_bx_vec2(mov_info.1.p), |p| from_bx_vec2(p.point));
                let rel_speed =
                    (self.velocity_at(mov_body, pt) - self.velocity_at(plat_body, pt)).dot(outward);
                if rel_speed > 1.0e-5 {
                    if allow_latch {
                        *latch = 0;
                    }
                    suppress = true;
                }
                continue;
            }

            let mov_bounds = mov_info.2.compute_aabb(mov_info.1);
            let mov_center = from_bx_vec2((mov_bounds.min + mov_bounds.max) * 0.5);
            let surf_tol = ow.surface_tolerance * self.inv_ppm;
            let mut front = false;
            let mut approaching = false;
            if faces {
                if m.points().is_empty() {
                    let plat_top = shape_support_point_2d(&plat_info.2, plat_info.1, outward);
                    if (mov_center - plat_top).dot(outward) >= -surf_tol {
                        front = true;
                        let rel_speed = (self.velocity_at(mov_body, plat_top)
                            - self.velocity_at(plat_body, plat_top))
                        .dot(outward);
                        approaching = rel_speed <= 1.0e-5;
                    }
                } else {
                    for p in m.points() {
                        let plat_pt =
                            from_bx_vec2(plat_info.1.p + plat_info.1.q.rotate(p.local_anchor_a));
                        if (mov_center - plat_pt).dot(outward) >= -surf_tol
                            || p.separation >= -surf_tol
                        {
                            front = true;
                            let rel_speed = (self.velocity_at(mov_body, plat_pt)
                                - self.velocity_at(plat_body, plat_pt))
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
        if suppress {
            out.enabled = false;
        }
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
        latch: &mut u32,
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
}

impl BaryxShape2d {
    pub(crate) fn from_collider(collider: &Collider2d) -> Result<Self, PhysicsError2d> {
        let valid_edge = |a: Vec2, b: Vec2| positive_finite((b - a).length_squared());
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
        let shape = Self { parts };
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
        let inertia = (total_inertia - total_mass * com.length_squared()).max(1.0e-6);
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
        let inertia = (total_inertia - total_mass * com.length_squared()).max(1.0e-6);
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

#[derive(Clone)]
struct BaryxBodyCollider {
    spec: ColliderSpec,
    shapes: Vec<ShapeId>,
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
    explicit_body: bool,
    collider: Option<BaryxBodyCollider>,
    pose: PreviousPhysicsPose2d,
    accepted: Transform,
    written: Option<TransformWrite>,
    local_target: PhysicsPose2d,
    parent_axes: Option<Affine2>,
    order: BodyOrder,
    locked_axes: LockedAxes2d,
    ccd: bool,
    damping: (f32, f32),
    gravity_scale: f32,
    user_force: Vec2,
    user_torque: f32,
    last_velocity: Option<Velocity2d>,
    cached_mass: f32,
    cached_local_com: Vec2,
    cached_inertia: f32,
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

/// Complete `baryx-2d` simulation world owned by [`crate::PhysicsWorld2d`].
pub(crate) struct BaryxWorld2d {
    world: World2d,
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
    active_contacts: nara_physics::ContactLifecycle<Vec2>,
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

impl BaryxWorld2d {
    pub(crate) fn new() -> Self {
        let mut world = World2d::new();
        let gravity = Vec2::new(0.0, -GRAVITY_METERS_PER_SECOND_SQUARED);
        let _ = world.set_gravity(to_bx_vec2(gravity));
        world.sync_queries();
        Self {
            world,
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
            active_contacts: nara_physics::ContactLifecycle::default(),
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
            self.world
                .set_gravity(self.to_world_vec(gravity))
                .map_err(|_| PhysicsError2d::InvalidGravity)?;
            let ids: Vec<BodyId> = self
                .bodies
                .values()
                .filter(|entry| !entry.parked)
                .map(|entry| entry.body_id)
                .collect();
            for id in ids {
                let _ = self.world.wake_body(id);
            }
        }
        Ok(())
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
            if scale_changed && self.bodies.is_empty() {
                if let Ok(mut scaled) =
                    World2d::try_with_config(world_gravity, SolverConfig::default())
                {
                    scaled.sync_queries();
                    self.world = scaled;
                }
            } else {
                let _ = self.world.set_gravity(world_gravity);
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
        self.world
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
                let pose = self.from_world_tf(self.world.body_transform(entry.body_id)?);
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
                let pose = self.from_world_tf(self.world.body_transform(entry.body_id)?);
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
                let pose = self.from_world_tf(self.world.body_transform(entry.body_id)?);
                let (lin, ang) = self.world.body_velocity(entry.body_id)?;
                let sleeping = !self.world.is_body_awake(entry.body_id).unwrap_or(false);
                Some(PhysicsBodySample {
                    entity,
                    pose,
                    velocity: Velocity2d {
                        linear: self.from_world_vec(lin),
                        angular: ang,
                    },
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
        self.world.visit_contact_manifolds(|shape_a, shape_b, m| {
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
            let normal = from_bx_vec2(m.normal);
            let ppm = self.pixels_per_meter;
            let points = m
                .points()
                .iter()
                .map(|p| {
                    let pt = from_bx_vec2(p.point) * ppm;
                    let mut cp = ContactPoint {
                        local_a: from_bx_vec2(p.local_anchor_a) * ppm,
                        local_b: from_bx_vec2(p.local_anchor_b) * ppm,
                        world_a: pt,
                        world_b: pt,
                        distance: p.separation * ppm,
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

    pub(crate) fn checkpoint_copy(&self) -> Self {
        let mut snapshot = World2dSnapshot::default();
        self.world.capture_snapshot(&mut snapshot);
        let mut world =
            World2d::try_with_config(self.to_world_vec(self.gravity), SolverConfig::default())
                .unwrap_or_else(|_| World2d::new());
        let _ = world.restore_snapshot(&snapshot);
        world.sync_queries();
        Self {
            world,
            posture_residuals: self.posture_residuals.clone(),
            pending_pushes: self.pending_pushes.clone(),
            identity: self.identity.clone(),
            synchronized: false,
            configured: self.configured,
            custom_gravity: self.custom_gravity,
            pixels_per_meter: self.pixels_per_meter,
            gravity: self.gravity,
            areas: self.areas.clone(),
            bodies: self.bodies.clone(),
            retired_order: self.retired_order.clone(),
            shape_entities: self.shape_entities.clone(),
            body_entities: self.body_entities.clone(),
            active_contacts: self.active_contacts.clone(),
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
        }
    }

    pub(crate) fn state_digest(&self) -> Result<[u8; 32], PhysicsError2d> {
        self.world
            .canonical_digest(DigestMode::ExactInternal)
            .map_err(|_| PhysicsError2d::InvalidPose)
    }

    pub(crate) fn encode_binary_state(&self) -> Result<Vec<u8>, PhysicsError2d> {
        let mut out = Vec::new();
        self.world
            .encode_binary_state(&mut out)
            .map_err(|_| PhysicsError2d::InvalidPose)?;
        Ok(out)
    }

    pub(crate) fn encode_solver_state(&self, entities: &[Entity], out: &mut FixedBytes<'_>) {
        out.tag(0xB2);
        out.f32(self.pixels_per_meter);
        out.floats(self.gravity.to_array());
        out.flag(self.configured);
        out.flag(self.custom_gravity);
        if let Ok(digest) = self.world.canonical_digest(DigestMode::ExactInternal) {
            for byte in digest {
                out.tag(byte);
            }
        }
        out.len_prefix(self.pending_pushes.len());
        for pending in &self.pending_pushes {
            out.entity(pending.target_entity);
            out.floats(pending.local_point.to_array());
            out.floats(pending.direction.to_array());
            out.floats(pending.velocity.to_array());
            pending.push.encode_settings(out);
        }
        out.len_prefix(self.pending_rebase_contacts.len());
        for (pair, started) in &self.pending_rebase_contacts {
            out.entity(pair.a);
            out.entity(pair.b);
            out.flag(*started);
            out.flag(pair.is_sensor);
            out.floats(pair.point.to_array());
            out.floats(pair.normal.to_array());
            out.f32(pair.penetration);
        }
        for &entity in entities {
            out.option(self.bodies.get(&entity), |out, entry| {
                out.tag(entry.motion as u8 | (u8::from(entry.parked) << 7));
                if let Some(tf) = self.world.body_transform(entry.body_id) {
                    let p = self.from_world_tf(tf);
                    out.floats(p.translation.to_array());
                    out.f32(p.rotation);
                }
                if let Some((lin, ang)) = self.world.body_velocity(entry.body_id) {
                    out.floats(self.from_world_vec(lin).to_array());
                    out.f32(ang);
                }
                out.floats(entry.pose.previous.translation.to_array());
                out.f32(entry.pose.previous.rotation);
                out.floats(entry.pose.current.translation.to_array());
                out.f32(entry.pose.current.rotation);
                out.flag(entry.pose.snap);
                out.u64(entry.pose.tick);
                out.option(self.posture_residuals.get(&entity), |out, residual| {
                    for &axis in residual {
                        out.f64(axis);
                    }
                });
            });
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
            let _ = self.world.set_body_transform(entry.body_id, tf);
            self.world.sync_queries();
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
    ) {
        self.synchronized = true;
        self.errors.clear();
        let mut parked_bodies = Vec::new();
        for (present, entity) in changes {
            if !present {
                let entry = &self.bodies[&entity];
                let park = disabled
                    .get(entity)
                    .is_ok_and(|(policy, kind, shape, compound)| {
                        *policy == PhysicsDisablePolicy2d::Sleep
                            && (!entry.explicit_body || kind)
                            && entry
                                .collider
                                .as_ref()
                                .is_none_or(|collider| match &collider.spec {
                                    ColliderSpec::Primitive(_) => shape,
                                    ColliderSpec::Compound(_) => compound,
                                })
                    });
                if !park {
                    self.retire_body(entity);
                } else if !entry.parked {
                    parked_bodies.push(entry.body_id);
                    self.park_body(entity);
                }
                continue;
            }
            let Ok(input) = bodies.get(entity) else {
                continue;
            };
            let teleport = input.teleport;
            match self.synchronize_body(input, default_mode) {
                Ok(consumed) => {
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
                Err(error) => {
                    self.retire_body(entity);
                    self.errors.insert(entity, error);
                }
            }
        }

        // Apply character pushes before stepping.
        self.apply_character_pushes();

        // Synchronize joints.
        self.synchronize_joints(joints);

        // Apply persistent user forces/torques each tick (Baryx clears them at end of step).
        let inv_ppm = self.inv_ppm();
        let inv_ppm2 = inv_ppm * inv_ppm;
        for entry in self.bodies.values() {
            if !entry.parked && entry.motion == RigidBodyMode::Dynamic {
                if entry.user_force != Vec2::ZERO {
                    let _ = self
                        .world
                        .apply_force(entry.body_id, self.to_world_vec(entry.user_force));
                }
                if entry.user_torque != 0.0 {
                    let _ = self
                        .world
                        .apply_torque(entry.body_id, entry.user_torque * inv_ppm2);
                }
            }
        }

        // Ensure query BVH is synced before areas & drop-throughs.
        self.world.sync_queries();

        // Apply physics areas.
        let substeps = self.world.config().substeps.max(1);
        let active_areas = self.collect_active_areas(area_inputs);
        let mut restored_areas = self.apply_areas(&active_areas, dt, substeps, &mut messages.areas);
        // Convert non-area authored damping to substep-equivalent rate for single-step parity.
        let area_body_ids: HashMap<BodyId, ()> =
            restored_areas.iter().map(|&(bid, ..)| (bid, ())).collect();
        if dt > 0.0 && substeps > 1 {
            for entry in self.bodies.values() {
                if !entry.parked
                    && entry.motion == RigidBodyMode::Dynamic
                    && !area_body_ids.contains_key(&entry.body_id)
                    && (entry.damping.0 > 0.0 || entry.damping.1 > 0.0)
                {
                    let eq_lin = baryx_equivalent_damping(entry.damping.0, dt, substeps);
                    let eq_ang = baryx_equivalent_damping(entry.damping.1, dt, substeps);
                    let _ = self.world.set_body_damping(entry.body_id, eq_lin, eq_ang);
                    restored_areas.push((
                        entry.body_id,
                        entry.gravity_scale,
                        entry.damping.0,
                        entry.damping.1,
                    ));
                }
            }
        }

        // Snapshot pre-step poses for KinematicPosition velocity derivation and explicit drop-throughs.
        let kin_pre_poses: Vec<(Entity, BodyId, Transform2)> = self
            .bodies
            .iter()
            .filter(|(_, entry)| !entry.parked && entry.motion == RigidBodyMode::KinematicPosition)
            .filter_map(|(&ent, entry)| {
                let tf = self.world.body_transform(entry.body_id)?;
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
            let _ = self.world.wake_body(entry.body_id);
            let pre_tf = self.world.body_transform(entry.body_id).unwrap_or_default();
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
                let tf = self.world.body_transform(entry.body_id)?;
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
                    let Some(tf) = self.world.body_transform(entry.body_id) else {
                        continue;
                    };
                    let (lin, ang) = if entry.motion == RigidBodyMode::KinematicPosition {
                        let target = self.to_world_tf(entry.local_target).unwrap_or(tf);
                        (
                            from_bx_vec2(target.p - tf.p) / dt,
                            shortest_angle_diff(tf.q, target.q) / dt,
                        )
                    } else {
                        self.world
                            .body_velocity(entry.body_id)
                            .map_or((Vec2::ZERO, 0.0), |(l, a)| (from_bx_vec2(l), a))
                    };
                    body_vels.insert(entry.body_id, (lin, ang, from_bx_vec2(tf.p)));
                    if let Some(col) = &entry.collider {
                        for &sid in &col.shapes {
                            if let Some(desc) = self.world.shape(sid) {
                                hook_shapes.insert(
                                    sid,
                                    (
                                        ent,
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
                let _ = self.world.step_with_hooks(dt, &InlineScheduler, &hooks);
            } else {
                let _ = self.world.step_default(dt);
            }
        }
        self.world.sync_queries();

        // Compute post-step KinematicPosition finite-difference velocity for character platform carry,
        // and project closing normal velocity for dynamic riders carried by rotating kinematic supports
        // (baryx-2d's post-substep `limit_carried_pairs` corrects position without updating velocity).
        let mut rotated_kinematics = Vec::new();
        if dt > 0.0 && dt.is_finite() {
            for (ent, body_id, pre_tf) in kin_pre_poses {
                if let Some(post_tf) = self.world.body_transform(body_id)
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
            let slop = self.world.config().linear_slop;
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
                let one_way_outward = plat_col.one_way.map(|ow| {
                    from_bx_vec2(plat_tf.q.rotate(to_bx_vec2(ow.normal.normalize_or_zero())))
                        .normalize_or_zero()
                });
                let qf = QueryFilter2d {
                    collision: to_bx_filter(plat_col.groups),
                    exclude_body: Some(plat_body),
                    sensor_mode: SensorMode::Exclude,
                    body_types: 1 << (BodyType::Dynamic as u8),
                    ..QueryFilter2d::ALL
                };
                let mut contacts = Vec::new();
                for &sid in &plat_col.shapes {
                    let Some(desc) = self.world.shape(sid) else {
                        continue;
                    };
                    let world_tf = compose_tf2(plat_tf, desc.local_transform);
                    contacts.clear();
                    if self
                        .world
                        .collide_shape(&desc.shape, world_tf, slop, qf, &mut contacts)
                        .is_err()
                    {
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
                        // `contact_normal` points from query (`plat`) to target (`dyn`), so `-contact_normal`
                        // or `contact_normal`? Check Baryx convention: `collide_shape` returns normal pointing
                        // from target to query (separating query out of target). Invert for rider outward normal.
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
                        if let Some((lin, ang)) = self.world.body_velocity(hit.body) {
                            let mut v = from_bx_vec2(lin);
                            let vn = v.dot(normal);
                            if vn < 0.0 {
                                v -= normal * vn;
                                if dyn_entry.locked_axes.lock_translation_x {
                                    v.x = 0.0;
                                }
                                if dyn_entry.locked_axes.lock_translation_y {
                                    v.y = 0.0;
                                }
                                let _ = self.world.set_body_velocity(hit.body, to_bx_vec2(v), ang);
                            }
                        }
                    }
                }
            }
        }

        // Enforce locked translation axes post-step.
        for (body_id, locks, prev_p) in locked_positions {
            if let (Some(mut tf), Some((mut lin, ang))) = (
                self.world.body_transform(body_id),
                self.world.body_velocity(body_id),
            ) {
                let mut changed = false;
                if locks.lock_translation_x {
                    tf.p.x = prev_p.x;
                    lin.x = 0.0;
                    changed = true;
                }
                if locks.lock_translation_y {
                    tf.p.y = prev_p.y;
                    lin.y = 0.0;
                    changed = true;
                }
                if changed {
                    let _ = self.world.set_body_transform(body_id, tf);
                    let _ = self.world.set_body_velocity(body_id, lin, ang);
                }
            }
        }
        if !self.bodies.is_empty() {
            self.world.sync_queries();
        }

        // Keep parked bodies asleep.
        for id in parked_bodies {
            let _ = self.world.set_body_sleeping(id, true);
        }

        // Restore temporary area overrides.
        for (body_id, gravity_scale, lin_damp, ang_damp) in restored_areas {
            let _ = self.world.set_body_gravity_scale(body_id, gravity_scale);
            let _ = self.world.set_body_damping(body_id, lin_damp, ang_damp);
        }
        if !active_areas.is_empty() {
            self.sample_areas(&active_areas, &mut messages.areas, None);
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

        self.publish_events(dt, messages);
        self.retired_order.clear();
    }

    fn synchronize_body(
        &mut self,
        input: BodyInputItem<'_, '_>,
        default_mode: PhysicsInterpolation,
    ) -> Result<crate::dynamics::ConsumedImpulses, PhysicsError2d> {
        let entity = input.entity;
        let local = input.local.ok_or(PhysicsError2d::MissingBodyTransform)?;
        let motion = input.kind.copied().unwrap_or_default().mode;
        if (motion.requires_root() || input.motor) && reserves_pose_3d(input.body_3d) {
            return Err(PhysicsError2d::ConflictingPoseWriters);
        }
        if !local.xy().is_finite() || !local.rotation.is_finite() {
            return Err(PhysicsError2d::InvalidPose);
        }
        if input.parented && motion.requires_root() {
            return Err(if motion == RigidBodyMode::Dynamic {
                PhysicsError2d::ParentedDynamic
            } else {
                PhysicsError2d::ParentedVelocityKinematic
            });
        }
        let body_type = match motion {
            RigidBodyMode::Static => BodyType::Static,
            RigidBodyMode::KinematicPosition | RigidBodyMode::KinematicVelocity => {
                BodyType::Kinematic
            }
            RigidBodyMode::Dynamic => BodyType::Dynamic,
        };
        input.dynamics.validate()?;
        let mass = input.mass.copied();
        if let Some(mass) = mass {
            mass.validate()?;
        }
        if body_type == BodyType::Dynamic
            && (input.collider.is_some_and(Collider2d::is_line)
                || input.compound.is_some_and(|spec| spec.massless))
        {
            return Err(PhysicsError2d::MasslessDynamicCollider);
        }
        let material = input.material.copied().unwrap_or_default();
        if !material.is_valid() {
            return Err(PhysicsError2d::InvalidMaterial);
        }
        let one_way = input.one_way.copied();
        if let Some(ow) = one_way {
            let scale = ow.normal.abs().max_element();
            if !ow.normal.is_finite() || scale == 0.0 || !nonnegative_finite(ow.surface_tolerance) {
                return Err(PhysicsError2d::InvalidOneWayCollider);
            }
        }
        if input.collider.is_some() && input.compound.is_some() {
            return Err(PhysicsError2d::ConflictingColliders);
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
                    .world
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
        let initial_pose = if motion.requires_root() {
            self.from_world_tf(pose_tf)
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

        if needs_recreate {
            self.retire_body(entity);
        }

        let created = !self.bodies.contains_key(&entity);
        if created {
            let mut desc = BodyDesc2d {
                body_type,
                position: pose_tf.p,
                rotation: pose_tf.q,
                linear_damping: damping.linear,
                angular_damping: damping.angular,
                gravity_scale,
                fixed_rotation: locks.lock_rotation,
                is_bullet: ccd_enabled,
                user_data: entity.to_bits(),
                ..BodyDesc2d::default()
            };
            if motion == RigidBodyMode::KinematicVelocity {
                let vel = input.dynamics.velocity_or_default();
                desc.linear_velocity = self.to_world_vec(vel.linear);
                desc.angular_velocity = vel.angular;
            }
            let body_id = self
                .world
                .create_body(desc)
                .map_err(|_| PhysicsError2d::InvalidPose)?;
            self.body_entities.insert(body_id, entity);
            self.bodies.insert(
                entity,
                BaryxBodyEntry {
                    body_id,
                    motion,
                    parked: false,
                    explicit_body: input.kind.is_some(),
                    collider: None,
                    pose: PreviousPhysicsPose2d::new(initial_pose),
                    accepted: *local,
                    written: None,
                    local_target,
                    parent_axes,
                    order,
                    locked_axes: locks,
                    ccd: ccd_enabled,
                    damping: (damping.linear, damping.angular),
                    gravity_scale,
                    user_force: Vec2::ZERO,
                    user_torque: 0.0,
                    last_velocity: None,
                    cached_mass: 0.0,
                    cached_local_com: Vec2::ZERO,
                    cached_inertia: 0.0,
                    kinematic_vel: (Vec2::ZERO, 0.0),
                },
            );
        }

        let entry = self.bodies.get_mut(&entity).unwrap();
        let body_id = entry.body_id;
        entry.order = order;
        entry.explicit_body = input.kind.is_some();
        let old_motion = entry.motion;
        let type_changed = old_motion != motion;
        entry.motion = motion;
        entry.locked_axes = locks;

        if resumed {
            entry.parked = false;
            entry.pose = PreviousPhysicsPose2d::new(initial_pose);
            let _ = self.world.set_body_enabled(body_id, true);
            let _ = self.world.wake_body(body_id);
        }
        if update_pose || !edited {
            entry.accepted = *local;
        }
        if update_pose {
            entry.local_target = local_target;
        }
        entry.parent_axes = parent_axes;
        if type_changed && motion == RigidBodyMode::Static {
            entry.pose.tick = self.committed_tick;
        }
        entry.pose.snap |= reposition || type_changed || (edited && !motion.requires_root());
        entry.pose.character_target = None;

        if !created {
            if type_changed {
                let _ = self.world.set_body_type(body_id, body_type);
            }
            if type_changed || reposition {
                let _ = self.world.set_body_transform(body_id, pose_tf);
            } else if motion == RigidBodyMode::KinematicPosition {
                let _ = self
                    .world
                    .set_kinematic_target(body_id, pose_tf.p, pose_tf.q);
            } else if motion == RigidBodyMode::Static
                && self.world.body_transform(body_id) != Some(pose_tf)
            {
                let _ = self.world.set_body_transform(body_id, pose_tf);
            }
            if entry.ccd != ccd_enabled && body_type == BodyType::Dynamic {
                let _ = self.world.set_body_bullet(body_id, ccd_enabled);
                entry.ccd = ccd_enabled;
            }
        }

        // Synchronize shapes.
        let has_collider = input.collider.is_some() || input.compound.is_some();
        let density_for_shape = match mass {
            Some(MassProperties2d {
                mass: ColliderMass2d::Density(d),
                ..
            }) => d,
            _ => 1.0,
        };
        let shape_changed = new_collider_data.is_some() || (created && has_collider);
        let mut mass_changed = resumed
            || created
            || type_changed
            || shape_changed
            || entry
                .collider
                .as_ref()
                .is_some_and(|c| !has_collider || c.mass != mass);

        let mut retired_one_way_platform = false;
        if let Some((spec, parts, unit_mass)) = new_collider_data {
            // Replacing geometry clears natural character passages for this platform while
            // preserving explicit drop-through passages.
            for passages in self.one_way_passages.values_mut() {
                if let Some(p) = passages.get_mut(&entity) {
                    p.natural.clear();
                }
            }
            if let Some(old) = entry.collider.take() {
                for sid in old.shapes {
                    let _ = self.world.detach_shape(sid);
                    self.shape_entities.remove(&sid);
                }
            }
            let mut shape_ids = Vec::with_capacity(parts.len());
            let ppm = self.pixels_per_meter;
            let inv_ppm = 1.0 / ppm;
            for (local_tf, shape) in parts {
                let is_line = matches!(shape, Shape2d::Segment(_) | Shape2d::ChainSegment(_));
                // Baryx 2D rejects Segment/ChainSegment on Dynamic bodies; wrap massless edges
                // inside dynamic compounds as thin density-0 capsules so mass comes only from solids.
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
                desc.restitution = material.restitution.min(1.0);
                desc.filter = to_bx_filter(groups);
                desc.is_sensor = input.sensor;
                desc.enable_hit_events = true;
                desc.user_data = entity.to_bits();
                let sid = self
                    .world
                    .attach_shape(body_id, desc)
                    .map_err(|_| PhysicsError2d::InvalidCollider)?;
                self.shape_entities.insert(sid, entity);
                shape_ids.push(sid);
            }
            entry.cached_mass = unit_mass.0 * density_for_shape;
            entry.cached_local_com = unit_mass.1;
            entry.cached_inertia = unit_mass.2 * density_for_shape;
            entry.collider = Some(BaryxBodyCollider {
                spec,
                shapes: shape_ids,
                sensor: input.sensor,
                groups,
                material,
                one_way,
                mass,
            });
            mass_changed = true;
        } else if !has_collider {
            if let Some(old) = entry.collider.take() {
                let was_one_way = old.one_way.is_some();
                for sid in old.shapes {
                    let _ = self.world.detach_shape(sid);
                    self.shape_entities.remove(&sid);
                }
                entry.cached_mass = 0.0;
                entry.cached_local_com = Vec2::ZERO;
                entry.cached_inertia = 0.0;
                if was_one_way {
                    retired_one_way_platform = true;
                }
            }
        } else if let Some(col) = &mut entry.collider {
            let needs_replace = col.sensor != input.sensor || col.groups != groups;
            if needs_replace {
                for &sid in &col.shapes {
                    if let Some(mut desc) = self.world.shape(sid) {
                        desc.is_sensor = input.sensor;
                        desc.filter = to_bx_filter(groups);
                        desc.friction = material.friction;
                        desc.restitution = material.restitution.min(1.0);
                        let _ = self.world.replace_shape(sid, desc);
                    }
                }
                col.sensor = input.sensor;
                col.groups = groups;
                col.material = material;
            } else if col.material != material {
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
            if col.one_way != one_way {
                let cleared_one_way = col.one_way.is_some() && one_way.is_none();
                col.one_way = one_way;
                if cleared_one_way {
                    retired_one_way_platform = true;
                }
            }
            col.mass = mass;
        }

        if retired_one_way_platform {
            Self::retire_one_way_platform_state(
                &mut self.solver_passages,
                &mut self.one_way_passages,
                &mut self.one_way_exits,
                entity,
            );
        }

        // Apply custom mass properties for dynamic bodies.
        if mass_changed
            && body_type == BodyType::Dynamic
            && let Some(col) = &entry.collider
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
                let (m, com, inertia) = match mass {
                    Some(MassProperties2d {
                        mass: ColliderMass2d::Mass(explicit_mass),
                        center_of_mass,
                    }) => {
                        let scale = explicit_mass / unit.0;
                        (
                            explicit_mass,
                            center_of_mass.unwrap_or(unit.1),
                            (unit.2 * scale).max(1.0e-6),
                        )
                    }
                    Some(MassProperties2d {
                        mass: ColliderMass2d::Density(density),
                        center_of_mass,
                    }) => (
                        unit.0 * density,
                        center_of_mass.unwrap_or(unit.1),
                        (unit.2 * density).max(1.0e-6),
                    ),
                    None => (unit.0, unit.1, unit.2.max(1.0e-6)),
                };
                if !positive_finite(m) || !com.is_finite() || !positive_finite(inertia) {
                    return Err(PhysicsError2d::InvalidMassProperties);
                }
                entry.cached_mass = m;
                entry.cached_local_com = com;
                entry.cached_inertia = inertia;
                let inv_ppm = 1.0 / self.pixels_per_meter;
                let _ = self.world.set_body_mass_properties(
                    body_id,
                    m,
                    to_bx_vec2(com * inv_ppm),
                    (inertia * inv_ppm * inv_ppm).max(1.0e-6),
                );
            }
        }

        // Synchronize dynamics (velocities, damping, gravity scale, forces, impulses).
        let ppm = self.pixels_per_meter;
        let inv_ppm = 1.0 / ppm;
        let inv_ppm2 = inv_ppm * inv_ppm;
        if motion == RigidBodyMode::KinematicVelocity {
            let velocity = input.dynamics.velocity_or_default();
            let _ = self.world.set_body_velocity(
                body_id,
                to_bx_vec2(velocity.linear * inv_ppm),
                velocity.angular,
            );
            return Ok(crate::dynamics::ConsumedImpulses::default());
        }
        if body_type != BodyType::Dynamic {
            return Ok(crate::dynamics::ConsumedImpulses::default());
        }

        let current_vel = self
            .world
            .body_velocity(body_id)
            .map(|(l, a)| Velocity2d {
                linear: from_bx_vec2(l) * ppm,
                angular: a,
            })
            .unwrap_or_default();
        let last_vel = if created || type_changed || resumed {
            None
        } else {
            entry.last_velocity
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
            let _ = self.world.set_body_velocity(
                body_id,
                to_bx_vec2(desired_vel.linear * inv_ppm),
                desired_vel.angular,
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
        let force_at_point = input.dynamics.force_at_point_or_default();
        let tf = self.world.body_transform(body_id).unwrap_or(pose_tf);
        let world_com = from_bx_vec2(tf.p) * ppm
            + from_bx_vec2(tf.q.rotate(to_bx_vec2(entry.cached_local_com)));
        let mut total_force = force.force + force_at_point.force;
        let lever = force_at_point.point - world_com;
        let mut total_torque = force.torque + lever.perp_dot(force_at_point.force);
        if !total_force.is_finite() || !total_torque.is_finite() {
            return Err(PhysicsError2d::InvalidForce);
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
        entry.user_force = total_force;
        entry.user_torque = total_torque;

        let impulse = input
            .dynamics
            .impulse_opt()
            .filter(|i| *i != ExternalImpulse2d::default());
        let impulse_at_point = input
            .dynamics
            .impulse_at_point_opt()
            .filter(|i| i.impulse != Vec2::ZERO);
        if entry.cached_mass <= 0.0 {
            return Ok(crate::dynamics::ConsumedImpulses::default());
        }
        if let Some(imp) = impulse_at_point {
            let lever = imp.point - world_com;
            if !lever.perp_dot(imp.impulse).is_finite() {
                return Err(PhysicsError2d::InvalidImpulse);
            }
            let mut lin = imp.impulse;
            if locks.lock_translation_x {
                lin.x = 0.0;
            }
            if locks.lock_translation_y {
                lin.y = 0.0;
            }
            if lin != Vec2::ZERO {
                if locks.lock_rotation {
                    let _ = self.world.apply_impulse(body_id, to_bx_vec2(lin * inv_ppm));
                } else {
                    let _ = self.world.apply_impulse_at_point(
                        body_id,
                        to_bx_vec2(lin * inv_ppm),
                        to_bx_vec2(imp.point * inv_ppm),
                    );
                }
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
                let _ = self.world.apply_impulse(body_id, to_bx_vec2(lin * inv_ppm));
            }
            if imp.torque_impulse != 0.0 && !locks.lock_rotation {
                let _ = self
                    .world
                    .apply_angular_impulse(body_id, imp.torque_impulse * inv_ppm2);
            }
        }
        Ok(crate::dynamics::ConsumedImpulses {
            center: impulse.is_some(),
            at_point: impulse_at_point.is_some(),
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
        to_remove.sort_unstable_by_key(|owner| self.joints[owner].order);
        for owner in to_remove {
            if let Some(entry) = self.joints.remove(&owner) {
                let _ = self.world.destroy_joint(entry.joint_id);
            }
        }

        let mut ordered: Vec<Entity> = joints.iter().map(|(owner, ..)| owner).collect();
        ordered.sort_unstable_by_key(|&owner| {
            EntityOrderKey::new(owner, joints.get(owner).ok().and_then(|(.., id)| id))
        });

        for owner in ordered {
            let Ok((_, &joint, motor, identity)) = joints.get(owner) else {
                continue;
            };
            let motor = motor.copied();
            let order = EntityOrderKey::new(owner, identity);

            // If a position-stiffness motor is active, update drive speed dynamically.
            let needs_recreate = if let Some(entry) = self.joints.get_mut(&owner) {
                let endpoints_ok = self.bodies.get(&joint.first).is_some_and(|b| !b.parked)
                    && self.bodies.get(&joint.second).is_some_and(|b| !b.parked);
                if endpoints_ok
                    && entry.spec == joint
                    && entry.motor == motor
                    && motor.is_none_or(|m| m.stiffness == 0.0 && m.damping == 0.0)
                {
                    entry.order = order;
                    false
                } else if endpoints_ok
                    && entry.spec.first == joint.first
                    && entry.spec.second == joint.second
                    && entry.spec.first_frame == joint.first_frame
                    && entry.spec.second_frame == joint.second_frame
                    && entry.spec.kind == joint.kind
                    && entry.motor == motor
                    && entry.spec.contacts_enabled != joint.contacts_enabled
                {
                    let _ = self
                        .world
                        .set_joint_collide_connected(entry.joint_id, joint.contacts_enabled);
                    entry.spec.contacts_enabled = joint.contacts_enabled;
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
        joint: Joint2d,
        motor: Option<JointMotor2d>,
        order: EntityOrderKey,
    ) -> Result<BaryxJointEntry, PhysicsError2d> {
        if joint.first == joint.second {
            return Err(PhysicsError2d::JointSameBody);
        }
        let body_a = self
            .bodies
            .get(&joint.first)
            .filter(|b| !b.parked)
            .map(|b| b.body_id)
            .ok_or(PhysicsError2d::JointBodyUnavailable(joint.first))?;
        let body_b = self
            .bodies
            .get(&joint.second)
            .filter(|b| !b.parked)
            .map(|b| b.body_id)
            .ok_or(PhysicsError2d::JointBodyUnavailable(joint.second))?;

        let f1 = self
            .to_world_tf(joint.first_frame)
            .map_err(|_| PhysicsError2d::InvalidJoint)?;
        let f2 = self
            .to_world_tf(joint.second_frame)
            .map_err(|_| PhysicsError2d::InvalidJoint)?;
        let ref_angle = joint.second_frame.rotation - joint.first_frame.rotation;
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
                            .world
                            .body_transform(body_a)
                            .map(|t| from_bx_rot2(t.q))
                            .unwrap_or(0.0);
                        let qb = self
                            .world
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
                        let wa = self.world.body_velocity(body_a).map_or(0.0, |(_, w)| w);
                        let wb = self.world.body_velocity(body_b).map_or(0.0, |(_, w)| w);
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
                    let speed = if m.stiffness > 0.0 {
                        let ta = self.world.body_transform(body_a).unwrap_or_default();
                        let tb = self.world.body_transform(body_b).unwrap_or_default();
                        let pa = ta.p + ta.q.rotate(f1.p);
                        let pb = tb.p + tb.q.rotate(f2.p);
                        let world_axis = ta.q.rotate(axis_a);
                        let current = (pb - pa).dot(world_axis);
                        let err = m.target_pos * inv_ppm - current;
                        m.target_vel * inv_ppm + err * (m.stiffness / m.damping.max(1.0)).min(60.0)
                    } else {
                        m.target_vel * inv_ppm
                    };
                    (true, speed, m.max_force * inv_ppm)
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
                let ma = self.bodies[&joint.first].cached_mass;
                let mb = self.bodies[&joint.second].cached_mass;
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
            user_data: 0,
        };
        let joint_id = self
            .world
            .create_joint(desc)
            .map_err(|_| PhysicsError2d::InvalidJoint)?;
        Ok(BaryxJointEntry {
            order,
            spec: joint,
            motor,
            joint_id,
        })
    }

    fn close_contacts_for(&mut self, entity: Entity) {
        let pairs: Vec<ContactPair<Vec2>> = self
            .active_contacts
            .values()
            .copied()
            .filter(|pair| pair.a == entity || pair.b == entity)
            .collect();
        for pair in pairs {
            self.pending_rebase_contacts
                .extend(self.active_contacts.transition(pair, false));
        }
    }

    fn park_body(&mut self, entity: Entity) {
        self.close_contacts_for(entity);
        if let Some(entry) = self.bodies.get_mut(&entity) {
            entry.parked = true;
            entry.user_force = Vec2::ZERO;
            entry.user_torque = 0.0;
            entry.last_velocity = None;
            let _ = self
                .world
                .set_body_velocity(entry.body_id, BxVec2::ZERO, 0.0);
            let _ = self.world.set_body_sleeping(entry.body_id, true);
            let _ = self.world.set_body_enabled(entry.body_id, false);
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
        self.close_contacts_for(entity);
        self.posture_residuals.remove(&entity);
        self.one_way_passages.remove(&entity);
        self.retire_one_way_platform(entity);
        if let Some(entry) = self.bodies.remove(&entity) {
            self.retired_order.insert(entity, entry.order);
            self.body_entities.remove(&entry.body_id);
            if let Some(col) = &entry.collider {
                for sid in &col.shapes {
                    self.shape_entities.remove(sid);
                }
            }
            let _ = self.world.destroy_body(entry.body_id);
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
        dt: f32,
        substeps: u32,
        messages: &mut Messages<PhysicsAreaEvent2d>,
    ) -> Vec<(BodyId, f32, f32, f32)> {
        let mut hits: Vec<(Entity, usize)> = Vec::new();
        self.sample_areas(active, messages, Some(&mut hits));
        hits.sort_unstable_by_key(|&(body, area_idx)| (self.body_order_key(body), body, area_idx));

        let mut restored = Vec::new();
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
            let Some(body_tf) = self.world.body_transform(body_id) else {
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
                let Some(area_tf) = self.world.body_transform(area_entry.body_id) else {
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
                let _ = self.world.set_body_gravity_scale(body_id, next_scale);
                let eq_lin = baryx_equivalent_damping(lin_damp, dt, substeps);
                let eq_ang = baryx_equivalent_damping(ang_damp, dt, substeps);
                let _ = self.world.set_body_damping(body_id, eq_lin, eq_ang);
                if force_vec != Vec2::ZERO {
                    let _ = self
                        .world
                        .apply_force(body_id, self.to_world_vec(force_vec));
                }
                restored.push((body_id, authored_scale, authored_lin, authored_ang));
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
                let _ = self.world.wake_body(entry.body_id);
            }
        }
        self.areas.applied = next_applied;
        restored
    }

    fn sample_areas(
        &mut self,
        areas: &[(Entity, PhysicsArea2d)],
        messages: &mut Messages<PhysicsAreaEvent2d>,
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
            let Some(area_tf) = self.world.body_transform(area_entry.body_id) else {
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
            for &sid in &area_col.shapes {
                let Some(desc) = self.world.shape(sid) else {
                    continue;
                };
                let tf = compose_tf2(area_tf, desc.local_transform);
                overlap_buf.clear();
                if self
                    .world
                    .overlap_shape(&desc.shape, tf, filter, &mut overlap_buf)
                    .is_ok()
                {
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
                messages.write(if entered {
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
            for &sid in &col.shapes {
                if let Some(desc) = self.world.shape(sid) {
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

        // Snapshot current manifold geometry by (Entity, Entity) pair for event geometry & forces.
        type ManifoldGeom2d = (Vec2, Vec2, f32, f32, f32, f32);
        let mut manifold_geom: HashMap<(Entity, Entity), ManifoldGeom2d> = HashMap::new();
        self.world.visit_contact_manifolds(|sa, sb, m| {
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
            let mut total_n = 0.0f32;
            let mut max_n = 0.0f32;
            let mut total_t = 0.0f32;
            let mut best_point = Vec2::ZERO;
            let mut best_pen = 0.0f32;
            for p in m.points() {
                let pen = (-p.separation).max(0.0) * ppm;
                let n_imp = p.normal_impulse * ppm;
                let t_imp = p.tangent_impulse.abs() * ppm;
                total_n += n_imp;
                total_t += t_imp;
                if n_imp >= max_n {
                    max_n = n_imp;
                    best_point = from_bx_vec2(p.point) * ppm;
                    best_pen = best_pen.max(pen);
                }
            }
            if !m.points().is_empty() && best_point == Vec2::ZERO {
                best_point = from_bx_vec2(m.points()[0].point) * ppm;
            }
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
            if ea == eb || self.is_sensor_entity(ea) || self.is_sensor_entity(eb) {
                continue;
            }
            let (a, b) = if self.body_order_key(ea) <= self.body_order_key(eb) {
                (ea, eb)
            } else {
                (eb, ea)
            };
            let (point, normal, penetration) = manifold_geom
                .get(&(a, b))
                .map(|&(p, n, pen, ..)| (p, n, pen))
                .unwrap_or_else(|| {
                    let pa = self
                        .world
                        .body_transform(ev.body_a)
                        .map_or(Vec2::ZERO, |t| self.from_world_vec(t.p));
                    let pb = self
                        .world
                        .body_transform(ev.body_b)
                        .map_or(Vec2::ZERO, |t| self.from_world_vec(t.p));
                    ((pa + pb) * 0.5, Vec2::ZERO, 0.0)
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
                    let scaled_imp = normal_impulse * ppm;
                    if scaled_imp > 0.0
                        && let Some(entry) = manifold_geom.get_mut(&(a, b))
                        && scaled_imp > entry.3
                    {
                        if entry.3 > 0.0 && (entry.3 - entry.4).abs() > 1.0e-6 {
                            let ratio = scaled_imp / entry.3;
                            entry.4 *= ratio;
                        } else {
                            entry.4 = scaled_imp;
                        }
                        entry.3 = scaled_imp;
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
            let (mut point, mut normal, mut penetration) = {
                let pa = self
                    .world
                    .body_transform(ev.sensor_body)
                    .map_or(Vec2::ZERO, |t| self.from_world_vec(t.p));
                let pb = self
                    .world
                    .body_transform(ev.visitor_body)
                    .map_or(Vec2::ZERO, |t| self.from_world_vec(t.p));
                ((pa + pb) * 0.5, Vec2::ZERO, 0.0)
            };
            if ev.entered
                && let (Some(sa_desc), Some(sb_desc), Some(tfa), Some(tfb)) = (
                    self.world.shape(ev.sensor_shape),
                    self.world.shape(ev.visitor_shape),
                    self.world.body_transform(ev.sensor_body),
                    self.world.body_transform(ev.visitor_body),
                )
            {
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
            transitions.extend(self.active_contacts.transition(pair, ev.entered));
        }

        let ordered_transitions =
            nara_physics::drain_contact_transitions(&mut transitions, |entity| {
                self.body_order_key(entity)
            });
        messages.write_contacts(ordered_transitions);

        // Emit ImpactEvent2d & ContactForceEvent2d for active solved solid manifolds.
        if dt > 0.0 {
            let mut force_pairs: Vec<_> = manifold_geom.into_iter().collect();
            force_pairs.sort_unstable_by_key(|&((a, b), _)| {
                (self.body_order_key(a), self.body_order_key(b))
            });
            for ((a, b), (point, normal, _pen, total_n, max_n, total_t)) in force_pairs {
                if max_n > 0.0 {
                    messages.impacts.write(ImpactEvent2d {
                        a,
                        b,
                        point,
                        normal,
                        total_normal_impulse: total_n,
                        max_normal_impulse: max_n,
                        total_tangent_impulse: total_t,
                    });
                }
                if total_n > 0.0 {
                    let total_mag = total_n / dt;
                    let max_mag = max_n / dt;
                    messages.forces.write(ContactForceEvent2d {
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

    pub(crate) fn write_back_dynamic_state(
        &mut self,
        time: &FixedTime,
        state: &mut Query<
            (&mut Transform, Option<&mut Velocity2d>),
            nara_ecs::With<crate::RigidBody2d>,
        >,
    ) {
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
                (!entry.parked && entry.motion != RigidBodyMode::Static).then_some(entity)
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
                let Some(tf) = self.world.body_transform(entry.body_id) else {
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
                entry.last_velocity = None;
                if entry.motion == RigidBodyMode::Dynamic
                    && let Some((lin, ang)) = self.world.body_velocity(entry.body_id)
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

        // Native bulk origin shift (`shift_origin(d)` subtracts `d` from every body).
        let ppm = self.pixels_per_meter;
        let inv_ppm = self.inv_ppm();
        let _ = self
            .world
            .shift_origin(self.to_world_vec(event.delta.truncate()));

        let mut entities: Vec<Entity> = self.bodies.keys().copied().collect();
        entities.sort_unstable_by_key(|&e| (self.body_order_key(e), e));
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
            if let Some(axes) = &mut entry.parent_axes {
                axes.translation = translate(entity, axes.translation);
            }
            // Adjust origin-exempt entities back to their untranslated position.
            if let Some(tf) = self.world.body_transform(entry.body_id) {
                let shifted_scene = from_bx_vec2(tf.p) * ppm;
                let pre = shifted_scene + event.delta.truncate();
                let desired = translate(entity, pre);
                if (desired - shifted_scene).length_squared() > 1.0e-10 {
                    let _ = self.world.set_body_transform(
                        entry.body_id,
                        Transform2 {
                            p: to_bx_vec2(desired * inv_ppm),
                            q: tf.q,
                        },
                    );
                }
            }
        }
        self.world.sync_queries();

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
    }

    // ---- Queries ----

    fn query_filter(&self, filter: PhysicsQueryFilter2d) -> QueryFilter2d {
        let mut qf = QueryFilter2d {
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
        };
        let extra: Vec<BodyId> = filter
            .exclude_entities
            .into_iter()
            .flatten()
            .filter_map(|e| self.bodies.get(&e).map(|b| b.body_id))
            .collect();
        if !extra.is_empty()
            && let Ok(updated) = qf.exclude_bodies(&extra)
        {
            qf = updated;
        }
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
        let qf = self.query_filter(filter);
        let Some(first) = self.world.cast_ray_with_predicate(ray, qf, |_, body_id| {
            self.body_entities
                .get(&body_id)
                .is_some_and(|&e| filter.includes_entity(e) && include(e))
        }) else {
            return Ok(None);
        };
        // Check for exact distance ties by collecting all hits at `<= first.t`.
        let first_scene = (first.t * self.pixels_per_meter).next_up();
        let mut best: Option<RayHit2d> = None;
        let mut seen = HashMap::<Entity, RayHit2d>::new();
        let all = self.collect_ray_hits(ray, qf, &|e| filter.includes_entity(e) && include(e));
        for hit in all {
            if hit.distance <= first_scene {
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
        let qf = self.query_filter(filter);
        Ok(self
            .world
            .cast_ray_with_predicate(ray, qf, |_, body_id| {
                self.body_entities
                    .get(&body_id)
                    .is_some_and(|&e| filter.includes_entity(e) && include(e))
            })
            .is_some_and(|hit| hit.t <= ray.max_t))
    }

    pub(crate) fn cast_ray_all(
        &self,
        origin: Vec2,
        direction: Vec2,
        max_distance: f32,
        filter: PhysicsQueryFilter2d,
    ) -> Result<Vec<RayHit2d>, PhysicsError2d> {
        let ray = self.world_ray_2d(origin, direction, max_distance)?;
        let qf = self.query_filter(filter);
        let mut per_entity = HashMap::<Entity, RayHit2d>::new();
        for hit in self.collect_ray_hits(ray, qf, &|e| filter.includes_entity(e)) {
            per_entity
                .entry(hit.entity)
                .and_modify(|prev| {
                    if hit.distance < prev.distance {
                        *prev = hit;
                    }
                })
                .or_insert(hit);
        }
        let mut hits: Vec<RayHit2d> = per_entity.into_values().collect();
        hits.sort_unstable_by(|a, b| self.compare_hits(a.distance, a.entity, b.distance, b.entity));
        Ok(hits)
    }

    fn collect_ray_hits(
        &self,
        ray: Ray2d,
        qf: QueryFilter2d,
        include: &dyn Fn(Entity) -> bool,
    ) -> Vec<RayHit2d> {
        // Compute ray AABB to visit every candidate shape cleanly.
        let end = ray.origin + ray.dir * ray.max_t;
        let aabb = Aabb2 {
            min: BxVec2::new(ray.origin.x.min(end.x), ray.origin.y.min(end.y)),
            max: BxVec2::new(ray.origin.x.max(end.x), ray.origin.y.max(end.y)),
        };
        let mut candidates = Vec::new();
        self.world.query_aabb(aabb, qf, &mut candidates);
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
                .world
                .cast_ray_with_predicate(ray, qf, |cand_sid, _| cand_sid == sid)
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
        hits
    }

    pub(crate) fn colliders_at_point(
        &self,
        point: Vec2,
        filter: PhysicsQueryFilter2d,
    ) -> Result<Vec<Entity>, PhysicsError2d> {
        if !point.is_finite() {
            return Err(PhysicsError2d::InvalidQueryPoint);
        }
        let qf = self.query_filter(filter);
        let mut shapes = Vec::new();
        self.world
            .overlap_point(self.to_world_vec(point), qf, &mut shapes);
        let mut entities: Vec<Entity> = shapes
            .into_iter()
            .filter_map(|sid| self.shape_entities.get(&sid).copied())
            .filter(|&e| filter.includes_entity(e))
            .collect();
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
        let qf = self.query_filter(filter);
        let bx_pt = self.to_world_vec(point);
        let Some(first) = self
            .world
            .project_point(bx_pt, qf)
            .map_err(|_| PhysicsError2d::InvalidQueryPoint)?
        else {
            return Ok(None);
        };
        let search_r = if solid && first.inside {
            1.0e-3
        } else {
            first.distance + 1.0e-3
        };
        let bounds = Aabb2::new(
            BxVec2::new(bx_pt.x - search_r, bx_pt.y - search_r),
            BxVec2::new(bx_pt.x + search_r, bx_pt.y + search_r),
        );
        let mut candidates = Vec::new();
        self.world.query_aabb(bounds, qf, &mut candidates);
        if !candidates.contains(&first.shape) {
            candidates.push(first.shape);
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
                self.world.shape(sid),
                self.world.body_transform(entry.body_id),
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
        let qf = self.query_filter(filter);
        let mut best: Option<ShapeHit2d> = None;
        for part in &world_shape.parts {
            let (cast_part, _skin) = castable_shape_2d(part);
            let mut seen_bodies: Vec<BodyId> = Vec::new();
            let mut best_part_frac: Option<f32> = None;
            loop {
                let hit = self
                    .world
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
        let qf = self.query_filter(filter);
        let bounds = Aabb2 {
            min: self.to_world_vec(min),
            max: self.to_world_vec(max),
        };
        let mut shapes = Vec::new();
        self.world.query_aabb(bounds, qf, &mut shapes);
        for sid in shapes {
            let Some(&entity) = self.shape_entities.get(&sid) else {
                continue;
            };
            if filter.includes_entity(entity) {
                hits.push(entity);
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
        let qf = self.query_filter(filter);
        let mut shapes = Vec::new();
        for part in &world_shape.parts {
            shapes.clear();
            self.world
                .overlap_shape(part, tf, qf, &mut shapes)
                .map_err(|_| PhysicsError2d::InvalidCollider)?;
            for &sid in &shapes {
                if let Some(&entity) = self.shape_entities.get(&sid)
                    && filter.includes_entity(entity)
                {
                    hits.push(entity);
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
        let Some(tf_a) = self.world.body_transform(ea.body_id) else {
            return false;
        };
        let qf = QueryFilter2d {
            sensor_mode: SensorMode::Include,
            ..QueryFilter2d::ALL
        };
        let mut hits = Vec::new();
        for &sid_a in &ca.shapes {
            let Some(desc_a) = self.world.shape(sid_a) else {
                continue;
            };
            hits.clear();
            let world_a = compose_tf2(tf_a, desc_a.local_transform);
            let (query_shape, _) = castable_shape_2d(&desc_a.shape);
            if self
                .world
                .overlap_shape(&query_shape, world_a, qf, &mut hits)
                .is_ok()
                && hits.iter().any(|sid| cb.shapes.contains(sid))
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
        let Some(post_tf) = self.world.body_transform(eb.body_id) else {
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
        for &sid in &cb.shapes {
            let Some(desc) = self.world.shape(sid) else {
                continue;
            };
            let (cast_shape, _) = castable_shape_2d(&desc.shape);
            let start = compose_tf2(pre_tf, desc.local_transform);
            if let Ok(Some(hit)) =
                self.world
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
                    .world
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
            if self.world.overlap_shape(&qpart, tf, qf, &mut hits).is_ok() {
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
                .world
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
                    if exclude_dynamic && self.world.body_type(h.body) == Some(BodyType::Dynamic) {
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
                            .world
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
                    .world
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
        self.world.query_aabb(search, qf, &mut candidates);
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
            let part_index = col.shapes.iter().position(|&s| s == sid).unwrap_or(0);
            if self.shape_ignores_one_way_part(filter.owner, entity, part_index)
                && self.shape_overlaps_body_2d(shape, tf, entry.body_id, Some(sid))
            {
                continue;
            }
            let Some(body_tf) = self.world.body_transform(entry.body_id) else {
                continue;
            };
            let Some(shape_desc) = self.world.shape(sid) else {
                continue;
            };
            let part_world_tf = compose_tf2(body_tf, shape_desc.local_transform);
            let outward = from_bx_vec2(body_tf.q.rotate(to_bx_vec2(ow.normal.normalize_or_zero())))
                .normalize_or_zero();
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
                        .world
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
                    if let Ok(Some(h)) =
                        self.world
                            .cast_shape_with_collector(&inflated, tf, disp, qf, |h| {
                                h.shape == sid
                                    && matches!(
                                        h.status,
                                        ShapeCastStatus2d::Hit
                                            | ShapeCastStatus2d::InitialOverlap
                                            | ShapeCastStatus2d::ZeroMotion
                                    )
                            })
                    {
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
                                .world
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
                                .world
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
        let qf = QueryFilter2d {
            sensor_mode: SensorMode::Exclude,
            ..self.query_filter(filter.query)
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
        let qf = QueryFilter2d {
            sensor_mode: SensorMode::Exclude,
            ..self.query_filter(filter.query)
        };
        let mut active: BTreeMap<Entity, BaryxCharPassage> = BTreeMap::new();
        let mut exited: BTreeSet<(Entity, Entity)> = BTreeSet::new();

        // Check all one-way platforms overlapping `end`.
        let mut overlap_shapes = Vec::new();
        for part in &shape.parts {
            let (qpart, _) = castable_shape_2d(part);
            let mut buf = Vec::new();
            if self.world.overlap_shape(&qpart, end, qf, &mut buf).is_ok() {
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
            let part_idx = col.shapes.iter().position(|&s| s == sid).unwrap_or(0);
            let passage = active.entry(platform).or_default();
            if explicit {
                passage.explicit = true;
            } else {
                let latched = self.shape_ignores_one_way_part(Some(owner), platform, part_idx)
                    && self.shape_overlaps_body_2d(shape, start, entry.body_id, Some(sid));
                let body_tf = self.world.body_transform(entry.body_id).unwrap_or_default();
                let outward =
                    from_bx_vec2(body_tf.q.rotate(to_bx_vec2(ow.normal.normalize_or_zero())))
                        .normalize_or_zero();
                let surf_tol = ow.surface_tolerance * self.inv_ppm();
                let mut started_supported = false;
                for char_part in &shape.parts {
                    let (qpart, _) = castable_shape_2d(char_part);
                    let mut contacts = Vec::new();
                    if self
                        .world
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
                            self.world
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
                    let target_tf = self.world.body_transform(hit.body).unwrap_or_default();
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
        if exclude_dyn && self.world.body_type(stair_body) == Some(BodyType::Dynamic) {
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
        let qf = QueryFilter2d {
            sensor_mode: SensorMode::Exclude,
            ..self.query_filter(filter.query)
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
                    .world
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
                && self.world.body_type(support.body_id) != Some(BodyType::Static)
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
            let tf = self.world.body_transform(body_id)?;
            let (lin, ang) = entry.kinematic_vel;
            let r = world_point - from_bx_vec2(tf.p);
            return Some(lin + Vec2::new(-ang * r.y, ang * r.x));
        }
        self.world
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
            let Some(tf) = self.world.body_transform(entry.body_id) else {
                continue;
            };
            let world_point = tf.p + tf.q.rotate(to_bx_vec2(local_point * inv_ppm));
            let target_vel = self
                .world
                .velocity_at_point(entry.body_id, world_point)
                .map_or(Vec2::ZERO, |v| from_bx_vec2(v) * ppm);
            let closing = (velocity - target_vel).dot(direction);
            let impulse = push.impulse(entry.cached_mass, closing);
            if impulse > 0.0 {
                let _ = self
                    .world
                    .apply_impulse(entry.body_id, to_bx_vec2(direction * (impulse * inv_ppm)));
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
        struct Sink<'a> {
            draw: &'a mut nara_render_frame::DebugDraw2d,
            ppm: f32,
        }
        impl baryx_2d::DebugDraw2d for Sink<'_> {
            fn line(&mut self, a: BxVec2, b: BxVec2, color: u32) {
                if self.draw.remaining_lines() == 0 {
                    return;
                }
                let r = ((color >> 24) & 0xff) as f32 / 255.0;
                let g = ((color >> 16) & 0xff) as f32 / 255.0;
                let bl = ((color >> 8) & 0xff) as f32 / 255.0;
                let al = (color & 0xff) as f32 / 255.0;
                self.draw.line(
                    from_bx_vec2(a) * self.ppm,
                    from_bx_vec2(b) * self.ppm,
                    nara_core::Color::rgba(r, g, bl, al),
                );
            }
            fn point(&mut self, _p: BxVec2, _size: f32, _color: u32) {}
        }
        let _ = config;
        let flags = baryx_2d::DebugDrawFlags {
            bodies: true,
            sensors: true,
            joints: true,
            contacts: false,
            aabbs: false,
            bvh: false,
            ..Default::default()
        };
        let mut sink = Sink {
            draw,
            ppm: self.pixels_per_meter,
        };
        self.world.debug_draw(flags, &mut sink);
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
        let Some(tf) = self.world.body_transform(entry.body_id) else {
            return;
        };
        let ppm = self.pixels_per_meter;
        for &sid in &col.shapes {
            if draw.remaining_lines() == 0 {
                break;
            }
            if let Some(desc) = self.world.shape(sid) {
                let stf = compose_tf2(tf, desc.local_transform);
                let bounds = desc.shape.compute_aabb(stf);
                draw.box_outline(
                    [
                        Vec2::new(bounds.min.x, bounds.min.y) * ppm,
                        Vec2::new(bounds.max.x, bounds.min.y) * ppm,
                        Vec2::new(bounds.max.x, bounds.max.y) * ppm,
                        Vec2::new(bounds.min.x, bounds.max.y) * ppm,
                    ],
                    color,
                );
            }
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
        world.sync_queries();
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

    fn static_filter(filter: StaticQueryFilter<'_>) -> QueryFilter2d {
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
        else {
            return Ok(None);
        };
        if !hit.started_inside || solid {
            if hit.t > ray.max_t {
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
                distance: hit.t + 0.0,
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
        let span = ((bounds.max - bounds.min).length() + (ray.origin - bounds.min).length() + 2.0)
            .max(ray.max_t + 2.0);
        let rev_ray = Ray2d {
            origin: ray.origin + ray.dir * span,
            dir: -ray.dir,
            max_t: span,
        };
        let Some(back_hit) = self
            .world
            .cast_ray_with_predicate(rev_ray, qf, |cand, _| cand == sid)
        else {
            return Ok(None);
        };
        let exit_t = span - back_hit.t;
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
        self.world.query_aabb(aabb, qf, &mut candidates);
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

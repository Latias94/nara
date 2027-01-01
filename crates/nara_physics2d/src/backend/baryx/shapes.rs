use std::borrow::Cow;

use super::*;

const MAX_POLYGON_VERTICES: usize = 8;
pub(super) const SEGMENT_CAST_SKIN: f32 = 0.0025;

pub(super) fn scale_shape_2d(shape: &Shape2d, factor: f32) -> Shape2d {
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

#[inline]
pub(super) fn shortest_angle_diff(from: Rot2, to: Rot2) -> f32 {
    let rel_sin = to.sin * from.cos - to.cos * from.sin;
    let rel_cos = to.cos * from.cos + to.sin * from.sin;
    rel_sin.atan2(rel_cos)
}

#[inline]
pub(super) fn is_zero_mask_groups(groups: CollisionGroups2d) -> bool {
    groups.memberships.0 == 0 || groups.filters.0 == 0
}

pub(super) fn segment_endpoints_survive(seg: &Segment2d, tf: Transform2) -> bool {
    let a = tf.p + tf.q.rotate(seg.a);
    let b = tf.p + tf.q.rotate(seg.b);
    let d = b - a;
    a.is_finite()
        && b.is_finite()
        && d.x.is_finite()
        && d.y.is_finite()
        && positive_finite(d.x * d.x + d.y * d.y)
}

pub(super) fn castable_shape_2d(part: &Shape2d) -> (Shape2d, f32) {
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

pub(super) fn shape_support_point_2d(shape: &Shape2d, tf: Transform2, world_dir: Vec2) -> Vec2 {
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

pub(super) fn shape_extrema_support_2d(
    shape: &BaryxShape2d,
    tf: Transform2,
    world_dir: Vec2,
) -> Vec2 {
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
pub(super) fn to_bx_filter(groups: CollisionGroups2d) -> CollisionFilter {
    CollisionFilter::new(groups.memberships.0, groups.filters.0)
}

/// Validated `baryx-2d` representation of a single [`Collider2d`].
///
/// Polylines and convex polygons with more than 8 hull vertices decompose into multiple
/// `baryx-2d` shapes attached to the same body.
#[derive(Clone, Debug)]
pub(crate) struct BaryxShape2d {
    pub(crate) parts: Vec<Shape2d>,

    scene_mass: (f32, Vec2, f32),
    pub(crate) hull_points: Option<Arc<[Vec2]>>,
}

impl BaryxShape2d {
    pub(crate) fn from_collider(collider: &Collider2d) -> Result<Self, PhysicsError2d> {
        let valid_edge = |a: Vec2, b: Vec2| positive_finite((b - a).length_squared());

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
                if !cfg!(feature = "rapier") || hull.len() > MAX_POLYGON_VERTICES {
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
        Self::from_native_parts(parts, hull_points)
    }

    pub(crate) fn from_native_parts(
        parts: Vec<Shape2d>,
        hull_points: Option<Arc<[Vec2]>>,
    ) -> Result<Self, PhysicsError2d> {
        let scene_mass = unit_mass(parts.iter().map(|part| (Transform2::default(), part)))?;
        let shape = Self {
            parts,
            scene_mass,
            hull_points,
        };
        shape.validate_pose(Transform2::default())?;
        Ok(shape)
    }

    /// Tight bounds for the broad phase. Admission validates every part first.
    #[cfg(not(feature = "rapier"))]
    pub(crate) fn compute_aabb(&self, tf: Transform2) -> Aabb2 {
        self.parts.iter().fold(Aabb2::EMPTY, |bounds, part| {
            bounds.union(part.compute_aabb(tf))
        })
    }

    pub(crate) fn bounds_at(&self, tf: Transform2) -> Result<Aabb2, PhysicsError2d> {
        checked_bounds(self.parts.iter().map(|part| (tf, part)))
    }

    pub(crate) fn validate_pose(&self, tf: Transform2) -> Result<(), PhysicsError2d> {
        self.bounds_at(tf).map(|_| ())
    }

    pub(crate) fn unit_mass_properties(&self) -> (f32, Vec2, f32) {
        self.scene_mass
    }
}

/// Local scene bounds stay valid across body motion and origin shifts.
#[derive(Clone, Copy, Debug)]
pub(super) struct ColliderBounds(Aabb2);

impl ColliderBounds {
    pub(super) fn at(self, translation: Vec2, rotation: Rot2) -> (Vec2, Vec2) {
        let basis = [Vec2::X, Vec2::Y].map(|axis| {
            from_bx_vec2(rotation.rotate(to_bx_vec2(axis)))
                .to_array()
                .map(f64::from)
        });
        let (min, max) = nara_physics::transformed_aabb(
            from_bx_vec2(self.0.min).to_array(),
            from_bx_vec2(self.0.max).to_array(),
            translation.to_array(),
            basis,
        );
        (Vec2::from_array(min), Vec2::from_array(max))
    }
}

/// Validated `baryx-2d` representation of a [`crate::CompoundCollider2d`].
#[derive(Clone, Debug)]
pub(crate) struct BaryxCompound2d {
    pub(super) bounds: ColliderBounds,
    scene_mass: (f32, Vec2, f32),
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

            for sub in shape.parts {
                expanded.push((tf, sub));
            }
        }
        if u32::try_from(expanded.len()).is_err() {
            return Err(PhysicsError2d::InvalidCollider);
        }
        let local = expanded.iter().map(|(tf, part)| (*tf, part));
        let bounds = ColliderBounds(checked_bounds(local.clone())?);
        let scene_mass = unit_mass(local)?;
        Ok(Self {
            parts: expanded,
            bounds,
            scene_mass,
        })
    }

    pub(crate) fn validate_pose(&self, world: Transform2) -> Result<(), PhysicsError2d> {
        checked_bounds(
            self.parts
                .iter()
                .map(|(local, part)| (compose_tf2(world, *local), part)),
        )
        .map(|_| ())
    }

    pub(crate) fn unit_mass_properties(&self) -> (f32, Vec2, f32) {
        self.scene_mass
    }
}

fn validate_bounds(b: Aabb2, lines_only: bool) -> Result<(), PhysicsError2d> {
    let ext = b.max - b.min;
    if b.min.is_finite()
        && b.max.is_finite()
        && ((b.min + b.max) * 0.5).is_finite()
        && nara_physics::has_finite_squared_length([ext.x, ext.y])
        && (ext.x.min(ext.y) > 0.0
            || (lines_only && ext.x.min(ext.y) >= 0.0 && ext.x.max(ext.y) > 0.0))
    {
        Ok(())
    } else {
        Err(PhysicsError2d::InvalidCollider)
    }
}

pub(super) fn checked_bounds<'a>(
    parts: impl Iterator<Item = (Transform2, &'a Shape2d)>,
) -> Result<Aabb2, PhysicsError2d> {
    let mut bounds = Aabb2::EMPTY;
    let mut lines_only = true;
    for (tf, part) in parts {
        let segment = match part {
            Shape2d::Segment(seg) => Some(*seg),
            Shape2d::ChainSegment(c) => Some(Segment2d { a: c.a, b: c.b }),
            _ => None,
        };
        if segment.is_some_and(|seg| !segment_endpoints_survive(&seg, tf)) {
            return Err(PhysicsError2d::InvalidCollider);
        }
        let b = part.compute_aabb(tf);
        validate_bounds(b, segment.is_some())?;
        lines_only &= segment.is_some();
        bounds = bounds.union(b);
    }
    validate_bounds(bounds, lines_only)?;
    Ok(bounds)
}

/// Combine central moments about the running center. Subtracting two large
/// moments about the origin loses the inertia of distant, small parts.
fn unit_mass<'a>(
    parts: impl Iterator<Item = (Transform2, &'a Shape2d)>,
) -> Result<(f32, Vec2, f32), PhysicsError2d> {
    let mut mass = 0.0_f64;
    let mut center = Vec2::ZERO.as_dvec2();
    let mut inertia = 0.0_f64;
    for (tf, part) in parts {
        if matches!(part, Shape2d::Segment(_) | Shape2d::ChainSegment(_)) {
            continue;
        }
        let mp = part
            .try_mass_properties(1.0)
            .map_err(|_| PhysicsError2d::InvalidCollider)?;
        let m = f64::from(mp.mass);
        let offset = from_bx_vec2(tf.p + tf.q.rotate(mp.center)).as_dvec2() - center;
        let ratio = m / (mass + m);
        inertia += f64::from(mp.inertia) + offset.length_squared() * mass * ratio;
        center += offset * ratio;
        mass += m;
    }
    if mass == 0.0 {
        return Ok((0.0, Vec2::ZERO, 0.0));
    }
    let (mass, center, inertia) = (mass as f32, center.as_vec2(), inertia as f32);
    if positive_finite(mass) && center.is_finite() && positive_finite(inertia) {
        Ok((mass, center, inertia))
    } else {
        Err(PhysicsError2d::InvalidCollider)
    }
}

#[inline]
pub(super) fn compose_tf2(parent: Transform2, local: Transform2) -> Transform2 {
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
    pts.sort_unstable_by(|a, b| {
        (a[0] + 0.0)
            .total_cmp(&(b[0] + 0.0))
            .then_with(|| (a[1] + 0.0).total_cmp(&(b[1] + 0.0)))
    });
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

impl BaryxWorld2d {
    pub(super) fn inflated_shape_2d(part: &Shape2d, margin: f32) -> Shape2d {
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
                let mut polygon = b.to_polygon();
                polygon.radius = margin;
                Shape2d::Polygon(polygon)
            }
            Shape2d::Polygon(p) => {
                let mut polygon = *p;
                polygon.radius += margin;
                Shape2d::Polygon(polygon)
            }
            Shape2d::Scaled(_) => part.clone(),
        }
    }
}

impl BaryxWorld2d {
    #[inline]
    pub(super) fn inv_ppm(&self) -> f32 {
        1.0 / self.state.pixels_per_meter
    }

    #[inline]
    pub(super) fn to_world_vec(&self, v: Vec2) -> BxVec2 {
        to_bx_vec2(v * self.inv_ppm())
    }

    #[inline]
    #[allow(clippy::wrong_self_convention)]
    pub(super) fn from_world_vec(&self, v: BxVec2) -> Vec2 {
        from_bx_vec2(v) * self.state.pixels_per_meter
    }

    #[inline]
    pub(super) fn to_world_tf(&self, pose: PhysicsPose2d) -> Result<Transform2, PhysicsError2d> {
        to_bx_tf2(PhysicsPose2d::new(
            pose.translation * self.inv_ppm(),
            pose.rotation,
        ))
    }

    #[inline]
    #[allow(clippy::wrong_self_convention)]
    pub(super) fn from_world_tf(&self, tf: Transform2) -> PhysicsPose2d {
        PhysicsPose2d::new(self.from_world_vec(tf.p), from_bx_rot2(tf.q))
    }

    #[inline]
    pub(super) fn to_world_baryx_shape<'a>(
        &self,
        shape: &'a BaryxShape2d,
    ) -> Cow<'a, BaryxShape2d> {
        let factor = self.inv_ppm();
        if factor == 1.0 {
            return Cow::Borrowed(shape);
        }
        Cow::Owned(BaryxShape2d {
            parts: shape
                .parts
                .iter()
                .map(|p| scale_shape_2d(p, factor))
                .collect(),
            scene_mass: shape.scene_mass,
            hull_points: shape.hull_points.clone(),
        })
    }
}

impl ColliderSpec {
    pub(super) fn encode_geometry(&self, out: &mut FixedBytes<'_>) {
        match self {
            ColliderSpec::Primitive(shape) => {
                out.tag(0);
                shape.encode_geometry(out);
            }
            ColliderSpec::Compound(parts) => {
                out.tag(1);
                parts.encode_checkpoint(out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_scale_borrows_prepared_geometry() {
        let mut world = BaryxWorld2d::new();
        let shape = BaryxShape2d::from_collider(&Collider2d::circle(1.0)).unwrap();
        assert!(matches!(
            world.to_world_baryx_shape(&shape),
            Cow::Borrowed(_)
        ));
        world.state.pixels_per_meter = 2.0;
        assert!(matches!(world.to_world_baryx_shape(&shape), Cow::Owned(_)));
    }

    #[test]
    fn invalid_solid_moments_do_not_turn_into_massless_lines() {
        for radius in [1.0e-13, 1.0e12] {
            assert!(matches!(
                BaryxShape2d::from_collider(&Collider2d::circle(radius)),
                Err(PhysicsError2d::InvalidCollider)
            ));
        }
        let part = CompoundPart2d {
            pose: PhysicsPose2d::IDENTITY,
            shape: Collider2d::circle(2.5e9),
        };
        BaryxShape2d::from_collider(&part.shape).unwrap();
        assert!(matches!(
            BaryxCompound2d::from_parts(&vec![part; 8]),
            Err(PhysicsError2d::InvalidCollider)
        ));
    }

    #[test]
    fn aggregate_line_bounds_must_be_representable_even_for_valid_parts() {
        let line = |x| CompoundPart2d {
            pose: PhysicsPose2d::new(Vec2::X * x, 0.0),
            shape: Collider2d::segment(Vec2::NEG_Y, Vec2::Y),
        };
        let valid = BaryxCompound2d::from_parts(&[line(-5.0), line(5.0)]).unwrap();
        assert_eq!(valid.unit_mass_properties(), (0.0, Vec2::ZERO, 0.0));
        assert!(matches!(
            BaryxCompound2d::from_parts(&[line(-1.0e19), line(1.0e19)]),
            Err(PhysicsError2d::InvalidCollider)
        ));
    }
}

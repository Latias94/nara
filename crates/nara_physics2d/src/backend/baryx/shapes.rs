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
        && (d.x * d.x + d.y * d.y) > 0.0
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
    pub(super) fn from_world_tf(&self, tf: Transform2) -> PhysicsPose2d {
        PhysicsPose2d::new(self.from_world_vec(tf.p), from_bx_rot2(tf.q))
    }

    #[inline]
    pub(super) fn to_world_baryx_shape(&self, shape: &BaryxShape2d) -> BaryxShape2d {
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
}

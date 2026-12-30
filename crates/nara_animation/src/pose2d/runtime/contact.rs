use super::*;

/// A circle is a capsule with coincident endpoints.
#[derive(Clone, Copy)]
pub(super) struct Collider {
    pub a: Vec2,
    pub b: Vec2,
    pub radius: f32,
}

impl Collider {
    pub fn new(world: &World, entity: Entity, shape: SpringCollider2d) -> Option<Self> {
        let pose = chain::current(world, entity)?;
        let (a, b, radius) = match shape {
            SpringCollider2d::Circle { offset, radius } => (offset, offset, radius),
            SpringCollider2d::Capsule { a, b, radius } => (a, b, radius),
        };
        // Largest singular value of the XY basis, including parent shear.
        let x = pose.matrix2.x_axis;
        let y = pose.matrix2.y_axis;
        let scale = 0.5 * ((x + y.perp()).length() + (x - y.perp()).length());
        let radius = scale * radius;
        let a = pose.transform_point2(a);
        let b = pose.transform_point2(b);
        (a.is_finite() && b.is_finite() && radius.is_finite() && radius >= 0.).then_some(Self {
            a,
            b,
            radius,
        })
    }

    fn clearance(self, p: Vec2) -> f32 {
        let axis = self.b - self.a;
        let t = if axis.length_squared() > 0. {
            ((p - self.a).dot(axis) / axis.length_squared()).clamp(0., 1.)
        } else {
            0.
        };
        (p - self.a - axis * t).length() - self.radius
    }

    // Intersect the fixed-length link's circle with the two end caps and
    // parallel sides. Full circles and infinite lines are safe supersets:
    // every candidate is checked against the actual capsule below.
    fn boundaries(self, origin: Vec2, length: f32, particle: f32, mut visit: impl FnMut(Vec2)) {
        let radius = self.radius + particle;
        let mut intersect = |normal: Vec2, d: f32| {
            if d.abs() <= length {
                let cos = d / length;
                let side = normal.perp() * (1. - cos * cos).max(0.).sqrt();
                visit(normal * cos + side);
                visit(normal * cos - side);
            }
        };
        for center in [self.a, self.b] {
            let v = center - origin;
            let d = v.length();
            if d > 0. {
                intersect(
                    v / d,
                    (length * length + d * d - radius * radius) / (2. * d),
                );
            }
            if self.a == self.b {
                break;
            }
        }
        if let Some(axis) = (self.b - self.a).try_normalize() {
            let normal = axis.perp();
            let d = (self.a - origin).dot(normal);
            intersect(normal, d + radius);
            intersect(normal, d - radius);
        }
    }
}

/// Select the closest permitted direction on a fixed-radius arc. If the arc
/// is fully obstructed, retain the angle bound and prefer greater clearance.
pub(super) fn constrain(
    origin: Vec2,
    rest: Vec2,
    desired: Vec2,
    limit: f32,
    particle: f32,
    colliders: &[Collider],
) -> Vec2 {
    let length = rest.length();
    let rest = rest / length;
    let desired = desired.try_normalize().unwrap_or(rest);
    let bounded = |dir| Vec2::from_angle(chain::turn(rest, dir).clamp(-limit, limit)).rotate(rest);
    let clearance = |dir| {
        let point = origin + dir * length;
        colliders
            .iter()
            .map(|c| c.clearance(point) - particle)
            .fold(f32::INFINITY, f32::min)
    };
    let mut best = bounded(desired);
    let mut gap = clearance(best);
    if gap < 0. {
        let epsilon = length * 2e-6;
        let mut consider = |dir| {
            let dir = bounded(dir);
            let next = clearance(dir);
            if (next >= -epsilon && (gap < -epsilon || dir.dot(desired) > best.dot(desired)))
                || (gap < -epsilon && next > gap)
            {
                best = dir;
                gap = next;
            }
        };
        consider(Vec2::from_angle(limit).rotate(rest));
        consider(Vec2::from_angle(-limit).rotate(rest));
        for c in colliders {
            c.boundaries(origin, length, particle, &mut consider);
        }
    }
    best * length
}

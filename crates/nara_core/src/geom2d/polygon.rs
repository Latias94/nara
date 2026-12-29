use super::*;

// Products of two binary32 coordinates are exact in binary64. Accumulate them
// in a non-overlapping expansion (TwoSum) so cancellation cannot flip a sign.
#[derive(Default)]
struct Expansion(Vec<f64>);
impl Expansion {
    fn add(&mut self, mut x: f64) {
        let mut n = 0;
        for i in 0..self.0.len() {
            let y = self.0[i];
            let sum = x + y;
            let part = sum - x;
            let residual = (x - (sum - part)) + (y - part);
            if residual != 0. {
                self.0[n] = residual;
                n += 1;
            }
            x = sum;
        }
        self.0.truncate(n);
        if x != 0. {
            self.0.push(x);
        }
    }
    fn edge(&mut self, a: Vec2, b: Vec2) {
        self.add(f64::from(a.x) * f64::from(b.y));
        self.add(-f64::from(a.y) * f64::from(b.x));
    }
}

/// Signed Cartesian area of a finite ring. Positive is counterclockwise.
pub fn signed_area(points: &[Vec2]) -> f64 {
    let mut area = Expansion::default();
    for (i, &a) in points.iter().enumerate() {
        area.edge(a, points[(i + 1) % points.len()]);
    }
    area.0.iter().sum::<f64>() * 0.5
}

pub(super) fn turn(a: Vec2, b: Vec2, c: Vec2) -> f64 {
    let u = b.as_dvec2() - a.as_dvec2();
    let v = c.as_dvec2() - a.as_dvec2();
    let (x, y) = (u.x * v.y, u.y * v.x);
    let det = x - y;
    if det.abs() > (x.abs() + y.abs()) * 4. * f64::EPSILON || x == 0. || y == 0. {
        return det;
    }
    let mut exact = Expansion::default();
    exact.edge(a, b);
    exact.edge(b, c);
    exact.edge(c, a);
    exact.0.iter().sum()
}

pub(super) fn intersects(a: Vec2, b: Vec2, c: Vec2, d: Vec2) -> bool {
    a.min(b).cmple(c.max(d)).all()
        && c.min(d).cmple(a.max(b)).all()
        && turn(a, b, c) * turn(a, b, d) <= 0.
        && turn(c, d, a) * turn(c, d, b) <= 0.
}

pub(super) fn validate(points: &[Vec2], closed: bool, work: &mut Work) -> Result<()> {
    check_points(points)?;
    let n = points.len();
    if n < 2 + usize::from(closed) {
        return Err(Degenerate);
    }
    let edges = n - usize::from(!closed);
    let edge = |i: usize| (points[i], points[(i + 1) % n]);
    for i in 0..edges {
        let (a, b) = edge(i);
        if a == b {
            return Err(Degenerate);
        }
        if closed || i + 1 < edges {
            let c = points[(i + 2) % n];
            if turn(a, b, c) == 0. && !(a.min(c).cmple(b).all() && b.cmple(a.max(c)).all()) {
                return Err(Degenerate);
            }
        }
    }
    // Sweep the widest axis so long vertical chains remain cheap. Charge
    // candidates even when their boxes miss on the other axis.
    let lo = points.iter().copied().fold(Vec2::INFINITY, Vec2::min);
    let hi = points.iter().copied().fold(Vec2::NEG_INFINITY, Vec2::max);
    let extent = hi.as_dvec2() - lo.as_dvec2();
    let axis = usize::from(extent.y > extent.x);
    let left = |i| {
        let (a, b) = edge(i);
        a[axis].min(b[axis])
    };
    let mut order: Vec<_> = (0..edges).collect();
    order.sort_by(|&i, &j| left(i).total_cmp(&left(j)));
    for (k, &i) in order.iter().enumerate() {
        let (a, b) = edge(i);
        for &j in &order[k + 1..] {
            if left(j) > a[axis].max(b[axis]) {
                break;
            }
            work.charge(1)?;
            let gap = i.abs_diff(j);
            if gap == 1 || (closed && gap == n - 1) {
                continue;
            }
            let (c, d) = edge(j);
            if intersects(a, b, c, d) {
                return Err(SelfIntersecting);
            }
        }
    }
    if closed && signed_area(points) == 0. {
        return Err(Degenerate);
    }
    Ok(())
}

/// Reject crossings, touches between non-adjacent edges and collinear reversals.
pub fn validate_simple_polygon(points: &[Vec2]) -> Result<()> {
    validate(points, true, &mut Work::new())
}

/// Validate an open contour without introducing a closing edge.
pub fn validate_simple_polyline(points: &[Vec2]) -> Result<()> {
    validate(points, false, &mut Work::new())
}

use glam::DVec3;

#[derive(Debug, Clone, Copy)]
pub(super) struct Cubic {
    pub(super) points: [DVec3; 4],
}

impl Cubic {
    pub(super) const fn new(points: [DVec3; 4]) -> Self {
        Self { points }
    }

    pub(super) fn position(self, t: f64) -> DVec3 {
        self.split(t).0.points[3]
    }

    fn differences(self) -> [DVec3; 3] {
        let [a, b, c, d] = self.points;
        [b - a, c - b, d - c]
    }

    pub(super) fn velocity(self, t: f64) -> DVec3 {
        let [a, b, c] = self.differences();
        3.0 * a.lerp(b, t).lerp(b.lerp(c, t), t)
    }

    pub(super) fn acceleration(self, t: f64) -> DVec3 {
        let [a, b, c] = self.differences();
        6.0 * (b - a).lerp(c - b, t)
    }

    pub(super) fn tangent(self, t: f64) -> DVec3 {
        if let Some(tangent) = self.velocity(t).try_normalize() {
            return tangent;
        }
        // At a stop, travel follows the first nonzero Taylor term on the available side.
        let second = if t == 1.0 {
            -self.acceleration(t)
        } else {
            self.acceleration(t)
        };
        second.try_normalize().unwrap_or_else(|| {
            let [a, b, c] = self.differences();
            (c - 2.0 * b + a)
                .try_normalize()
                .or_else(|| [a, b, c].into_iter().find_map(DVec3::try_normalize))
                .unwrap_or(DVec3::X)
        })
    }

    pub(super) fn fits_f32(self, segment_count: f64) -> bool {
        let fits = |point: DVec3| point.abs().max_element() <= f64::from(f32::MAX);
        let [a, b, c] = self.differences();
        self.points.into_iter().all(fits)
            && [a, b, c]
                .into_iter()
                .all(|v| fits(v * (3.0 * segment_count)))
            && [b - a, c - b]
                .into_iter()
                .all(|a| fits(a * (6.0 * segment_count * segment_count)))
    }

    pub(super) fn is_constant(self) -> bool {
        self.points[1..]
            .iter()
            .all(|point| *point == self.points[0])
    }

    pub(super) fn split(self, t: f64) -> (Self, Self) {
        let [a, b, c, d] = self.points;
        let ab = a.lerp(b, t);
        let bc = b.lerp(c, t);
        let cd = c.lerp(d, t);
        let abc = ab.lerp(bc, t);
        let bcd = bc.lerp(cd, t);
        let middle = abc.lerp(bcd, t);
        (
            Self::new([a, ab, abc, middle]),
            Self::new([middle, bcd, cd, d]),
        )
    }

    pub(super) fn hull_bounds(self) -> (DVec3, DVec3) {
        let [a, b, c, d] = self.points;
        (a.min(b).min(c).min(d), a.max(b).max(c).max(d))
    }

    pub(super) fn subdivided_bounds(self, depth: u32) -> (DVec3, DVec3) {
        if depth == 0 {
            return self.hull_bounds();
        }
        let (left, right) = self.split(0.5);
        let (left_min, left_max) = left.subdivided_bounds(depth - 1);
        let (right_min, right_max) = right.subdivided_bounds(depth - 1);
        (left_min.min(right_min), left_max.max(right_max))
    }

    /// The distance to a finite chord is convex, so its maximum over the control hull
    /// is attained at a control point. A coincident chord uses the common endpoint.
    pub(super) fn chord_error_squared(self) -> f64 {
        let [a, b, c, d] = self.points;
        let chord = d - a;
        let length_squared = chord.length_squared();
        let error = |point: DVec3| {
            let relative = point - a;
            if length_squared == 0.0 {
                relative.length_squared()
            } else {
                let t = (relative.dot(chord) / length_squared).clamp(0.0, 1.0);
                (relative - chord * t).length_squared()
            }
        };
        error(b).max(error(c))
    }

    /// Sign changes in the degree-five Bernstein coefficients of the squared-distance
    /// derivative bound the number of stationary points in the interior of the span.
    pub(super) fn distance_derivative_variations(self, query: DVec3) -> usize {
        let [p, q, r, s] = self.points.map(|point| point - query);
        let [a, b, c] = self.differences();
        // Multiply the cubic position and quadratic velocity bases. Binomial denominators
        // and the common derivative scale are positive, so they do not affect the signs.
        let coefficients = [
            p.dot(a),
            2.0 * p.dot(b) + 3.0 * q.dot(a),
            p.dot(c) + 6.0 * q.dot(b) + 3.0 * r.dot(a),
            3.0 * q.dot(c) + 6.0 * r.dot(b) + s.dot(a),
            3.0 * r.dot(c) + 2.0 * s.dot(b),
            s.dot(c),
        ];
        let mut previous = None;
        let mut variations = 0;
        for coefficient in coefficients.into_iter().filter(|&value| value != 0.0) {
            let positive = coefficient > 0.0;
            variations += usize::from(previous.is_some_and(|sign| sign != positive));
            previous = Some(positive);
        }
        variations
    }

    pub(super) fn speed_extrema(self) -> [f64; 3] {
        // If v = at² + bt + c, the slope of squared speed is proportional to v · v′.
        // Its cubic has up to two turning points, which bracket every speed extremum.
        let [c, middle, last] = self.differences();
        let a = c - 2.0 * middle + last;
        let b = 2.0 * (middle - c);
        let turning_points = quadratic_roots(
            6.0 * a.length_squared(),
            6.0 * a.dot(b),
            b.length_squared() + 2.0 * a.dot(c),
        );
        let slope = |t| self.velocity(t).dot(self.acceleration(t));
        let mut cuts = [1.0; 3];
        let mut count = 0;
        let mut start = 0.0;
        let mut start_slope = slope(start);
        for end in turning_points
            .into_iter()
            .filter(|&t| t > 0.0 && t < 1.0)
            .chain([1.0])
        {
            let end_slope = slope(end);
            if end_slope == 0.0 && end < 1.0 {
                cuts[count] = end;
                count += 1;
            } else if start_slope != 0.0
                && end_slope != 0.0
                && start_slope.is_sign_positive() != end_slope.is_sign_positive()
            {
                cuts[count] = bisect_root(start, end, start_slope, slope);
                count += 1;
            }
            start = end;
            start_slope = end_slope;
        }
        cuts
    }

    pub(super) fn arc_length(self, start: f64, end: f64, speed_extrema: &[f64; 3]) -> f64 {
        if start == end {
            return 0.0;
        }
        // Sampling on both sides of an off-grid cusp keeps the quadrature from missing
        // a narrow speed reversal near an integration endpoint.
        let mut sum = 0.0;
        let mut left = start;
        for right in speed_extrema
            .iter()
            .copied()
            .filter(|&t| start < t && t < end)
            .chain([end])
        {
            let estimate = self.integrate_speed(left, right);
            sum += self.refine_length(left, right, estimate, 12);
            left = right;
        }
        sum
    }

    fn refine_length(self, start: f64, end: f64, estimate: f64, depth: u32) -> f64 {
        let middle = start.midpoint(end);
        let left = self.integrate_speed(start, middle);
        let right = self.integrate_speed(middle, end);
        let refined = left + right;
        if depth == 0 || (refined - estimate).abs() <= refined * 1.0e-11 {
            return refined;
        }
        self.refine_length(start, middle, left, depth - 1)
            + self.refine_length(middle, end, right, depth - 1)
    }

    fn integrate_speed(self, start: f64, end: f64) -> f64 {
        // Five-point Gauss–Legendre rule on [-1, 1], mapped to the caller's interval.
        const NODES: [(f64, f64); 2] = [
            (0.538_469_310_105_683_1, 0.478_628_670_499_366_47),
            (0.906_179_845_938_664, 0.236_926_885_056_189_08),
        ];
        let half = (end - start) * 0.5;
        let middle = start.midpoint(end);
        let mut integral = self.velocity(middle).length() * (128.0 / 225.0);
        for (node, weight) in NODES {
            let delta = half * node;
            integral += weight
                * (self.velocity(middle - delta).length() + self.velocity(middle + delta).length());
        }
        half * integral
    }
}

fn quadratic_roots(a: f64, b: f64, c: f64) -> [f64; 2] {
    if a == 0.0 {
        return [if b == 0.0 { 1.0 } else { -c / b }, 1.0];
    }
    let discriminant = b.mul_add(b, -4.0 * a * c);
    if discriminant <= 0.0 {
        // A double root leaves the slope monotone across it.
        return [1.0; 2];
    }
    let numerator = -0.5 * (b + discriminant.sqrt().copysign(b));
    let first = numerator / a;
    let second = c / numerator;
    [first.min(second), first.max(second)]
}

fn bisect_root(mut lo: f64, mut hi: f64, lo_value: f64, evaluate: impl Fn(f64) -> f64) -> f64 {
    for _ in 0..128 {
        let t = lo.midpoint(hi);
        if t == lo || t == hi {
            return t;
        }
        let value = evaluate(t);
        if value == 0.0 {
            return t;
        }
        if value.is_sign_positive() == lo_value.is_sign_positive() {
            lo = t;
        } else {
            hi = t;
        }
    }
    lo.midpoint(hi)
}

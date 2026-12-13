use glam::DVec3;

#[derive(Debug, Clone, Copy)]
pub(super) struct Cubic {
    pub(super) start: DVec3,
    pub(super) end: DVec3,
    // Bézier control-edge deltas preserve the endpoint derivatives at any world position.
    edges: [DVec3; 3],
}

impl Cubic {
    pub(super) fn bezier([start, outgoing, incoming, end]: [DVec3; 4]) -> Self {
        Self {
            start,
            end,
            edges: [outgoing - start, incoming - outgoing, end - incoming],
        }
    }

    pub(super) fn hermite(
        start: DVec3,
        end: DVec3,
        start_velocity: DVec3,
        end_velocity: DVec3,
    ) -> Self {
        let first = start_velocity / 3.0;
        let last = end_velocity / 3.0;
        Self {
            start,
            end,
            edges: [first, (end - start) - (first + last), last],
        }
    }

    pub(super) fn position(self, t: f64) -> DVec3 {
        // Evaluate the displacement in local coordinates before adding the nearer endpoint.
        let s = 1.0 - t;
        let chord = self.end - self.start;
        let [first, _, last] = self.edges;
        let handles = (s * first - t * last) * (3.0 * s * t);
        if t <= 0.5 {
            self.start + (chord * (t * t * (1.0 + 2.0 * s)) + handles)
        } else {
            self.end + (handles - chord * (s * s * (1.0 + 2.0 * t)))
        }
    }

    pub(super) fn chord(self, start: f64, end: f64) -> DVec3 {
        // Simpson's rule integrates the quadratic velocity exactly in local coordinates.
        let middle = start.midpoint(end);
        (self.velocity(start) + 4.0 * self.velocity(middle) + self.velocity(end))
            * ((end - start) / 6.0)
    }

    pub(super) fn velocity(self, t: f64) -> DVec3 {
        let [a, b, c] = self.edges;
        3.0 * a.lerp(b, t).lerp(b.lerp(c, t), t)
    }

    pub(super) fn acceleration(self, t: f64) -> DVec3 {
        let [a, b, c] = self.edges;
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
            let [a, b, c] = self.edges;
            (c - 2.0 * b + a)
                .try_normalize()
                .or_else(|| [a, b, c].into_iter().find_map(DVec3::try_normalize))
                .unwrap_or(DVec3::X)
        })
    }

    pub(super) fn fits_f32(self, segment_count: f64) -> bool {
        let fits = |point: DVec3| point.abs().max_element() <= f64::from(f32::MAX);
        let [a, b, c] = self.edges;
        let velocity_scale = 3.0 * segment_count;
        self.control_points().into_iter().all(fits)
            && self.edges.into_iter().all(|v| fits(v * velocity_scale))
            && [a, c]
                .into_iter()
                .all(|v| v == DVec3::ZERO || (v * velocity_scale).as_vec3() != glam::Vec3::ZERO)
            && [b - a, c - b]
                .into_iter()
                .all(|a| fits(a * (6.0 * segment_count * segment_count)))
    }

    pub(super) fn is_constant(self) -> bool {
        self.edges == [DVec3::ZERO; 3]
    }

    pub(super) fn split(self, t: f64) -> (Self, Self) {
        let [a, b, c] = self.edges;
        let ab = a.lerp(b, t);
        let bc = b.lerp(c, t);
        let center_edge = ab.lerp(bc, t);
        let middle = self.position(t);
        let s = 1.0 - t;
        (
            Self {
                start: self.start,
                end: middle,
                edges: [a * t, ab * t, center_edge * t],
            },
            Self {
                start: middle,
                end: self.end,
                edges: [center_edge * s, bc * s, c * s],
            },
        )
    }

    fn control_points(self) -> [DVec3; 4] {
        let [a, _, c] = self.edges;
        [self.start, self.start + a, self.end - c, self.end]
    }

    pub(super) fn hull_bounds(self) -> (DVec3, DVec3) {
        let [a, b, c, d] = self.control_points();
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
        let [first, _, last] = self.edges;
        let chord = self.end - self.start;
        let length_squared = chord.length_squared();
        let error = |relative: DVec3| {
            if length_squared == 0.0 {
                relative.length_squared()
            } else {
                let t = (relative.dot(chord) / length_squared).clamp(0.0, 1.0);
                (relative - chord * t).length_squared()
            }
        };
        error(first).max(error(chord - last))
    }

    /// Sign changes in the degree-five Bernstein coefficients of the squared-distance
    /// derivative bound the number of stationary points in the interior of the span.
    pub(super) fn distance_derivative_variations(self, query: DVec3) -> usize {
        let p = self.start - query;
        let s = self.end - query;
        let [a, b, c] = self.edges;
        let q = p + a;
        let r = s - c;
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
        let [c, middle, last] = self.edges;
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

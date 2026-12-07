/// The signed half of a planar lower-link ellipse, translated by the upper link.
struct HalfEllipse {
    upper: f64,
    along: f64,
    across: f64,
    skew: f64,
}

impl HalfEllipse {
    // Parameter u = tan(angle / 2) in [-1, 1]. This runs from one collinear
    // end of the ellipse to the other, through the requested side of the bend plane.
    fn point(&self, u: f64) -> (f64, f64) {
        let denominator = 1.0 + u * u;
        let sine = 2.0 * u / denominator;
        let cosine = (1.0 - u * u) / denominator;
        (
            self.upper + self.along * sine + self.skew * cosine,
            self.across * cosine,
        )
    }

    fn radius(&self, u: f64) -> f64 {
        let (x, y) = self.point(u);
        x.hypot(y)
    }

    fn turning_points(&self) -> Vec<f64> {
        // Set the derivative of |upper + A*cos(angle) + B*sin(angle)|² to zero.
        // Substitution of u yields a quartic, isolating every radial extremum even for a
        // thin or skewed ellipse whose reachable arc would be missed by uniform samples.
        let pa = self.upper * self.skew;
        let pb = self.upper * self.along;
        let ab = self.skew * self.along;
        let difference =
            self.along * self.along - self.skew * self.skew - self.across * self.across;
        let mut points = Vec::with_capacity(6);
        points.push(-1.0);
        points.extend(roots(&[
            pb + ab,
            2.0 * (difference - pa),
            -6.0 * ab,
            -2.0 * (pa + difference),
            ab - pb,
        ]));
        points.push(1.0);
        points
    }

    fn elbow(&self, points: &[f64], distance: f64, tolerance: f64) -> Option<f64> {
        // Between consecutive extrema the radius is monotone. Prefer the interval nearest
        // the first collinear pose, so multiple solutions have a deterministic branch.
        let residual = |u| self.radius(u) - distance;
        for pair in points.windows(2) {
            let (low, high) = (pair[0], pair[1]);
            let u = if residual(low).abs() <= tolerance {
                low
            } else if residual(high).abs() <= tolerance {
                high
            } else if residual(low).is_sign_negative() != residual(high).is_sign_negative() {
                bisect(low, high, residual)
            } else {
                continue;
            };
            let (x, y) = self.point(u);
            return Some(y.atan2(x));
        }
        None
    }
}

pub(super) fn clamp_distance(distance: f64, inner: f64, outer: f64, min: f32, max: f32) -> f64 {
    let boundary = |fraction: f32| {
        (outer * f64::from(fraction.clamp(0.0, 1.0)))
            .max(inner)
            .max(outer * 1e-9)
    };
    let far = boundary(max);
    distance.clamp(boundary(min).min(far), far)
}

pub(super) fn anisotropic(
    upper: f64,
    along: f64,
    across: f64,
    skew: f64,
    distance: f64,
    min: f32,
    max: f32,
) -> Option<(f64, f64)> {
    let preferred = HalfEllipse {
        upper,
        along,
        across,
        skew,
    };
    let opposite = HalfEllipse {
        across: -across,
        skew: -skew,
        ..preferred
    };
    let preferred_points = preferred.turning_points();
    let opposite_points = opposite.turning_points();
    let radii = preferred_points
        .iter()
        .map(|&point| preferred.radius(point))
        .chain(opposite_points.iter().map(|&point| opposite.radius(point)));
    let (inner, outer) = radii.fold((f64::INFINITY, 0.0_f64), |(inner, outer), radius| {
        (inner.min(radius), outer.max(radius))
    });
    if !inner.is_finite() || !outer.is_finite() {
        return None;
    }
    let distance = clamp_distance(distance, inner, outer, min, max);
    let tolerance = outer * 1e-12;
    let elbow = preferred
        .elbow(&preferred_points, distance, tolerance)
        .or_else(|| opposite.elbow(&opposite_points, distance, tolerance))?;
    Some((distance, elbow))
}

/// Isolate polynomial roots inside (-1, 1) using extrema of the polynomial. Degree is at
/// most four. Including stationary roots also covers an extremum at a tangent solution.
fn roots(coefficients: &[f64]) -> Vec<f64> {
    let Some(degree) = coefficients
        .iter()
        .rposition(|&coefficient| coefficient != 0.0)
    else {
        return Vec::new();
    };
    if degree == 0 {
        return Vec::new();
    }
    if degree == 1 {
        let root = -coefficients[0] / coefficients[1];
        return if -1.0 < root && root < 1.0 {
            vec![root]
        } else {
            Vec::new()
        };
    }
    let derivative: Vec<_> = coefficients[..=degree]
        .iter()
        .enumerate()
        .skip(1)
        .map(|(power, coefficient)| power as f64 * coefficient)
        .collect();
    let evaluate = |x| {
        coefficients[..=degree]
            .iter()
            .rev()
            .fold(0.0_f64, |value, term| value.mul_add(x, *term))
    };
    let tolerance = coefficients
        .iter()
        .map(|coefficient| coefficient.abs())
        .sum::<f64>()
        * 1e-14;
    let mut found = Vec::with_capacity(degree);
    let mut low = -1.0;
    for high in roots(&derivative).into_iter().chain([1.0]) {
        if evaluate(low).is_sign_negative() != evaluate(high).is_sign_negative() {
            found.push(bisect(low, high, evaluate));
        }
        if high < 1.0 && evaluate(high).abs() <= tolerance {
            found.push(high);
        }
        low = high;
    }
    found
}

fn bisect(mut low: f64, mut high: f64, evaluate: impl Fn(f64) -> f64) -> f64 {
    let negative = evaluate(low).is_sign_negative();
    for _ in 0..52 {
        let middle = (low + high) * 0.5;
        let value = evaluate(middle);
        if value == 0.0 || middle == low || middle == high {
            return middle;
        }
        if value.is_sign_negative() == negative {
            low = middle;
        } else {
            high = middle;
        }
    }
    (low + high) * 0.5
}

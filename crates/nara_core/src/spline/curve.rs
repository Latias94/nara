use glam::{DVec3, Vec3};

use super::{CatmullRomKind, SplineError, cubic::Cubic};

pub(super) const ARC_STEPS: usize = 16;
const MAX_POLYLINE_DEPTH: u32 = 16;

#[derive(Debug, Clone)]
pub(super) struct Curve {
    pub(super) segments: Vec<Segment>,
    pub(super) closed: bool,
    bounds: (Vec3, Vec3),
}

#[derive(Debug, Clone)]
pub(super) struct Segment {
    pub(super) cubic: Cubic,
    distances: [f64; ARC_STEPS + 1],
    speed_extrema: [f64; 3],
    end_distance: f64,
}

impl Curve {
    pub(super) fn catmull_rom(
        points: Vec<DVec3>,
        kind: CatmullRomKind,
        closed: bool,
    ) -> Result<Self, SplineError> {
        let count = points.len();
        validate_count(count, if closed { 3 } else { 2 })?;
        for (index, point) in points.iter().enumerate() {
            if !point.is_finite() {
                return Err(SplineError::NonFinitePoint { index });
            }
        }
        if closed {
            let first = points[0];
            let second = points[1..].iter().copied().find(|&point| point != first);
            if second.is_none_or(|second| {
                !points[1..]
                    .iter()
                    .any(|&point| point != first && point != second)
            }) {
                return Err(SplineError::InsufficientDistinctPoints);
            }
        }
        let segments = count - usize::from(!closed);
        let spans = (0..segments)
            .map(|first| {
                let second = (first + 1) % count;
                let length = points[first].distance(points[second]);
                match kind {
                    CatmullRomKind::Uniform => Ok(1.0),
                    _ if length == 0.0 => {
                        Err(SplineError::DuplicateConsecutivePoints { first, second })
                    }
                    CatmullRomKind::Centripetal => Ok(length.sqrt()),
                    CatmullRomKind::Chordal => Ok(length),
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        let tangent = |knot: usize| {
            if !closed && knot == 0 {
                return (points[1] - points[0]) / spans[0];
            }
            if !closed && knot == count - 1 {
                return (points[knot] - points[knot - 1]) / spans[knot - 1];
            }
            let prior = if knot == 0 { count - 1 } else { knot - 1 };
            let next = (knot + 1) % count;
            let before = spans[prior];
            let after = spans[knot];
            // Blend the two secants using the opposite time interval as the weight.
            let incoming = (points[knot] - points[prior]) / before;
            let outgoing = (points[next] - points[knot]) / after;
            (after * incoming + before * outgoing) / (before + after)
        };
        let cubics = spans.iter().copied().enumerate().map(|(index, span)| {
            let next = (index + 1) % count;
            Cubic::hermite(
                points[index],
                points[next],
                tangent(index) * span,
                tangent(next) * span,
            )
        });
        Self::new(cubics, closed)
    }

    pub(super) fn bezier(knots: Vec<[DVec3; 3]>, closed: bool) -> Result<Self, SplineError> {
        let count = knots.len();
        validate_count(count, 2)?;
        for (index, knot) in knots.iter().enumerate() {
            if knot.iter().any(|point| !point.is_finite()) {
                return Err(SplineError::NonFinitePoint { index });
            }
        }
        let cubics = (0..count - usize::from(!closed)).map(|index| {
            let [start, _, outgoing] = knots[index];
            let [end, incoming, _] = knots[(index + 1) % count];
            Cubic::bezier([start, outgoing, incoming, end])
        });
        Self::new(cubics, closed)
    }

    fn new(
        cubics: impl ExactSizeIterator<Item = Cubic>,
        closed: bool,
    ) -> Result<Self, SplineError> {
        let count = cubics.len();
        let mut segments = Vec::with_capacity(count);
        let mut length = 0.0;
        let (mut min, mut max) = (DVec3::splat(f64::INFINITY), DVec3::splat(f64::NEG_INFINITY));
        for (segment, cubic) in cubics.enumerate() {
            if cubic.is_constant() {
                return Err(SplineError::ZeroLengthSegment { segment });
            }
            if !cubic.fits_f32(count as f64) {
                return Err(SplineError::OutOfRange);
            }
            let speed_extrema = cubic.speed_extrema();
            let distances = Segment::build_distances(cubic, &speed_extrema);
            let end_distance = length + distances[ARC_STEPS];
            if end_distance <= length || end_distance > f64::from(f32::MAX) {
                return Err(SplineError::OutOfRange);
            }
            segments.push(Segment {
                cubic,
                distances,
                speed_extrema,
                end_distance,
            });
            length = end_distance;
            let (lower, upper) = cubic.subdivided_bounds(4);
            min = min.min(lower);
            max = max.max(upper);
        }
        // Check the same conversion used by the public distance sampling methods.
        let public_length = f64::from(length as f32);
        let mut previous = 0.0;
        for segment in &segments {
            let end = (segment.end_distance / length * public_length) as f32;
            if end <= previous {
                return Err(SplineError::OutOfRange);
            }
            previous = end;
        }
        Ok(Self {
            segments,
            closed,
            bounds: (-round_up(-min), round_up(max)),
        })
    }

    pub(super) const fn bounds(&self) -> (Vec3, Vec3) {
        self.bounds
    }

    pub(super) fn position(&self, t: f32) -> DVec3 {
        let (index, local) = self.split_parameter(t);
        self.segments[index].cubic.position(local)
    }

    pub(super) fn velocity(&self, t: f32) -> DVec3 {
        let (index, local) = self.split_parameter(t);
        self.segments[index].cubic.velocity(local) * self.segments.len() as f64
    }

    pub(super) fn acceleration(&self, t: f32) -> DVec3 {
        let (index, local) = self.split_parameter(t);
        let count = self.segments.len() as f64;
        self.segments[index].cubic.acceleration(local) * (count * count)
    }

    pub(super) fn tangent(&self, t: f32) -> DVec3 {
        let (index, local) = self.split_parameter(t);
        self.segments[index].cubic.tangent(local)
    }

    pub(super) fn total_length(&self) -> f32 {
        self.length() as f32
    }

    fn length(&self) -> f64 {
        self.segments
            .last()
            .expect("validated segment count")
            .end_distance
    }

    pub(super) fn distance_to_t(&self, distance: f32) -> f32 {
        let (index, local) = self.parameter_at_distance(distance);
        self.combine_parameter(index, local)
    }

    pub(super) fn t_to_distance(&self, t: f32) -> f32 {
        let (index, local) = self.split_parameter(t);
        self.distance_at_parameter(index, local)
    }

    pub(super) fn distance_at_parameter(&self, index: usize, local: f64) -> f32 {
        let length = self.total_length();
        let distance = (self.arc_fraction(index, local) * f64::from(length)) as f32;
        if self.closed {
            distance.min(length.next_down())
        } else {
            distance
        }
    }

    pub(super) fn position_at_distance(&self, distance: f32) -> DVec3 {
        let (index, local) = self.parameter_at_distance(distance);
        self.segments[index].cubic.position(local)
    }

    pub(super) fn arc_fraction(&self, index: usize, local: f64) -> f64 {
        let arc = self.start_distance(index) + self.segments[index].distance_at(local);
        arc / self.length()
    }

    pub(super) fn parameter_at_distance(&self, distance: f32) -> (usize, f64) {
        // Use the public length as the period so distance == total_length() hits the seam exactly.
        let period = f64::from(self.total_length());
        let fraction = normalize(f64::from(distance), period, self.closed) / period;
        self.split_distance(fraction * self.length())
    }

    pub(super) fn split_parameter(&self, t: f32) -> (usize, f64) {
        let scaled = normalize(f64::from(t), 1.0, self.closed) * self.segments.len() as f64;
        let index = (scaled as usize).min(self.segments.len() - 1);
        (index, scaled - index as f64)
    }

    pub(super) fn combine_parameter(&self, index: usize, local: f64) -> f32 {
        let t = (index as f64 + local) / self.segments.len() as f64;
        if !self.closed {
            t as f32
        } else if t == 1.0 {
            0.0
        } else {
            (t as f32).min(1.0_f32.next_down())
        }
    }

    fn start_distance(&self, index: usize) -> f64 {
        if index == 0 {
            0.0
        } else {
            self.segments[index - 1].end_distance
        }
    }

    fn split_distance(&self, distance: f64) -> (usize, f64) {
        if distance == 0.0 {
            return (0, 0.0);
        }
        let index = self
            .segments
            .partition_point(|segment| segment.end_distance <= distance);
        if let Some(segment) = self.segments.get(index) {
            (
                index,
                segment.parameter_at(distance - self.start_distance(index)),
            )
        } else {
            (index - 1, 1.0)
        }
    }

    pub(super) fn uniform_points(&self, count: usize) -> impl ExactSizeIterator<Item = DVec3> + '_ {
        let intervals = (count.saturating_sub(usize::from(!self.closed))).max(1) as f64;
        (0..count).map(move |index| {
            let arc = self.length() * (index as f64 / intervals);
            let (index, local) = self.split_distance(arc);
            self.segments[index].cubic.position(local)
        })
    }

    pub(super) fn adaptive_polyline<V>(
        &self,
        max_chord_error: f32,
        max_subdivisions: u32,
        project: impl Fn(DVec3) -> V,
    ) -> Vec<V> {
        let error_squared = f64::from(max_chord_error.max(0.0)).powi(2);
        let depth = max_subdivisions.min(MAX_POLYLINE_DEPTH);
        let mut points = Vec::new();
        points.push(project(self.segments[0].cubic.start));
        let mut emit = |point| points.push(project(point));
        for segment in &self.segments {
            append_polyline(segment.cubic, error_squared, depth, &mut emit);
        }
        points
    }

    pub(super) fn closest_parameter(&self, query: DVec3) -> f32 {
        if !query.is_finite() {
            return 0.0;
        }
        let mut best = Closest {
            query,
            segment: 0,
            t: 0.0,
            position: self.segments[0].cubic.start,
        };
        for (index, segment) in self.segments.iter().enumerate() {
            for step in 0..=ARC_STEPS {
                let t = grid_t(step);
                best.consider(index, t, segment.cubic.position(t));
            }
        }
        for (index, segment) in self.segments.iter().enumerate() {
            visit_spans(segment.cubic, 0, 0.0, 1.0, index, &mut best);
        }
        self.combine_parameter(best.segment, best.t)
    }
}

impl Segment {
    pub(super) fn arc_length(&self, start: f64, end: f64) -> f64 {
        self.cubic.arc_length(start, end, &self.speed_extrema)
    }

    fn build_distances(cubic: Cubic, speed_extrema: &[f64; 3]) -> [f64; ARC_STEPS + 1] {
        let mut distances = [0.0; ARC_STEPS + 1];
        for step in 1..=ARC_STEPS {
            distances[step] = distances[step - 1]
                + cubic.arc_length(grid_t(step - 1), grid_t(step), speed_extrema);
        }
        distances
    }

    fn distance_at(&self, t: f64) -> f64 {
        let step = (t * ARC_STEPS as f64) as usize;
        let start = self.distances[step];
        if t == grid_t(step) {
            return start;
        }
        (start + self.arc_length(grid_t(step), t)).min(self.distances[step + 1])
    }

    fn parameter_at(&self, distance: f64) -> f64 {
        let upper = self.distances.partition_point(|&length| length <= distance);
        if upper > ARC_STEPS {
            return 1.0;
        }
        let step = upper - 1;
        let length = self.distances[upper] - self.distances[step];
        let target = distance - self.distances[step];
        let start = grid_t(step);
        if target == 0.0 {
            return start;
        }
        let tolerance = target.min(length - target) * 1.0e-12;
        let (mut lo, mut hi) = (start, grid_t(upper));
        let mut t = lo + (hi - lo) * (target / length);
        for _ in 0..128 {
            let error = self.arc_length(start, t) - target;
            if error.abs() <= tolerance {
                return t;
            }
            if error < 0.0 {
                lo = t;
            } else {
                hi = t;
            }
            let middle = lo.midpoint(hi);
            if middle == lo || middle == hi {
                return middle;
            }
            let next = t - error / self.cubic.velocity(t).length();
            t = if lo < next && next < hi { next } else { middle };
        }
        t
    }
}

pub(super) fn grid_t(index: usize) -> f64 {
    index as f64 / ARC_STEPS as f64
}

fn round_up(bound: DVec3) -> Vec3 {
    Vec3::from_array(bound.to_array().map(|value| {
        let rounded = value as f32;
        if f64::from(rounded) < value {
            rounded.next_up()
        } else {
            rounded
        }
    }))
}

fn validate_count(actual: usize, minimum: usize) -> Result<(), SplineError> {
    if actual < minimum {
        return Err(SplineError::InsufficientPoints { minimum, actual });
    }
    Ok(())
}

fn normalize(value: f64, period: f64, closed: bool) -> f64 {
    if value.is_nan() {
        return 0.0;
    }
    if !closed {
        return value.clamp(0.0, period);
    }
    if !value.is_finite() {
        return 0.0;
    }
    let wrapped = value.rem_euclid(period);
    if wrapped == period { 0.0 } else { wrapped }
}

fn append_polyline(cubic: Cubic, error_squared: f64, depth: u32, emit: &mut impl FnMut(DVec3)) {
    if depth == 0 || cubic.chord_error_squared() <= error_squared {
        emit(cubic.end);
    } else {
        let (left, right) = cubic.split(0.5);
        append_polyline(left, error_squared, depth - 1, emit);
        append_polyline(right, error_squared, depth - 1, emit);
    }
}

struct Closest {
    query: DVec3,
    segment: usize,
    t: f64,
    position: DVec3,
}

impl Closest {
    fn consider(&mut self, segment: usize, t: f64, position: DVec3) {
        let difference = distance_difference(position, self.position, self.query);
        if difference < 0.0 || (difference == 0.0 && (segment, t) < (self.segment, self.t)) {
            self.segment = segment;
            self.t = t;
            self.position = position;
        }
    }
}

// Factoring the difference of squares preserves small offsets from distant queries.
fn distance_difference(a: DVec3, b: DVec3, query: DVec3) -> f64 {
    (a - b).dot((a - query) + (b - query))
}

// Refine every LUT span whose control hull can still beat the best sample. Pruning against
// the hull preserves candidates around anchors, self-intersections, and small loops.
fn visit_spans(cubic: Cubic, depth: u32, lo: f64, hi: f64, index: usize, best: &mut Closest) {
    let query = best.query;
    let (lower, upper) = cubic.hull_bounds();
    if distance_difference(query.clamp(lower, upper), best.position, query) > 0.0 {
        return;
    }
    if depth >= 4 {
        let variations = cubic.distance_derivative_variations(query);
        if variations == 0 {
            return;
        }
        if variations == 1 || depth == 24 {
            let (local, position) = golden_section(cubic, query);
            best.consider(index, lo + (hi - lo) * local, position);
            return;
        }
    }
    let middle = lo.midpoint(hi);
    let (left, right) = cubic.split(0.5);
    best.consider(index, middle, left.end);
    visit_spans(left, depth + 1, lo, middle, index, best);
    visit_spans(right, depth + 1, middle, hi, index, best);
}

fn golden_section(cubic: Cubic, query: DVec3) -> (f64, DVec3) {
    const RATIO: f64 = 0.618_033_988_749_894_9;
    let (mut lo, mut hi) = (0.0, 1.0);
    let (mut a, mut b) = (1.0 - RATIO, RATIO);
    let (mut point_a, mut point_b) = (cubic.position(a), cubic.position(b));
    for _ in 0..36 {
        if distance_difference(point_a, point_b, query) <= 0.0 {
            (hi, b, point_b) = (b, a, point_a);
            a = hi - (hi - lo) * RATIO;
            point_a = cubic.position(a);
        } else {
            (lo, a, point_a) = (a, b, point_b);
            b = lo + (hi - lo) * RATIO;
            point_b = cubic.position(b);
        }
    }
    if distance_difference(point_a, point_b, query) <= 0.0 {
        (a, point_a)
    } else {
        (b, point_b)
    }
}

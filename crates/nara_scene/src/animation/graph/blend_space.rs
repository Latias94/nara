use nara_core::Vec2;
use spade::{DelaunayTriangulation, Point2, PositionInTriangulation, Triangulation};

const PADDING: (usize, f64) = (0, 0.0);

/// Samples must be nonempty, finite, and strictly increasing. The query must be finite.
pub(super) fn weights_1d(samples: &[f32], value: f32) -> [(usize, f64); 2] {
    debug_assert!(!samples.is_empty() && value.is_finite());
    let upper = samples.partition_point(|&sample| sample < value);
    if upper == 0 || upper == samples.len() || samples[upper] == value {
        return [(upper.min(samples.len() - 1), 1.0), PADDING];
    }

    let lower = upper - 1;
    let [start, end, value] = [samples[lower], samples[upper], value].map(f64::from);
    let span = end - start;
    [
        (lower, (end - value) / span),
        (upper, (value - start) / span),
    ]
}

#[derive(Debug)]
pub(super) struct BlendSpace2d {
    triangulation: DelaunayTriangulation<Point2<f64>>,
}

impl BlendSpace2d {
    pub(super) fn new(points: &[Vec2]) -> Option<Self> {
        if points.is_empty() || points.iter().any(|point| !point.is_finite()) {
            return None;
        }

        // Stable bulk loading keeps authored indices and merges duplicate positions.
        let vertices = points.iter().copied().map(scaled_point).collect();
        let triangulation = DelaunayTriangulation::bulk_load_stable(vertices).ok()?;
        (triangulation.num_vertices() == points.len()).then_some(Self { triangulation })
    }

    /// Returns weights in authored index order, followed by zero-weight padding.
    pub(super) fn weights(&self, value: Vec2) -> [(usize, f64); 3] {
        debug_assert!(value.is_finite());
        let value = scaled_point(value);
        let triangulation = &self.triangulation;
        if triangulation.num_vertices() == 1 {
            return [(0, 1.0), PADDING, PADDING];
        }
        if triangulation.all_vertices_on_line() {
            return self.hull_weights(value);
        }

        use PositionInTriangulation::*;
        match triangulation.locate(value) {
            OnVertex(vertex) => [(vertex.index(), 1.0), PADDING, PADDING],
            OnEdge(edge) => {
                let [from, to] = triangulation.directed_edge(edge).vertices();
                let toward_from = projection(to.position(), from.position(), value);
                let toward_to = projection(from.position(), to.position(), value);
                edge_weights(from.index(), to.index(), toward_from, toward_to)
            }
            OnFace(face) => {
                let vertices = triangulation.face(face).vertices();
                let [a, b, c] = vertices.map(|vertex| vertex.position());
                let areas = [area(b, c, value), area(c, a, value), area(a, b, value)];
                let total = areas.iter().sum::<f64>();
                let mut weights = std::array::from_fn(|i| (vertices[i].index(), areas[i] / total));
                weights.sort_unstable_by_key(|&(index, _)| index);
                weights
            }
            OutsideOfConvexHull(_) => self.hull_weights(value),
            NoTriangulation => {
                unreachable!("a non-collinear triangulation has at least three vertices")
            }
        }
    }

    fn hull_weights(&self, value: Point2<f64>) -> [(usize, f64); 3] {
        // Outward perpendiculars select an edge. The region between the outward
        // perpendiculars of two adjacent edges selects their shared vertex.
        for edge in self.triangulation.convex_hull() {
            let [from, to] = edge.vertices();
            let toward_from = projection(to.position(), from.position(), value);
            let toward_to = projection(from.position(), to.position(), value);
            if toward_from >= 0.0
                && toward_to >= 0.0
                && edge.side_query(value).is_on_left_side_or_on_line()
            {
                return edge_weights(from.index(), to.index(), toward_from, toward_to);
            }
            if toward_from <= 0.0
                && projection(to.position(), edge.next().to().position(), value) <= 0.0
            {
                return [(to.index(), 1.0), PADDING, PADDING];
            }
        }
        unreachable!("an exterior query projects onto the hull")
    }
}

fn scaled_point(point: Vec2) -> Point2<f64> {
    // Scaling by 2^7 keeps every finite f32, including subnormals, within Spade's limits.
    Point2::new(f64::from(point.x) * 128.0, f64::from(point.y) * 128.0)
}

fn edge_weights(from: usize, to: usize, toward_from: f64, toward_to: f64) -> [(usize, f64); 3] {
    if toward_to <= 0.0 {
        return [(from, 1.0), PADDING, PADDING];
    }
    if toward_from <= 0.0 {
        return [(to, 1.0), PADDING, PADDING];
    }

    let total = toward_from + toward_to;
    let mut weights = [(from, toward_from / total), (to, toward_to / total)];
    weights.sort_unstable_by_key(|&(index, _)| index);
    [weights[0], weights[1], PADDING]
}

fn area(a: Point2<f64>, b: Point2<f64>, c: Point2<f64>) -> f64 {
    precise_sum([
        a.x * b.y,
        -a.y * b.x,
        b.x * c.y,
        -b.y * c.x,
        c.x * a.y,
        -c.y * a.x,
    ])
    .abs()
}

fn projection(from: Point2<f64>, to: Point2<f64>, value: Point2<f64>) -> f64 {
    // Expand the dot product of (value - from) and (to - from) so a far perpendicular query
    // cannot round away the offset along the edge.
    precise_sum([
        value.x * to.x,
        -value.x * from.x,
        -from.x * to.x,
        from.x * from.x,
        value.y * to.y,
        -value.y * from.y,
        -from.y * to.y,
        from.y * from.y,
    ])
}

fn precise_sum<const N: usize>(terms: [f64; N]) -> f64 {
    // Each product of two widened f32 coordinates is exact. Preserve the
    // rounding residual of each addition until the cancelling terms have met.
    let mut partials = [0.0_f64; N];
    let mut len = 0;
    for mut term in terms {
        let mut write = 0;
        for read in 0..len {
            let mut partial = partials[read];
            if term.abs() < partial.abs() {
                std::mem::swap(&mut term, &mut partial);
            }
            let sum = term + partial;
            let residual = partial - (sum - term);
            if residual != 0.0 {
                partials[write] = residual;
                write += 1;
            }
            term = sum;
        }
        partials[write] = term;
        len = write + 1;
    }
    partials[..len].iter().sum()
}

#[cfg(test)]
mod tests;

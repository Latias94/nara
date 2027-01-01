#[cfg(feature = "cooked")]
use std::collections::BTreeSet;

use nara_core::Vec2;

use super::definition::MAX_NODES;

#[cfg(any(feature = "cook", feature = "runtime"))]
mod bake;

#[cfg(feature = "runtime")]
const PADDING: (usize, f64) = (0, 0.0);

/// Samples must be nonempty, finite, and strictly increasing. Non-finite queries fall back
/// deterministically to the first sample.
#[cfg(feature = "runtime")]
pub(super) fn weights_1d(samples: &[f32], value: f32) -> [(usize, f64); 2] {
    debug_assert!(!samples.is_empty());
    if !value.is_finite() {
        return [(0, 1.0), PADDING];
    }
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

#[cfg(feature = "cooked")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Topology {
    Single,
    Collinear {
        ordered_indices: Vec<u32>,
    },
    Triangulated {
        triangles: Vec<[u32; 3]>,
        hull_edges: Vec<[u32; 2]>,
    },
}

/// Authored coordinates and a counterclockwise triangulation. All indices are authored slots.
#[cfg(feature = "cooked")]
#[derive(Clone, Debug)]
pub(super) struct BlendSpace2d {
    pub(super) points: Vec<Vec2>,
    pub(super) topology: Topology,
}

#[cfg(feature = "cooked")]
impl BlendSpace2d {
    #[cfg(feature = "runtime")]
    pub(super) fn new(points: Vec<Vec2>) -> Option<Self> {
        Self::bake(points)
    }

    #[cfg(any(feature = "cook", feature = "runtime"))]
    pub(super) fn bake(points: Vec<Vec2>) -> Option<Self> {
        let order = sorted_points(&points)?;
        let topology = match degenerate(&points, &order) {
            Some(topology) => topology,
            #[cfg(feature = "cook")]
            None => bake::triangulate_spade(&points)?,
            #[cfg(not(feature = "cook"))]
            None => bake::triangulate_runtime(&points, &order),
        };
        Some(Self { points, topology })
    }

    pub(super) fn from_tables(points: Vec<Vec2>, topology: Topology) -> Option<Self> {
        let order = sorted_points(&points)?;
        match (&topology, degenerate(&points, &order)) {
            (
                Topology::Triangulated {
                    triangles,
                    hull_edges,
                },
                None,
            ) => {
                if !valid_mesh(&points, &order, triangles, hull_edges) {
                    return None;
                }
            }
            (topology, Some(expected)) if *topology == expected => {}
            _ => return None,
        }
        Some(Self { points, topology })
    }

    #[cfg(all(test, feature = "runtime"))]
    pub(super) fn weights(&self, value: Vec2) -> [(usize, f64); 3] {
        self.weights_with_hint(value, &mut None, &mut None)
    }

    /// Returns positive weights in authored index order and remembers the last face and hull edge.
    #[cfg(feature = "runtime")]
    pub(super) fn weights_with_hint(
        &self,
        value: Vec2,
        face: &mut Option<usize>,
        hull_edge: &mut Option<usize>,
    ) -> [(usize, f64); 3] {
        if !value.is_finite() {
            // There is no geometric distance to a non-finite query. Use the first authored sample.
            return [(0, 1.0), PADDING, PADDING];
        }
        let value = Point::from(value);
        let point = |index: u32| Point::from(self.points[index as usize]);
        match &self.topology {
            Topology::Single => [(0, 1.0), PADDING, PADDING],
            Topology::Collinear { ordered_indices } => {
                let upper = ordered_indices.partition_point(|&index| {
                    let first = ordered_indices[0];
                    let last = *ordered_indices.last().expect("validated line");
                    if index == first {
                        projection(point(first), point(last), value) > 0.0
                    } else {
                        projection(point(index), point(first), value) < 0.0
                    }
                });
                if upper == 0 || upper == ordered_indices.len() {
                    let index = ordered_indices[upper.min(ordered_indices.len() - 1)];
                    return [(index as usize, 1.0), PADDING, PADDING];
                }
                pair_weights(
                    &self.points,
                    ordered_indices[upper - 1],
                    ordered_indices[upper],
                    value,
                )
            }
            Topology::Triangulated {
                triangles,
                hull_edges,
            } => {
                let in_face = |&triangle: &[u32; 3]| {
                    let [a, b, c] = triangle.map(point);
                    let areas = [area(b, c, value), area(c, a, value), area(a, b, value)];
                    if areas.iter().any(|&area| area < 0.0) {
                        return None;
                    }
                    if let Some(edge) = areas.iter().position(|&area| area == 0.0) {
                        return Some(pair_weights(
                            &self.points,
                            triangle[(edge + 1) % 3],
                            triangle[(edge + 2) % 3],
                            value,
                        ));
                    }
                    let total: f64 = areas.iter().sum();
                    let mut weights =
                        std::array::from_fn(|i| (triangle[i] as usize, areas[i] / total));
                    weights.sort_unstable_by_key(|&(index, _)| index);
                    Some(weights)
                };
                // Each exterior Voronoi region is an outward edge strip or a vertex wedge.
                let on_hull = |index: usize| {
                    let &[from, to] = hull_edges.get(index)?;
                    let a = point(from);
                    let b = point(to);
                    let toward_from = projection(b, a, value);
                    let toward_to = projection(a, b, value);
                    if toward_from >= 0.0 && toward_to >= 0.0 && area(a, b, value) <= 0.0 {
                        return Some(edge_weights(
                            from as usize,
                            to as usize,
                            toward_from,
                            toward_to,
                        ));
                    }
                    let next = hull_edges[(index + 1) % hull_edges.len()][1];
                    let c = point(next);
                    if toward_from <= 0.0 && projection(b, c, value) <= 0.0 && area(a, b, c) > 0.0 {
                        return Some([(to as usize, 1.0), PADDING, PADDING]);
                    }
                    None
                };
                if let Some(weights) = face
                    .and_then(|index| triangles.get(index))
                    .and_then(in_face)
                    .or_else(|| hull_edge.and_then(on_hull))
                {
                    return weights;
                }
                for (index, triangle) in triangles.iter().enumerate() {
                    if *face != Some(index)
                        && let Some(weights) = in_face(triangle)
                    {
                        *face = Some(index);
                        return weights;
                    }
                }
                for index in 0..hull_edges.len() {
                    if *hull_edge != Some(index)
                        && let Some(weights) = on_hull(index)
                    {
                        *hull_edge = Some(index);
                        return weights;
                    }
                }
                // A numeric crack can miss every region. Project onto the closest
                // closed segment, breaking ties in canonical hull order.
                let mut best = f64::INFINITY;
                let mut weights = [(0, 1.0), PADDING, PADDING];
                for (index, &[from, to]) in hull_edges.iter().enumerate() {
                    let candidate = pair_weights(&self.points, from, to, value);
                    let projected = candidate.iter().fold((0., 0.), |(x, y), &(i, w)| {
                        let p = Point::from(self.points[i]);
                        (x + w * p.x, y + w * p.y)
                    });
                    let distance =
                        (projected.0 - value.x).powi(2) + (projected.1 - value.y).powi(2);
                    if distance < best {
                        best = distance;
                        weights = candidate;
                        *hull_edge = Some(index);
                    }
                }
                weights
            }
        }
    }
}

pub(super) fn sorted_points(points: &[Vec2]) -> Option<Vec<u32>> {
    if points.is_empty()
        || points.len() > MAX_NODES
        || points.iter().any(|point| !point.is_finite())
    {
        return None;
    }
    let mut order: Vec<_> = (0..points.len() as u32).collect();
    order.sort_unstable_by(|&a, &b| {
        let (a, b) = (points[a as usize], points[b as usize]);
        a.x.partial_cmp(&b.x)
            .unwrap()
            .then_with(|| a.y.partial_cmp(&b.y).unwrap())
    });
    order
        .windows(2)
        .all(|pair| points[pair[0] as usize] != points[pair[1] as usize])
        .then_some(order)
}

#[cfg(feature = "cooked")]
fn degenerate(points: &[Vec2], order: &[u32]) -> Option<Topology> {
    if points.len() == 1 {
        return Some(Topology::Single);
    }
    let point = |index: u32| Point::from(points[index as usize]);
    let a = point(order[0]);
    let b = point(order[order.len() - 1]);
    order[1..order.len() - 1]
        .iter()
        .all(|&index| area(a, b, point(index)) == 0.0)
        .then(|| Topology::Collinear {
            ordered_indices: order.to_vec(),
        })
}

#[cfg(feature = "cooked")]
fn valid_mesh(points: &[Vec2], order: &[u32], triangles: &[[u32; 3]], hull: &[[u32; 2]]) -> bool {
    if triangles.is_empty()
        || hull.len() < 3
        || hull.len() > points.len()
        || triangles.len() != 2 * points.len() - 2 - hull.len()
    {
        return false;
    }
    let mut used = vec![false; points.len()];
    let mut edges = BTreeSet::new();
    for &[a, b, c] in triangles {
        if [a, b, c]
            .iter()
            .any(|&index| index as usize >= points.len())
            || area(
                points[a as usize].into(),
                points[b as usize].into(),
                points[c as usize].into(),
            ) <= 0.0
        {
            return false;
        }
        for [from, to] in [[a, b], [b, c], [c, a]] {
            used[from as usize] = true;
            if !edges.insert([from, to]) {
                return false;
            }
        }
    }
    // Positive faces with paired interior edges and this single convex boundary cover the
    // hull once. Keeping collinear boundary vertices also forbids gaps along sample edges.
    let mut boundary: BTreeSet<_> = edges
        .iter()
        .copied()
        .filter(|&[a, b]| !edges.contains(&[b, a]))
        .collect();
    let [lower, upper] = hull_chains(points, order, |_| {});
    let expected = ccw_boundary(&lower, &upper);
    used.iter().all(|&used| used)
        && expected.len() == hull.len()
        && hull
            .iter()
            .zip(hull.iter().cycle().skip(1))
            .all(|(a, b)| a[1] == b[0])
        && hull.iter().all(|edge| boundary.remove(edge))
        && boundary.is_empty()
        && expected
            .iter()
            .all(|&[a, b]| edges.contains(&[a, b]) && !edges.contains(&[b, a]))
}

// Lexicographic insertion is always on or outside the previous hull. The two chains
// expose exactly the edges swept by each insertion, keeping collinear samples on the rim.
#[cfg(feature = "cooked")]
fn hull_chains(points: &[Vec2], order: &[u32], mut face: impl FnMut([u32; 3])) -> [Vec<u32>; 2] {
    let point = |index: u32| Point::from(points[index as usize]);
    let mut chains = [Vec::new(), Vec::new()];
    for &new in order {
        for (side, chain) in chains.iter_mut().enumerate() {
            while let [.., a, b] = chain.as_slice() {
                let turn = area(point(*a), point(*b), point(new));
                let triangle = match (side, turn) {
                    (0, turn) if turn < 0.0 => [*a, new, *b],
                    (1, turn) if turn > 0.0 => [*a, *b, new],
                    _ => break,
                };
                face(triangle);
                chain.pop();
            }
            chain.push(new);
        }
    }
    chains
}

#[cfg(feature = "cooked")]
fn ccw_boundary(lower: &[u32], upper: &[u32]) -> Vec<[u32; 2]> {
    let mut edges: Vec<_> = lower
        .windows(2)
        .map(|e| [e[0], e[1]])
        .chain(upper.windows(2).rev().map(|e| [e[1], e[0]]))
        .collect();
    canonical_hull(&mut edges);
    edges
}

#[cfg(feature = "cooked")]
fn canonical_hull(edges: &mut [[u32; 2]]) {
    if let Some((start, _)) = edges.iter().enumerate().min_by_key(|(_, edge)| edge[0]) {
        edges.rotate_left(start);
    }
}

#[cfg(feature = "cooked")]
#[derive(Clone, Copy)]
struct Point {
    x: f64,
    y: f64,
}

#[cfg(feature = "cooked")]
impl From<Vec2> for Point {
    fn from(point: Vec2) -> Self {
        Self {
            x: f64::from(point.x),
            y: f64::from(point.y),
        }
    }
}

#[cfg(feature = "runtime")]
fn pair_weights(points: &[Vec2], from: u32, to: u32, value: Point) -> [(usize, f64); 3] {
    let a = points[from as usize].into();
    let b = points[to as usize].into();
    edge_weights(
        from as usize,
        to as usize,
        projection(b, a, value),
        projection(a, b, value),
    )
}

#[cfg(feature = "runtime")]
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

#[cfg(feature = "cooked")]
fn area(a: Point, b: Point, c: Point) -> f64 {
    precise_sum([
        a.x * b.y,
        -a.y * b.x,
        b.x * c.y,
        -b.y * c.x,
        c.x * a.y,
        -c.y * a.x,
    ])
}

#[cfg(feature = "runtime")]
fn projection(from: Point, to: Point, value: Point) -> f64 {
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

#[cfg(feature = "cooked")]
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

#[cfg(all(test, feature = "runtime"))]
#[path = "../../tests/unit/animation/graph/blend_space/tests.rs"]
mod tests;

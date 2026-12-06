use std::collections::BTreeMap;

use nara_core::Vec2;

use super::{Point, Topology, area, precise_sum};

#[cfg(feature = "cook")]
pub(super) fn triangulate_spade(points: &[Vec2]) -> Option<Topology> {
    use spade::{DelaunayTriangulation, Point2, Triangulation};

    let vertices = points
        .iter()
        // Scaling by 2^7 puts every finite f32, including subnormals, in Spade's range.
        .map(|point| Point2::new(f64::from(point.x) * 128.0, f64::from(point.y) * 128.0))
        .collect();
    let triangulation = DelaunayTriangulation::<Point2<f64>>::bulk_load_stable(vertices).ok()?;
    let mut triangles: Vec<_> = triangulation
        .inner_faces()
        .map(|face| face.vertices().map(|vertex| vertex.index() as u32))
        .collect();
    let mut hull_edges: Vec<_> = triangulation
        .convex_hull()
        .map(|edge| [edge.to().index() as u32, edge.from().index() as u32])
        .collect();
    hull_edges.reverse();
    super::canonical_hull(&mut hull_edges);
    legalize(points, &mut triangles);
    Some(Topology::Triangulated {
        triangles,
        hull_edges,
    })
}

#[cfg(all(feature = "runtime", any(test, not(feature = "cook"))))]
pub(super) fn triangulate_runtime(points: &[Vec2], order: &[u32]) -> Topology {
    let mut triangles = Vec::new();
    let [lower, upper] = super::hull_chains(points, order, |triangle| triangles.push(triangle));
    let hull_edges = super::ccw_boundary(&lower, &upper);
    legalize(points, &mut triangles);
    Topology::Triangulated {
        triangles,
        hull_edges,
    }
}

fn directed_edges([a, b, c]: [u32; 3]) -> [([u32; 2], u32); 3] {
    [([a, b], c), ([b, c], a), ([c, a], b)]
}

fn legalize(points: &[Vec2], triangles: &mut [[u32; 3]]) {
    let mut edges = BTreeMap::new();
    let mut pending = Vec::new();
    for (index, &triangle) in triangles.iter().enumerate() {
        for (edge, opposite) in directed_edges(triangle) {
            edges.insert(edge, (index, opposite));
            if edges.contains_key(&[edge[1], edge[0]]) {
                pending.push(edge);
            }
        }
    }
    while let Some([a, b]) = pending.pop() {
        let (Some(&(left, c)), Some(&(right, d))) = (edges.get(&[a, b]), edges.get(&[b, a])) else {
            continue;
        };
        let [pa, pb, pc, pd] = [a, b, c, d].map(|index| Point::from(points[index as usize]));
        if area(pc, pd, pb) <= 0.0 || area(pd, pc, pa) <= 0.0 {
            continue;
        }
        let side = incircle(pa, pb, pc, pd);
        // Cocircular diagonals have the same Delaunay score. A stable authored index
        // tie-break makes both builders choose the same topology.
        if side < 0.0 || (side == 0.0 && (a.min(b), a.max(b)) < (c.min(d), c.max(d))) {
            continue;
        }
        edges.remove(&[a, b]);
        edges.remove(&[b, a]);
        for (index, triangle) in [(left, [c, d, b]), (right, [d, c, a])] {
            triangles[index] = triangle;
            for (edge, opposite) in directed_edges(triangle) {
                edges.insert(edge, (index, opposite));
                if edge != [c, d] && edge != [d, c] {
                    pending.push(edge);
                }
            }
        }
    }
    for triangle in triangles.iter_mut() {
        let start = if triangle[0] < triangle[1] && triangle[0] < triangle[2] {
            0
        } else if triangle[1] < triangle[2] {
            1
        } else {
            2
        };
        triangle.rotate_left(start);
    }
    triangles.sort_unstable();
}

fn incircle(a: Point, b: Point, c: Point, d: Point) -> f64 {
    // Expand the determinant along x²+y². Products of two f32 coordinates fit exactly
    // in f64. For products of those terms, FMA recovers the exact rounding residual.
    let terms = |p: Point, q: Point, r: Point, s: Point, sign: f64| {
        let lift = [sign * p.x * p.x, sign * p.y * p.y];
        let cross = [
            q.x * r.y,
            -q.y * r.x,
            r.x * s.y,
            -r.y * s.x,
            s.x * q.y,
            -s.y * q.x,
        ];
        lift.into_iter().flat_map(move |weight| {
            cross.into_iter().flat_map(move |term| {
                let product = weight * term;
                [product, weight.mul_add(term, -product)]
            })
        })
    };
    let mut determinant = [0.0; 96];
    for (slot, term) in determinant.iter_mut().zip(
        terms(a, b, c, d, 1.0)
            .chain(terms(b, a, c, d, -1.0))
            .chain(terms(c, a, b, d, 1.0))
            .chain(terms(d, a, b, c, -1.0)),
    ) {
        *slot = term;
    }
    precise_sum(determinant)
}

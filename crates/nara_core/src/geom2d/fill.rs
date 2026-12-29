use super::polygon::{intersects, turn, validate};
use super::*;

struct Ring {
    ids: Vec<u32>,
    depth: usize,
    parent: Option<usize>,
    area: f64,
}

fn edges(ids: &[u32]) -> impl Iterator<Item = (u32, u32)> + '_ {
    ids.iter().copied().zip(ids.iter().copied().cycle().skip(1))
}

// Half-open Y intervals count a vertex once. Ring contact is rejected first.
fn contains(points: &[Vec2], ids: &[u32], q: Vec2) -> bool {
    let mut inside = false;
    for (a, b) in edges(ids) {
        let (a, b) = (points[a as usize], points[b as usize]);
        if (a.y > q.y) != (b.y > q.y) && (turn(a, b, q) > 0.) == (b.y > a.y) {
            inside = !inside;
        }
    }
    inside
}

fn classify(points: &[Vec2], rings: &mut [Ring], work: &mut Work) -> Result<()> {
    let mut ancestry = Vec::with_capacity(rings.len());
    for i in 0..rings.len() {
        for j in 0..i {
            let (a, b) = (&rings[i].ids, &rings[j].ids);
            for (p, q) in edges(a) {
                work.charge(b.len())?;
                for (r, s) in edges(b) {
                    let [p, q, r, s] = [p, q, r, s].map(|id| points[id as usize]);
                    if intersects(p, q, r, s) {
                        return Err(SelfIntersecting);
                    }
                }
            }
        }
        let q = points[rings[i].ids[0] as usize];
        let mut containers = Vec::new();
        for (j, candidate) in rings.iter().enumerate() {
            if i == j {
                continue;
            }
            work.charge(candidate.ids.len())?;
            if contains(points, &candidate.ids, q) {
                containers.push(j);
            }
        }
        let ring = &mut rings[i];
        ring.depth = containers.len();
        ancestry.push(containers);
        let outer = ring.depth.is_multiple_of(2);
        if outer != (ring.area > 0.) {
            ring.ids[1..].reverse();
        }
        if !outer {
            let p = |i: usize| points[ring.ids[i] as usize];
            let right = (0..ring.ids.len())
                .max_by(|&i, &j| p(i).x.total_cmp(&p(j).x).then(p(j).y.total_cmp(&p(i).y)))
                .ok_or(Degenerate)?;
            ring.ids.rotate_left(right);
        }
    }
    // Strict containment orders all ancestors. Using depth avoids comparing
    // rounded areas for nested contours at widely different coordinate scales.
    for (i, containers) in ancestry.into_iter().enumerate() {
        rings[i].parent = containers.into_iter().max_by_key(|&j| rings[j].depth);
    }
    Ok(())
}

// Test the local filled sector, including the correct occurrence of a bridge
// endpoint when multiple holes connect to the same original vertex.
fn in_cone(points: &[Vec2], ring: &[u32], i: usize, q: Vec2) -> bool {
    let n = ring.len();
    let [a, b, c] = [(i + n - 1) % n, i, (i + 1) % n].map(|j| points[ring[j] as usize]);
    let left = turn(a, b, q) > 0.;
    let right = turn(b, c, q) > 0.;
    if turn(a, b, c) >= 0. {
        left && right
    } else {
        left || right
    }
}

fn bridge(points: &[Vec2], outer: &mut Vec<u32>, hole: &[u32], work: &mut Work) -> Result<()> {
    let h = hole[0];
    let p = points[h as usize];
    let mut best = None;
    let mut distance = f64::INFINITY;
    work.charge(outer.len())?;
    for (i, &v) in outer.iter().enumerate() {
        let q = points[v as usize];
        let d = p.as_dvec2().distance_squared(q.as_dvec2());
        // All remaining holes are strictly left of the open bridge segment.
        if q.x <= p.x || d >= distance || !in_cone(points, outer, i, p) {
            continue;
        }
        let mut visible = true;
        for (a, b) in edges(outer) {
            work.charge(1)?;
            if a != v && b != v && intersects(p, q, points[a as usize], points[b as usize]) {
                visible = false;
                break;
            }
        }
        if visible {
            best = Some(i);
            distance = d;
        }
    }
    let i = best.ok_or(InvalidPath)?;
    let v = outer[i];
    work.charge(outer.len() + hole.len())?;
    outer.splice(i + 1..i + 1, hole.iter().copied().chain([h, v]));
    Ok(())
}

// Clip a weakly simple CCW ring. Both occurrences of each bridge endpoint
// share an index. All other points on a potential diagonal block that ear.
fn clip(points: &[Vec2], ring: &[u32], work: &mut Work, indices: &mut Vec<u32>) -> Result<()> {
    let n = ring.len();
    if n - 2 > (MAX_GEOM2D_INDICES - indices.len()) / 3 {
        return Err(Capacity);
    }
    // Strictly convex rings are a common case for sampled splines. A bridge
    // always introduces a reflex angle, so this fast path cannot span a hole.
    if (0..n).all(|i| {
        let [a, b, c] = [i, (i + 1) % n, (i + 2) % n].map(|j| points[ring[j] as usize]);
        turn(a, b, c) > 0.
    }) {
        for edge in ring[1..].windows(2) {
            indices.extend([ring[0], edge[0], edge[1]]);
        }
        return Ok(());
    }
    // Even with no misses each successful ear scans all remaining non-ear
    // vertices. Reject impossible budgets before entering the quadratic loop.
    let minimum = (n - 3) as u64 * (n - 2) as u64 / 2;
    if minimum > work.0 as u64 {
        return Err(Capacity);
    }
    let mut next: Vec<_> = (0..n).map(|i| (i + 1) % n).collect();
    let mut prev: Vec<_> = (0..n).map(|i| (i + n - 1) % n).collect();
    let mut i = 1;
    let mut remaining = n;
    let mut misses = 0;
    while remaining >= 3 {
        work.charge(1)?;
        let (l, r) = (prev[i], next[i]);
        let ids = [ring[l], ring[i], ring[r]];
        let [a, b, c] = ids.map(|id| points[id as usize]);
        let mut ear = turn(a, b, c) > 0.;
        let mut j = next[r];
        while ear && j != l {
            work.charge(1)?;
            let p = points[ring[j] as usize];
            if !ids.contains(&ring[j])
                && turn(a, b, p) >= 0.
                && turn(b, c, p) >= 0.
                && turn(c, a, p) >= 0.
            {
                ear = false;
            }
            j = next[j];
        }
        if ear {
            indices.extend(ids);
            next[l] = r;
            prev[r] = l;
            remaining -= 1;
            misses = 0;
        } else {
            misses += 1;
            if misses == remaining {
                return Err(Degenerate);
            }
        }
        i = r;
    }
    Ok(())
}

/// Counterclockwise triangles indexing the original points, in either winding.
pub fn triangulate_polygon(points: &[Vec2]) -> Result<Vec<[u32; 3]>> {
    let mut work = Work::new();
    validate(points, true, &mut work)?;
    let mut ring: Vec<_> = (0..points.len() as u32).collect();
    if signed_area(points) < 0. {
        ring[1..].reverse();
    }
    let mut indices = Vec::new();
    clip(points, &ring, &mut work, &mut indices)?;
    Ok(indices.as_chunks::<3>().0.to_vec())
}

/// Even-odd fill. Input winding and subpath order do not determine hole status.
pub fn triangulate_fill(path: &Path2d, style: &FillStyle2d) -> Result<GeomMesh2d> {
    nonnegative(style.feather_width)?;
    let mut points = Vec::new();
    let mut rings = Vec::new();
    let mut work = Work::new();
    for mut contour in flatten_path(path, style.tolerance)? {
        if contour.first() != contour.last() {
            return Err(InvalidPath);
        }
        contour.pop();
        validate(&contour, true, &mut work)?;
        let start = points.len() as u32;
        rings.push(Ring {
            ids: (start..start + contour.len() as u32).collect(),
            depth: 0,
            parent: None,
            area: signed_area(&contour),
        });
        points.extend(contour);
    }
    if rings.is_empty() {
        return Err(InvalidPath);
    }
    classify(&points, &mut rings, &mut work)?;
    let mut mesh = GeomMesh2d::empty();
    for (i, outer) in rings.iter().enumerate() {
        if !outer.depth.is_multiple_of(2) {
            continue;
        }
        let mut holes: Vec<_> = rings.iter().filter(|r| r.parent == Some(i)).collect();
        let x = |h: &Ring| points[h.ids[0] as usize].x;
        holes.sort_by(|a, b| x(b).total_cmp(&x(a)));
        let mut merged = outer.ids.clone();
        for hole in holes {
            bridge(&points, &mut merged, &hole.ids, &mut work)?;
        }
        clip(&points, &merged, &mut work, &mut mesh.indices)?;
    }
    let lo = points
        .iter()
        .copied()
        .fold(Vec2::INFINITY, Vec2::min)
        .as_dvec2();
    let hi = points
        .iter()
        .copied()
        .fold(Vec2::NEG_INFINITY, Vec2::max)
        .as_dvec2();
    let extent = (hi - lo).max(glam::DVec2::splat(f64::MIN_POSITIVE));
    for p in points {
        mesh.vertex(p, ((p.as_dvec2() - lo) / extent).as_vec2(), 1.)?;
    }
    for ring in rings {
        mesh.fringe(&ring.ids, style.feather_width)?;
    }
    Ok(mesh)
}

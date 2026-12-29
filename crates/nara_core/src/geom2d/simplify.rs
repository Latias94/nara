use super::*;
use super::{curves::distance_squared, polygon::validate};
use std::{cmp::Reverse, collections::BinaryHeap};

// Positive squared distances sort by bits. Prefer earlier spans on ties.
type Span = (u64, Reverse<(usize, usize, usize)>);
fn enqueue(
    points: &[Vec2],
    start: usize,
    end: usize,
    heap: &mut BinaryHeap<Span>,
    work: &mut Work,
) -> Result<()> {
    if end <= start + 1 {
        return Ok(());
    }
    work.charge(end - start - 1)?;
    let a = points[start].as_dvec2();
    let b = points[end % points.len()].as_dvec2();
    let mut error = 0.;
    let mut split = start + 1;
    for (i, p) in points.iter().enumerate().take(end).skip(start + 1) {
        let d = distance_squared(p.as_dvec2(), a, b);
        if d > error {
            error = d;
            split = i;
        }
    }
    heap.push((error.to_bits(), Reverse((start, split, end))));
    Ok(())
}

fn reduce(
    points: &[Vec2],
    closed: bool,
    tolerance: Option<f32>,
    limit: usize,
) -> Result<Vec<Vec2>> {
    let mut work = Work::new();
    validate(points, closed, &mut work)?;
    let minimum = 2 + usize::from(closed);
    if limit < minimum {
        return Err(Capacity);
    }
    if tolerance.is_none() && points.len() <= limit {
        return Ok(points.to_vec());
    }
    let threshold = f64::from(tolerance.unwrap_or(0.)).powi(2);
    let n = points.len();
    let mut splits = vec![0];
    if !closed {
        splits.push(n - 1);
    }
    let mut heap = BinaryHeap::new();
    enqueue(
        points,
        0,
        if closed { n } else { n - 1 },
        &mut heap,
        &mut work,
    )?;
    while let Some((bits, Reverse((start, split, end)))) = heap.pop() {
        if splits.len() >= minimum && f64::from_bits(bits) <= threshold {
            break;
        }
        if splits.len() == limit {
            if tolerance.is_some() {
                return Err(Capacity);
            }
            break;
        }
        splits.push(split);
        enqueue(points, start, split, &mut heap, &mut work)?;
        enqueue(points, split, end, &mut heap, &mut work)?;
    }
    // RDP shortcuts may cross other arms of a narrow contour. Keep the
    // unsimplified input for tolerance mode. In budget mode retry smaller
    // prefixes of the same refinement tree down to the seed triangle/chord.
    loop {
        let mut ids = splits.clone();
        ids.sort_unstable();
        let candidate: Vec<_> = ids.into_iter().map(|i| points[i]).collect();
        match validate(&candidate, closed, &mut work) {
            Ok(())
                if !closed || signed_area(&candidate).signum() == signed_area(points).signum() =>
            {
                return Ok(candidate);
            }
            Err(Capacity) => return Err(Capacity),
            _ if tolerance.is_some() => {
                return if n <= limit {
                    Ok(points.to_vec())
                } else {
                    Err(Capacity)
                };
            }
            _ if splits.len() == minimum => {
                // At an extreme vertex a simple polygon has a strict convex turn.
                let i = (0..n)
                    .min_by(|&i, &j| {
                        points[i]
                            .x
                            .total_cmp(&points[j].x)
                            .then(points[i].y.total_cmp(&points[j].y))
                    })
                    .ok_or(Degenerate)?;
                let triangle = vec![points[(i + n - 1) % n], points[i], points[(i + 1) % n]];
                validate(&triangle, true, &mut work)?;
                return Ok(triangle);
            }
            _ => splits.truncate((splits.len() * 3 / 4).max(minimum)),
        }
    }
}

/// Simplify an implicit ring or open chain within a chord tolerance. Preserve
/// open endpoints, ring winding, and simplicity. Never repeat a closing point.
pub fn simplify_contour(points: &[Vec2], closed: bool, tolerance: f32) -> Result<Vec<Vec2>> {
    positive(tolerance)?;
    reduce(points, closed, Some(tolerance), MAX_GEOM2D_VERTICES)
}

/// RDP on flattened path data. A repeated seam denotes a closed contour and
/// counts toward the requested limit. A tolerance that cannot fit fails closed.
pub fn simplify_rdp(points: &[Vec2], tolerance: f32, max_vertices: usize) -> Result<Vec<Vec2>> {
    positive(tolerance)?;
    check_points(points)?;
    let closed = points.len() > 1 && points.first() == points.last();
    let mut out = reduce(
        &points[..points.len() - usize::from(closed)],
        closed,
        Some(tolerance),
        max_vertices.saturating_sub(usize::from(closed)),
    )?;
    if closed {
        out.push(out[0]);
    }
    Ok(out)
}

/// Prioritize the largest RDP error until the budget is reached. Closed results
/// use an implicit seam even when the input repeats its first sample.
pub fn simplify_to_max_vertices(
    points: &[Vec2],
    closed: bool,
    max_vertices: usize,
) -> Result<Vec<Vec2>> {
    let repeated = closed && points.len() > 1 && points.first() == points.last();
    reduce(
        &points[..points.len() - usize::from(repeated)],
        closed,
        None,
        max_vertices,
    )
}

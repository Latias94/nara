use crate::viewport::{PanelPoint, PanelSize};
use nara_core::EntityUuid;

pub(crate) fn pick_box<'a, T: 'a>(
    size: PanelSize,
    min: PanelPoint,
    max: PanelPoint,
    candidates: impl IntoIterator<Item = &'a T>,
    intersects: impl Fn(&T, [[f64; 2]; 2]) -> bool,
    entity: impl Fn(&T) -> EntityUuid,
) -> Vec<EntityUuid> {
    if !min.0.is_finite() || !max.0.is_finite() {
        return Vec::new();
    }
    let [x0, y0] = min.0.as_dvec2().to_array();
    let [x1, y1] = max.0.as_dvec2().to_array();
    let [width, height] = size.as_vec2().as_dvec2().to_array();
    let lower = [x0.min(x1).max(0.0), y0.min(y1).max(0.0)];
    let upper = [x0.max(x1).min(width), y0.max(y1).min(height)];
    if lower[0] > upper[0] || lower[1] > upper[1] {
        return Vec::new();
    }
    let mut hits: Vec<_> = candidates
        .into_iter()
        .filter(|candidate| intersects(candidate, [lower, upper]))
        .map(entity)
        .collect();
    hits.sort_unstable();
    hits.dedup();
    hits
}

pub(crate) fn polygon_intersects_rect(points: &mut [[f64; 2]], [min, max]: [[f64; 2]; 2]) -> bool {
    if points.is_empty() {
        return false;
    }
    let in_axis = |point: [f64; 2], axis| min[axis] <= point[axis] && point[axis] <= max[axis];
    if points
        .iter()
        .any(|&point| in_axis(point, 0) && in_axis(point, 1))
    {
        return true;
    }
    // The marquee's axes give a cheap separating-axis check before building the hull.
    if (0..2).any(|axis| {
        points.iter().all(|p| p[axis] < min[axis]) || points.iter().all(|p| p[axis] > max[axis])
    }) {
        return false;
    }
    points.sort_unstable_by(|a, b| a[0].total_cmp(&b[0]).then_with(|| a[1].total_cmp(&b[1])));
    let mut hull = [[0.0; 2]; 64];
    let mut end = 0;
    for reverse in [false, true] {
        let start = end;
        let mut previous = None;
        for index in 0..points.len() {
            let index = if reverse {
                points.len() - 1 - index
            } else {
                index
            };
            let next = points[index];
            if previous == Some(next) {
                continue;
            }
            previous = Some(next);
            while end >= start + 2 && turn(hull[end - 2], hull[end - 1], next) <= 0.0 {
                end -= 1;
            }
            hull[end] = next;
            end += 1;
        }
        end -= 1;
    }
    if end < 2 {
        return false;
    }
    let rect = [min, [max[0], min[1]], max, [min[0], max[1]]];
    // The hull's edge normals are the remaining separating axes. A segment hull has
    // opposing edges and uses both sides of its line.
    (0..end).all(|index| {
        let from = hull[index];
        let to = hull[(index + 1) % end];
        rect.into_iter().any(|point| turn(from, to, point) >= 0.0)
    })
}

fn turn([ax, ay]: [f64; 2], [bx, by]: [f64; 2], [cx, cy]: [f64; 2]) -> f64 {
    (bx - ax) * (cy - ay) - (by - ay) * (cx - ax)
}

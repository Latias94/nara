use glam::DVec2;
use nara_core::Vec2;

fn turn(origin: DVec2, side: DVec2, next: DVec2) -> f64 {
    (side - origin).perp_dot(next - origin)
}

fn on_edge(point: DVec2, [a, b]: [DVec2; 2]) -> bool {
    let edge = b - a;
    let t = (point - a).dot(edge) / edge.length_squared();
    (0.0..=1.0).contains(&t)
        && turn(a, b, point).abs() <= 8.0 * f64::EPSILON * edge.length_squared()
}

// Entries follow the neighbor's CCW edge, so they run left to right as seen entering it.
// Restart the funnel at the committed corner whenever the opposite side crosses it.
pub(super) fn append(points: &mut Vec<Vec2>, portals: &[[DVec2; 2]], start: DVec2, goal: DVec2) {
    let first = portals
        .iter()
        .take_while(|&&edge| on_edge(start, edge))
        .count();
    let portals = &portals[first..];
    let last = portals
        .iter()
        .rev()
        .take_while(|&&edge| on_edge(goal, edge))
        .count();
    let portals = &portals[..portals.len() - last];

    let section_start = points.len() - 1;
    let mut apex = start;
    let (mut left, mut right) = (start, start);
    let (mut left_index, mut right_index) = (0, 0);
    let mut index = 0;
    while index <= portals.len() {
        let [next_left, next_right] = portals.get(index).copied().unwrap_or([goal; 2]);
        if turn(apex, right, next_right) >= 0.0 {
            if apex == right || turn(apex, left, next_right) < 0.0 {
                right = next_right;
                right_index = index;
            } else {
                push(points, section_start, left);
                apex = left;
                right = apex;
                right_index = left_index;
                index = left_index + 1;
                continue;
            }
        }
        if turn(apex, left, next_left) <= 0.0 {
            if apex == left || turn(apex, right, next_left) > 0.0 {
                left = next_left;
                left_index = index;
            } else {
                push(points, section_start, right);
                apex = right;
                left = apex;
                left_index = right_index;
                index = right_index + 1;
                continue;
            }
        }
        index += 1;
    }
    push(points, section_start, goal);
}

fn push(points: &mut Vec<Vec2>, section_start: usize, point: DVec2) {
    let point = point.as_vec2();
    while points.len() >= section_start + 2 {
        let before = points[points.len() - 2].as_dvec2();
        let tip = points[points.len() - 1].as_dvec2();
        let next = point.as_dvec2();
        if turn(before, tip, next) != 0.0 || (tip - before).dot(next - tip) < 0.0 {
            break;
        }
        points.pop();
    }
    if points.last() != Some(&point) {
        points.push(point);
    }
}

use std::collections::VecDeque;

use glam::{DVec2, DVec3, Vec3Swizzles};
use nara_core::Vec3;

#[derive(Clone, Copy)]
struct Corner {
    position: DVec3,
    portal: usize,
}

#[derive(Clone, Copy)]
pub(crate) struct PortalEdge {
    pub(crate) outgoing: [DVec3; 2],
    pub(crate) incoming: [DVec3; 2],
}

impl PortalEdge {
    pub(crate) fn shared(points: [DVec3; 2]) -> Self {
        Self {
            outgoing: points,
            incoming: points,
        }
    }
}

fn turn(origin: Corner, side: Corner, candidate: DVec3) -> f64 {
    (side.position - origin.position)
        .xz()
        .perp_dot((candidate - origin.position).xz())
}

pub(crate) fn pull(corridor: &[PortalEdge], start: DVec3, goal: DVec3) -> Vec<Vec3> {
    let mut points = vec![start.as_vec3()];
    let mut first = 0;
    let mut from = start;
    for (index, portal) in corridor.iter().enumerate() {
        if portal
            .outgoing
            .into_iter()
            .zip(portal.incoming)
            .all(|(from, to)| {
                let scale = from.abs().max(to.abs()).max_element().max(1.0);
                from.distance(to) <= REL_EPS * scale
            })
        {
            continue;
        }
        let outgoing = portal.outgoing[0].midpoint(portal.outgoing[1]);
        let incoming = portal.incoming[0].midpoint(portal.incoming[1]);
        points.extend(
            pull_chunk(&corridor[first..index], from, outgoing)
                .into_iter()
                .skip(1),
        );
        points.push(incoming.as_vec3());
        first = index + 1;
        from = incoming;
    }
    points.extend(
        pull_chunk(&corridor[first..], from, goal)
            .into_iter()
            .skip(1),
    );
    points.dedup();
    points
}

fn pull_chunk(corridor: &[PortalEdge], start: DVec3, goal: DVec3) -> Vec<Vec3> {
    // Projection onto a crease can select either incident triangle. A portal already
    // occupied by an endpoint places no constraint on the next tangent. Test in XYZ
    // so a coincident edge on another floor still participates in the funnel.
    let on_edge = |point: DVec3, [a, b]: [DVec3; 2]| {
        let edge = b - a;
        let t = (point - a).dot(edge) / edge.length_squared();
        let eps = REL_EPS * a.abs().max(b.abs()).max(point.abs()).max_element().max(1.0);
        point.distance(a.lerp(b, t.clamp(0.0, 1.0))) <= eps
    };
    let first = corridor
        .iter()
        .take_while(|edge| on_edge(start, edge.outgoing))
        .count();
    let corridor = &corridor[first..];
    let last = corridor
        .iter()
        .rev()
        .take_while(|edge| on_edge(goal, edge.outgoing))
        .count();
    let corridor = &corridor[..corridor.len() - last];
    let mut portals = Vec::with_capacity(corridor.len() + 2);
    portals.push(PortalEdge::shared([start; 2]));
    portals.extend_from_slice(corridor);
    portals.push(PortalEdge::shared([goal; 2]));

    let mut apex = Corner {
        position: start,
        portal: 0,
    };
    let mut corners = vec![apex];
    let (mut left, mut right) = (VecDeque::new(), VecDeque::new());
    for (index, edge) in corridor.iter().enumerate() {
        for (side, &position) in edge.outgoing.iter().enumerate() {
            // Successive portals of a triangle share one vertex. Only the new vertex
            // extends a hull. Keep the first portal index of each continuous corner.
            if index != 0 && corridor[index - 1].outgoing[side] == position {
                continue;
            }
            let next = Corner {
                position,
                portal: index + 1,
            };
            if side == 0 {
                extend_hull(&mut left, &mut right, &mut apex, &mut corners, next, 1.0);
            } else {
                extend_hull(&mut right, &mut left, &mut apex, &mut corners, next, -1.0);
            }
        }
    }
    let end = Corner {
        position: goal,
        portal: portals.len() - 1,
    };
    extend_hull(&mut left, &mut right, &mut apex, &mut corners, end, 1.0);
    corners.extend(left);
    let mut points = vec![start.as_vec3()];
    let mut samples = Vec::new();
    for segment in corners.windows(2) {
        append_segment(&mut points, &mut samples, &portals, segment[0], segment[1]);
    }
    points.push(goal.as_vec3());
    points.dedup();
    let mut count = 0;
    for index in 0..points.len() {
        let next = points[index];
        while count >= 2 {
            let before = points[count - 2].as_dvec3();
            let current = points[count - 1].as_dvec3();
            let after = next.as_dvec3();
            let span = after - before;
            let scale = before
                .abs()
                .max(current.abs())
                .max(after.abs())
                .max_element();
            let on_segment = (current - before).cross(span).length()
                <= REL_EPS * scale.max(1.0) * span.length()
                && (current - before).dot(current - after) <= 0.0;
            if !on_segment {
                break;
            }
            count -= 1;
        }
        points[count] = next;
        count += 1;
    }
    points.truncate(count);
    points
}

/// The two deques are the shortest paths from their shared apex to the portal endpoints.
/// A vertex leaves a hull once, either as a redundant bend at the back or as a committed
/// corner at the front. No triangle is revisited when the apex advances.
fn extend_hull(
    chain: &mut VecDeque<Corner>,
    opposite: &mut VecDeque<Corner>,
    apex: &mut Corner,
    corners: &mut Vec<Corner>,
    next: Corner,
    winding: f64,
) {
    while let Some(&tip) = chain.back() {
        let before = chain.iter().rev().nth(1).copied().unwrap_or(*apex);
        if winding * turn(before, tip, next.position) > 0.0 {
            break;
        }
        chain.pop_back();
    }
    if chain.is_empty() {
        while let Some(&tip) = opposite.front() {
            if winding * turn(*apex, tip, next.position) >= 0.0 {
                break;
            }
            corners.push(tip);
            *apex = tip;
            opposite.pop_front();
        }
    }
    if next.position != apex.position {
        chain.push_back(next);
    }
}

fn append_midpoints(points: &mut Vec<Vec3>, portals: &[PortalEdge], end: DVec3) {
    for portal in portals {
        points.push(portal.outgoing[0].midpoint(portal.outgoing[1]).as_vec3());
    }
    points.push(end.as_vec3());
}

/// Lift the pulled segment onto its own triangles. A crossing is determined by its position
/// along that specific shared XYZ edge, including when a different floor covers the same XZ.
fn append_segment(
    points: &mut Vec<Vec3>,
    samples: &mut Vec<DVec3>,
    portals: &[PortalEdge],
    from: Corner,
    to: Corner,
) {
    let crossed = &portals[(from.portal + 1).min(to.portal)..to.portal];
    let origin = from.position.xz();
    let direction = to.position.xz() - origin;
    samples.clear();
    samples.push(from.position);
    let mut progress = 0.0;
    for &portal in crossed {
        let [left, right] = portal.outgoing;
        let Some((along, edge_t)) = crossing(origin, direction, left.xz(), right.xz(), progress)
        else {
            // A folded projection or a rounded boundary endpoint has no ordered XZ chord.
            append_midpoints(points, crossed, to.position);
            return;
        };
        samples.push(left.lerp(right, edge_t));
        progress = along;
    }
    samples.push(to.position);
    samples.dedup_by(|a, b| {
        let scale = a.abs().max(b.abs()).max_element().max(1.0);
        a.distance(*b) <= REL_EPS * scale
    });
    let mut anchor = from.position;
    for pair in samples[1..].windows(2) {
        let (incoming, outgoing) = (pair[0] - anchor, pair[1] - pair[0]);
        let scale = anchor
            .abs()
            .max(pair[0].abs())
            .max(pair[1].abs())
            .max_element();
        let pos_eps = REL_EPS * scale.max(1.0);
        if incoming.length() > pos_eps
            && outgoing.length() > pos_eps
            && (incoming.cross(outgoing).length() > pos_eps * (pair[1] - anchor).length()
                || incoming.dot(outgoing) < 0.0)
        {
            points.push(pair[0].as_vec3());
            anchor = pair[0];
        }
    }
    points.push(to.position.as_vec3());
}

const REL_EPS: f64 = 64.0 * f64::EPSILON;

/// Parameters on the ray segment and the portal. For travel along an edge, use the first
/// crossing that preserves corridor order. The tolerance is dimensionless in both parameters.
pub(crate) fn crossing(
    origin: DVec2,
    direction: DVec2,
    left: DVec2,
    right: DVec2,
    previous: f64,
) -> Option<(f64, f64)> {
    let edge = right - left;
    let offset = left - origin;
    let max_abs_coord = origin
        .abs()
        .max((origin + direction).abs())
        .max(left.abs())
        .max(right.abs())
        .max_element();
    let pos_eps = REL_EPS * max_abs_coord.max(1.0);
    let edge_len = edge.length();
    let length = direction.length();
    let along_eps = pos_eps / length.max(pos_eps);
    let edge_eps = pos_eps / edge_len;
    let determinant = direction.perp_dot(edge);
    let (along, edge_t) = if determinant.abs() > REL_EPS * length * edge_len {
        (
            offset.perp_dot(edge) / determinant,
            offset.perp_dot(direction) / determinant,
        )
    } else {
        if offset.perp_dot(edge).abs() > pos_eps * edge_len {
            return None;
        }
        let length = direction.length_squared();
        let along = if length == 0.0 {
            previous
        } else {
            let a = offset.dot(direction) / length;
            let b = (right - origin).dot(direction) / length;
            let along = previous.max(a.min(b));
            if along > a.max(b) + along_eps {
                return None;
            }
            along
        };
        (
            along,
            (direction * along - offset).dot(edge) / edge.length_squared(),
        )
    };
    (along >= previous - along_eps
        && along <= 1.0 + along_eps
        && (-edge_eps..=1.0 + edge_eps).contains(&edge_t))
    .then_some((along.clamp(previous, 1.0), edge_t.clamp(0.0, 1.0)))
}

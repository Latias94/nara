use std::{cmp::Reverse, ops::ControlFlow};

use glam::DVec2;
use nara_ecs::Entity;
use nara_scene::EntityOrderKey;
use rstar::{AABB, RTree, RTreeObject};

#[cfg(feature = "3d")]
use crate::tiled::shape::WorldShape;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Intent {
    pub(crate) desired: DVec2,
    pub(crate) priority: u8,
    pub(crate) neighbor_distance: f64,
    pub(crate) time_horizon: f64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Body {
    pub(crate) entity: Entity,
    pub(crate) order: EntityOrderKey,
    pub(crate) position: DVec2,
    pub(crate) velocity: DVec2,
    pub(crate) radius: f64,
    pub(crate) height_span: Option<[f64; 2]>,
    /// Passive bodies, including obstacles, leave the full correction to the active agent.
    pub(crate) intent: Option<Intent>,
}

impl RTreeObject for Body {
    type Envelope = AABB<[f64; 2]>;

    fn envelope(&self) -> Self::Envelope {
        search_envelope(self.position, self.radius)
    }
}

fn search_envelope(center: DVec2, radius: f64) -> AABB<[f64; 2]> {
    let extent = DVec2::splat(radius);
    AABB::from_corners((center - extent).to_array(), (center + extent).to_array())
}

#[cfg(feature = "3d")]
#[derive(Clone, Copy)]
pub(super) struct ShapeBody {
    pub(super) entity: Entity,
    pub(super) order: EntityOrderKey,
    pub(super) shape: WorldShape,
    pub(super) velocity: DVec2,
    pub(super) bounds: AABB<[f64; 2]>,
    pub(super) height: [f64; 2],
}

#[cfg(feature = "3d")]
impl RTreeObject for ShapeBody {
    type Envelope = AABB<[f64; 2]>;

    fn envelope(&self) -> Self::Envelope {
        self.bounds
    }
}

#[derive(Default)]
pub(crate) struct OrcaScratch {
    neighbors: Vec<(usize, Body)>,
    #[cfg(feature = "3d")]
    nearby: Vec<ShapeBody>,
    lines: Vec<Line>,
    projected: Vec<Line>,
}

impl OrcaScratch {
    /// Builds and solves the permitted velocity half-planes using reusable buffers.
    pub(crate) fn solve(
        &mut self,
        body: Body,
        preferred: DVec2,
        (speed, waypoint_speed): (f64, f64),
        dt: f64,
        crowd: &RTree<Body>,
        #[cfg(feature = "3d")] shapes: Option<&RTree<ShapeBody>>,
    ) -> DVec2 {
        let Some(intent) = body.intent else {
            return preferred;
        };
        let envelope = search_envelope(body.position, intent.neighbor_distance.max(body.radius));
        let neighbors = &mut self.neighbors;
        neighbors.clear();
        let _: ControlFlow<()> = crowd.locate_in_envelope_intersecting_int(envelope, |other| {
            if other.entity != body.entity
                && body.height_span.zip(other.height_span).is_none_or(
                    |([base, top], [other_base, other_top])| base < other_top && other_base < top,
                )
                && body.position.distance_squared(other.position)
                    <= intent
                        .neighbor_distance
                        .max(body.radius + other.radius)
                        .powi(2)
            {
                neighbors.push((neighbors.len(), *other));
            }
            ControlFlow::Continue(())
        });
        // A single world snapshot and stable constraint ordering keep pair updates reciprocal.
        // The old stack traversal visited leaves in reverse, which breaks ties for entities
        // that participate as both a passive agent and an obstacle.
        neighbors.sort_unstable_by_key(|(index, other)| {
            (
                other.order,
                other.entity,
                other.intent.is_some(),
                Reverse(*index),
            )
        });
        let lines = &mut self.lines;
        lines.clear();
        let mut passing_bias = 0.0_f64;
        let forward = intent.desired.normalize_or_zero();
        for &(_, other) in neighbors.iter() {
            let separation = other.position - body.position;
            let distance = separation.length();
            let radius = body.radius + other.radius;
            let reciprocal = other
                .intent
                .filter(|other| distance <= other.neighbor_distance.max(radius));
            let mut horizon = intent.time_horizon.max(dt);
            let mut share = 1.0;
            if let Some(other) = reciprocal {
                horizon = horizon.min(other.time_horizon.max(dt));
                let rank = f64::from(other.priority) + 1.0;
                share = rank / (f64::from(intent.priority) + 1.0 + rank);
            }
            // Prefer passing on the right in a nearly head-on encounter. The objective changes
            // within the same ORCA constraints, including when the other body waits in place.
            if distance > 0.0 {
                let toward = separation / distance;
                let other_preferred = reciprocal.map_or(other.velocity, |other| other.desired);
                let closing_speed = (intent.desired - other_preferred).dot(toward);
                if distance < radius + horizon * closing_speed {
                    let facing = forward.dot(toward);
                    let alignment = reciprocal.map_or(facing, |other| {
                        facing.min(-other.desired.normalize_or_zero().dot(toward))
                    });
                    passing_bias = passing_bias.max(((alignment - 0.8) / 0.2).clamp(0.0, 1.0));
                }
            }
            let tie = if (body.order, body.entity) < (other.order, other.entity) {
                DVec2::X
            } else {
                DVec2::NEG_X
            };
            let line = velocity_obstacle(
                separation,
                body.velocity - other.velocity,
                radius,
                horizon,
                dt,
                tie,
            );
            lines.push(Line {
                point: body.velocity + line.point * share,
                direction: line.direction,
            });
        }
        #[cfg(feature = "3d")]
        let mut slide = DVec2::ZERO;
        #[cfg(not(feature = "3d"))]
        let slide = DVec2::ZERO;
        #[cfg(feature = "3d")]
        if let Some(shapes) = shapes {
            // A pulled route can turn at the next corner. Predicting straight beyond that
            // waypoint can hold the agent back from an otherwise clear approach to it.
            let horizon = intent.time_horizon.max(dt);
            let preferred_speed = preferred.length();
            let horizon = if preferred_speed > 0.0 {
                (waypoint_speed * dt / preferred_speed).clamp(dt, horizon)
            } else {
                horizon
            };
            let nearby = &mut self.nearby;
            nearby.clear();
            let _: ControlFlow<()> =
                shapes.locate_in_envelope_intersecting_int(envelope, |other| {
                    if other.entity != body.entity
                        && body.height_span.is_none_or(|[base, top]| {
                            base < other.height[1] && other.height[0] < top
                        })
                    {
                        nearby.push(*other);
                    }
                    ControlFlow::Continue(())
                });
            nearby.sort_unstable_by_key(|other| (other.order, other.entity));
            for other in nearby {
                let (outward, clearance) = other.shape.horizontal_clearance(body.position);
                if clearance > intent.neighbor_distance.max(body.radius) {
                    continue;
                }
                let gap = clearance - body.radius;
                let horizon = if gap < 0.0 { dt } else { horizon };
                let line = Line {
                    point: other.velocity - outward * (gap / horizon),
                    direction: -counterclockwise(outward),
                };
                lines.push(line);
                let blocked_speed = line.violation(preferred).min(speed);
                if gap >= 0.0 && blocked_speed > slide.length() {
                    let relative = preferred - other.velocity;
                    let center = other.shape.horizontal_center() - body.position;
                    let side = if relative.perp_dot(center) > 0.0 {
                        -1.0
                    } else {
                        1.0
                    };
                    slide = line.direction * (side * blocked_speed);
                }
            }
        }
        let right = counterclockwise(forward);
        let objective = preferred + right * (speed * 0.2 * passing_bias) + slide;
        if waypoint_speed < speed {
            // Limit ordinary steps at a waypoint. If the smaller speed disc conflicts with an
            // avoidance constraint, solve at full speed so the agent can still move out of danger.
            let (velocity, failed) = linear_program(lines, waypoint_speed, objective, false);
            if failed.is_none() {
                return velocity;
            }
        }
        let (velocity, failed) = linear_program(lines, speed, objective, false);
        failed.map_or(velocity, |index| {
            minimize_violation(lines, speed, velocity, index, &mut self.projected)
        })
    }
}

#[derive(Clone, Copy)]
struct Line {
    point: DVec2,
    direction: DVec2,
}

impl Line {
    fn violation(self, velocity: DVec2) -> f64 {
        self.direction.perp_dot(self.point - velocity)
    }
}

/// Returns the displacement to the nearest boundary of the velocity obstacle and its tangent.
fn velocity_obstacle(
    separation: DVec2,
    relative_velocity: DVec2,
    radius: f64,
    horizon: f64,
    dt: f64,
    tie: DVec2,
) -> Line {
    let distance_squared = separation.length_squared();
    let radius_squared = radius * radius;
    if distance_squared <= radius_squared {
        let w = relative_velocity - separation / dt;
        let outward = w
            .try_normalize()
            .unwrap_or_else(|| (-separation).normalize_or(tie));
        return Line {
            point: outward * (radius / dt - w.length()),
            direction: -counterclockwise(outward),
        };
    }
    let w = relative_velocity - separation / horizon;
    let dot = w.dot(separation);
    if dot < 0.0 && dot * dot > radius_squared * w.length_squared() {
        let outward = w.normalize();
        return Line {
            point: outward * (radius / horizon - w.length()),
            direction: -counterclockwise(outward),
        };
    }
    let leg = (distance_squared - radius_squared).sqrt();
    let side = if separation.perp_dot(w) > 0.0 {
        1.0
    } else {
        -1.0
    };
    let direction =
        (separation * (side * leg) + counterclockwise(separation) * radius) / distance_squared;
    Line {
        point: direction * relative_velocity.dot(direction) - relative_velocity,
        direction,
    }
}

fn counterclockwise(vector: DVec2) -> DVec2 {
    DVec2::new(-vector.y, vector.x)
}

const EPSILON: f64 = 1.0e-12;

fn linear_program(
    lines: &[Line],
    speed: f64,
    objective: DVec2,
    maximize: bool,
) -> (DVec2, Option<usize>) {
    let mut velocity = if maximize {
        objective * speed
    } else {
        objective.clamp_length_max(speed)
    };
    for (index, &line) in lines.iter().enumerate() {
        if line.violation(velocity) > EPSILON {
            let Some(result) = project_to_line(line, &lines[..index], speed, objective, maximize)
            else {
                return (velocity, Some(index));
            };
            velocity = result;
        }
    }
    (velocity, None)
}

fn project_to_line(
    line: Line,
    previous: &[Line],
    speed: f64,
    objective: DVec2,
    maximize: bool,
) -> Option<DVec2> {
    let along = line.point.dot(line.direction);
    let discriminant = along * along + speed * speed - line.point.length_squared();
    if discriminant < 0.0 {
        return None;
    }
    let extent = discriminant.sqrt();
    let (mut left, mut right) = (-along - extent, -along + extent);
    for &other in previous {
        let denominator = line.direction.perp_dot(other.direction);
        let numerator = other.direction.perp_dot(line.point - other.point);
        if denominator.abs() <= EPSILON {
            if numerator < -EPSILON {
                return None;
            }
            continue;
        }
        let intersection = numerator / denominator;
        if denominator > 0.0 {
            right = right.min(intersection);
        } else {
            left = left.max(intersection);
        }
        if left > right {
            return None;
        }
    }
    let projection = if maximize {
        if objective.dot(line.direction) < 0.0 {
            left
        } else {
            right
        }
    } else {
        line.direction
            .dot(objective - line.point)
            .clamp(left, right)
    };
    Some(line.point + line.direction * projection)
}

/// When constraints conflict, minimize their violations successively within the speed disc.
fn minimize_violation(
    lines: &[Line],
    speed: f64,
    mut velocity: DVec2,
    first: usize,
    projected: &mut Vec<Line>,
) -> DVec2 {
    let mut violation = 0.0;
    for index in first..lines.len() {
        let line = lines[index];
        if line.violation(velocity) <= violation + EPSILON {
            continue;
        }
        projected.clear();
        for other in &lines[..index] {
            let determinant = line.direction.perp_dot(other.direction);
            let point = if determinant.abs() <= EPSILON {
                if line.direction.dot(other.direction) > 0.0 {
                    continue;
                }
                (line.point + other.point) * 0.5
            } else {
                line.point
                    + line.direction
                        * (other.direction.perp_dot(line.point - other.point) / determinant)
            };
            projected.push(Line {
                point,
                direction: (other.direction - line.direction).normalize(),
            });
        }
        let (candidate, failed) =
            linear_program(projected, speed, counterclockwise(line.direction), true);
        if failed.is_none() {
            velocity = candidate;
        }
        violation = line.violation(velocity);
    }
    velocity
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_ecs::World;

    #[test]
    fn scratch_preserves_iterator_order_for_equal_neighbor_keys() {
        let mut world = World::new();
        let agent = world.spawn_empty().id();
        let body = Body {
            entity: agent,
            order: EntityOrderKey::Runtime(agent),
            position: DVec2::ZERO,
            velocity: DVec2::X,
            radius: 0.25,
            height_span: None,
            intent: Some(Intent {
                desired: DVec2::X,
                priority: 0,
                neighbor_distance: 32.0,
                time_horizon: 1.0,
            }),
        };
        let crowd = RTree::bulk_load(
            (0..8)
                .flat_map(|index| {
                    let entity = world.spawn_empty().id();
                    [-1.0, 1.0].map(move |side| Body {
                        entity,
                        order: EntityOrderKey::Runtime(entity),
                        position: DVec2::new(0.5 + f64::from(index) * 0.125, side),
                        intent: None,
                        ..body
                    })
                })
                .collect(),
        );
        let envelope = search_envelope(body.position, 32.0);
        let mut expected: Vec<_> = crowd.locate_in_envelope_intersecting(envelope).collect();
        expected.sort_by_key(|other| (other.order, other.entity, other.intent.is_some()));
        let mut scratch = OrcaScratch::default();
        let mut solve = || {
            scratch.solve(
                body,
                DVec2::X,
                (1.0, 1.0),
                0.01,
                &crowd,
                #[cfg(feature = "3d")]
                None,
            )
        };
        let first = solve();
        assert_eq!(solve(), first);
        assert!(
            scratch
                .neighbors
                .iter()
                .map(|(_, other)| (other.entity, other.position))
                .eq(expected.iter().map(|other| (other.entity, other.position)))
        );
    }
}

#[cfg(feature = "3d")]
use std::ops::ControlFlow;

use glam::DVec2;
use nara_ecs::Entity;
use nara_scene::EntityOrderKey;
#[cfg(feature = "3d")]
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

// One center per body. Cell width covers both the maximum search distance and any
// overlapping pair. Search nine cells, verify hash collisions, then apply the exact
// radius test. Never truncate valid ORCA constraints in a dense cell.
#[derive(Default)]
pub(crate) struct Crowd {
    pub bodies: Vec<Body>,
    width: f64,
    heads: Vec<usize>,
    cells: Vec<Cell>,
    ordered: Vec<usize>,
}

struct Cell {
    xy: [i64; 2],
    next: usize,
}

impl Crowd {
    fn cell(&self, position: DVec2) -> [i64; 2] {
        (position / self.width).floor().to_array().map(|x| x as i64)
    }

    fn bucket(&self, [x, y]: [i64; 2]) -> usize {
        let hash = (x as u64)
            .wrapping_mul(0x9e3779b97f4a7c15)
            .wrapping_add((y as u64).wrapping_mul(0xd6e8feb86659fd93));
        (hash ^ (hash >> 32)) as usize & (self.heads.len() - 1)
    }

    pub fn rebuild(&mut self) {
        self.width = self.bodies.iter().fold(f64::MIN_POSITIVE, |w, b| {
            w.max(2.0 * b.radius)
                .max(b.intent.map_or(0., |i| i.neighbor_distance))
        });
        // Leave room for rounding in both the distance subtraction and the cell
        // division. Otherwise -epsilon and +range can round to an accepted pair
        // while their floor indices differ by two.
        self.width *= 1. + 8. * f64::EPSILON;
        self.heads.clear();
        self.heads
            .resize(self.bodies.len().next_power_of_two(), usize::MAX);
        self.cells.clear();
        self.ordered.clear();
        self.ordered.extend(0..self.bodies.len());
        let key = |i: usize| {
            let b = &self.bodies[i];
            // The snapshot always appends obstacles before agents. The source
            // index breaks ties for a passive agent sharing its obstacle's ID.
            (b.order, b.entity, b.intent.is_some(), i)
        };
        self.ordered.sort_unstable_by_key(|&i| key(i));
        for &id in &self.ordered {
            let xy = self.cell(self.bodies[id].position);
            let bucket = self.bucket(xy);
            let next = std::mem::replace(&mut self.heads[bucket], self.cells.len());
            self.cells.push(Cell { xy, next });
        }
    }

    fn candidates(&self, position: DVec2, range: f64, mut visit: impl FnMut(usize, &Body)) {
        // An external solver can query the snapshot with a larger range than its members.
        if range > self.width {
            for (rank, &id) in self.ordered.iter().enumerate() {
                visit(rank, &self.bodies[id]);
            }
            return;
        }
        let [x, y] = self.cell(position);
        for a in x.saturating_sub(1)..=x.saturating_add(1) {
            for b in y.saturating_sub(1)..=y.saturating_add(1) {
                let xy = [a, b];
                let mut i = self.heads[self.bucket(xy)];
                while i != usize::MAX {
                    let cell = &self.cells[i];
                    if cell.xy == xy {
                        visit(i, &self.bodies[self.ordered[i]]);
                    }
                    i = cell.next;
                }
            }
        }
    }
}

#[cfg(feature = "3d")]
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
    pub tested: usize,
    neighbors: Vec<usize>,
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
        crowd: &Crowd,
        #[cfg(feature = "3d")] shapes: Option<&RTree<ShapeBody>>,
    ) -> DVec2 {
        let Some(intent) = body.intent else {
            return preferred;
        };
        #[cfg(feature = "3d")]
        let envelope = search_envelope(body.position, intent.neighbor_distance.max(body.radius));
        let neighbors = &mut self.neighbors;
        neighbors.clear();
        crowd.candidates(
            body.position,
            intent.neighbor_distance.max(2. * body.radius),
            |rank, other| {
                self.tested += usize::from(other.entity != body.entity);
                if other.entity != body.entity
                    && body.height_span.zip(other.height_span).is_none_or(
                        |([base, top], [other_base, other_top])| {
                            base < other_top && other_base < top
                        },
                    )
                    && body.position.distance_squared(other.position)
                        <= intent
                            .neighbor_distance
                            .max(body.radius + other.radius)
                            .powi(2)
                {
                    neighbors.push(rank);
                }
            },
        );
        neighbors.sort_unstable();
        let lines = &mut self.lines;
        lines.clear();
        let mut passing_bias = 0.0_f64;
        let forward = intent.desired.normalize_or_zero();
        for &rank in neighbors.iter() {
            let other = &crowd.bodies[crowd.ordered[rank]];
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
    fn grid_matches_full_scan_across_cell_edges_and_reuses_storage() {
        let mut world = World::new();
        let mut grid = Crowd::default();
        for i in 0..260 {
            let entity = world.spawn_empty().id();
            let mut position = DVec2::new(
                f64::from((i * 17) % 37) - 18.,
                f64::from((i * 31) % 23) - 11.,
            );
            if i >= 258 {
                position = DVec2::splat(f64::from(f32::MAX));
            }
            grid.bodies.push(Body {
                entity,
                order: EntityOrderKey::Runtime(entity),
                position,
                velocity: DVec2::ZERO,
                radius: if i % 8 == 0 { 2. } else { 0.25 },
                height_span: Some([f64::from(i % 3), f64::from(i % 3) + 1.5]),
                intent: Some(Intent {
                    desired: DVec2::X,
                    priority: 1,
                    neighbor_distance: f64::from(i % 5),
                    time_horizon: 1.,
                }),
            });
        }
        grid.bodies.reverse();
        grid.rebuild();
        let capacity = |g: &Crowd| (g.heads.capacity(), g.cells.capacity(), g.ordered.capacity());
        let initial = capacity(&grid);
        let mut solver = OrcaScratch::default();
        for &body in &grid.bodies {
            solver.solve(
                body,
                DVec2::X,
                (1., 1.),
                0.01,
                &grid,
                #[cfg(feature = "3d")]
                None,
            );
            let mut expected: Vec<_> = grid
                .bodies
                .iter()
                .filter(|other| {
                    let [a, b] = body.height_span.unwrap();
                    let [x, y] = other.height_span.unwrap();
                    body.entity != other.entity
                        && a < y
                        && x < b
                        && body.position.distance(other.position)
                            <= body
                                .intent
                                .unwrap()
                                .neighbor_distance
                                .max(body.radius + other.radius)
                })
                .map(|other| other.entity)
                .collect();
            expected.sort_unstable();
            assert!(
                solver
                    .neighbors
                    .iter()
                    .map(|&i| grid.bodies[grid.ordered[i]].entity)
                    .eq(expected)
            );
        }
        for _ in 0..8 {
            grid.rebuild();
            assert_eq!(capacity(&grid), initial);
        }
    }

    #[test]
    fn grid_cross_zero_pair_matches_brute_force() {
        let mut world = World::new();
        let mut grid = Crowd::default();
        for x in [-1e-17_f32, 1.] {
            let entity = world.spawn_empty().id();
            grid.bodies.push(Body {
                entity,
                order: EntityOrderKey::Runtime(entity),
                position: DVec2::X * f64::from(x),
                velocity: DVec2::ZERO,
                radius: 0.25,
                height_span: None,
                intent: Some(Intent {
                    desired: DVec2::X,
                    priority: 0,
                    neighbor_distance: 1.,
                    time_horizon: 1.,
                }),
            });
        }
        grid.rebuild();
        for &b in &grid.bodies {
            let mut solver = OrcaScratch::default();
            solver.solve(
                b,
                DVec2::X,
                (1., 1.),
                0.1,
                &grid,
                #[cfg(feature = "3d")]
                None,
            );
            let expected: Vec<_> = grid
                .bodies
                .iter()
                .filter(|o| o.entity != b.entity && b.position.distance_squared(o.position) <= 1.)
                .map(|o| o.entity)
                .collect();
            assert_eq!(expected.len(), 1);
            assert!(
                solver
                    .neighbors
                    .iter()
                    .map(|&i| grid.bodies[grid.ordered[i]].entity)
                    .eq(expected)
            );
        }
    }

    #[test]
    fn scratch_preserves_snapshot_order_for_equal_neighbor_keys() {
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
        let bodies: Vec<_> = (0..8)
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
            .collect();
        let mut expected = bodies.clone();
        expected.sort_by_key(|other| (other.order, other.entity, other.intent.is_some()));
        let mut crowd = Crowd {
            bodies,
            ..Default::default()
        };
        crowd.rebuild();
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
                .map(|&rank| {
                    let other = &crowd.bodies[crowd.ordered[rank]];
                    (other.entity, other.position)
                })
                .eq(expected.iter().map(|other| (other.entity, other.position)))
        );
    }
}

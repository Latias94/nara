#[cfg(feature = "2d")]
mod grid;
#[cfg(feature = "2d")]
pub use grid::{GridCrowd2d, grid_wall_to_avoid};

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
    pub(crate) max_speed: f64,
    pub(crate) layers: u32,
    pub(crate) mask: u32,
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
        let mut max_coord = 0.0_f64;
        self.width = self.bodies.iter().fold(0.0_f64, |w, b| {
            max_coord = max_coord.max(b.position.x.abs()).max(b.position.y.abs());
            w.max(2.0 * b.radius)
                .max(b.intent.map_or(0., |i| i.neighbor_distance))
        });
        if self.width == 0. {
            self.width = 1.;
        } else {
            // Keep cell indices well within i64 range even for ultra-tiny radii or
            // large coordinates; wider cells remain strictly conservative.
            self.width = self.width.max(max_coord * 1e-12).max(1e-6);
        }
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

const INITIAL_ORCA_PEERS: usize = 32;
const INITIAL_ORCA_PASSIVE: usize = 16;
const INITIAL_ORCA_WALLS: usize = 16;

pub(crate) struct OrcaScratch {
    pub tested: usize,
    pub work: crate::metrics::OrcaWork,
    pub frame_velocity: DVec2,
    neighbors: Vec<usize>,
    #[cfg(feature = "3d")]
    nearby: Vec<ShapeBody>,
    peers: Vec<AvoidNeighbor>,
    passive: Vec<PassiveObstacle>,
    walls: Vec<WallSegment>,
    #[cfg(feature = "2d")]
    raw2: Vec<hodox::NavWallSegment2d>,
    #[cfg(feature = "3d")]
    raw3: Vec<hodox::NavWallSegment3d>,
    #[cfg(test)]
    input: Option<AvoidAgentInput>,
    scratch: AvoidScratch,
    capacity: [usize; 3],
    pub infeasible: usize,
}

impl Default for OrcaScratch {
    fn default() -> Self {
        Self {
            tested: 0,
            work: Default::default(),
            frame_velocity: DVec2::ZERO,
            neighbors: Vec::with_capacity(INITIAL_ORCA_PEERS + INITIAL_ORCA_PASSIVE),
            #[cfg(feature = "3d")]
            nearby: Vec::with_capacity(INITIAL_ORCA_PASSIVE),
            peers: Vec::with_capacity(INITIAL_ORCA_PEERS),
            passive: Vec::with_capacity(INITIAL_ORCA_PASSIVE),
            walls: Vec::with_capacity(INITIAL_ORCA_WALLS),
            #[cfg(feature = "2d")]
            raw2: Vec::with_capacity(INITIAL_ORCA_WALLS),
            #[cfg(feature = "3d")]
            raw3: Vec::with_capacity(INITIAL_ORCA_WALLS),
            #[cfg(test)]
            input: None,
            scratch: AvoidScratch::with_capacity(
                INITIAL_ORCA_PEERS,
                INITIAL_ORCA_PASSIVE,
                INITIAL_ORCA_WALLS,
            ),
            capacity: [INITIAL_ORCA_PEERS, INITIAL_ORCA_PASSIVE, INITIAL_ORCA_WALLS],
            infeasible: 0,
        }
    }
}
use hodox::{SurfacePoint, verim::DVec3};
use hodox_avoid::{
    AvoidAgentId, AvoidAgentInput, AvoidNeighbor, AvoidOutcome, AvoidScratch, PassiveObstacle,
    WallClearanceConvention, WallSegment, verim::Vec2,
};
fn narrow(p: DVec2) -> Vec2 {
    Vec2::new(p.x as f32, p.y as f32)
}
fn collect<V: SurfacePoint>(
    view: &hodox::NavView<V>,
    filter: hodox::filter::NavQueryFilter,
    body: Body,
    reach: f64,
    raw: &mut Vec<hodox::NavWallSegment<V>>,
    walls: &mut Vec<WallSegment>,
) -> bool {
    let [bottom, top] = body.height_span.unwrap_or_default();
    let origin =
        V::from_xyz(DVec3::new(body.position.x, bottom, body.position.y) + view.origin().xyz());
    let lo = V::from_xyz(origin.xyz() - DVec3::new(reach, 0., reach));
    let hi = V::from_xyz(origin.xyz() + DVec3::new(reach, top - bottom, reach));
    let count = loop {
        match view.query().collect_wall_segments(lo, hi, filter, raw) {
            Ok(n) => break n,
            Err(hodox::QueryCapacityError) => {
                raw.resize((raw.len() * 2).max(16), Default::default())
            }
        }
    };
    walls.clear();
    for wall in &raw[..count] {
        let Some(w) = wall.try_rebase_f32(origin) else {
            walls.clear();
            return false;
        };
        let clearance = avoidance_clearance(w.clearance);
        walls.push(WallSegment {
            ends: w.ends,
            height_span: w.height_span,
            clearance,
        });
    }
    true
}
pub(crate) fn avoidance_clearance(
    clearance: hodox::identity::WallClearanceConvention,
) -> WallClearanceConvention {
    use hodox::identity::WallClearanceConvention as Source;
    match clearance {
        Source::SolidBoundary => WallClearanceConvention::SolidBoundary,
        Source::ErodedAgentCenter => WallClearanceConvention::ErodedAgentCenter,
    }
}
impl OrcaScratch {
    pub fn clear_walls(&mut self) {
        self.walls.clear();
    }
    #[cfg(feature = "2d")]
    pub fn walls2(
        &mut self,
        view: &hodox::NavView2d,
        filter: hodox::filter::NavQueryFilter,
        body: Body,
        speed: f64,
        dt: f64,
    ) -> bool {
        collect(
            view,
            filter,
            body,
            body.radius + speed * body.intent.map_or(dt, |i| i.time_horizon.max(dt)),
            &mut self.raw2,
            &mut self.walls,
        )
    }
    #[cfg(feature = "3d")]
    pub fn walls3(
        &mut self,
        view: &hodox::NavView3d,
        filter: hodox::filter::NavQueryFilter,
        body: Body,
        speed: f64,
        dt: f64,
    ) -> bool {
        collect(
            view,
            filter,
            body,
            body.radius + speed * body.intent.map_or(dt, |i| i.time_horizon.max(dt)),
            &mut self.raw3,
            &mut self.walls,
        )
    }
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
                    && other
                        .intent
                        .is_none_or(|peer| peer.layers & intent.mask != 0)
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

        self.peers.clear();
        self.passive.clear();
        let base = body.height_span.unwrap_or_default()[0];
        let span = |h: Option<[f64; 2]>| h.unwrap_or_default().map(|y| (y - base) as f32);
        let forward = (intent.desired - self.frame_velocity).normalize_or_zero();
        let mut bias = 0_f64;
        let horizon = intent.time_horizon.max(dt);
        for &rank in neighbors.iter() {
            let other = crowd.bodies[crowd.ordered[rank]];
            let offset = other.position - body.position;
            let towards = offset.normalize_or_zero();
            let closing =
                (intent.desired - other.intent.map_or(other.velocity, |i| i.desired)).dot(towards);
            if closing > 0. && offset.length() < body.radius + other.radius + horizon * closing {
                bias = bias.max(((forward.dot(towards) - 0.8) * 5.).clamp(0., 1.));
            }
            if let Some(i) = other.intent {
                // A peer outside its own search radius cannot reciprocate.
                let mask = if offset.length() <= i.neighbor_distance.max(body.radius + other.radius)
                {
                    i.mask
                } else {
                    0
                };
                self.peers.push(
                    AvoidNeighbor::new(
                        AvoidAgentId(2 * rank as u64 + 2),
                        narrow(offset),
                        other.radius as f32,
                        i.max_speed as f32,
                        i.time_horizon.max(dt) as f32,
                    )
                    .velocity(narrow(other.velocity - self.frame_velocity))
                    .height_span(span(other.height_span))
                    .priority(i.priority)
                    .avoidance_layers(i.layers, mask),
                );
            } else {
                self.passive.push(PassiveObstacle {
                    position: narrow(offset),
                    velocity: narrow(other.velocity - self.frame_velocity),
                    radius: other.radius as f32,
                    height_span: span(other.height_span),
                });
            }
        }
        #[cfg(feature = "3d")]
        if let Some(shapes) = shapes {
            self.nearby.clear();
            let _: ControlFlow<()> = shapes.locate_in_envelope_intersecting_int(envelope, |s| {
                if s.entity != body.entity
                    && body
                        .height_span
                        .is_none_or(|[base, top]| base < s.height[1] && s.height[0] < top)
                {
                    self.nearby.push(*s);
                }
                ControlFlow::Continue(())
            });
            self.nearby.sort_unstable_by_key(|s| (s.order, s.entity));
            for s in &self.nearby {
                let (normal, clearance) = s.shape.horizontal_clearance(body.position);
                let radius = s.shape.cylinder_bounds().0;
                let offset = -normal * (radius + clearance);
                let toward = (s.shape.horizontal_center() - body.position).normalize_or_zero();
                if clearance < body.radius + horizon * (preferred - s.velocity).dot(toward) {
                    bias = bias.max(((forward.dot(toward) - 0.8) * 5.).clamp(0., 1.));
                }
                self.passive.push(PassiveObstacle {
                    position: narrow(offset),
                    radius: radius as f32,
                    velocity: narrow(s.velocity - self.frame_velocity),
                    height_span: span(Some(s.height)),
                });
            }
        }
        // At a shared endpoint the radial wall constraint can oppose a
        // tangential departure. Bias into the walkable half-plane, then solve
        // with the complete wall set and trace the resulting displacement.
        let mut desired = preferred + forward.perp() * (speed * 0.2 * bias);
        for wall in &self.walls {
            if wall.clearance != WallClearanceConvention::ErodedAgentCenter {
                continue;
            }
            let [a, b] = wall.ends;
            let edge = b - a;
            if a.length_squared().min(b.length_squared()) < 1e-10 && edge.length_squared() > 0. {
                let inward = DVec2::new(-f64::from(edge.y), f64::from(edge.x)).normalize_or_zero();
                if inward.dot(forward) < 1e-4 {
                    desired += inward * (speed * 0.02 - inward.dot(desired)).max(0.);
                }
            }
        }
        // Even IDs identify snapshot peers. The odd owner ID also works for
        // external solves whose owner is absent from the snapshot.
        let rank = crowd.ordered.partition_point(|&i| {
            let o = crowd.bodies[i];
            (o.order, o.entity) < (body.order, body.entity)
        });
        let wall_horizon = if preferred.length() > 0. {
            (waypoint_speed * dt / preferred.length()).clamp(dt, horizon)
        } else {
            horizon
        };
        let mut owner = AvoidAgentInput::new(
            AvoidAgentId(2 * rank as u64 + 1),
            Vec2::ZERO,
            body.radius as f32,
            speed as f32,
            horizon as f32,
        )
        .velocity(narrow(body.velocity - self.frame_velocity))
        .height_span(span(body.height_span))
        .priority(intent.priority)
        .avoidance_group(intent.layers)
        .avoidance_mask(intent.mask)
        .preferred_velocity(narrow(desired))
        .speed_limit(speed.min(waypoint_speed) as f32)
        .wall_horizon(wall_horizon as f32);
        #[cfg(test)]
        {
            self.input = Some(owner);
        }
        let needed = [self.peers.len(), self.passive.len(), self.walls.len()];
        if (0..3).any(|i| self.capacity[i] < needed[i]) {
            self.capacity =
                std::array::from_fn(|i| self.capacity[i].max(needed[i].next_power_of_two()));
            let [agents, obstacles, walls] = self.capacity;
            self.scratch = AvoidScratch::with_capacity(agents, obstacles, walls);
        }
        self.work.submitted_agents += 1;
        loop {
            self.work.owner_solves += 1;
            self.work.submitted_neighbors += self.peers.len();
            self.work.submitted_walls += self.walls.len();
            let Ok(outcome) = hodox_avoid::solve_orca_agent(
                &owner,
                &self.peers,
                &self.passive,
                &self.walls,
                dt as f32,
                &mut self.scratch,
            ) else {
                return DVec2::ZERO;
            };
            let v = match outcome {
                AvoidOutcome::Feasible(v) => v,
                AvoidOutcome::Infeasible {
                    fallback,
                    violation,
                } => {
                    if owner.speed_limit < speed as f32 {
                        self.work.retries += 1;
                        owner.speed_limit = speed as f32;
                        continue;
                    }
                    self.infeasible += usize::from(violation > 0.);

                    fallback
                }
            };
            if v == narrow(preferred) {
                return preferred;
            }
            return DVec2::new(v.x.into(), v.y.into());
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use nara_ecs::World;

    #[test]
    fn zero_extent_bodies_keep_distant_cells_separate() {
        let mut world = World::new();
        let mut crowd = Crowd::default();
        for i in 1..=128 {
            let mut body = participant(world.spawn_empty().id(), f64::from(i * 4), 0);
            body.radius = 0.;
            body.intent.as_mut().unwrap().neighbor_distance = 0.;
            crowd.bodies.push(body);
        }
        crowd.rebuild();
        let mut seen = Vec::new();
        crowd.candidates(crowd.bodies[0].position, 0., |_, peer| {
            seen.push(peer.entity)
        });
        assert_eq!(seen, [crowd.bodies[0].entity]);
    }

    fn participant(entity: Entity, x: f64, priority: u8) -> Body {
        Body {
            entity,
            order: EntityOrderKey::Runtime(entity),
            position: DVec2::new(x, 0.),
            velocity: DVec2::ZERO,
            radius: 0.25,
            height_span: Some([12., 14.]),
            intent: Some(Intent {
                max_speed: 1.,
                layers: 1,
                mask: u32::MAX,
                desired: DVec2::Y,
                priority,
                neighbor_distance: 2.,
                time_horizon: 1.,
            }),
        }
    }

    fn run(solver: &mut OrcaScratch, body: Body, crowd: &Crowd, cap: f64) -> [u64; 2] {
        solver
            .solve(
                body,
                DVec2::Y,
                (1., cap),
                0.125,
                crowd,
                #[cfg(feature = "3d")]
                None,
            )
            .to_array()
            .map(f64::to_bits)
    }

    #[test]
    fn owner_frames_match_fresh_full_scan_bit_for_bit() {
        let mut world = World::new();
        let frame = DVec2::new(0.125, -0.75);
        let mut solver = OrcaScratch {
            frame_velocity: frame,
            ..Default::default()
        };
        for n in [32, 128, 511, 512, 513] {
            let mut crowd = Crowd::default();
            for i in 0..n {
                let entity = world.spawn_empty().id();
                let body = participant(
                    entity,
                    16_777_216. + (i / 2) as f64 * 8. + (i % 2) as f64 * 0.75,
                    1 - (i % 2) as u8,
                );
                crowd.bodies.push(body);
            }
            // A passive obstacle shares its owner's entity, with a distinct snapshot rank.
            crowd.bodies.push(Body {
                intent: None,
                ..crowd.bodies[0]
            });
            crowd.rebuild();
            solver.work = Default::default();
            let actual: Vec<_> = crowd.bodies[..n]
                .iter()
                .map(|&b| run(&mut solver, b, &crowd, 1.))
                .collect();
            assert_eq!(solver.work.submitted_agents, n);
            assert_eq!(solver.work.owner_solves, n);
            assert_eq!(solver.work.submitted_neighbors, 2 * (n / 2));
            assert_eq!(solver.work.retries, 0);
            // Force the independent full-snapshot candidate path for every owner.
            crowd.width = 0.;
            for (i, &b) in crowd.bodies[..n].iter().enumerate().rev() {
                let mut solo = OrcaScratch {
                    frame_velocity: frame,
                    ..Default::default()
                };
                assert_eq!(actual[i], run(&mut solo, b, &crowd, 1.), "n={n}, owner={i}");
                assert_eq!(solo.input.unwrap().agent.velocity, narrow(-frame));
                if !solo.peers.is_empty() {
                    assert_eq!(solo.input.unwrap().agent.max_speed, 1.);
                    assert_eq!(solo.peers[0].max_speed, 1.);
                }
            }
        }
    }

    #[test]
    fn dense_group_solves_only_owners_and_submits_all_neighbors() {
        let mut world = World::new();
        let mut crowd = Crowd::default();
        for i in 0..32 {
            let mut b = participant(world.spawn_empty().id(), i as f64, 0);
            b.intent.as_mut().unwrap().neighbor_distance = 32.;
            crowd.bodies.push(b);
        }
        crowd.rebuild();
        let mut solver = OrcaScratch::default();
        for &b in &crowd.bodies {
            run(&mut solver, b, &crowd, 1.);
        }
        assert_eq!(solver.work.submitted_agents, 32);
        assert_eq!(solver.work.owner_solves, 32);
        assert_eq!(solver.work.submitted_neighbors, 992);
        assert_eq!(solver.work.retries, 0);
    }

    #[test]
    fn asymmetric_layers_and_priorities_reach_the_owner_solve() {
        let mut world = World::new();
        let mut crowd = Crowd::default();
        let owner = participant(world.spawn_empty().id(), 0., 255);
        let mut peer = participant(world.spawn_empty().id(), 0.25, 7);
        peer.intent.as_mut().unwrap().mask = 0;
        crowd.bodies.extend([owner, peer]);
        crowd.rebuild();
        let mut solver = OrcaScratch::default();
        run(&mut solver, owner, &crowd, 1.);
        assert_eq!(solver.input.unwrap().agent.priority, 255);
        assert_eq!(solver.peers[0].priority, 7);
        assert_eq!(solver.peers[0].avoidance_mask, 0);
        run(&mut solver, peer, &crowd, 1.);
        assert!(solver.peers.is_empty());
    }

    #[test]
    fn endpoint_bias_preserves_input_order_and_infeasible_retry_matches_uncapped_solve() {
        let mut world = World::new();
        let body = participant(world.spawn_empty().id(), 0., 0);
        let mut crowd = Crowd::default();
        crowd.bodies.push(body);
        crowd.rebuild();
        let wall = |b| WallSegment {
            ends: [Vec2::ZERO, b],
            height_span: [0., 2.],
            clearance: WallClearanceConvention::ErodedAgentCenter,
        };
        let mut solver = OrcaScratch {
            walls: vec![wall(-Vec2::X), wall(Vec2::new(-1., 1.))],
            ..Default::default()
        };
        let mut fresh = OrcaScratch::default();
        let mut inputs = Vec::new();
        for _ in 0..2 {
            fresh.walls.clone_from(&solver.walls);
            assert_eq!(
                run(&mut solver, body, &crowd, 1.),
                run(&mut fresh, body, &crowd, 1.)
            );
            let v = solver.input.unwrap().preferred_velocity;
            inputs.push([v.x, v.y].map(f32::to_bits));
            solver.walls.reverse();
        }
        assert_ne!(inputs[0], inputs[1]);
        solver.walls.truncate(1);
        solver.walls[0].clearance = WallClearanceConvention::SolidBoundary;
        fresh.walls.clone_from(&solver.walls);
        solver.work = Default::default();
        assert_eq!(
            run(&mut solver, body, &crowd, 0.125),
            run(&mut fresh, body, &crowd, 1.)
        );
        assert_eq!(
            (
                solver.work.submitted_agents,
                solver.work.owner_solves,
                solver.work.retries,
                solver.work.submitted_walls
            ),
            (1, 2, 1, 2)
        );
    }

    #[cfg(feature = "2d")]
    #[test]
    fn wall_collection_grows_and_keeps_each_fragments_clearance() {
        use hodox::{
            identity::{AgentProfile, TileCoord, WallClearanceConvention as Clearance},
            verim::DVec2 as Point,
        };
        let profile = AgentProfile::humanoid_default();
        let mut nav = hodox::NavWorld2d::new();
        let mut tx = nav.begin_transaction();
        let origin = Point::X * 16_777_216.;
        for i in 0..6 {
            let tile = hodox::NavTile2d::from_triangles(
                [Point::ZERO, Point::X, Point::Y]
                    .map(|v| origin + v + Point::X * (2. * f64::from(i))),
                [[0, 1, 2]],
                profile,
                Clearance::SolidBoundary,
            )
            .unwrap()
            .with_edge_clearance(0, 0, Clearance::ErodedAgentCenter)
            .unwrap();
            tx.mount_tile(TileCoord(i, 0), tile);
        }
        nav.commit(tx).unwrap();
        let entity = World::new().spawn_empty().id();
        let body = Body {
            entity,
            order: EntityOrderKey::Runtime(entity),
            position: DVec2::new(origin.x, 0.),
            velocity: DVec2::ZERO,
            radius: 0.25,
            height_span: None,
            intent: None,
        };
        let mut scratch = OrcaScratch::default();
        for _ in 0..2 {
            assert!(scratch.walls2(
                &nav.view(),
                hodox::filter::NavQueryFilter::all(profile),
                body,
                16.,
                1.
            ));
            assert_eq!(scratch.walls.len(), 18);
            assert_eq!(
                scratch
                    .walls
                    .iter()
                    .filter(|w| w.clearance == WallClearanceConvention::ErodedAgentCenter)
                    .count(),
                6
            );
            assert!(scratch.walls.iter().all(|w| w.ends[0] != w.ends[1]));
        }
    }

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
                    max_speed: 1.,
                    layers: 1,
                    mask: u32::MAX,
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
                    max_speed: 1.,
                    layers: 1,
                    mask: u32::MAX,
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
                max_speed: 1.,
                layers: 1,
                mask: u32::MAX,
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

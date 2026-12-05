use std::{
    cmp::Ordering,
    collections::{BinaryHeap, HashMap},
};

use glam::DVec3;

use super::{
    NavMeshAsset, NavQueryError, NavQueryFilter, OffMeshLink3d, OffMeshLinkId, Projection,
    SurfaceQuery,
};

/// Each half-edge is `3 * triangle + side`. Its opposite is the neighbor's entry edge.
#[derive(Debug)]
pub(super) struct TriangleGraph {
    opposite: Vec<[Option<usize>; 3]>,
    component: Vec<u32>,
    outgoing: HashMap<u32, Vec<DirectedLink>>,
    links: HashMap<OffMeshLinkId, RegisteredLink>,
    next_link: u64,
}

pub(super) fn edge(asset: &NavMeshAsset, id: usize) -> [u32; 2] {
    let triangle = asset.triangles()[id / 3];
    [triangle[id % 3], triangle[(id % 3 + 1) % 3]]
}

fn midpoint(asset: &NavMeshAsset, id: usize) -> DVec3 {
    let [a, b] = edge(asset, id).map(|vertex| asset.vertices()[vertex as usize].as_dvec3());
    (a + b) * 0.5
}

impl TriangleGraph {
    pub(super) fn new(asset: &NavMeshAsset) -> Self {
        let count = asset.triangles().len();
        let mut opposite = vec![[None; 3]; count];
        let mut unmatched = HashMap::<[u32; 2], usize>::new();
        for id in 0..count * 3 {
            let [a, b] = edge(asset, id);
            if let Some(other) = unmatched.remove(&[b, a]) {
                opposite[id / 3][id % 3] = Some(other);
                opposite[other / 3][other % 3] = Some(id);
            } else {
                unmatched.insert([a, b], id);
            }
        }
        let mut component = vec![u32::MAX; count];
        let mut stack = Vec::new();
        for root in 0..count {
            if component[root] != u32::MAX {
                continue;
            }
            component[root] = root as u32;
            stack.push(root);
            while let Some(triangle) = stack.pop() {
                for other in opposite[triangle].iter().flatten().map(|id| id / 3) {
                    if component[other] == u32::MAX {
                        component[other] = root as u32;
                        stack.push(other);
                    }
                }
            }
        }
        Self {
            opposite,
            component,
            outgoing: HashMap::new(),
            links: HashMap::new(),
            next_link: 0,
        }
    }

    pub(super) fn portals(&self, triangle: u32) -> &[Option<usize>; 3] {
        &self.opposite[triangle as usize]
    }

    pub(super) fn add_link(
        &mut self,
        link: OffMeshLink3d,
        start: Projection,
        end: Projection,
    ) -> Result<OffMeshLinkId, NavQueryError> {
        let id = OffMeshLinkId(self.next_link);
        self.next_link = self
            .next_link
            .checked_add(1)
            .ok_or(NavQueryError::LinkLimit)?;
        self.links.insert(id, RegisteredLink { link, start, end });
        self.outgoing
            .entry(start.triangle)
            .or_default()
            .push(DirectedLink { id, reverse: false });
        if link.bidirectional {
            self.outgoing
                .entry(end.triangle)
                .or_default()
                .push(DirectedLink { id, reverse: true });
        }
        Ok(id)
    }

    pub(super) fn remove_link(&mut self, id: OffMeshLinkId) -> bool {
        let Some(RegisteredLink { start, end, .. }) = self.links.remove(&id) else {
            return false;
        };
        for triangle in [start.triangle, end.triangle] {
            if let Some(links) = self.outgoing.get_mut(&triangle) {
                links.retain(|key| key.id != id);
                if links.is_empty() {
                    self.outgoing.remove(&triangle);
                }
            }
        }
        true
    }

    pub(super) fn link(&self, id: OffMeshLinkId) -> Option<OffMeshLink3d> {
        self.links.get(&id).map(|entry| entry.link)
    }

    pub(super) fn traverse(&self, key: DirectedLink) -> (OffMeshLink3d, Projection, Projection) {
        let RegisteredLink { link, start, end } = self.links[&key.id];
        if key.reverse {
            (link, end, start)
        } else {
            (link, start, end)
        }
    }

    pub(super) fn links_from(&self, triangle: u32) -> impl Iterator<Item = DirectedLink> + '_ {
        self.outgoing.get(&triangle).into_iter().flatten().copied()
    }
}

#[derive(Clone, Copy, Debug)]
struct RegisteredLink {
    link: OffMeshLink3d,
    start: Projection,
    end: Projection,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct DirectedLink {
    pub(super) id: OffMeshLinkId,
    reverse: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum ArrivalId {
    Start,
    Goal,
    Portal(usize),
    Link(DirectedLink),
}

pub(super) struct Corridor {
    pub(super) arrivals: Vec<ArrivalId>,
    pub(super) end: DVec3,
    pub(super) is_partial: bool,
}

impl SurfaceQuery {
    /// Search arrivals at individual portals and directed links. A triangle can have several
    /// different arrival positions. A separate goal state charges the final in-triangle leg.
    pub(super) fn corridor(
        &self,
        start: Projection,
        goal: Option<Projection>,
        destination: DVec3,
        filter: &NavQueryFilter,
        allow_partial: bool,
    ) -> Option<Corridor> {
        let graph = &self.graph;
        if !allow_partial {
            let goal = goal?;
            if graph.links.is_empty()
                && graph.component[start.triangle as usize]
                    != graph.component[goal.triangle as usize]
            {
                return None;
            }
        }
        // Every transition costs at least its XYZ displacement times this factor. Discounted
        // areas and links can lower the bound, including across disconnected components.
        let link_bound = graph
            .links
            .values()
            .map(|entry| f64::from(entry.link.cost_multiplier))
            .fold(1.0, f64::min);
        let mut queue = SearchQueue {
            destination: goal.map_or(destination, |goal| goal.position),
            distance_bound: filter.minimum_cost() * link_bound,
            pending: BinaryHeap::new(),
            discovered: HashMap::new(),
        };
        queue.offer(ArrivalId::Start, start.position, 0.0, ArrivalId::Start);
        let mut partial = None;
        while let Some(Arrival { id, cost, .. }) = queue.pop() {
            let Projection { triangle, position } = match id {
                ArrivalId::Start => start,
                ArrivalId::Goal => return Some(queue.finish(id, goal?.position, false)),
                ArrivalId::Portal(edge) => Projection {
                    triangle: (edge / 3) as u32,
                    position: midpoint(&self.asset, edge),
                },
                ArrivalId::Link(key) => graph.traverse(key).2,
            };
            let area_cost = filter.cost(self.areas[triangle as usize]);
            let cost_to = |point| cost + position.distance(point) * area_cost;
            if let Some(goal) = goal.filter(|goal| goal.triangle == triangle) {
                queue.offer(ArrivalId::Goal, goal.position, cost_to(goal.position), id);
            }
            if allow_partial {
                let point = self.triangle(triangle).closest(destination);
                let score = (point.distance_squared(destination), cost_to(point), id);
                if partial.as_ref().is_none_or(|(best, _)| score < *best) {
                    partial = Some((score, point));
                }
            }
            for (side, &portal) in graph.portals(triangle).iter().enumerate() {
                if id == ArrivalId::Portal(triangle as usize * 3 + side) {
                    continue;
                }
                if let Some(portal) = portal.filter(|edge| self.walkable((edge / 3) as u32, filter))
                {
                    let point = midpoint(&self.asset, portal);
                    queue.offer(ArrivalId::Portal(portal), point, cost_to(point), id);
                }
            }
            for key in graph.links_from(triangle) {
                let (link, from, to) = graph.traverse(key);
                if filter.area_mask.contains(link.area) && self.walkable(to.triangle, filter) {
                    let crossing = from.position.distance(to.position)
                        * f64::from(link.cost_multiplier)
                        * filter.cost(link.area);
                    queue.offer(
                        ArrivalId::Link(key),
                        to.position,
                        cost_to(from.position) + crossing,
                        id,
                    );
                }
            }
        }
        let ((_, _, id), point) = partial?;
        Some(queue.finish(id, point, true))
    }
}

struct SearchQueue {
    destination: DVec3,
    distance_bound: f64,
    pending: BinaryHeap<Arrival>,
    discovered: HashMap<ArrivalId, (f64, ArrivalId)>,
}

impl SearchQueue {
    fn offer(&mut self, id: ArrivalId, position: DVec3, cost: f64, parent: ArrivalId) {
        let state = self.discovered.entry(id).or_insert((f64::INFINITY, parent));
        if cost < state.0 {
            *state = (cost, parent);
            self.pending.push(Arrival {
                id,
                cost,
                estimate: cost + self.distance_bound * position.distance(self.destination),
            });
        }
    }

    fn pop(&mut self) -> Option<Arrival> {
        while let Some(arrival) = self.pending.pop() {
            if arrival.cost == self.discovered[&arrival.id].0 {
                return Some(arrival);
            }
        }
        None
    }

    fn finish(&self, mut id: ArrivalId, end: DVec3, is_partial: bool) -> Corridor {
        if id == ArrivalId::Goal {
            id = self.discovered[&id].1;
        }
        let mut arrivals = Vec::new();
        while id != ArrivalId::Start {
            arrivals.push(id);
            id = self.discovered[&id].1;
        }
        arrivals.reverse();
        Corridor {
            arrivals,
            end,
            is_partial,
        }
    }
}

#[derive(Debug)]
struct Arrival {
    id: ArrivalId,
    cost: f64,
    estimate: f64,
}

impl PartialEq for Arrival {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Arrival {}

impl Ord for Arrival {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .estimate
            .total_cmp(&self.estimate)
            .then_with(|| other.cost.total_cmp(&self.cost))
            .then_with(|| other.id.cmp(&self.id))
    }
}

impl PartialOrd for Arrival {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

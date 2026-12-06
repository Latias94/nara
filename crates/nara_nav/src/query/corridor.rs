use std::{
    cmp::Ordering,
    collections::{BinaryHeap, HashMap},
    sync::atomic::{AtomicU64, Ordering::Relaxed},
};

use glam::DVec3;

use super::{
    NavMeshAsset, NavQueryError, NavQueryFilter, OffMeshLink3d, OffMeshLinkId, Projection,
    ResolvedLink, SurfaceQuery,
};

#[derive(Debug, Default)]
pub(super) struct OffMeshLinks {
    outgoing: HashMap<u32, Vec<DirectedLink>>,
    entries: HashMap<OffMeshLinkId, ResolvedLink>,
}

fn midpoint(asset: &NavMeshAsset, id: usize) -> DVec3 {
    let [a, b] = asset
        .edge(id)
        .map(|vertex| asset.vertices()[vertex as usize].as_dvec3());
    (a + b) * 0.5
}

impl OffMeshLinks {
    pub(super) fn add_link(&mut self, link: ResolvedLink) -> Result<OffMeshLinkId, NavQueryError> {
        static NEXT_LINK_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_LINK_ID
            .fetch_update(Relaxed, Relaxed, |next| next.checked_add(1))
            .map(OffMeshLinkId)
            .map_err(|_| NavQueryError::LinkLimit)?;
        self.entries.insert(id, link);
        self.outgoing
            .entry(link.start.triangle)
            .or_default()
            .push(DirectedLink { id, reverse: false });
        if link.declaration.link.bidirectional {
            self.outgoing
                .entry(link.end.triangle)
                .or_default()
                .push(DirectedLink { id, reverse: true });
        }
        Ok(id)
    }

    pub(super) fn remove_link(&mut self, id: OffMeshLinkId) -> bool {
        let Some(ResolvedLink { start, end, .. }) = self.entries.remove(&id) else {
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
        self.entries.get(&id).map(|entry| entry.declaration.link)
    }

    pub(super) fn traverse(&self, key: DirectedLink) -> (OffMeshLink3d, Projection, Projection) {
        let ResolvedLink {
            declaration,
            start,
            end,
        } = self.entries[&key.id];
        let link = declaration.link;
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
    pub(super) fn first_unreachable_triangle(
        &self,
        start: u32,
        filter: &NavQueryFilter,
    ) -> Option<u32> {
        let mut seen = vec![false; self.areas.len()];
        let mut pending = Vec::new();
        if self.walkable(start, filter) {
            seen[start as usize] = true;
            pending.push(start);
        }
        while let Some(triangle) = pending.pop() {
            let portals = self
                .asset
                .portals(triangle)
                .iter()
                .flatten()
                .map(|edge| (edge / 3) as u32);
            let links = self.links.links_from(triangle).filter_map(|key| {
                let (link, _, to) = self.links.traverse(key);
                filter.area_mask.contains(link.area).then_some(to.triangle)
            });
            for next in portals.chain(links) {
                if !seen[next as usize] && self.walkable(next, filter) {
                    seen[next as usize] = true;
                    pending.push(next);
                }
            }
        }
        (0..self.areas.len() as u32)
            .find(|&triangle| !seen[triangle as usize] && self.walkable(triangle, filter))
    }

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
        if !allow_partial {
            let goal = goal?;
            if self.links.entries.is_empty()
                && !self.asset.same_component(start.triangle, goal.triangle)
            {
                return None;
            }
        }
        // Every transition costs at least its XYZ displacement times this factor. Discounted
        // areas and links can lower the bound, including across disconnected components.
        let link_bound = self
            .links
            .entries
            .values()
            .map(|entry| f64::from(entry.declaration.link.cost_multiplier))
            .fold(1.0, f64::min);
        let area_costs = self.asset.area_costs();
        let mut queue = SearchQueue {
            destination: goal.map_or(destination, |goal| goal.position),
            distance_bound: filter.minimum_cost(area_costs) * link_bound,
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
                ArrivalId::Link(key) => self.links.traverse(key).2,
            };
            let area_cost = filter.cost(self.areas[triangle as usize], area_costs);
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
            for (side, &portal) in self.asset.portals(triangle).iter().enumerate() {
                if id == ArrivalId::Portal(triangle as usize * 3 + side) {
                    continue;
                }
                if let Some(portal) = portal.filter(|edge| self.walkable((edge / 3) as u32, filter))
                {
                    let point = midpoint(&self.asset, portal);
                    queue.offer(ArrivalId::Portal(portal), point, cost_to(point), id);
                }
            }
            for key in self.links.links_from(triangle) {
                let (link, from, to) = self.links.traverse(key);
                if filter.area_mask.contains(link.area) && self.walkable(to.triangle, filter) {
                    let crossing = from.position.distance(to.position)
                        * f64::from(link.cost_multiplier)
                        * filter.cost(link.area, area_costs);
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

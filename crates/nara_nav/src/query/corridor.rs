use std::collections::HashMap;

use glam::DVec3;

use crate::asset::{LinkBudget, LinkKey};

use crate::search::{ArrivalId, DirectedLink, SearchQueue};

use super::{
    NavMesh3dAsset, NavQueryError, NavQueryFilter, OffMeshLink3d, OffMeshLinkId, Projection,
    ResolvedLink, SurfaceQuery,
};

#[derive(Debug, Default)]
#[cfg_attr(feature = "rollback", derive(Clone))]
pub(super) struct OffMeshLinks {
    pub(super) unavailable: std::collections::HashSet<OffMeshLinkId>,
    pub(super) policies: HashMap<OffMeshLinkId, crate::OffMeshLinkPolicy>,
    // Count endpoints by connected component, including closed links. A zero
    // count proves no added shortcut can be reached from that component.
    endpoints: HashMap<usize, usize>,
    outgoing: HashMap<u32, Vec<DirectedLink>>,
    pub(super) entries: HashMap<OffMeshLinkId, ResolvedLink>,
    budget: LinkBudget<3>,
    presented_keys: HashMap<LinkKey<3>, usize>,
}

fn midpoint(asset: &NavMesh3dAsset, id: usize) -> DVec3 {
    let [a, b] = asset
        .edge(id)
        .map(|vertex| asset.source_vertices()[vertex as usize]);
    (a + b) * 0.5
}

impl OffMeshLinks {
    pub(super) fn set_presentation_basis(&mut self, source_to_local: DVec3) {
        self.presented_keys.clear();
        for link in self.entries.values() {
            let key = declaration_key(link.local_declaration(source_to_local));
            *self.presented_keys.entry(key).or_default() += 1;
        }
    }

    pub(super) fn contains_declaration(&self, link: OffMeshLink3d) -> bool {
        self.presented_keys.contains_key(&declaration_key(link))
    }

    pub(super) fn touches(&self, component: usize) -> bool {
        self.endpoints.contains_key(&component)
    }

    pub(super) fn contains_key(&self, key: &LinkKey<3>) -> bool {
        self.budget.contains_key(key)
    }

    pub(super) fn face_degree(&self, face: u32) -> usize {
        self.budget.face_degree(face)
    }

    pub(super) fn add_link(
        &mut self,
        link: ResolvedLink,
        asset: &NavMesh3dAsset,
    ) -> Result<OffMeshLinkId, NavQueryError> {
        let id = OffMeshLinkId::allocate()?;
        self.insert(id, link, asset)?;
        Ok(id)
    }
    pub(super) fn insert(
        &mut self,
        id: OffMeshLinkId,
        link: ResolvedLink,
        asset: &NavMesh3dAsset,
    ) -> Result<(), NavQueryError> {
        self.budget.insert(link.key(), link.incident_faces())?;
        let key = declaration_key(link.local_declaration(asset.source_to_local()));
        *self.presented_keys.entry(key).or_default() += 1;
        for face in link.incident_faces() {
            *self.endpoints.entry(asset.component(face)).or_default() += 1;
        }
        self.entries.insert(id, link);
        let mut add = |face, reverse| {
            let keys = self.outgoing.entry(face).or_default();
            let key = DirectedLink { id, reverse };
            keys.insert(keys.partition_point(|k| *k < key), key);
        };
        add(link.start.triangle, false);
        if link.declaration.link.bidirectional {
            add(link.end.triangle, true);
        }
        Ok(())
    }

    pub(super) fn remove_link(&mut self, id: OffMeshLinkId, asset: &NavMesh3dAsset) -> bool {
        self.policies.remove(&id);
        self.unavailable.remove(&id);
        self.unindex(id, asset).is_some()
    }

    // Moving a link only replaces spatial indices. Admission state belongs to the handle.
    pub(super) fn unindex(
        &mut self,
        id: OffMeshLinkId,
        asset: &NavMesh3dAsset,
    ) -> Option<ResolvedLink> {
        let link = self.entries.remove(&id)?;
        self.budget.remove(link.key(), link.incident_faces());
        let key = declaration_key(link.local_declaration(asset.source_to_local()));
        if let std::collections::hash_map::Entry::Occupied(mut count) =
            self.presented_keys.entry(key)
        {
            *count.get_mut() -= 1;
            if *count.get() == 0 {
                count.remove();
            }
        }
        for triangle in link.incident_faces() {
            let component = asset.component(triangle);
            let count = self
                .endpoints
                .get_mut(&component)
                .expect("registered endpoint");
            *count -= 1;
            if *count == 0 {
                self.endpoints.remove(&component);
            }
            if let Some(links) = self.outgoing.get_mut(&triangle) {
                links.retain(|key| key.id != id);
                if links.is_empty() {
                    self.outgoing.remove(&triangle);
                }
            }
        }
        Some(link)
    }

    pub(super) fn link(&self, id: OffMeshLinkId) -> Option<OffMeshLink3d> {
        self.entries.get(&id).map(|entry| entry.declaration.link)
    }

    pub(super) fn traverse(&self, key: DirectedLink) -> (OffMeshLink3d, Projection, Projection) {
        let ResolvedLink {
            declaration,
            start,
            end,
            ..
        } = self.entries[&key.id];
        let link = declaration.link;
        if key.reverse {
            (link, end, start)
        } else {
            (link, start, end)
        }
    }

    pub(super) fn links_from(&self, triangle: u32) -> impl Iterator<Item = DirectedLink> + '_ {
        self.outgoing
            .get(&triangle)
            .into_iter()
            .flatten()
            .copied()
            .filter(|key| {
                !self.policies.contains_key(&key.id) && !self.unavailable.contains(&key.id)
            })
    }
}

fn declaration_key(link: OffMeshLink3d) -> LinkKey<3> {
    LinkKey::new(
        [link.start, link.end].map(|point| (0, point.as_dvec3().to_array())),
        link.bidirectional,
        link.cost_multiplier,
        link.area,
        link.tag,
    )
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
        let search_goal = goal.map_or(destination, |goal| goal.position);
        let minimum = filter.minimum_cost(area_costs) * link_bound;
        let estimate = |position: DVec3| minimum * position.distance(search_goal);
        let mut queue = SearchQueue::default();
        queue.offer(
            ArrivalId::Start,
            0.0,
            estimate(start.position),
            ArrivalId::Start,
        );
        let mut partial = None;
        while let Some((id, cost)) = queue.pop() {
            let Projection { triangle, position } = match id {
                ArrivalId::Start => start,
                ArrivalId::Goal => {
                    return Some(Corridor {
                        arrivals: queue.trace(id),
                        end: goal?.position,
                        is_partial: false,
                    });
                }
                ArrivalId::Portal(edge) => Projection {
                    triangle: (edge / 3) as u32,
                    position: midpoint(&self.asset, edge),
                },
                ArrivalId::Link(key) => self.links.traverse(key).2,
            };
            let area_cost = filter.cost(self.areas[triangle as usize], area_costs);
            let cost_to = |point| cost + position.distance(point) * area_cost;
            if let Some(goal) = goal.filter(|goal| goal.triangle == triangle) {
                queue.offer(ArrivalId::Goal, cost_to(goal.position), 0.0, id);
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
                    queue.offer(
                        ArrivalId::Portal(portal),
                        cost_to(point),
                        estimate(point),
                        id,
                    );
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
                        cost_to(from.position) + crossing,
                        estimate(to.position),
                        id,
                    );
                }
            }
        }
        let ((_, _, id), point) = partial?;
        Some(Corridor {
            arrivals: queue.trace(id),
            end: point,
            is_partial: true,
        })
    }
}

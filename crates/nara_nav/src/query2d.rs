use std::{collections::HashMap, sync::Arc};

use glam::DVec2;
use nara_asset::{AssetProductRef, AssetServer, Assets, Handle};
use nara_core::Vec2;
use nara_ecs::{DetectChangesMut, Res, ResMut, Resource};

use crate::OffMeshLinkPolicy;
use crate::{
    NavBinding, NavBindingTarget, NavMesh2dAsset, NavMeshError, NavQueryFilter, NavReachability,
    OffMeshLinkId,
    asset::{LinkAnchor2d, ResolvedLink2d},
    search::{ArrivalId, DirectedLink, SearchQueue},
};

mod funnel;
pub(crate) mod surface;

pub use surface::{NavRaycastHit2d, NavRaycastOutcome2d};
use surface::{Projection, Triangle, walkable};

/// World-space XY waypoints and the off-mesh segments between them.
#[derive(Clone, Debug)]
pub struct NavPath2d {
    points: Vec<Vec2>,
    links: Vec<NavPathLink2d>,
    generation: Arc<()>,
}

impl PartialEq for NavPath2d {
    fn eq(&self, other: &Self) -> bool {
        self.points == other.points && self.links == other.links
    }
}

impl NavPath2d {
    pub(crate) fn active_link(&self, next: usize) -> Option<&NavPathLink2d> {
        let index = self
            .links
            .binary_search_by_key(&next.checked_sub(1)?, |link| link.start_index)
            .ok()?;
        self.links.get(index)
    }
    #[must_use]
    pub fn points(&self) -> &[Vec2] {
        &self.points
    }

    #[must_use]
    pub fn links(&self) -> &[NavPathLink2d] {
        &self.links
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NavPathLink2d {
    pub id: OffMeshLinkId,
    pub tag: u32,
    pub area: crate::NavAreaId,
    /// Index of the entry waypoint. The exit is the next waypoint.
    pub start_index: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NavPath2dResult {
    pub path: NavPath2d,
    /// The path ends at the closest reachable position to the goal.
    pub is_partial: bool,
}

/// Planar pathfinding over a cooked mesh, with weighted portals and directed links.
#[derive(Debug, Default, Resource)]
#[cfg_attr(feature = "rollback", derive(Clone))]
pub struct NavMesh2dQuery {
    mesh: Option<Arc<NavMesh2dAsset>>,
    links: Arc<HashMap<OffMeshLinkId, usize>>,
    outgoing: Arc<HashMap<u32, Vec<DirectedLink>>>,
    policies: HashMap<OffMeshLinkId, OffMeshLinkPolicy>,
    link_bound: f64,
    generation: Arc<()>,
    filter: NavQueryFilter,
    filter_revision: Arc<()>,
    binding: Option<NavBinding<NavMesh2dAsset>>,
    #[cfg(feature = "rollback")]
    rollback_digest: std::sync::OnceLock<[u8; 32]>,
}

impl NavMesh2dQuery {
    pub(crate) fn resolve_crossing(
        &self,
        saved: &crate::ActiveOffMeshLink2d,
        bound: bool,
        filter: &NavQueryFilter,
    ) -> Option<crate::traversal::Binding<DVec2>> {
        let mesh = self.mesh()?;
        let entry = |id: &OffMeshLinkId| {
            self.links
                .get(id)
                .map(|&index| &mesh.resolved_links()[index])
        };
        let ids = self.links.keys();
        let matches = |id: &OffMeshLinkId| {
            entry(id).is_some_and(|link| {
                let declaration = link.declaration;
                let point = |p: DVec2| p.as_vec2();
                saved.matches(
                    point(link.start.position),
                    point(link.end.position),
                    declaration.bidirectional,
                    declaration.tag,
                    declaration.area,
                )
            })
        };
        let id = saved.resolve_id(bound, entry(&saved.id).is_some(), ids.copied(), matches)?;
        let link = entry(&id)?;
        let point = |p: DVec2| p.as_vec2().as_dvec2();
        let mut anchors = [point(link.start.position), point(link.end.position)];
        if anchors[0].as_vec2() != saved.start {
            anchors.reverse();
        }
        let allowed = filter.area_mask.contains(saved.area)
            && [&link.start, &link.end].into_iter().all(|anchor| {
                anchor
                    .faces
                    .iter()
                    .any(|&face| walkable(mesh, face, filter))
            });
        Some(crate::traversal::Binding {
            id,
            anchors,
            allowed,
        })
    }

    /// Handles in registration order, including closed links. Use this to pair cooked
    /// declarations with fresh handles before restoring policy and agent records.
    #[must_use]
    pub fn off_mesh_link_ids(&self) -> Vec<OffMeshLinkId> {
        let mut ids: Vec<_> = self.links.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// Current policy for this query's handle, including links unavailable to planning.
    #[must_use]
    pub fn off_mesh_link_policy(&self, id: OffMeshLinkId) -> Option<OffMeshLinkPolicy> {
        self.links
            .contains_key(&id)
            .then(|| self.policies.get(&id).copied().unwrap_or_default())
    }

    /// Returns false for an unknown handle. Reopening can improve previously partial routes.
    pub fn set_off_mesh_link_policy(
        &mut self,
        id: OffMeshLinkId,
        policy: OffMeshLinkPolicy,
    ) -> bool {
        let Some(old) = self.off_mesh_link_policy(id) else {
            return false;
        };
        if old != policy {
            let policies = &mut self.policies;
            if policy == OffMeshLinkPolicy::Open {
                policies.remove(&id);
                self.filter_revision = Arc::new(());
            } else {
                policies.insert(id, policy);
            }
        }
        true
    }

    pub fn new(mesh: Arc<NavMesh2dAsset>) -> Result<Self, NavMeshError> {
        if mesh.triangle_areas().len() != mesh.triangles().len() {
            return Err(NavMeshError::InvalidAreaCount);
        }
        let mut nav = Self {
            link_bound: 1.0,
            ..Self::default()
        };
        let mut links = HashMap::new();
        let mut outgoing = HashMap::<_, Vec<_>>::new();
        for (index, link) in mesh.resolved_links().iter().enumerate() {
            let id = OffMeshLinkId::allocate()?;
            nav.link_bound = nav
                .link_bound
                .min(f64::from(link.declaration.cost_multiplier));
            links.insert(id, index);
            let mut add_direction = |anchor: &LinkAnchor2d, reverse| {
                for &face in anchor.faces.iter() {
                    outgoing
                        .entry(face)
                        .or_default()
                        .push(DirectedLink { id, reverse });
                }
            };
            add_direction(&link.start, false);
            if link.declaration.bidirectional {
                add_direction(&link.end, true);
            }
        }
        nav.links = Arc::new(links);
        nav.outgoing = Arc::new(outgoing);
        nav.mesh = Some(mesh);
        Ok(nav)
    }

    #[must_use]
    pub fn mesh(&self) -> Option<&NavMesh2dAsset> {
        self.mesh.as_deref()
    }

    /// Default area mask and cost overrides inherited by autonomous agents.
    #[must_use]
    pub fn filter(&self) -> &NavQueryFilter {
        &self.filter
    }

    pub fn set_filter(&mut self, filter: NavQueryFilter) {
        if self.filter != filter {
            self.filter = filter;
            self.filter_revision = Arc::new(());
        }
    }

    pub(crate) fn filter_revision(&self) -> &Arc<()> {
        &self.filter_revision
    }

    /// Follow a slot, including one that has not loaded yet. Keep the installed surface
    /// until a complete replacement can be published.
    pub fn bind_handle(&mut self, handle: Handle<NavMesh2dAsset>) {
        NavBinding::bind(&mut self.binding, NavBindingTarget::Handle(handle));
    }

    /// Follow the source-scoped product even before the asset server allocates its handle.
    pub fn bind_product(&mut self, product: AssetProductRef) {
        NavBinding::bind(&mut self.binding, NavBindingTarget::Product(product));
    }

    #[must_use]
    pub fn asset_binding(&self) -> Option<&NavBinding<NavMesh2dAsset>> {
        self.binding.as_ref()
    }

    #[must_use]
    pub fn last_reload_error(&self) -> Option<&NavMeshError> {
        self.binding.as_ref()?.last_reload_error.as_ref()
    }

    /// Bind and poll immediately. Unavailable products remain pending and rejected revisions
    /// keep returning the cached error until a new publication arrives.
    pub fn refresh_from_assets(
        &mut self,
        product: AssetProductRef,
        server: &AssetServer,
        assets: &Assets<NavMesh2dAsset>,
    ) -> Result<bool, NavMeshError> {
        self.bind_product(product);
        let changed = self.refresh_bound(server, assets);
        if self.binding.as_ref().is_some_and(|b| b.pending) {
            return Err(NavMeshError::NotResident(product));
        }
        if let Some(error) = self.last_reload_error() {
            return Err(error.clone());
        }
        Ok(changed)
    }

    fn refresh_bound(&mut self, server: &AssetServer, assets: &Assets<NavMesh2dAsset>) -> bool {
        let Some(binding) = &mut self.binding else {
            return false;
        };
        let (changed, candidate) = binding.poll(server, assets, Self::new);
        if let Some(mut candidate) = candidate {
            candidate.binding = self.binding.take();
            candidate.filter = std::mem::take(&mut self.filter);
            candidate.filter_revision = Arc::clone(&self.filter_revision);
            *self = candidate;
        }
        changed
    }

    /// Finds the nearest point on triangles whose area passes `filter`.
    #[must_use]
    pub fn closest_point(&self, point: Vec2, filter: &NavQueryFilter) -> Option<Vec2> {
        let mesh = self.mesh()?;
        mesh.surface_index()
            .project(point, f32::INFINITY, |id| {
                walkable(mesh, id, filter).then_some(true)
            })
            .map(|hit| hit.position.as_vec2())
    }

    /// Includes the edges of allowed triangles.
    #[must_use]
    pub fn contains_point(&self, point: Vec2, filter: &NavQueryFilter) -> bool {
        self.mesh().is_some_and(|mesh| {
            mesh.surface_index()
                .containing(point, |id| walkable(mesh, id, filter))
                .is_some()
        })
    }

    /// Finds a complete route between the projected start and goal.
    #[must_use]
    pub fn find_path(&self, start: Vec2, goal: Vec2, filter: &NavQueryFilter) -> Option<NavPath2d> {
        self.find_path_with_options(start, goal, f32::INFINITY, filter, false)
            .map(|result| result.path)
    }

    #[must_use]
    pub fn reachability(
        &self,
        start: Vec2,
        goal: Vec2,
        filter: &NavQueryFilter,
    ) -> NavReachability<NavPath2d> {
        if self.mesh.is_none() {
            return NavReachability::Unknown;
        }
        match self.find_path_with_options(start, goal, f32::INFINITY, filter, true) {
            Some(result) if result.is_partial => NavReachability::Partial(result.path),
            Some(result) => NavReachability::Reachable(result.path),
            None => NavReachability::Unreachable,
        }
    }

    /// Searches arrivals at indexed portal midpoints and link exits using area-weighted distance.
    /// Endpoints select the nearest face, preferring an allowed face when equally close. A
    /// partial path can end on a reachable face when the goal is excluded or beyond snap range.
    /// A snap distance of infinity projects endpoints at any distance.
    #[must_use]
    pub fn find_path_with_options(
        &self,
        start: Vec2,
        goal: Vec2,
        max_snap_distance: f32,
        filter: &NavQueryFilter,
        allow_partial: bool,
    ) -> Option<NavPath2dResult> {
        let mesh = self.mesh()?;
        if !goal.is_finite() {
            return None;
        }
        let project = |point| project_endpoint(mesh, point, max_snap_distance, filter);
        let start = project(start)?;
        let end = project(goal);
        if !allow_partial {
            let end = end?;
            if self.links.is_empty()
                && mesh.component_id(start.triangle) != mesh.component_id(end.triangle)
            {
                return None;
            }
        }

        let destination = goal.as_dvec2();
        let estimate_end = end.map_or(destination, |end| end.position);
        let lower_bound = filter.minimum_cost(mesh.costs()) * self.link_bound;
        let estimate = |position: DVec2| lower_bound * position.distance(estimate_end);
        let midpoint = |edge| {
            let [a, b] = mesh.edge(edge).map(Vec2::as_dvec2);
            (a + b) * 0.5
        };
        let mut queue = SearchQueue::default();
        queue.offer(
            ArrivalId::Start,
            0.0,
            estimate(start.position),
            ArrivalId::Start,
        );
        let mut partial = None;
        while let Some((id, cost)) = queue.pop() {
            let single;
            let (position, faces): (DVec2, &[u32]) = match id {
                ArrivalId::Start => {
                    single = [start.triangle];
                    (start.position, &single)
                }
                ArrivalId::Goal => {
                    return Some(NavPath2dResult {
                        path: self.make_path(mesh, start.position, queue.trace(id), end?.position),
                        is_partial: false,
                    });
                }
                ArrivalId::Portal(edge) => {
                    single = [(edge / 3) as u32];
                    (midpoint(edge), &single)
                }
                ArrivalId::Link(key) => {
                    let (_, _, to) = self.crossing(mesh, key);
                    (to.position, &to.faces)
                }
            };
            // All allowed destination faces share one link arrival and one crossing cost.
            // Expanding that arrival once avoids pairing every source face with every exit.
            for triangle in faces
                .iter()
                .copied()
                .filter(|&face| walkable(mesh, face, filter))
            {
                let area_cost = filter.cost(mesh.triangle_areas()[triangle as usize], mesh.costs());
                let cost_to = |point| cost + position.distance(point) * area_cost;
                if let Some(end) = end.filter(|end| end.triangle == triangle) {
                    queue.offer(ArrivalId::Goal, cost_to(end.position), 0.0, id);
                }
                if allow_partial {
                    let point = Triangle::new(mesh, triangle).closest(destination);
                    let score = (point.distance_squared(destination), cost_to(point), id);
                    if partial.as_ref().is_none_or(|(best, _)| score < *best) {
                        partial = Some((score, point));
                    }
                }
                for (side, &portal) in mesh.portals(triangle).iter().enumerate() {
                    if id == ArrivalId::Portal(triangle as usize * 3 + side) {
                        continue;
                    }
                    if let Some(portal) =
                        portal.filter(|edge| walkable(mesh, (edge / 3) as u32, filter))
                    {
                        let point = midpoint(portal);
                        queue.offer(
                            ArrivalId::Portal(portal),
                            cost_to(point),
                            estimate(point),
                            id,
                        );
                    }
                }
                for &key in self.outgoing.get(&triangle).into_iter().flatten() {
                    if self.policies.contains_key(&key.id) {
                        continue;
                    }
                    let (link, from, to) = self.crossing(mesh, key);
                    let area = link.declaration.area;
                    if filter.area_mask.contains(area) {
                        let crossing = from.position.distance(to.position)
                            * f64::from(link.declaration.cost_multiplier)
                            * filter.cost(area, mesh.costs());
                        queue.offer(
                            ArrivalId::Link(key),
                            cost_to(from.position) + crossing,
                            estimate(to.position),
                            id,
                        );
                    }
                }
            }
        }
        let ((_, _, id), point) = partial?;
        Some(NavPath2dResult {
            path: self.make_path(mesh, start.position, queue.trace(id), point),
            is_partial: true,
        })
    }

    #[must_use]
    pub fn is_path_current(&self, path: &NavPath2d) -> bool {
        Arc::ptr_eq(&self.generation, &path.generation)
    }

    pub(crate) fn remaining_links_open(&self, path: &NavPath2d, next: usize, active: bool) -> bool {
        self.policies.is_empty()
            || path
                .links
                .iter()
                // A later restriction can be repaired safely after the current landing.
                .filter(|m| m.start_index + 1 >= next && (!active || m.start_index + 1 == next))
                .all(|m| {
                    self.policies
                        .get(&m.id)
                        .is_none_or(|policy| policy.permits(active && m.start_index + 1 == next))
                })
    }

    pub(crate) fn remaining_is_open(
        &self,
        path: &NavPath2d,
        next: usize,
        position: DVec2,
        filter: &NavQueryFilter,
    ) -> bool {
        let Some(mesh) = self.mesh().filter(|_| self.is_path_current(path)) else {
            return false;
        };

        if next >= path.points.len() {
            return true;
        }
        if next == 0
            && surface::published_projection(mesh, path.points[0].as_dvec2(), filter).is_none()
        {
            return false;
        }
        let mut position = if next == 0 {
            path.points[0].as_dvec2()
        } else {
            position
        };
        for (index, &waypoint) in path.points.iter().enumerate().skip(next.max(1)) {
            let waypoint = waypoint.as_dvec2();
            let open = match path
                .links
                .binary_search_by_key(&(index - 1), |link| link.start_index)
            {
                Ok(link) => {
                    let link = &mesh.resolved_links()[self.links[&path.links[link].id]];
                    filter.area_mask.contains(link.declaration.area)
                        && [&link.start, &link.end].into_iter().all(|anchor| {
                            anchor
                                .faces
                                .iter()
                                .any(|&face| walkable(mesh, face, filter))
                        })
                }
                Err(_) => surface::segment_is_open(mesh, position, waypoint, filter),
            };
            if !open {
                return false;
            }
            position = waypoint;
        }
        true
    }

    pub(crate) fn generation(&self) -> &Arc<()> {
        &self.generation
    }

    pub(crate) fn can_project_start(
        &self,
        point: Vec2,
        snap: f32,
        filter: &NavQueryFilter,
    ) -> bool {
        self.mesh()
            .is_some_and(|mesh| project_endpoint(mesh, point, snap, filter).is_some())
    }

    fn crossing<'a>(
        &self,
        mesh: &'a NavMesh2dAsset,
        key: DirectedLink,
    ) -> (&'a ResolvedLink2d, &'a LinkAnchor2d, &'a LinkAnchor2d) {
        let link = &mesh.resolved_links()[self.links[&key.id]];
        if key.reverse {
            (link, &link.end, &link.start)
        } else {
            (link, &link.start, &link.end)
        }
    }

    fn make_path(
        &self,
        mesh: &NavMesh2dAsset,
        start: DVec2,
        route: Vec<ArrivalId>,
        end: DVec2,
    ) -> NavPath2d {
        let mut path = NavPath2d {
            points: vec![start.as_vec2()],
            links: Vec::new(),
            generation: Arc::clone(&self.generation),
        };
        let mut portals = Vec::new();
        let mut section_start = start;
        for entry in route {
            match entry {
                ArrivalId::Portal(edge) => portals.push(mesh.edge(edge).map(Vec2::as_dvec2)),
                ArrivalId::Link(key) => {
                    let (link, from, to) = self.crossing(mesh, key);
                    funnel::append(&mut path.points, &portals, section_start, from.position);
                    path.links.push(NavPathLink2d {
                        id: key.id,
                        tag: link.declaration.tag,
                        area: link.declaration.area,
                        start_index: path.points.len() - 1,
                    });
                    path.points.push(to.position.as_vec2());
                    section_start = to.position;
                    portals.clear();
                }
                ArrivalId::Start | ArrivalId::Goal => {}
            }
        }
        funnel::append(&mut path.points, &portals, section_start, end);
        path
    }
}

fn project_endpoint(
    mesh: &NavMesh2dAsset,
    point: Vec2,
    snap: f32,
    filter: &NavQueryFilter,
) -> Option<Projection> {
    mesh.surface_index()
        .project(point, snap, |id| Some(walkable(mesh, id, filter)))
        .filter(|hit| walkable(mesh, hit.triangle, filter))
}

pub(crate) fn refresh_bound_mesh(
    mut query: ResMut<NavMesh2dQuery>,
    server: Res<AssetServer>,
    assets: Res<Assets<NavMesh2dAsset>>,
    #[cfg(feature = "rollback")] pinned: Option<Res<crate::rollback::PinnedAssetBindings>>,
) {
    #[cfg(feature = "rollback")]
    if pinned.is_some() {
        return;
    }
    if query
        .bypass_change_detection()
        .refresh_bound(&server, &assets)
    {
        query.set_changed();
    }
}

#[cfg(feature = "rollback")]
mod rollback;

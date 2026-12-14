use std::{collections::HashMap, sync::Arc};

use glam::DVec2;
use nara_asset::{AssetProductRef, AssetServer, AssetSlotRevision, Assets, Handle};
use nara_core::Vec2;
use nara_ecs::{DetectChangesMut, Res, ResMut, Resource};

use crate::{
    NavMesh2dAsset, NavMeshError, NavQueryFilter, NavReachability, OffMeshLinkId,
    asset::{AssetBinding, LinkAnchor2d, ResolvedLink2d},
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
    link_bound: f64,
    generation: Arc<()>,
    binding: Option<AssetBinding>,
    bound_handle: Option<(Handle<NavMesh2dAsset>, Option<AssetSlotRevision>)>,
    #[cfg(feature = "rollback")]
    rollback_digest: std::sync::OnceLock<[u8; 32]>,
}

impl NavMesh2dQuery {
    pub fn new(mesh: Arc<NavMesh2dAsset>) -> Result<Self, NavMeshError> {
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

    /// Follows a typed asset slot. The plugin installs the mesh when it is resident and
    /// refreshes it on publication. Unavailable or invalid replacements keep the current mesh.
    pub fn bind_handle(&mut self, handle: Handle<NavMesh2dAsset>) {
        if self
            .bound_handle
            .as_ref()
            .is_none_or(|(bound, _)| *bound != handle)
        {
            self.bound_handle = Some((handle, None));
        }
        self.binding = None;
    }

    fn refresh_handle(&mut self, assets: &Assets<NavMesh2dAsset>) -> Result<bool, NavMeshError> {
        let Some((handle, previous)) = &self.bound_handle else {
            return Ok(false);
        };
        let Some(asset) = assets.get(*handle) else {
            return Ok(false);
        };
        let revision = assets.slot_revision(*handle);
        if previous.as_ref() == Some(&revision) {
            return Ok(false);
        }
        let mut replacement = Self::new(Arc::new(asset.clone()))?;
        replacement.bound_handle = Some((*handle, Some(revision)));
        *self = replacement;
        Ok(true)
    }

    /// Refreshes a resident product. Missing products leave the current surface usable.
    /// [`crate::Nav2dPlugin`] observes subsequent publications for a bound query.
    pub fn refresh_from_assets(
        &mut self,
        product: AssetProductRef,
        server: &AssetServer,
        assets: &Assets<NavMesh2dAsset>,
    ) -> Result<bool, NavMeshError> {
        let handle = server
            .get_product_handle(product)
            .ok_or(NavMeshError::NotResident(product))?;
        let asset = assets
            .get(handle)
            .ok_or(NavMeshError::NotResident(product))?;
        let revision = assets.slot_revision(handle);
        if self
            .binding
            .as_ref()
            .is_some_and(|binding| binding.product == product && binding.revision == revision)
        {
            return Ok(false);
        }
        let mut replacement = Self::new(Arc::new(asset.clone()))?;
        replacement.binding = Some(AssetBinding { product, revision });
        *self = replacement;
        Ok(true)
    }

    #[must_use]
    pub fn asset_binding(&self) -> Option<(AssetProductRef, &AssetSlotRevision)> {
        self.binding
            .as_ref()
            .map(|binding| (binding.product, &binding.revision))
    }

    fn refresh_bound(
        &mut self,
        server: &AssetServer,
        assets: &Assets<NavMesh2dAsset>,
    ) -> Result<bool, NavMeshError> {
        if let Some((product, _)) = self.asset_binding() {
            self.refresh_from_assets(product, server, assets)
        } else {
            self.refresh_handle(assets)
        }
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
        .is_ok_and(|changed| changed)
    {
        query.set_changed();
    }
}

#[cfg(feature = "rollback")]
mod rollback;

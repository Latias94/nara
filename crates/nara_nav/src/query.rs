use std::sync::Arc;

use glam::{DVec2, DVec3, Vec3Swizzles};
use nara_core::Vec3;
use nara_ecs::Resource;
use nara_scene::WorldOriginOffset3d;
use rstar::{AABB, PointDistance, RTree, RTreeObject};

use crate::OffMeshLinkPolicy;
use crate::{
    NavAreaId, NavAreaMask, NavBinding, NavMesh3dAsset, NavMeshError, NavReachability,
    asset::LinkKey,
    filter::{NavQueryError, NavQueryFilter, OffMeshLink3d, OffMeshLinkId},
    search::ArrivalId,
    tiled::{NavTileRevision, query::TiledCorridor},
};

mod binding;
mod corridor;
pub(crate) mod funnel;
mod motion;
#[cfg(feature = "rollback")]
mod rollback;
mod surface;

pub(crate) use binding::refresh_bound_mesh;
use corridor::{Corridor, OffMeshLinks};
pub(crate) use surface::{Carve, horizontal_rounding, signed_distance};
pub use surface::{NavRaycastHit3d, NavRaycastOutcome3d};

/// Terrain-height waypoints and any off-mesh crossings between them.
#[derive(Clone, Debug, PartialEq)]
pub struct NavPath3d {
    points: Vec<Vec3>,
    source_points: Arc<[DVec3]>,
    suffix_lengths: Arc<[f64]>,
    source_to_local: DVec3,
    links: Vec<NavPathLink3d>,
    triangles: Vec<u32>,
    surface_generation: Arc<()>,
    tile_corridor: Vec<NavTileRevision>,
    tiled: Option<TiledCorridor>,
}

impl NavPath3d {
    /// Convert a retained path into the new local coordinate basis after a world rebase.
    pub fn translate_origin(&mut self, translation: Vec3) {
        self.source_to_local += translation.as_dvec3();
        for (point, source) in self.points.iter_mut().zip(self.source_points.iter()) {
            *point = (*source + self.source_to_local).as_vec3();
        }
    }

    #[must_use]
    pub fn points(&self) -> &[Vec3] {
        &self.points
    }

    pub(crate) fn first_face(&self) -> Option<u32> {
        self.triangles.first().copied()
    }

    pub(crate) fn waypoint(&self, index: usize) -> Option<DVec3> {
        self.source_points
            .get(index)
            .map(|&point| point + self.source_to_local)
    }

    pub(crate) fn active_link(&self, next: usize) -> Option<&NavPathLink3d> {
        let entry = next.checked_sub(1)?;
        let index = self
            .links
            .binary_search_by_key(&entry, |link| link.start_index)
            .ok()?;
        self.links.get(index)
    }

    pub(crate) fn route_distance(&self, next: usize, position: DVec3) -> f64 {
        self.source_points.get(next).map_or(0.0, |&point| {
            (position - self.source_to_local).distance(point) + self.suffix_lengths[next]
        })
    }

    /// The off-mesh segments, in travel order. Each uses two consecutive waypoints.
    #[must_use]
    pub fn links(&self) -> &[NavPathLink3d] {
        &self.links
    }

    /// Published revisions of the distinct tiles along the corridor, in first-visit order.
    #[must_use]
    pub fn tile_corridor(&self) -> &[NavTileRevision] {
        &self.tile_corridor
    }

    pub(crate) fn tiled(
        source_points: Vec<DVec3>,
        source_to_local: DVec3,
        identity: Arc<()>,
        corridor: Vec<NavTileRevision>,
        tiled: TiledCorridor,
        links: Vec<NavPathLink3d>,
    ) -> Self {
        Self {
            points: local_waypoints(&source_points, source_to_local),
            suffix_lengths: suffix_lengths(&source_points),
            source_points: source_points.into(),
            source_to_local,
            links,
            triangles: Vec::new(),
            surface_generation: identity,
            tile_corridor: corridor,
            tiled: Some(tiled),
        }
    }

    pub(crate) fn belongs_to(&self, identity: &Arc<()>) -> bool {
        Arc::ptr_eq(&self.surface_generation, identity)
    }

    pub(crate) fn tiled_corridor(&self) -> Option<&TiledCorridor> {
        self.tiled.as_ref()
    }
}

/// A directed off-mesh crossing in a returned path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NavPathLink3d {
    pub id: OffMeshLinkId,
    pub tag: u32,
    pub area: crate::NavAreaId,
    /// Index of the entry waypoint in [`NavPath3d::points`]. The exit is the next waypoint.
    pub start_index: usize,
    pub reverse: bool,
    pub revision: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NavPath3dResult {
    pub path: NavPath3d,
    /// The last waypoint is the closest reachable position to the requested goal.
    pub is_partial: bool,
}

/// Any-angle navigation over a cooked 3D mesh. Endpoint heights distinguish overlapping floors.
/// Indexed portals and explicit links connect the surfaces. The query starts with cooked areas
/// and links. Runtime edits and obstacle carves belong to the query.
#[derive(Debug, Default, Resource)]
#[cfg_attr(feature = "rollback", derive(Clone))]
#[component(on_insert = crate::origin::sync_inserted_query)]
pub struct NavMesh3dQuery {
    surface: Option<SurfaceQuery>,
    motions: crate::traversal::Motions<DVec3>,
    binding: Option<NavBinding<NavMesh3dAsset>>,
    source_to_local: DVec3,
    filter: NavQueryFilter,
    revision: Arc<()>,
    removal_revision: RemovalRevision,
    // A snapshot can fork at any deletion. Retain identities only until the next addition.
    removal_ancestors: Vec<Arc<()>>,
    carve_revision: Arc<()>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct RemovalRevision {
    pub(crate) token: Arc<()>,
    depth: usize,
}

#[derive(Debug)]
#[cfg_attr(feature = "rollback", derive(Clone))]
struct SurfaceQuery {
    asset: Arc<NavMesh3dAsset>,
    links: OffMeshLinks,
    authored: std::collections::BTreeMap<OffMeshLinkId, LinkDeclaration>,
    generation: Arc<()>,
    areas: Vec<NavAreaId>,
    carved: Vec<bool>,
    carves: Vec<Carve>,
}

impl NavMesh3dQuery {
    /// Matches this query to the active world origin without changing geometry or path identity.
    /// A world with an origin resource automatically synchronizes inserted queries. Use this
    /// explicitly when querying a standalone value in a rebased coordinate system.
    pub fn sync_world_origin(&mut self, origin: &WorldOriginOffset3d) {
        self.set_source_to_local(-DVec3::from_array(origin.accumulated_offset));
    }

    pub(crate) fn set_source_to_local(&mut self, translation: DVec3) -> bool {
        if self.source_to_local == translation {
            return false;
        }
        self.source_to_local = translation;
        if let Some(surface) = &mut self.surface {
            Arc::make_mut(&mut surface.asset).set_source_to_local(translation);
            surface.links.set_presentation_basis(translation);
        }
        true
    }

    pub(crate) fn source_to_local(&self) -> DVec3 {
        self.source_to_local
    }

    pub(crate) fn resolve_crossing(
        &self,
        saved: &crate::ActiveOffMeshLink3d,
        bound: bool,
        filter: &NavQueryFilter,
    ) -> Option<crate::traversal::Binding<DVec3>> {
        let surface = self.surface.as_ref()?;
        let entry = |id: &OffMeshLinkId| surface.links.entries.get(id);
        let ids = surface.links.entries.keys();
        let matches = |id: &OffMeshLinkId| {
            entry(id).is_some_and(|link| {
                let declaration = link.declaration.link;
                let point = |p: DVec3| (p + self.source_to_local).as_vec3();
                let [start, end] = self
                    .in_transit(*id)
                    .map(|points| points.map(DVec3::as_vec3))
                    .unwrap_or_else(|| [point(link.start.position), point(link.end.position)]);
                saved.matches(
                    start,
                    end,
                    declaration.bidirectional,
                    declaration.tag,
                    declaration.area,
                )
            })
        };
        let id = saved.resolve_id(bound, entry(&saved.id).is_some(), ids.copied(), matches)?;
        let link = entry(&id)?;
        // A compact record cannot distinguish the two directions if both
        // endpoints round to the same public coordinate after a rebase.
        if !bound && saved.start == saved.end && link.declaration.link.bidirectional {
            return None;
        }
        let point = |p: DVec3| p + self.source_to_local;
        let mut anchors = self
            .in_transit(id)
            .unwrap_or_else(|| [point(link.start.position), point(link.end.position)]);
        let reverse = anchors[0].as_vec3() != saved.start;
        if reverse {
            anchors.reverse();
        }
        let allowed = filter.area_mask.contains(saved.area)
            && [&link.start, &link.end]
                .into_iter()
                .all(|anchor| surface.walkable(anchor.triangle, filter));
        Some(crate::traversal::Binding {
            id,
            reverse,
            anchors,
            allowed,
        })
    }

    /// Handles in registration order, including closed links. Use this to pair cooked
    /// declarations with fresh handles before restoring policy and agent records.
    #[must_use]
    pub fn off_mesh_link_ids(&self) -> Vec<OffMeshLinkId> {
        let mut ids: Vec<_> = self
            .surface
            .iter()
            .flat_map(|s| s.links.entries.keys().copied())
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Current policy for this query's handle, including links unavailable to planning.
    #[must_use]
    pub fn off_mesh_link_policy(&self, id: OffMeshLinkId) -> Option<OffMeshLinkPolicy> {
        let links = &self.surface.as_ref()?.links;
        links
            .entries
            .contains_key(&id)
            .then(|| links.policies.get(&id).copied().unwrap_or_default())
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
            let Some(surface) = self.surface.as_mut() else {
                return false;
            };
            let policies = &mut surface.links.policies;
            if policy == OffMeshLinkPolicy::Open {
                policies.remove(&id);
                self.removal_ancestors.clear();
                self.removal_revision = RemovalRevision::default();
            } else {
                policies.insert(id, policy);
            }
        }
        true
    }

    pub fn new(asset: Arc<NavMesh3dAsset>) -> Result<Self, NavMeshError> {
        if asset.triangle_areas().len() != asset.triangles().len() {
            return Err(NavMeshError::InvalidAreaCount);
        }
        let source_to_local = asset.source_to_local();
        let surface = SurfaceQuery::new(asset)?;
        let motions = surface
            .authored
            .keys()
            .copied()
            .zip(surface.asset.traversal_kinds())
            .filter(|(_, kind)| *kind != crate::NavTraversalKind::Linear)
            .map(|(id, kind)| {
                (
                    id,
                    crate::traversal::LinkMotion {
                        kind,
                        ..Default::default()
                    },
                )
            })
            .collect();
        Ok(Self {
            motions,
            surface: Some(surface),
            source_to_local,
            ..Self::default()
        })
    }

    #[must_use]
    pub fn mesh(&self) -> Option<&NavMesh3dAsset> {
        self.surface.as_ref().map(|surface| surface.asset.as_ref())
    }

    #[must_use]
    pub fn filter(&self) -> &NavQueryFilter {
        &self.filter
    }

    /// Sets the default for queries and autonomous steering. Explicit filters can override it.
    pub fn set_filter(&mut self, filter: NavQueryFilter) {
        if self.filter != filter {
            self.filter = filter;
            self.revision = Arc::new(());
        }
    }

    /// Labels a triangle using its index in [`NavMesh3dAsset::triangles`].
    pub fn set_triangle_area(
        &mut self,
        triangle: u32,
        area: NavAreaId,
    ) -> Result<(), NavQueryError> {
        if !NavAreaMask::ALL.contains(area) {
            return Err(NavQueryError::InvalidArea(area));
        }
        let surface = self.surface.as_mut().ok_or(NavQueryError::NoMesh)?;
        let current = surface
            .areas
            .get_mut(triangle as usize)
            .ok_or(NavQueryError::InvalidTriangle(triangle))?;
        if *current != area {
            *current = area;
            self.revision = Arc::new(());
        }
        Ok(())
    }

    /// Projects both anchors onto the base mesh in 3D. Each direction can be used while its
    /// anchors and area pass the route's filter and current carves.
    pub fn add_off_mesh_link(
        &mut self,
        link: OffMeshLink3d,
        max_snap_distance: f32,
    ) -> Result<OffMeshLinkId, NavQueryError> {
        link.validate()?;
        let surface = self.surface.as_mut().ok_or(NavQueryError::NoMesh)?;
        if surface.links.contains_declaration(link) {
            return Err(NavQueryError::DuplicateLink);
        }
        let link = LinkDeclaration {
            link,
            max_snap_distance,
        }
        .resolve(surface.asset.surface_index(), self.source_to_local)?;
        let id = surface.links.add_link(link, &surface.asset)?;
        // Start a new deletion lineage. Filter and area revisions stay independent
        // so steering can distinguish unreachable links from global changes.
        self.removal_ancestors.clear();
        self.removal_revision = RemovalRevision::default();
        Ok(id)
    }

    /// Removes both directions of a registered link and reports whether it existed.
    pub fn remove_off_mesh_link(&mut self, id: OffMeshLinkId) -> bool {
        let removed = self.surface.as_mut().is_some_and(|surface| {
            surface.authored.remove(&id);
            surface.links.remove_link(id, &surface.asset)
        });
        if removed {
            self.motions.remove(&id);
            // Deleting an edge cannot improve another route. Check only remaining handles.
            self.removal_ancestors
                .push(std::mem::take(&mut self.removal_revision.token));
            self.removal_revision.depth = self.removal_ancestors.len();
        }
        removed
    }

    /// Projects in 3D onto the closest walkable triangle within `max_distance` scene units.
    #[must_use]
    pub fn project(&self, point: Vec3, max_distance: f32) -> Option<Vec3> {
        self.project_with_filter(point, max_distance, &self.filter)
    }

    #[must_use]
    pub fn project_with_filter(
        &self,
        point: Vec3,
        max_distance: f32,
        filter: &NavQueryFilter,
    ) -> Option<Vec3> {
        let surface = self.surface.as_ref()?;
        surface
            .asset
            .surface_index()
            .project(
                point.as_dvec3() - self.source_to_local,
                max_distance,
                |id| surface.walkable(id, filter).then_some(true),
            )
            .map(|projection| surface.asset.local_point(projection.position))
    }

    /// Finds a complete path under the default filter. Its last point is the projected goal.
    #[must_use]
    pub fn find_path(&self, start: Vec3, goal: Vec3, max_snap_distance: f32) -> Option<NavPath3d> {
        self.find_path_with_options(start, goal, max_snap_distance, &self.filter, false)
            .map(|result| result.path)
    }

    /// Distinguishes complete and partial paths, an unreachable start, and an absent mesh.
    #[must_use]
    pub fn reachability(
        &self,
        start: Vec3,
        goal: Vec3,
        max_snap_distance: f32,
    ) -> NavReachability<NavPath3d> {
        self.reachability_with_filter(start, goal, max_snap_distance, &self.filter)
    }

    #[must_use]
    pub fn reachability_with_filter(
        &self,
        start: Vec3,
        goal: Vec3,
        max_snap_distance: f32,
        filter: &NavQueryFilter,
    ) -> NavReachability<NavPath3d> {
        if self.surface.is_none() {
            return NavReachability::Unknown;
        }
        match self.find_path_with_options(start, goal, max_snap_distance, filter, true) {
            Some(result) if result.is_partial => NavReachability::Partial(result.path),
            Some(result) => NavReachability::Reachable(result.path),
            None => NavReachability::Unreachable,
        }
    }

    /// Returns the lowest-index walkable triangle inaccessible from `start` under the default
    /// filter. Follows portals and directed links without building a separate path to each face.
    /// An excluded or carved start reaches no triangles.
    pub fn first_unreachable_triangle(&self, start: u32) -> Result<Option<u32>, NavQueryError> {
        let surface = self.surface.as_ref().ok_or(NavQueryError::NoMesh)?;
        if start as usize >= surface.areas.len() {
            return Err(NavQueryError::InvalidTriangle(start));
        }
        Ok(surface.first_unreachable_triangle(start, &self.filter))
    }

    /// Searches portal midpoints and link anchors by weighted 3D distance, then pulls a
    /// height-aware path through that corridor. Walking legs use the area of the current
    /// triangle. Each link uses its area cost times its own multiplier.
    ///
    /// Endpoints select the closest triangle in 3D within `max_snap_distance`, preferring a
    /// walkable triangle at equal distance. The start must be walkable. With `allow_partial`, an
    /// unreachable goal (including one outside snap range) selects the closest point to the
    /// requested goal, measured in 3D over all reachable triangles. Ties favor lower route cost.
    #[must_use]
    pub fn find_path_with_options(
        &self,
        start: Vec3,
        goal: Vec3,
        max_snap_distance: f32,
        filter: &NavQueryFilter,
        allow_partial: bool,
    ) -> Option<NavPath3dResult> {
        self.find_path_precise(
            start.as_dvec3(),
            goal.as_dvec3(),
            max_snap_distance,
            filter,
            allow_partial,
        )
    }

    pub(crate) fn find_path_precise(
        &self,
        start: DVec3,
        goal: DVec3,
        max_snap_distance: f32,
        filter: &NavQueryFilter,
        allow_partial: bool,
    ) -> Option<NavPath3dResult> {
        let surface = self.surface.as_ref()?;
        let start = start - self.source_to_local;
        let goal = goal - self.source_to_local;
        if !goal.is_finite() {
            return None;
        }
        let preference = |id| Some(surface.walkable(id, filter));
        let index = surface.asset.surface_index();
        let start = surface.path_start(start, max_snap_distance, filter)?;
        let snapped_goal = index
            .project(goal, max_snap_distance, preference)
            .filter(|goal| surface.walkable(goal.triangle, filter));
        let corridor = surface.corridor(start, snapped_goal, goal, filter, allow_partial)?;
        Some(surface.make_path(start, corridor, &self.motions))
    }

    pub(crate) fn revision(&self) -> &Arc<()> {
        &self.revision
    }

    pub(crate) fn carve_revision(&self) -> &Arc<()> {
        &self.carve_revision
    }

    pub(crate) fn removal_revision(&self) -> &RemovalRevision {
        &self.removal_revision
    }

    pub(crate) fn isolated_route(&self, path: &NavPath3d) -> bool {
        self.surface.as_ref().is_some_and(|surface| {
            surface.owns_path(path)
                && path.links.is_empty()
                && path
                    .first_face()
                    .is_some_and(|face| !surface.links.touches(surface.asset.component(face)))
        })
    }

    pub(crate) fn only_removed_since(&self, previous: &RemovalRevision) -> bool {
        self.removal_ancestors
            .get(previous.depth)
            .is_some_and(|token| Arc::ptr_eq(token, &previous.token))
    }

    pub(crate) fn can_project_start(
        &self,
        point: DVec3,
        snap: f32,
        filter: &NavQueryFilter,
    ) -> bool {
        self.surface.as_ref().is_some_and(|surface| {
            surface
                .path_start(point - self.source_to_local, snap, filter)
                .is_some()
        })
    }

    /// Checks whether a path belongs to this mesh generation and all its link handles still
    /// exist. Area filters and carves can change walkability within a mesh generation.
    #[must_use]
    pub fn is_path_current(&self, path: &NavPath3d) -> bool {
        self.surface.as_ref().is_some_and(|surface| {
            surface.owns_path(path)
                && path
                    .links
                    .iter()
                    .all(|link| self.off_mesh_link_revision(link.id) == Some(link.revision))
        })
    }

    pub(crate) fn has_restrictions(&self) -> bool {
        self.surface
            .as_ref()
            .is_some_and(|s| !s.links.policies.is_empty())
    }

    pub(crate) fn remaining_links_open(
        &self,
        path: &NavPath3d,
        active: bool,
        next: usize,
        filter: &NavQueryFilter,
    ) -> bool {
        path.links
            .iter()
            .filter(|link| link.start_index + 1 >= next)
            .all(|marker| {
                self.off_mesh_link_revision(marker.id) == Some(marker.revision)
                    && self
                        .surface
                        .as_ref()
                        .filter(|surface| {
                            // Defer restrictions on later spans until the current landing.
                            (active && marker.start_index + 1 > next)
                                || surface
                                    .links
                                    .policies
                                    .get(&marker.id)
                                    .is_none_or(|policy| policy.permits(active))
                        })
                        .and_then(|surface| surface.links.link(marker.id))
                        .is_some_and(|link| filter.area_mask.contains(link.area))
            })
    }

    pub(crate) fn route_is_open(
        &self,
        path: &NavPath3d,
        active: bool,
        next: usize,
        position: DVec3,
        filter: &NavQueryFilter,
    ) -> bool {
        let Some(surface) = self
            .surface
            .as_ref()
            .filter(|surface| surface.owns_path(path))
        else {
            return false;
        };
        // A vertical ray from a crossing can land on an unrelated floor. The directed
        // takeoff and landing faces are consecutive entries in the original corridor.
        let first = if let Some(marker) = path.active_link(next) {
            let Some(link) = surface.links.entries.get(&marker.id) else {
                return false;
            };
            let mut faces = [link.start.triangle, link.end.triangle];
            if path.source_points[marker.start_index] == link.end.position {
                faces.reverse();
            }
            path.triangles
                .windows(2)
                .position(|pair| pair == faces)
                .unwrap_or(0)
        } else {
            let current = surface.vertical_projection(position, filter);
            if current.is_some_and(|point| !surface.walkable(point.triangle, filter)) {
                return false;
            }
            current
                .and_then(|point| path.triangles.iter().position(|&id| id == point.triangle))
                .unwrap_or(0)
        };
        path.triangles[first..]
            .iter()
            .all(|&id| surface.walkable(id, filter))
            && self.remaining_links_open(path, active, next, filter)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Projection {
    pub(crate) position: DVec3,
    pub(crate) triangle: u32,
}

impl SurfaceQuery {
    fn path_start(&self, point: DVec3, snap: f32, filter: &NavQueryFilter) -> Option<Projection> {
        self.asset
            .surface_index()
            .project(point, snap, |id| Some(self.walkable(id, filter)))
            .filter(|hit| self.walkable(hit.triangle, filter))
    }

    fn new(asset: Arc<NavMesh3dAsset>) -> Result<Self, NavQueryError> {
        let mut links = OffMeshLinks::default();
        let mut authored = std::collections::BTreeMap::new();
        for &link in asset.resolved_links() {
            let id = links.add_link(link, &asset)?;
            authored.insert(id, link.declaration);
        }
        Ok(Self {
            areas: asset.triangle_areas().to_vec(),
            carved: vec![false; asset.triangles().len()],
            carves: Vec::new(),
            generation: Arc::new(()),
            asset,
            authored,
            links,
        })
    }

    fn owns_path(&self, path: &NavPath3d) -> bool {
        path.belongs_to(&self.generation)
    }

    fn walkable(&self, index: u32, filter: &NavQueryFilter) -> bool {
        !self.carved[index as usize] && filter.area_mask.contains(self.areas[index as usize])
    }

    fn triangle(&self, index: u32) -> SurfaceTriangle {
        SurfaceTriangle::new(&self.asset, index)
    }

    fn make_path(
        &self,
        start: Projection,
        corridor: Corridor,
        motions: &crate::traversal::Motions<DVec3>,
    ) -> NavPath3dResult {
        let mut points = vec![start.position];
        let mut triangles = vec![start.triangle];
        let mut links = Vec::new();
        let mut portals = Vec::new();
        let mut section_start = start.position;
        for arrival in corridor.arrivals {
            match arrival {
                ArrivalId::Portal(edge) => {
                    let points = self
                        .asset
                        .edge(edge)
                        .map(|id| self.asset.source_vertices()[id as usize]);
                    portals.push(funnel::PortalEdge::shared(points));
                    triangles.push((edge / 3) as u32);
                }
                ArrivalId::Link(key) => {
                    let (link, from, to) = self.links.traverse(key);
                    points.extend(
                        funnel::pull(&portals, section_start, from.position)
                            .into_iter()
                            .skip(1),
                    );
                    links.push(NavPathLink3d {
                        id: key.id,
                        reverse: key.reverse,
                        revision: motions.get(&key.id).map_or(0, |m| m.revision),
                        tag: link.tag,
                        area: link.area,
                        start_index: points.len() - 1,
                    });
                    points.push(to.position);
                    triangles.push(to.triangle);
                    section_start = to.position;
                    portals.clear();
                }
                ArrivalId::Start | ArrivalId::Goal => {}
            }
        }
        points.extend(
            funnel::pull(&portals, section_start, corridor.end)
                .into_iter()
                .skip(1),
        );
        NavPath3dResult {
            path: NavPath3d {
                points: local_waypoints(&points, self.asset.source_to_local()),
                suffix_lengths: suffix_lengths(&points),
                source_points: points.into(),
                source_to_local: self.asset.source_to_local(),
                links,
                triangles,
                surface_generation: Arc::clone(&self.generation),
                tile_corridor: Vec::new(),
                tiled: None,
            },
            is_partial: corridor.is_partial,
        }
    }
}

fn suffix_lengths(points: &[DVec3]) -> Arc<[f64]> {
    let mut lengths = vec![0.0; points.len()];
    for (index, pair) in points.windows(2).enumerate().rev() {
        lengths[index] = pair[0].distance(pair[1]) + lengths[index + 1];
    }
    lengths.into()
}

fn local_waypoints(points: &[DVec3], source_to_local: DVec3) -> Vec<Vec3> {
    points
        .iter()
        .map(|point| (*point + source_to_local).as_vec3())
        .collect()
}

/// An authored 3D off-mesh link and its allowed endpoint projection distance.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LinkDeclaration {
    pub link: OffMeshLink3d,
    pub max_snap_distance: f32,
}

impl LinkDeclaration {
    pub(crate) fn resolve(
        self,
        index: &SurfaceIndex,
        source_to_local: DVec3,
    ) -> Result<ResolvedLink, NavQueryError> {
        let endpoints =
            [self.link.start, self.link.end].map(|point| point.as_dvec3() - source_to_local);
        self.resolve_endpoints(index, endpoints)
    }

    fn resolve_endpoints(
        self,
        index: &SurfaceIndex,
        endpoints: [DVec3; 2],
    ) -> Result<ResolvedLink, NavQueryError> {
        let snap = |point| {
            index
                .project(point, self.max_snap_distance, |_| Some(true))
                .ok_or(NavQueryError::InvalidLinkEndpoints)
        };

        Ok(ResolvedLink {
            declaration: self,
            endpoints,
            start: snap(endpoints[0])?,
            end: snap(endpoints[1])?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ResolvedLink {
    pub(crate) declaration: LinkDeclaration,
    endpoints: [DVec3; 2],
    start: Projection,
    end: Projection,
}

impl ResolvedLink {
    pub(crate) fn local_declaration(self, source_to_local: DVec3) -> OffMeshLink3d {
        let [start, end] = self
            .endpoints
            .map(|point| (point + source_to_local).as_vec3());
        OffMeshLink3d {
            start,
            end,
            ..self.declaration.link
        }
    }

    pub(crate) fn key(self) -> LinkKey<3> {
        let link = self.declaration.link;
        LinkKey::new(
            [self.start, self.end].map(|anchor| (anchor.triangle, anchor.position.to_array())),
            link.bidirectional,
            link.cost_multiplier,
            link.area,
            link.tag,
        )
    }

    pub(crate) fn incident_faces(self) -> impl Iterator<Item = u32> + Clone {
        let start = self.start.triangle;
        let end = self.end.triangle;
        std::iter::once(start).chain((start != end).then_some(end))
    }
}

#[derive(Debug)]
pub(crate) struct SurfaceIndex(RTree<SurfaceTriangle>, Box<[std::sync::OnceLock<bool>]>);

impl SurfaceIndex {
    pub(crate) fn new(asset: &NavMesh3dAsset) -> Self {
        Self(
            RTree::bulk_load(
                (0..asset.triangles().len() as u32)
                    .map(|index| SurfaceTriangle::new(asset, index))
                    .collect(),
            ),
            (0..asset.triangles().len())
                .map(|_| Default::default())
                .collect(),
        )
    }

    // A preference returns None to skip a face, or a rank for equal-distance projections.
    pub(crate) fn project(
        &self,
        point: DVec3,
        max_distance: f32,
        preference: impl Fn(u32) -> Option<bool>,
    ) -> Option<Projection> {
        if !point.is_finite() || !max_distance.is_finite() || max_distance < 0.0 {
            return None;
        }
        let mut limit = f64::from(max_distance).powi(2);
        let mut best = None;
        for (surface, distance) in self
            .0
            .nearest_neighbor_iter_with_distance_2(point.to_array())
        {
            if distance > limit {
                break;
            }
            if let Some(preferred) = preference(surface.index) {
                let rank = (distance, !preferred, surface.index);
                if best.as_ref().is_none_or(|(current, _)| rank < *current) {
                    best = Some((rank, surface));
                    limit = distance;
                }
            }
        }
        best.map(|(_, surface)| Projection {
            position: surface.closest(point),
            triangle: surface.index,
        })
    }

    pub(crate) fn nearest_projections(
        &self,
        point: DVec3,
        distance: f64,
    ) -> impl Iterator<Item = (f64, Projection)> + '_ {
        self.0
            .nearest_neighbor_iter_with_distance_2(point.to_array())
            .take_while(move |(_, squared)| *squared <= distance * distance)
            .map(move |(face, squared)| {
                (
                    squared,
                    Projection {
                        position: face.closest(point),
                        triangle: face.index,
                    },
                )
            })
    }

    pub(crate) fn overlapping_faces(
        &self,
        min: DVec3,
        max: DVec3,
    ) -> impl Iterator<Item = (u32, [DVec3; 3])> + '_ {
        self.0
            .locate_in_envelope_intersecting(AABB::from_corners(min.to_array(), max.to_array()))
            .map(|face| (face.index, face.points))
    }
}

#[derive(Debug)]
pub(crate) struct SurfaceTriangle {
    index: u32,
    points: [DVec3; 3],
}

impl SurfaceTriangle {
    pub(crate) fn new(asset: &NavMesh3dAsset, index: u32) -> Self {
        Self {
            index,
            points: asset.triangles()[index as usize]
                .map(|vertex| asset.source_vertices()[vertex as usize]),
        }
    }

    pub(crate) fn closest(&self, point: DVec3) -> DVec3 {
        let [a, b, c] = self.points;
        let ab = b - a;
        let ac = c - a;
        let normal = ab.cross(ac);
        let denominator = normal.length_squared();
        let offset = point - a;
        let u = offset.cross(ac).dot(normal) / denominator;
        let v = ab.cross(offset).dot(normal) / denominator;
        if u >= 0.0 && v >= 0.0 && u + v <= 1.0 {
            return point - normal * (offset.dot(normal) / denominator);
        }
        let on_edge = |first: DVec3, second: DVec3| {
            let direction = second - first;
            first
                + direction
                    * ((point - first).dot(direction) / direction.length_squared()).clamp(0.0, 1.0)
        };
        let [ab, bc, ca] = [on_edge(a, b), on_edge(b, c), on_edge(c, a)];
        let closest = |left: DVec3, right: DVec3| {
            if left.distance_squared(point) <= right.distance_squared(point) {
                left
            } else {
                right
            }
        };
        closest(closest(ab, bc), ca)
    }

    fn xz(&self) -> [DVec2; 3] {
        self.points.map(|point| point.xz())
    }
}

impl RTreeObject for SurfaceTriangle {
    type Envelope = AABB<[f64; 3]>;

    fn envelope(&self) -> Self::Envelope {
        let [a, b, c] = self.points;
        AABB::from_corners(a.min(b).min(c).to_array(), a.max(b).max(c).to_array())
    }
}

impl PointDistance for SurfaceTriangle {
    fn distance_2(&self, point: &[f64; 3]) -> f64 {
        let point = DVec3::from_array(*point);
        self.closest(point).distance_squared(point)
    }
}

#[cfg(test)]
mod tests;

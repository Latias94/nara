use std::sync::Arc;

use glam::{DVec2, DVec3};
use nara_core::Vec3;
use nara_ecs::Resource;
use nara_scene::WorldOriginOffset3d;
use rstar::{AABB, PointDistance, RTree, RTreeObject};

use crate::OffMeshLinkPolicy;
use crate::{
    NavAreaId, NavAreaMask, NavBinding, NavMesh3dAsset, NavMeshError, NavReachability,
    asset::LinkKey,
    filter::{NavQueryError, NavQueryFilter, OffMeshLink3d, OffMeshLinkId},
    tiled::{NavTileRevision, query::TiledCorridor},
};

mod binding;
mod island;
mod links;
pub use island::GangplankSettings;

mod motion;
#[cfg(feature = "rollback")]
mod rollback;
mod world;
pub(crate) fn desc(spec: OffMeshLink3d, a: DVec3, b: DVec3, snap: f32) -> hodox::OffMeshLinkDesc3d {
    hodox::OffMeshLinkDesc3d::new(to_h(a), to_h(b))
        .max_snap_distance(snap.into())
        .area(hodox::filter::NavAreaId::new(spec.area.0).unwrap())
        .tag(spec.tag)
        .cost_multiplier(spec.cost_multiplier.into())
        .bidirectional(spec.bidirectional)
}

pub(crate) use binding::refresh_bound_mesh;
use links::OffMeshLinks;
pub(crate) use world::{Carve, from_h, to_h};
pub use world::{ConnectivityEdit3d, NavRaycastHit3d, NavRaycastOutcome3d};

/// Terrain-height waypoints and any off-mesh crossings between them.
#[derive(Clone, Debug, PartialEq)]
pub struct NavPath3d {
    points: Vec<Vec3>,
    source_points: Arc<[DVec3]>,
    suffix_lengths: Arc<[f64]>,
    source_to_local: DVec3,
    links: Vec<NavPathLink3d>,
    #[cfg(feature = "rollback")]
    recipe: Option<crate::runtime::Recipe<hodox::verim::DVec3>>,
    pub(crate) corridor: hodox::PathCorridor,
    pub(crate) sequence: u64,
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

    pub(crate) fn first_face(&self) -> Option<hodox::identity::SurfaceKey> {
        self.corridor.current_surface()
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

    #[cfg(all(test, feature = "rollback"))]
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
            #[cfg(feature = "rollback")]
            recipe: None,
            corridor: Default::default(),
            sequence: 0,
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
    pub(crate) runtime: crate::runtime::Runtime<hodox::verim::DVec3>,
    surface: Option<SurfaceQuery>,
    gangplanks: std::collections::BTreeMap<OffMeshLinkId, island::Gangplank>,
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
        self.runtime.world.shift_origin(to_h(-translation));
        self.runtime.record_projection_change();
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
        if self.gangplanks.contains_key(&saved.id) {
            return self.deck_crossing(saved, bound, filter);
        }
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
        self.runtime.ids.keys().copied().collect()
    }

    /// Current policy for this query's handle, including links unavailable to planning.
    #[must_use]
    pub fn off_mesh_link_policy(&self, id: OffMeshLinkId) -> Option<OffMeshLinkPolicy> {
        let links = &self.surface.as_ref()?.links;
        self.runtime
            .ids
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
            if !self.runtime.set_policy(
                id,
                crate::traversal::effective_policy(
                    policy,
                    self.motions.get(&id).is_none_or(|m| m.ready),
                ),
            ) {
                return false;
            }
            if let Some(plank) = self.gangplanks.get_mut(&id) {
                plank.since = self.runtime.history.tick;
                plank.gate.set_deck_policy(policy);
            }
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
        let mut runtime = crate::runtime::Runtime::mounted(
            hodox_cook::mount_bundle_3d(surface.asset.bundle())?,
            surface.asset.agent_profile(),
            surface
                .authored
                .keys()
                .copied()
                .zip(surface.asset.bundle().links.keys().copied()),
        );
        #[cfg(feature = "rollback")]
        {
            runtime.history.source =
                crate::runtime::ProductSource::Spatial(surface.asset.shared_bundle());
        }
        runtime.record_mount(&Default::default());
        if source_to_local != DVec3::ZERO {
            runtime.world.shift_origin(to_h(-source_to_local));
            runtime.record_projection_change();
        }
        Ok(Self {
            runtime,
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
            self.runtime.record_projection_change();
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
            let mut index = triangle as usize;
            let mut tx = self.runtime.tx();
            let state = self.runtime.world.logical_state();
            for key in surface
                .asset
                .bundle()
                .tiles
                .keys()
                .filter(|k| k.variant.0 == 0)
            {
                let (island, coord) = (key.island, key.coord);
                let logical = state
                    .tiles
                    .get(&(island, coord))
                    .ok_or(NavQueryError::InvalidTriangle(triangle))?;
                let tile = &logical.package.base;
                if index >= tile.triangles().len() {
                    index -= tile.triangles().len();
                    continue;
                }
                let mut areas = tile.areas().to_vec();
                areas[index] = hodox::filter::NavAreaId::new(area.0).unwrap();
                let mut product = hodox::NavTile3d::new_with_costs(
                    tile.vertices().to_vec(),
                    tile.triangles().to_vec(),
                    areas,
                    *tile.cooked_costs(),
                    tile.profile(),
                    tile.wall_convention(),
                )
                .map_err(|_| NavQueryError::InvalidTriangle(triangle))?;
                product = product
                    .with_surface_ids(
                        Some(tile.sheets().to_vec()),
                        Some(tile.logical_faces().to_vec()),
                    )
                    .map_err(|_| NavQueryError::InvalidTriangle(triangle))?;
                for (face, sides) in tile.opposite().iter().enumerate() {
                    for (side, neighbor) in sides.iter().enumerate() {
                        let convention = tile.edge_clearance(face as u32, side as u8);
                        if neighbor.is_none() && convention != tile.wall_convention() {
                            product = product
                                .with_edge_clearance(face as u32, side as u8, convention)
                                .map_err(|_| NavQueryError::InvalidTriangle(triangle))?;
                        }
                    }
                }
                let mut package = (*logical.package).clone();
                package.base = Arc::new(product);
                tx.mount_tile_on_island(island, coord, package);
                tx.set_tile_variant_on_island(island, coord, logical.variant);
                for (&(owner, _), seam) in &state.seams {
                    if owner == island && [seam.tile_a, seam.tile_b].contains(&coord) {
                        tx.register_seam_on_island(owner, seam.clone());
                    }
                }
                break;
            }
            self.publish_surface(|runtime| runtime.commit(tx))
                .map_err(|_| NavQueryError::InvalidTriangle(triangle))?;
            self.surface.as_mut().unwrap().areas[triangle as usize] = area;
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
        if let Err(error) = self.runtime.insert(id, |tx, key| {
            tx.upsert_link(key, link.desc(), hodox::filter::OffMeshLinkPolicy::Open)
        }) {
            surface.links.remove_link(id, &surface.asset);
            return Err(error);
        }
        // Start a new deletion lineage. Filter and area revisions stay independent
        // so steering can distinguish unreachable links from global changes.
        self.removal_ancestors.clear();
        self.removal_revision = RemovalRevision::default();
        Ok(id)
    }

    /// Removes both directions of a registered link and reports whether it existed.
    pub fn remove_off_mesh_link(&mut self, id: OffMeshLinkId) -> bool {
        if !self.runtime.remove(id) {
            return false;
        }
        self.retire_link_indices(id)
    }

    // Both explicit removal and island retirement arrive here after Hodox has
    // retired the link. A gangplank has no entry in the static face index.
    fn retire_link_indices(&mut self, id: OffMeshLinkId) -> bool {
        self.runtime.ids.remove(&id);
        self.motions.remove(&id);
        let deck = self.gangplanks.remove(&id).is_some();
        let removed = self.surface.as_mut().is_some_and(|surface| {
            surface.authored.remove(&id);
            surface.links.remove_link(id, &surface.asset) || deck
        });
        if removed {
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
        if !max_distance.is_finite() {
            return None;
        }
        self.runtime
            .nearest(
                to_h(point.as_dvec3() - self.source_to_local),
                max_distance,
                filter,
            )
            .map(|p| (from_h(p.point) + self.source_to_local).as_vec3())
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
        NavReachability::from_search(
            self.find_path_precise(
                start.as_dvec3(),
                goal.as_dvec3(),
                max_snap_distance,
                filter,
                true,
            )
            .map(|r| (r.path, r.is_partial)),
        )
    }

    /// Returns the lowest-index walkable triangle inaccessible from `start` under the default
    /// filter. Follows portals and directed links without building a separate path to each face.
    /// An excluded or carved start reaches no triangles.
    pub fn first_unreachable_triangle(&self, start: u32) -> Result<Option<u32>, NavQueryError> {
        let surface = self.surface.as_ref().ok_or(NavQueryError::NoMesh)?;
        if start as usize >= surface.areas.len() {
            return Err(NavQueryError::InvalidTriangle(start));
        }
        let ids = surface.asset.triangles()[start as usize];
        let center = ids
            .map(|id| surface.asset.source_vertices()[id as usize])
            .into_iter()
            .sum::<DVec3>()
            / 3.;
        if !surface.walkable(start, &self.filter) {
            return Ok((0..surface.areas.len() as u32).find(|&i| surface.walkable(i, &self.filter)));
        }
        let view = self.view();
        let key = self
            .runtime
            .sample(|scratch| {
                view.query().find_first_unreachable_face(
                    to_h(center),
                    self.runtime.filter(&self.filter),
                    scratch,
                )
            })
            .map_err(|_| NavQueryError::InvalidTriangle(start))?;
        Ok(key.and_then(|k| self.runtime.face_index(k)))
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
        .ok()
    }

    pub(crate) fn find_path_precise(
        &self,
        start: DVec3,
        goal: DVec3,
        max_snap_distance: f32,
        filter: &NavQueryFilter,
        allow_partial: bool,
    ) -> crate::runtime::Search<NavPath3dResult> {
        let surface = self.surface.as_ref().ok_or(hodox::SearchOutcome::Unknown)?;
        let start = start - self.source_to_local;
        let goal = goal - self.source_to_local;
        if !max_snap_distance.is_finite() {
            return Err(hodox::SearchOutcome::Unreachable);
        }
        let start = self
            .runtime
            .endpoint(to_h(start), max_snap_distance, filter)
            .ok_or(hodox::SearchOutcome::Unreachable)?;
        let end = self.runtime.endpoint(to_h(goal), max_snap_distance, filter);
        let (output, is_partial) =
            self.runtime
                .plan(start, to_h(goal), end, filter, allow_partial)?;
        let path = NavPath3d::from_output(
            &self.runtime,
            output,
            self.source_to_local,
            surface.generation.clone(),
            |id| self.off_mesh_link_revision(id),
        )
        .ok_or(hodox::SearchOutcome::Invalidated)?;
        Ok(NavPath3dResult { path, is_partial })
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
                && self.runtime.valid_since(&path.corridor, path.sequence)
                && path.links.is_empty()
                && path
                    .first_face()
                    .and_then(|k| self.view().tile(k.tile)?.resolve_face(k))
                    .is_some_and(|face| {
                        (face as usize) < surface.areas.len()
                            && !surface.links.touches(surface.asset.component(face))
                    })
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
        self.runtime
            .endpoint(to_h(point - self.source_to_local), snap, filter)
            .is_some()
    }

    /// Checks mesh generation, remaining corridor dependencies and registered links.
    /// Custom area masks must still be applied when tracing the next displacement.
    #[must_use]
    pub fn is_path_current(&self, path: &NavPath3d) -> bool {
        self.runtime.valid_since(&path.corridor, path.sequence)
            && self.crossing_bindings_current(path)
    }

    // Committed crossings have their own admission contract through landing.
    pub(crate) fn crossing_bindings_current(&self, path: &NavPath3d) -> bool {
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
                        .is_some_and(|surface| {
                            (surface.links.link(marker.id).is_some()
                                || self.gangplanks.contains_key(&marker.id))
                                && filter.area_mask.contains(marker.area)
                        })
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
        if !self.remaining_links_open(path, active, next, filter) {
            return false;
        }
        if active && let Some(marker) = path.active_link(next) {
            return self
                .runtime
                .ids
                .get(&marker.id)
                .and_then(|key| self.view().link(*key).copied())
                .is_some_and(|l| {
                    l.points
                        .into_iter()
                        .all(|p| self.runtime.nearest(p, 0.001, filter).is_some())
                });
        }
        let _ = surface;
        let mut from = position - self.source_to_local;
        for i in next..path.source_points.len() {
            let end = path.source_points[i];
            if path.active_link(i).is_none() && from != end {
                let ray = self.view().query().nav_raycast(
                    to_h(from),
                    to_h(end),
                    self.runtime.filter(filter),
                );
                if ray.outcome != hodox::NavRaycastOutcome::Clear
                    || from_h(ray.position).distance(end) > 1e-4
                {
                    return false;
                }
            }
            from = end;
        }
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Projection {
    pub(crate) position: DVec3,
    pub(crate) triangle: u32,
}

impl SurfaceQuery {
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
}
impl NavPath3d {
    pub(crate) fn from_output(
        runtime: &crate::runtime::Runtime<hodox::verim::DVec3>,
        output: crate::runtime::Planned<hodox::verim::DVec3>,
        source_to_local: DVec3,
        surface_generation: Arc<()>,
        revision: impl Fn(OffMeshLinkId) -> Option<u64>,
    ) -> Option<Self> {
        let mut points = Vec::new();
        let mut links = Vec::new();
        for step in output.path.steps {
            match step {
                hodox::NavPathStep::Surface(p) => {
                    let p = from_h(p);
                    if points
                        .last()
                        .is_none_or(|q: &DVec3| q.as_vec3() != p.as_vec3())
                    {
                        points.push(p)
                    }
                }
                hodox::NavPathStep::OffMeshLink {
                    id: key,
                    start,
                    end,
                    tag,
                    ..
                } => {
                    let (id, reverse, area) = runtime.marker(key, start)?;
                    let p = from_h(start);
                    if points.last() != Some(&p) {
                        points.push(p);
                    }
                    links.push(NavPathLink3d {
                        id,
                        tag,
                        area,
                        reverse,
                        revision: revision(id)?,
                        start_index: points.len() - 1,
                    });
                    points.push(from_h(end));
                }
            }
        }
        Some(Self {
            points: local_waypoints(&points, source_to_local),
            suffix_lengths: suffix_lengths(&points),
            source_points: points.into(),
            source_to_local,
            links,
            #[cfg(feature = "rollback")]
            recipe: Some(output.recipe),
            corridor: output.path.corridor,
            sequence: runtime.history.seq,
            surface_generation,
            tile_corridor: Vec::new(),
            tiled: None,
        })
    }
    pub(crate) fn set_tiles(&mut self, revisions: Vec<NavTileRevision>, corridor: TiledCorridor) {
        self.tile_corridor = revisions;
        self.tiled = Some(corridor);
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
    fn desc(self) -> hodox::OffMeshLinkDesc3d {
        let [a, b] = self.endpoints;
        desc(
            self.declaration.link,
            a,
            b,
            self.declaration.max_snap_distance,
        )
    }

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
pub(crate) struct SurfaceIndex(RTree<SurfaceTriangle>);

impl SurfaceIndex {
    pub(crate) fn new(asset: &NavMesh3dAsset) -> Self {
        Self(RTree::bulk_load(
            (0..asset.triangles().len() as u32)
                .map(|index| SurfaceTriangle::new(asset, index))
                .collect(),
        ))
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

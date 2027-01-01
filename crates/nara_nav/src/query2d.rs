use std::{collections::HashMap, sync::Arc};

use glam::DVec2;
use nara_asset::{AssetProductRef, AssetServer, Assets, Handle};
use nara_core::Vec2;
use nara_ecs::{DetectChangesMut, Res, ResMut, Resource};

use crate::{NavQueryError, OffMeshLink2d, OffMeshLinkPolicy};
use std::collections::BTreeMap;

mod links;
use crate::{
    NavBinding, NavBindingTarget, NavMesh2dAsset, NavMeshError, NavQueryFilter, NavReachability,
    OffMeshLinkId, asset::ResolvedLink2d,
};

/// The first boundary of a walkable XY surface along a ray segment.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NavRaycastHit2d {
    pub point: Vec2,
    pub t: f32,
    pub triangle: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NavRaycastOutcome2d {
    NoSurface,
    Clear,
    Hit(NavRaycastHit2d),
}

/// World-space XY waypoints and the off-mesh segments between them.
#[derive(Clone, Debug)]
pub struct NavPath2d {
    #[cfg(feature = "rollback")]
    pub(crate) recipe: Option<crate::runtime::Recipe<hodox::verim::DVec2>>,
    pub(crate) corridor: crate::runtime::LiveCorridor,
    pub(crate) sequence: u64,
    poses: BTreeMap<hodox::identity::IslandId, hodox::identity::PoseRevision>,
    points: Vec<Vec2>,
    precise: Vec<DVec2>,
    links: Vec<NavPathLink2d>,
    generation: Arc<()>,
    carve_revision: Arc<()>,
}

impl PartialEq for NavPath2d {
    fn eq(&self, other: &Self) -> bool {
        self.precise == other.precise && self.links == other.links
    }
}

impl NavPath2d {
    pub fn translate_origin(&mut self, delta: Vec2) {
        for (point, precise) in self.points.iter_mut().zip(&mut self.precise) {
            *precise += delta.as_dvec2();
            *point = precise.as_vec2();
        }
    }
    pub(crate) fn waypoint(&self, index: usize) -> Option<DVec2> {
        self.precise.get(index).copied()
    }

    pub(crate) fn belongs_to(&self, nav: &NavMesh2dQuery) -> bool {
        Arc::ptr_eq(&self.generation, &nav.generation)
    }

    pub(crate) fn poses_current(&self, nav: &NavMesh2dQuery) -> bool {
        if self.poses.is_empty() {
            return true;
        }
        let view = nav.view();
        self.poses
            .iter()
            .all(|(&id, &revision)| view.island(id).is_some_and(|i| i.pose_revision == revision))
    }

    pub(crate) fn carve_changed(&self, nav: &NavMesh2dQuery) -> bool {
        !Arc::ptr_eq(&self.carve_revision, &nav.carve_revision)
    }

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
    pub reverse: bool,
    pub revision: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NavPath2dResult {
    pub path: NavPath2d,
    /// The path ends at the closest reachable position to the goal.
    pub is_partial: bool,
}

/// Planar pathfinding over a cooked mesh, with weighted portals and directed links.
#[derive(Clone, Copy, Debug, PartialEq)]
struct LinkDeclaration {
    spec: OffMeshLink2d,
    source_endpoints: [DVec2; 2],
}

impl LinkDeclaration {
    fn new(spec: OffMeshLink2d, source_endpoints: [DVec2; 2]) -> Self {
        let [start, end] = source_endpoints.map(DVec2::as_vec2);
        Self {
            spec: OffMeshLink2d { start, end, ..spec },
            source_endpoints,
        }
    }
}

#[derive(Debug, Default, Resource)]
#[cfg_attr(feature = "rollback", derive(Clone))]
#[component(on_insert = crate::origin2d::sync_inserted_query)]
pub struct NavMesh2dQuery {
    budget: crate::asset::LinkBudget<2>,
    origin_translation: DVec2,
    mesh: Option<Arc<NavMesh2dAsset>>,

    footprints: Vec<crate::runtime::Carve>,
    pub(crate) ecs_carves: bool,
    declarations: BTreeMap<OffMeshLinkId, LinkDeclaration>,
    motions: crate::traversal::Motions<DVec2>,
    links: Arc<BTreeMap<OffMeshLinkId, ResolvedLink2d>>,
    topology: u64,
    publication: Arc<()>,
    pub(crate) runtime: crate::runtime::Runtime<hodox::verim::DVec2>,
    policies: HashMap<OffMeshLinkId, OffMeshLinkPolicy>,

    generation: Arc<()>,
    carve_revision: Arc<()>,
    filter: NavQueryFilter,
    filter_revision: Arc<()>,
    binding: Option<NavBinding<NavMesh2dAsset>>,
}

impl NavMesh2dQuery {
    pub(crate) fn origin_translation(&self) -> DVec2 {
        self.origin_translation
    }
    pub(crate) fn sync_origin(&mut self, translation: DVec2) {
        let delta = translation - self.origin_translation;
        if delta == DVec2::ZERO {
            return;
        }
        self.origin_translation = translation;
        self.runtime.world.shift_origin(to_h(-translation));
        self.runtime.record_projection_change();
        if let Some(mesh) = &mut self.mesh {
            Arc::make_mut(mesh).translate_origin(delta);
        }
        let shift = glam::DVec3::new(delta.x, 0., delta.y);
        for carve in &mut self.footprints {
            if !carve.local {
                carve.center += shift;
            }
        }
        self.reindex();
    }
    fn link_allowed(&self, id: OffMeshLinkId, filter: &NavQueryFilter) -> bool {
        let view = self.view();
        let Some(link) = self.runtime.ids.get(&id).and_then(|&key| view.link(key)) else {
            return false;
        };
        let live = self.runtime.filter(filter);
        filter
            .area_mask
            .contains(crate::NavAreaId(link.desc.area.index() as u8))
            && link
                .incident_faces
                .iter()
                .zip(link.points)
                .all(|(keys, point)| {
                    keys.iter().any(|&key| {
                        view.query()
                            .validate_location(hodox::SurfaceLocation2d { key, point }, live)
                            .is_some()
                    })
                })
    }
    pub(crate) fn resolve_crossing(
        &self,
        saved: &crate::ActiveOffMeshLink2d,
        bound: bool,
        filter: &NavQueryFilter,
    ) -> Option<crate::traversal::Binding<DVec2>> {
        let entry = |id: &OffMeshLinkId| self.links.get(id);
        let ids = self.links.keys();
        let matches = |id: &OffMeshLinkId| {
            entry(id).is_some_and(|link| {
                let declaration = link.declaration;
                let point = |p: DVec2| p.as_vec2();
                let [start, end] = self
                    .in_transit(*id)
                    .map(|points| points.map(DVec2::as_vec2))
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
        if !bound && saved.start == saved.end && link.declaration.bidirectional {
            return None;
        }
        let mut anchors = self
            .in_transit(id)
            .unwrap_or([link.start.position, link.end.position]);
        let reverse = anchors[0].as_vec2() != saved.start;
        if reverse {
            anchors.reverse();
        }
        let allowed = self.link_allowed(id, filter);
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
        self.declarations.keys().copied().collect()
    }

    /// Current policy for this query's handle, including links unavailable to planning.
    #[must_use]
    pub fn off_mesh_link_policy(&self, id: OffMeshLinkId) -> Option<OffMeshLinkPolicy> {
        self.declarations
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
            if !self.runtime.set_policy(
                id,
                crate::traversal::effective_policy(
                    policy,
                    self.links.contains_key(&id) && self.motions.get(&id).is_none_or(|m| m.ready),
                ),
            ) {
                return false;
            }
            self.bump();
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
            runtime: crate::runtime::Runtime::mounted(
                hodox_cook::mount_bundle_2d(mesh.bundle())?,
                mesh.agent_profile(),
                std::iter::empty(),
            ),
            ..Self::default()
        };
        for (link, kind) in mesh.resolved_links().iter().zip(mesh.traversal_kinds()) {
            let id = OffMeshLinkId::allocate()?;
            if kind != crate::NavTraversalKind::Linear {
                nav.motions.insert(
                    id,
                    crate::traversal::LinkMotion {
                        kind,
                        ..Default::default()
                    },
                );
            }
            nav.declarations
                .insert(id, LinkDeclaration::new(link.declaration, link.endpoints));
        }
        nav.runtime.ids = nav
            .declarations
            .keys()
            .copied()
            .zip(mesh.bundle().links.keys().copied())
            .collect();

        #[cfg(feature = "rollback")]
        {
            nav.runtime.history.source =
                crate::runtime::ProductSource::Planar(mesh.shared_bundle());
        }
        nav.runtime.record_mount(&Default::default());
        nav.mesh = Some(mesh);
        nav.reindex();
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
            self.runtime.record_projection_change();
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
            candidate.sync_origin(self.origin_translation);
            candidate.runtime.record_mount(&self.runtime);
            candidate.restore_links(self);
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
        self.runtime
            .nearest(
                to_h(point.as_dvec2() - self.origin_translation),
                f32::INFINITY,
                filter,
            )
            .map(|hit| (from_h(hit.point) + self.origin_translation).as_vec2())
    }

    /// Includes the edges of allowed triangles.
    #[must_use]
    pub fn contains_point(&self, point: Vec2, filter: &NavQueryFilter) -> bool {
        self.runtime
            .nearest(to_h(point.as_dvec2() - self.origin_translation), 0., filter)
            .is_some()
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
        NavReachability::from_search(
            self.search(start, goal, f32::INFINITY, filter, true)
                .map(|r| (r.path, r.is_partial)),
        )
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
        self.search(start, goal, max_snap_distance, filter, allow_partial)
            .ok()
    }
    pub(crate) fn search(
        &self,
        start: Vec2,
        goal: Vec2,
        max_snap_distance: f32,
        filter: &NavQueryFilter,
        allow_partial: bool,
    ) -> crate::runtime::Search<NavPath2dResult> {
        self.mesh.as_ref().ok_or(hodox::SearchOutcome::Unknown)?;
        let start = self
            .project_endpoint(start, max_snap_distance, filter)
            .ok_or(hodox::SearchOutcome::Unreachable)?;
        let end = self.project_endpoint(goal, max_snap_distance, filter);
        let (output, is_partial) = self.runtime.plan(
            start,
            to_h(goal.as_dvec2() - self.origin_translation),
            end,
            filter,
            allow_partial,
        )?;
        self.build_path(output, is_partial)
            .ok_or(hodox::SearchOutcome::Invalidated)
    }
    /// Refresh retained corners from the current published geometry.
    pub fn pull_funnel(&self, path: &NavPath2d) -> Option<NavPath2d> {
        if !path.belongs_to(self) || !self.runtime.valid_since(&path.corridor, path.sequence) {
            return None;
        }
        self.build_path(
            self.runtime.pull(
                &path.corridor,
                #[cfg(feature = "rollback")]
                &path.recipe,
            )?,
            false,
        )
        .map(|r| r.path)
    }
    fn build_path(
        &self,
        output: crate::runtime::Planned<hodox::verim::DVec2>,
        is_partial: bool,
    ) -> Option<NavPath2dResult> {
        let mut precise = Vec::new();
        let mut links = Vec::new();
        for step in output.path.steps {
            match step {
                hodox::NavPathStep::Surface(p) => {
                    let p = from_h(p) + self.origin_translation;
                    if precise.last() != Some(&p) {
                        precise.push(p);
                    }
                }
                hodox::NavPathStep::OffMeshLink {
                    id: key,
                    start,
                    end,
                    tag,
                    ..
                } => {
                    let (id, reverse, area) = self.runtime.marker(key, start)?;
                    let [p, exit] = [start, end].map(|v| from_h(v) + self.origin_translation);
                    if precise.last() != Some(&p) {
                        precise.push(p);
                    }
                    links.push(NavPathLink2d {
                        id,
                        reverse,
                        area,
                        tag,
                        revision: self.off_mesh_link_revision(id)?,
                        start_index: precise.len() - 1,
                    });
                    precise.push(exit);
                }
            }
        }
        let view = self.view();
        let poses = output
            .path
            .corridor
            .tile_keys()
            .filter_map(|(key, _)| {
                let id = key.0;
                (id.0 != 0).then(|| (id, view.island(id).expect("live corridor").pose_revision))
            })
            .collect();
        let path = NavPath2d {
            poses,
            sequence: self.runtime.history.seq,
            points: precise.iter().map(|p| p.as_vec2()).collect(),
            precise,
            links,
            #[cfg(feature = "rollback")]
            recipe: Some(output.recipe),
            corridor: output.path.corridor.into(),
            generation: self.generation.clone(),
            carve_revision: self.carve_revision.clone(),
        };
        Some(NavPath2dResult { path, is_partial })
    }
    #[must_use]
    pub fn is_path_current(&self, path: &NavPath2d) -> bool {
        Arc::ptr_eq(&self.generation, &path.generation)
            && path.poses_current(self)
            && path.links.iter().all(|m| self.link_current(m))
            && (self.runtime.valid_since(&path.corridor, path.sequence)
                || (self.runtime.history.only_carves_since(path.sequence)
                    && path.carve_changed(self)
                    && self.remaining_is_open(path, 0, DVec2::ZERO, &self.filter)))
    }

    pub(crate) fn remaining_links_open(
        &self,
        path: &NavPath2d,
        next: usize,
        active: bool,
        filter: &NavQueryFilter,
    ) -> bool {
        path.links
            .iter()
            // A later restriction can be repaired safely after the current landing.
            .filter(|m| m.start_index + 1 >= next && (!active || m.start_index + 1 == next))
            .all(|m| {
                self.link_current(m)
                    && self.link_allowed(m.id, filter)
                    && self
                        .policies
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
        let Some(_) = self
            .mesh()
            .filter(|_| Arc::ptr_eq(&self.generation, &path.generation))
        else {
            return false;
        };

        if !path.poses_current(self) {
            return false;
        }
        if !self.runtime.history.only_carves_since(path.sequence)
            && !self.runtime.valid_since(&path.corridor, path.sequence)
            && !matches!(
                path.corridor
                    .revalidate(&self.view(), self.runtime.filter(filter)),
                hodox::CorridorStatus::CostChanged
            )
        {
            return false;
        }
        if next >= path.points.len() {
            return true;
        }
        if next == 0 && self.location(path.precise[0], filter).is_none() {
            return false;
        }
        let mut position = if next == 0 { path.precise[0] } else { position };
        for (index, &waypoint) in path.precise.iter().enumerate().skip(next.max(1)) {
            let open = match path
                .links
                .binary_search_by_key(&(index - 1), |link| link.start_index)
            {
                Ok(link) => self.link_allowed(path.links[link].id, filter),
                Err(_) => self
                    .constrain_step(position, waypoint, filter, &mut None, |_, _, _| {})
                    .is_some_and(|(hit, blocked)| !blocked || hit.as_vec2() == waypoint.as_vec2()),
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
        self.project_endpoint(point, snap, filter).is_some()
    }

    fn project_endpoint(
        &self,
        point: Vec2,
        snap: f32,
        f: &NavQueryFilter,
    ) -> Option<hodox::SurfaceLocation2d> {
        let hit =
            self.runtime
                .endpoint(to_h(point.as_dvec2() - self.origin_translation), snap, f)?;
        if !self.footprints.is_empty()
            && (from_h(hit.point) + self.origin_translation).as_vec2() != point
            && self
                .mesh
                .as_ref()?
                .surface_index()
                .containing(point, |_| true)
                .is_some()
        {
            return None;
        }
        Some(hit)
    }
    fn location(&self, p: DVec2, f: &NavQueryFilter) -> Option<hodox::SurfaceLocation2d> {
        let hit = self
            .runtime
            .nearest(to_h(p - self.origin_translation), f32::INFINITY, f)?;
        ((from_h(hit.point) + self.origin_translation).as_vec2() == p.as_vec2()).then_some(hit)
    }
    /// Admission and area overrides for projecting the committed view in source coordinates.
    pub fn view_filter(&self) -> hodox::filter::NavQueryFilter {
        self.runtime.filter(self.filter())
    }
    pub fn view(&self) -> hodox::NavView2d {
        self.runtime.world.view()
    }
    pub fn publications(&self) -> &std::collections::VecDeque<crate::NavPublication> {
        &self.runtime.history.log
    }
    crate::runtime::local::local_queries!(Vec2, as_dvec2, as_vec2, origin_translation, NavPath2d);
    #[must_use]
    pub fn find_path_to_any_with_filter(
        &self,
        start: Vec2,
        goals: &[Vec2],
        snap: f32,
        filter: &NavQueryFilter,
    ) -> Option<(usize, NavPath2d)> {
        self.mesh()?;
        let project = |p| self.project_endpoint(p, snap, filter);
        let (index, output) =
            self.runtime
                .plan_any(project(start)?, goals.iter().copied().map(project), filter)?;
        Some((index, self.build_path(output, false)?.path))
    }
    fn areas_changed(&mut self) {
        self.publication = Arc::new(());
        self.filter_revision = Arc::new(());
    }
    pub fn first_unreachable_triangle(&self, start: u32) -> Result<Option<u32>, NavQueryError> {
        let mesh = self.mesh().ok_or(NavQueryError::NoMesh)?;
        let tri = mesh
            .triangles()
            .get(start as usize)
            .ok_or(NavQueryError::InvalidTriangle(start))?;
        let p = tri
            .map(|i| mesh.vertex(i) - self.origin_translation)
            .into_iter()
            .sum::<DVec2>()
            / 3.;
        let view = self.view();
        let key = self
            .runtime
            .sample(|scratch| {
                view.query().find_first_unreachable_face(
                    to_h(p),
                    self.runtime.filter(&self.filter),
                    scratch,
                )
            })
            .map_err(|_| NavQueryError::InvalidTriangle(start))?;
        Ok(key.and_then(|k| self.runtime.face_index(k)))
    }
    pub fn begin_tick(&mut self, tick: u64) {
        self.runtime.history.tick = self.runtime.history.tick.max(tick);
    }
    pub fn raycast(
        &self,
        start: Vec2,
        end: Vec2,
        filter: &NavQueryFilter,
    ) -> Option<NavRaycastHit2d> {
        match self.raycast_outcome(start, end, filter) {
            NavRaycastOutcome2d::Hit(hit) => Some(hit),
            _ => None,
        }
    }
    pub fn raycast_outcome(
        &self,
        start: Vec2,
        end: Vec2,
        filter: &NavQueryFilter,
    ) -> NavRaycastOutcome2d {
        let view = self.view();
        let ray = view.query().nav_raycast(
            to_h(start.as_dvec2() - self.origin_translation),
            to_h(end.as_dvec2() - self.origin_translation),
            self.runtime.filter(filter),
        );
        match ray.outcome {
            hodox::NavRaycastOutcome::NoSurface => NavRaycastOutcome2d::NoSurface,
            hodox::NavRaycastOutcome::Clear => NavRaycastOutcome2d::Clear,
            hodox::NavRaycastOutcome::Hit => NavRaycastOutcome2d::Hit(NavRaycastHit2d {
                point: (from_h(ray.position) + self.origin_translation).as_vec2(),
                t: ray.t as f32,
                triangle: ray
                    .last
                    .and_then(|k| self.runtime.face_index(k))
                    .unwrap_or_default(),
            }),
        }
    }
    pub(crate) fn source_point(&self, point: DVec2) -> hodox::verim::DVec2 {
        to_h(point - self.origin_translation)
    }
    pub(crate) fn live_path(
        &self,
        output: crate::runtime::Planned<hodox::verim::DVec2>,
    ) -> Option<NavPath2d> {
        self.build_path(output, false).map(|r| r.path)
    }
    pub(crate) fn constrain_step(
        &self,
        start: DVec2,
        end: DVec2,
        f: &NavQueryFilter,
        current: &mut Option<hodox::identity::SurfaceKey>,
        finish: impl FnOnce(DVec2, hodox::SurfaceLocation2d, &[hodox::SurfaceVisit]),
    ) -> Option<(DVec2, bool)> {
        let p = match *current {
            Some(key) => hodox::SurfaceLocation2d {
                key,
                point: to_h(start - self.origin_translation),
            },
            None => self.location(start, f)?,
        };
        let view = self.view();
        let p = view
            .query()
            .validate_location(p, self.runtime.filter(f))
            .or_else(|| {
                let hit = self.location(start, f)?;
                (hit.key.tile_key() == p.key.tile_key()
                    && hit.key.incarnation == p.key.incarnation
                    && hit.key.sheet == p.key.sheet)
                    .then_some(hit)
            })?;
        self.runtime.walk(
            p,
            to_h(end - start),
            hodox::SurfaceMotionMode::Stop,
            f,
            |hit, visits| {
                *current = Some(hit.location.key);
                let point = from_h(hit.location.point) + self.origin_translation;
                finish(point, hit.location, visits);
                (
                    point,
                    hit.hit_wall.is_some() || hit.outcome != hodox::SurfaceMotionOutcome::Complete,
                )
            },
        )
    }
}
pub(crate) fn to_h(p: DVec2) -> hodox::verim::DVec2 {
    hodox::verim::DVec2::new(p.x, p.y)
}
fn from_h(p: hodox::verim::DVec2) -> DVec2 {
    DVec2::new(p.x, p.y)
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
#[cfg(test)]
mod tests;

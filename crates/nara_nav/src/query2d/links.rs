use super::*;
use crate::asset::{LinkBudget, MAX_ROWS};

crate::traversal::motion_api!(
    NavMesh2dQuery,
    Vec2,
    DVec2,
    as_dvec2,
    as_vec2,
    |query: &NavMesh2dQuery| query.origin_translation
);

impl NavMesh2dQuery {
    #[must_use]
    pub fn topology_version(&self) -> u64 {
        self.topology
    }

    pub(crate) fn publication(&self) -> &Arc<()> {
        &self.publication
    }
    pub(crate) fn carve_revision(&self) -> &Arc<()> {
        &self.carve_revision
    }

    pub(super) fn bump(&mut self) {
        self.topology += 1;
        self.publication = Arc::new(());
    }

    /// Register both directions atomically using the declaration's snap radius.
    pub fn add_off_mesh_link(
        &mut self,
        spec: OffMeshLink2d,
    ) -> Result<OffMeshLinkId, NavQueryError> {
        let mesh = self.mesh().ok_or(NavQueryError::NoMesh)?;
        if self.declarations.len() >= MAX_ROWS {
            return Err(NavQueryError::LinkLimit);
        }

        let endpoints = [spec.start.as_dvec2(), spec.end.as_dvec2()];
        let link = self.resolve_live(mesh, spec, endpoints)?;
        if link.start.position == link.end.position {
            return Err(NavQueryError::InvalidLinkEndpoints);
        }
        let mut budget = LinkBudget::default();
        for resolved in self.links.values() {
            budget.insert(resolved.key(), resolved.incident_faces())?;
        }
        budget.insert(link.key(), link.incident_faces())?;
        let id = OffMeshLinkId::allocate()?;
        self.runtime.insert(id, |tx, key| {
            tx.upsert_link(
                key,
                desc(spec, endpoints.map(|p| p - self.origin_translation)),
                hodox::filter::OffMeshLinkPolicy::Open,
            )
        })?;
        self.declarations.insert(
            id,
            LinkDeclaration::new(spec, endpoints.map(|point| point - self.origin_translation)),
        );
        self.motion_changed(id);
        Ok(id)
    }

    pub fn remove_off_mesh_link(&mut self, id: OffMeshLinkId) -> bool {
        if !self.runtime.remove(id) || self.declarations.remove(&id).is_none() {
            return false;
        }
        self.motions.remove(&id);
        self.policies.remove(&id);
        self.motion_changed(id);
        true
    }

    fn move_links(
        &self,
        changes: &crate::traversal::MotionChanges<DVec2>,
    ) -> std::collections::BTreeSet<OffMeshLinkId> {
        let mut moved = std::collections::BTreeSet::new();
        for &(id, points) in changes {
            if let Some(endpoints) = points
                && let Some(mesh) = self.mesh.as_ref()
                && mesh
                    .resolve_link(
                        self.declarations[&id].spec,
                        endpoints.map(|point| point + self.origin_translation),
                    )
                    .is_ok_and(|link| link.start.position != link.end.position)
            {
                moved.insert(id);
            }
        }
        moved
    }

    fn motion_changed(&mut self, _: OffMeshLinkId) {
        self.bump();
        self.reindex();
    }

    pub(super) fn link_current(&self, m: &NavPathLink2d) -> bool {
        self.links.contains_key(&m.id) && self.off_mesh_link_revision(m.id) == Some(m.revision)
    }

    /// Replace all carving obstacles for a standalone query in deterministic input order.
    /// The fixed-step plugin supplies its own snapshot from entity poses each tick.
    pub fn update_obstacles<'a>(
        &mut self,
        obstacles: impl IntoIterator<Item = (&'a crate::NavObstacle2d, nara_core::Affine2)>,
    ) -> bool {
        let mut footprints = Vec::new();
        for (obstacle, pose) in obstacles {
            obstacle.world_shape(pose, &mut footprints);
        }
        self.ecs_carves = false;
        self.set_carves(footprints)
    }

    pub(crate) fn set_ecs_carves(&mut self, footprints: &mut Vec<[DVec2; 2]>) -> bool {
        self.ecs_carves = true;
        if self.footprints == *footprints {
            return self.continue_carve();
        }
        self.set_carves(std::mem::take(footprints))
    }

    pub(crate) fn set_carves(&mut self, footprints: Vec<[DVec2; 2]>) -> bool {
        if self.footprints == footprints {
            return self.continue_carve();
        }
        self.publish_carves(footprints);
        true
    }
    fn continue_carve(&mut self) -> bool {
        if self.runtime.world.next_dirty_tile().is_some()
            && self
                .runtime
                .carve(32)
                .is_ok_and(|r| !r.publications.is_empty())
        {
            self.carve_revision = Arc::new(());
            self.bump();
            self.reindex();
            return true;
        }
        false
    }

    pub(super) fn publish_carves(&mut self, footprints: Vec<[DVec2; 2]>) {
        let offset = self.origin_translation;
        let bounds = footprints
            .iter()
            .map(|&[lo, hi]| (to_h(lo - offset), to_h(hi - offset)));
        if self.runtime.replace_obstacles(bounds).is_err() {
            return;
        }
        let _ = self.runtime.carve(32);
        // Some diagonal intersections have no binary64 representation on the
        // source edge. Try a bounded outward grid adjustment before deferring.
        if footprints.len() == 1
            && let Some(work) = self.runtime.world.next_dirty_tile()
            && work.obstacles.len() == 1
        {
            let obstacle = *work.obstacles.values().next().unwrap();
            let mut adjusted = None;
            for delta in [DVec2::X, DVec2::Y, DVec2::ONE] {
                let mut trial = obstacle;
                trial.min -= to_h(delta / 256.);
                trial.max += to_h(delta / 256.);
                if hodox::carve_tile(work.base, [trial], Default::default()).is_ok() {
                    adjusted = Some((trial.min, trial.max));
                    break;
                }
            }
            if let Some(bounds) = adjusted
                && self
                    .runtime
                    .replace_obstacles(std::iter::once(bounds))
                    .is_ok()
            {
                let _ = self.runtime.carve(32);
            }
        }
        self.footprints = footprints;
        self.carve_revision = Arc::new(());
        self.bump();
        self.reindex();
    }

    fn resolve_live(
        &self,
        mesh: &NavMesh2dAsset,
        spec: OffMeshLink2d,
        endpoints: [DVec2; 2],
    ) -> Result<ResolvedLink2d, NavQueryError> {
        let link = mesh.resolve_link(spec, endpoints)?;
        if !self.footprints.is_empty()
            && [&link.start, &link.end].iter().any(|a| {
                self.location(a.position, &NavQueryFilter::default())
                    .is_none()
            })
        {
            return Err(NavQueryError::InvalidLinkEndpoints);
        }
        Ok(link)
    }

    // Hodox binds one incident face per endpoint. In a filtered query an
    // exact edge/vertex may instead belong to another admissible incident face.
    // Resolve that tie on a private root, keeping public waypoints exact.
    pub(super) fn incident_links(
        &self,
        filter: &NavQueryFilter,
    ) -> Option<crate::runtime::Runtime<hodox::verim::DVec2>> {
        if filter.area_mask == crate::NavAreaMask::ALL {
            return None;
        }
        let mesh = self.mesh()?;
        let mut fork = None;
        for (&id, link) in self.links.iter() {
            let mut changed = false;
            let points = [&link.start, &link.end].map(|a| {
                let p = a.position - self.origin_translation;
                if a.faces.len() > 1
                    && a.faces.iter().any(|&i| !walkable(mesh, i, filter))
                    && let Some(&face) = a.faces.iter().find(|&&i| walkable(mesh, i, filter))
                {
                    let centroid = mesh.triangles()[face as usize]
                        .map(|i| mesh.vertex(i) - self.origin_translation)
                        .into_iter()
                        .sum::<DVec2>()
                        / 3.;
                    changed = true;
                    return p.lerp(centroid, 1e-12);
                }
                p
            });
            if changed {
                let (runtime, tx) = fork.get_or_insert_with(|| {
                    let r = self.runtime.clone();
                    let tx = r.tx();
                    (r, tx)
                });
                tx.upsert_link(
                    runtime.ids[&id],
                    desc(link.declaration, points),
                    self.off_mesh_link_policy(id)?.into(),
                );
            }
        }
        let (mut fork, tx) = fork?;
        fork.world.commit(tx).ok()?;
        Some(fork)
    }
    pub(super) fn reindex(&mut self) {
        let mut links = BTreeMap::new();
        let mut tx = self.runtime.tx();
        let mut dirty = false;
        if let Some(mesh) = self.mesh().filter(|_| !self.declarations.is_empty()) {
            let mut budget = LinkBudget::default();
            for (&id, &declaration) in &self.declarations {
                let spec = declaration.spec;
                let endpoints = self
                    .motions
                    .get(&id)
                    .filter(|motion| motion.ready)
                    .and_then(|motion| motion.last)
                    .unwrap_or(declaration.source_endpoints)
                    .map(|point| point + self.origin_translation);
                let Some(&key) = self.runtime.ids.get(&id) else {
                    continue;
                };
                let resolved = self
                    .resolve_live(mesh, spec, endpoints)
                    .ok()
                    .filter(|link| budget.insert(link.key(), link.incident_faces()).is_ok());
                let ready = self.motions.get(&id).is_none_or(|m| m.ready);
                let policy = if ready && resolved.is_some() {
                    self.off_mesh_link_policy(id).unwrap()
                } else {
                    OffMeshLinkPolicy::Closed
                };
                let view = self.view();
                if resolved.is_some()
                    && ready
                    && self.motions.get(&id).is_some_and(|m| m.last.is_some())
                {
                    let d = desc(spec, endpoints.map(|p| p - self.origin_translation));
                    if view.link(key).is_none_or(|l| l.desc != d) {
                        let anchor = |point| hodox::LinkAnchor2d::IslandLocal {
                            island: hodox::identity::IslandId(0),
                            point,
                        };
                        let anchored = hodox::OffMeshLinkDesc::new(anchor(d.start), anchor(d.end))
                            .area(d.area)
                            .tag(d.tag)
                            .cost_multiplier(d.cost_multiplier)
                            .bidirectional(d.bidirectional)
                            .max_snap_distance(d.max_snap_distance);
                        tx.upsert_anchored_link(key, anchored, policy.into());
                        dirty = true;
                    }
                }
                if view.policy(key) != Some(policy.into()) {
                    tx.set_link_policy(key, policy.into());
                    dirty = true;
                }
                let Some(link) = resolved else { continue };
                links.insert(id, link);
            }
        }
        if dirty && self.runtime.commit(tx).is_err() {
            return;
        }
        self.links = Arc::new(links);
    }

    // Match unchanged authored declarations exactly. Preserve runtime registrations
    // that still project, and never recycle a removed declaration's handle.
    pub(super) fn restore_links(&mut self, old: &Self) {
        let mut fresh = std::mem::take(&mut self.declarations);
        let base = self.mesh.as_ref().unwrap();

        for (&id, &declaration) in &old.declarations {
            if let Some((&other, _)) = fresh.iter().find(|(_, value)| **value == declaration) {
                fresh.remove(&other);
                let key = self.runtime.ids.remove(&other).unwrap();
                self.runtime.ids.insert(id, key);
            } else if old.mesh.as_ref().is_some_and(|asset| {
                asset.resolved_links().iter().any(|link| {
                    LinkDeclaration::new(
                        link.declaration,
                        link.endpoints.map(|point| point - old.origin_translation),
                    ) == declaration
                })
            }) || base
                .resolve_link(
                    declaration.spec,
                    declaration
                        .source_endpoints
                        .map(|point| point + self.origin_translation),
                )
                .is_err()
            {
                continue;
            }
            if !self.runtime.ids.contains_key(&id)
                && self
                    .runtime
                    .insert(id, |tx, key| {
                        tx.upsert_link(
                            key,
                            desc(declaration.spec, declaration.source_endpoints),
                            hodox::filter::OffMeshLinkPolicy::Open,
                        )
                    })
                    .is_err()
            {
                continue;
            }
            self.declarations.insert(id, declaration);
            if let Some(&motion) = old.motions.get(&id) {
                self.motions.insert(id, motion);
            }
            if let Some(&policy) = old.policies.get(&id) {
                self.policies.insert(id, policy);
            }
        }
        self.declarations.append(&mut fresh);
        self.topology = old.topology;
        self.ecs_carves = old.ecs_carves;
        if !self.set_carves(old.footprints.clone()) {
            self.bump();
            self.reindex();
        }
    }
}

pub(super) fn desc(spec: OffMeshLink2d, [a, b]: [DVec2; 2]) -> hodox::OffMeshLinkDesc2d {
    hodox::OffMeshLinkDesc2d::new(to_h(a), to_h(b))
        .bidirectional(spec.bidirectional)
        .cost_multiplier(spec.cost_multiplier.into())
        .tag(spec.tag)
        .area(hodox::filter::NavAreaId::new(spec.area.0).unwrap())
        .max_snap_distance(spec.max_snap_distance.into())
}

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
        self.bump();
        self.reindex();
        Ok(id)
    }

    pub fn remove_off_mesh_link(&mut self, id: OffMeshLinkId) -> bool {
        if !self.runtime.remove(id) || self.declarations.remove(&id).is_none() {
            return false;
        }
        self.motions.remove(&id);
        self.policies.remove(&id);
        self.bump();
        self.reindex();
        true
    }

    fn move_links(
        &mut self,
        changes: &crate::traversal::MotionChanges<DVec2>,
    ) -> Option<std::collections::BTreeSet<OffMeshLinkId>> {
        self.reindex_batch(changes)
    }

    fn motions_published(&mut self, _: &crate::traversal::MotionChanges<DVec2>) {
        self.bump();
    }

    fn motion_changed(&mut self, _: OffMeshLinkId) {
        self.bump();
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
    ) -> crate::runtime::Search<Option<crate::runtime::Runtime<hodox::verim::DVec2>>> {
        if filter.area_mask == crate::NavAreaMask::ALL {
            return Ok(None);
        }
        let mesh = self.mesh().ok_or(hodox::SearchOutcome::Unknown)?;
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
                    crate::traversal::effective_policy(
                        self.off_mesh_link_policy(id)
                            .ok_or(hodox::SearchOutcome::Invalidated)?,
                        self.motions.get(&id).is_none_or(|m| m.ready),
                    )
                    .into(),
                );
            }
        }
        let Some((mut fork, tx)) = fork else {
            return Ok(None);
        };
        fork.world
            .commit(tx)
            .map_err(|_| hodox::SearchOutcome::Invalidated)?;
        Ok(Some(fork))
    }
    pub(super) fn reindex(&mut self) {
        self.reindex_batch(&[]);
    }

    pub(super) fn reindex_batch(
        &mut self,
        changes: &crate::traversal::MotionChanges<DVec2>,
    ) -> Option<std::collections::BTreeSet<OffMeshLinkId>> {
        let pending: BTreeMap<_, _> = changes.iter().copied().collect();
        let mut moved = std::collections::BTreeSet::new();
        let mut links = BTreeMap::new();
        let mut tx = self.runtime.tx();
        let mut dirty = false;
        if let Some(mesh) = self.mesh().filter(|_| !self.declarations.is_empty()) {
            let mut budget = LinkBudget::default();
            let mut unavailable = Vec::new();
            // Reserve stationary registrations first. Pending anchors can swap docks.
            for (&id, &declaration) in self
                .declarations
                .iter()
                .filter(|(id, _)| !pending.contains_key(id))
                .chain(pending.keys().map(|id| (id, &self.declarations[id])))
            {
                let spec = declaration.spec;
                let motion = self.motions.get(&id);
                let sample = pending.get(&id);
                let ready = sample.map_or_else(|| motion.is_none_or(|m| m.ready), Option::is_some);
                let last = sample
                    .copied()
                    .flatten()
                    .or_else(|| motion.and_then(|m| m.published));
                let source = last.unwrap_or(declaration.source_endpoints);
                let endpoints = source.map(|point| point + self.origin_translation);
                let Some(&key) = self.runtime.ids.get(&id) else {
                    continue;
                };
                let resolved = ready
                    .then(|| self.resolve_live(mesh, spec, endpoints).ok())
                    .flatten()
                    .filter(|link| link.start.position != link.end.position)
                    .filter(|link| budget.insert(link.key(), link.incident_faces()).is_ok());
                let admitted = resolved.is_some();
                if !admitted && (!ready || sample.is_some()) {
                    unavailable.push(id);
                }
                if admitted && sample.is_some() {
                    moved.insert(id);
                }
                let policy =
                    crate::traversal::effective_policy(self.off_mesh_link_policy(id)?, admitted);
                let view = self.view();
                if last.is_some() && (admitted || (!ready && sample.is_none())) {
                    let d = desc(spec, source);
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
                        if let Some(link) = resolved {
                            links.insert(id, link);
                        }
                        continue;
                    }
                }
                if view.policy(key) != Some(policy.into()) {
                    tx.set_link_policy(key, policy.into());
                    dirty = true;
                }
                let Some(link) = resolved else { continue };
                links.insert(id, link);
            }
            // Riders can still resolve a platform between docks. Keep a closed
            // registration at the last published dock, independently of readiness.
            unavailable.sort_unstable();
            for id in unavailable {
                let declaration = self.declarations[&id];
                let endpoints = self
                    .motions
                    .get(&id)
                    .and_then(|m| m.published)
                    .unwrap_or(declaration.source_endpoints)
                    .map(|p| p + self.origin_translation);
                if let Ok(link) = self.resolve_live(mesh, declaration.spec, endpoints)
                    && budget.insert(link.key(), link.incident_faces()).is_ok()
                {
                    links.insert(id, link);
                }
            }
        }
        if dirty {
            self.runtime.commit(tx).ok()?;
        }
        self.links = Arc::new(links);
        Some(moved)
    }

    // Match unchanged authored declarations exactly. Preserve runtime registrations
    // that still project, and never recycle a removed declaration's handle.
    pub(super) fn restore_links(&mut self, old: &Self) {
        let mut fresh = std::mem::take(&mut self.declarations);
        let base = self.mesh.as_ref().unwrap();

        let key = |d: &LinkDeclaration| {
            let spec = d.spec;
            let [a, b] = d.source_endpoints.map(|v| v.to_array());
            let snap = spec.max_snap_distance;
            (
                crate::asset::LinkKey::new(
                    [(0, a), (1, b)],
                    spec.bidirectional,
                    spec.cost_multiplier,
                    spec.area,
                    spec.tag,
                ),
                if snap == 0. { 0 } else { snap.to_bits() },
            )
        };
        let matches =
            crate::traversal::remap_authored(&old.declarations, &fresh, &mut self.motions, key);
        let authored = old
            .mesh
            .iter()
            .flat_map(|mesh| mesh.resolved_links())
            .map(|link| {
                key(&LinkDeclaration::new(
                    link.declaration,
                    link.endpoints.map(|p| p - old.origin_translation),
                ))
            })
            .collect::<std::collections::HashSet<_>>();
        for (&id, &declaration) in &old.declarations {
            if let Some(&other) = matches.get(&id) {
                fresh.remove(&other);
                let key = self.runtime.ids.remove(&other).unwrap();
                self.runtime.ids.insert(id, key);
            } else if authored.contains(&key(&declaration))
                || base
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
                let motion = if matches.contains_key(&id) {
                    motion.reloaded(self.motions.get(&id))
                } else {
                    motion
                };
                self.motions.insert(id, motion);
            } else if let Some(motion) = self.motions.get_mut(&id) {
                motion.revision += 1;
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

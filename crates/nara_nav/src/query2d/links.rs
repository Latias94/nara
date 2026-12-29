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
        self.runtime.insert(
            id,
            desc(spec, endpoints.map(|p| p - self.origin_translation)),
            hodox::filter::OffMeshLinkPolicy::Open,
        )?;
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
        self.update_obstacles_on_island(Default::default(), obstacles)
    }
    /// Replace the standalone obstacle set, interpreting poses in world coordinates.
    pub fn update_obstacles_on_island<'a>(
        &mut self,
        island: hodox::identity::IslandId,
        obstacles: impl IntoIterator<Item = (&'a crate::NavObstacle2d, nara_core::Affine2)>,
    ) -> bool {
        let mut footprints = Vec::new();
        for (obstacle, pose) in obstacles {
            obstacle.world_shape(pose, island, &mut footprints);
        }
        self.ecs_carves = false;
        self.set_carves(footprints)
    }

    pub(crate) fn set_ecs_carves(&mut self, footprints: &mut Vec<crate::runtime::Carve>) -> bool {
        self.ecs_carves = true;
        let view = self.view();
        footprints.retain(|c| c.island.0 == 0 || view.island(c.island).is_some());
        if self.footprints == *footprints {
            return self.continue_carve();
        }
        self.set_carves(std::mem::take(footprints))
    }

    pub(crate) fn set_carves(&mut self, footprints: Vec<crate::runtime::Carve>) -> bool {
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

    pub(super) fn publish_carves(&mut self, mut footprints: Vec<crate::runtime::Carve>) {
        let offset = self.origin_translation;
        let view = self.view();
        footprints.retain(|c| c.island.0 == 0 || view.island(c.island).is_some());
        let bounds = self.runtime.resolve_carves(
            &self.footprints,
            &footprints,
            glam::DVec3::new(offset.x, 0., offset.y),
        );
        if self.runtime.replace_obstacles(bounds.into_iter()).is_err() {
            return;
        }
        // An edge crossing can be unrepresentable in binary64. Retry only a
        // precision failure, conservatively expanding a single box by one grid unit.
        if let Ok(report) = self.runtime.carve(32)
            && report.deferred.iter().any(|d| {
                d.reason == hodox::CarveFailure::Construction(hodox::CarveError::PrecisionLoss)
            })
            && let [obstacle] = self.runtime.obstacles.as_slice()
            && let hodox::ObstacleShape::Aabb { min, max } = obstacle.shape
            && let Some(work) = self.runtime.world.next_dirty_tile()
        {
            let adjusted = [DVec2::X, DVec2::Y, DVec2::ONE]
                .into_iter()
                .find_map(|step| {
                    let delta = to_h(step / 256.);
                    let (lo, hi) = (min - delta, max + delta);
                    let mut trial = hodox::DynamicObstacle::aabb(lo, hi).on_island(obstacle.island);
                    trial.padding = obstacle.padding;
                    hodox::carve_tile(work.base, [trial], Default::default())
                        .ok()
                        .map(|_| hodox::DynamicObstacle::aabb(lo, hi).on_island(obstacle.island))
                });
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
                        tx.upsert_link(key, d, policy.into());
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
                    .insert(
                        id,
                        desc(declaration.spec, declaration.source_endpoints),
                        hodox::filter::OffMeshLinkPolicy::Open,
                    )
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

impl NavMesh2dQuery {
    fn edit_island(
        &mut self,
        edit: impl FnOnce(&mut hodox::NavTransaction<hodox::verim::DVec2>),
    ) -> Result<(), hodox::TransactionError> {
        let mut tx = self.runtime.tx();
        edit(&mut tx);
        self.runtime.commit(tx)?;
        self.bump();
        Ok(())
    }
    pub fn mount_island(
        &mut self,
        id: hodox::identity::IslandId,
        pose: hodox::IslandPose2d,
    ) -> Result<(), hodox::TransactionError> {
        self.edit_island(|tx| tx.mount_island(id, pose))
    }
    pub fn mount_tile_on_island(
        &mut self,
        id: hodox::identity::IslandId,
        coord: hodox::identity::TileCoord,
        tile: impl Into<hodox::TilePackage2d>,
    ) -> Result<(), hodox::TransactionError> {
        self.edit_island(|tx| tx.mount_tile_on_island(id, coord, tile))
    }
    pub fn unmount_island(
        &mut self,
        id: hodox::identity::IslandId,
    ) -> Result<(), hodox::TransactionError> {
        self.runtime.unmount_island(id)?;
        self.footprints.retain(|o| o.island != id);
        self.bump();
        Ok(())
    }
    pub fn set_island_pose(
        &mut self,
        id: hodox::identity::IslandId,
        pose: hodox::IslandPose2d,
    ) -> Result<bool, hodox::TransactionError> {
        let old = self
            .view()
            .island(id)
            .ok_or(hodox::TransactionError::InvalidIsland)?
            .pose;
        let yaw = (pose.yaw_rad - old.yaw_rad).rem_euclid(std::f64::consts::TAU);
        if (pose.translation - old.translation).length_squared() <= 1e-6
            && yaw.min(std::f64::consts::TAU - yaw) <= 1e-4
        {
            return Ok(false);
        }
        self.edit_island(|tx| tx.set_island_pose(id, pose))?;
        Ok(true)
    }
}

type Attachments = HashMap<nara_ecs::Entity, crate::runtime::Attachment>;
impl NavMesh2dQuery {
    pub(crate) fn obstacle_pose(
        &self,
        entity: nara_ecs::Entity,
        obstacle: &crate::NavObstacle2d,
        pose: nara_core::Affine2,
        island: hodox::identity::IslandId,
        footprints: &mut Vec<crate::runtime::Carve>,
        (previous, bound): (&Attachments, &mut Attachments),
    ) -> Option<(Vec2, f32)> {
        let index = footprints.len();
        let radius = obstacle.world_shape(pose, island, footprints)?;
        if island.0 == 0 {
            return Some((pose.translation, radius));
        }
        let plane = |p: DVec2| glam::DVec3::new(p.x, 0., p.y);
        let offset = plane(self.origin_translation);
        if let Some(c) = footprints.get_mut(index) {
            c.center -= offset;
        }
        let Some((binding, live)) = crate::runtime::Attachment::resolve(
            &self.view(),
            island,
            plane(pose.translation.as_dvec2()) - offset,
            previous.get(&entity),
            footprints.get_mut(index),
        ) else {
            footprints.truncate(index);
            return None;
        };
        bound.insert(entity, binding);
        Some((
            (DVec2::new(live.x, live.z) + self.origin_translation).as_vec2(),
            radius,
        ))
    }
}

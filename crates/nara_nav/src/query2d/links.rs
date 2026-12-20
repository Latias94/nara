use super::*;
use crate::asset::{LinkBudget, MAX_ROWS};

crate::traversal::motion_api!(
    NavMesh2dQuery,
    Vec2,
    DVec2,
    as_dvec2,
    as_vec2,
    |_: &NavMesh2dQuery| DVec2::ZERO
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

        let link = self.resolve_live(mesh, spec)?;
        if link.start.position == link.end.position {
            return Err(NavQueryError::InvalidLinkEndpoints);
        }
        let mut budget = LinkBudget::default();
        for resolved in self.links.values() {
            budget.insert(resolved.key(), resolved.incident_faces())?;
        }
        budget.insert(link.key(), link.incident_faces())?;
        let id = OffMeshLinkId::allocate()?;
        self.declarations.insert(id, spec);
        self.motion_changed(id);
        Ok(id)
    }

    pub fn remove_off_mesh_link(&mut self, id: OffMeshLinkId) -> bool {
        if self.declarations.remove(&id).is_none() {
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
            if let Some([start, end]) = points
                && let Some(mesh) = self.base.as_ref()
                && mesh
                    .resolve_link(OffMeshLink2d {
                        start: start.as_vec2(),
                        end: end.as_vec2(),
                        ..self.declarations[&id]
                    })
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
        let mut rings = Vec::new();
        for (obstacle, pose) in obstacles {
            obstacle.world_shape(pose, &mut rings);
        }
        self.set_carves(rings)
    }

    pub(crate) fn set_carves(&mut self, rings: Vec<Vec<DVec2>>) -> bool {
        if self.rings == rings {
            return false;
        }
        self.mesh = self
            .base
            .as_ref()
            .and_then(|base| carve::carve(base, &rings));
        self.rings = rings;
        self.carve_revision = Arc::new(());
        self.bump();
        self.reindex();
        true
    }

    fn resolve_live(
        &self,
        mesh: &NavMesh2dAsset,
        spec: OffMeshLink2d,
    ) -> Result<ResolvedLink2d, NavQueryError> {
        let link = mesh.resolve_link(spec)?;
        // A carve may cover a dock. Never snap across the cut to another bank.
        if let Some(base) = self.base.as_deref().filter(|_| !self.rings.is_empty()) {
            let original = base.resolve_link(spec)?;
            if original.start.position.as_vec2() != link.start.position.as_vec2()
                || original.end.position.as_vec2() != link.end.position.as_vec2()
            {
                return Err(NavQueryError::InvalidLinkEndpoints);
            }
        }
        Ok(link)
    }

    pub(super) fn reindex(&mut self) {
        let mut links = BTreeMap::new();
        let mut outgoing = HashMap::<_, Vec<_>>::new();
        let mut bound = 1_f64;
        if let Some(mesh) = self.mesh().filter(|_| !self.declarations.is_empty()) {
            let mut budget = LinkBudget::default();
            for (&id, &declaration) in &self.declarations {
                let mut spec = declaration;
                if let Some(motion) = self.motions.get(&id)
                    && motion.ready
                    && let Some([a, b]) = motion.last
                {
                    spec.start = a.as_vec2();
                    spec.end = b.as_vec2();
                }
                let Ok(link) = self.resolve_live(mesh, spec) else {
                    continue;
                };
                if budget.insert(link.key(), link.incident_faces()).is_err() {
                    continue;
                }
                bound = bound.min(f64::from(spec.cost_multiplier));
                let mut add = |anchor: &LinkAnchor2d, reverse| {
                    for &face in anchor.faces.iter() {
                        outgoing
                            .entry(face)
                            .or_default()
                            .push(DirectedLink { id, reverse });
                    }
                };
                add(&link.start, false);
                if spec.bidirectional {
                    add(&link.end, true);
                }
                links.insert(id, link);
            }
        }
        self.link_bound = bound;
        self.outgoing = Arc::new(outgoing);
        self.links = Arc::new(links);
    }

    // Match unchanged authored declarations exactly. Preserve runtime registrations
    // that still project, and never recycle a removed declaration's handle.
    pub(super) fn restore_links(&mut self, old: &Self) {
        let mut fresh = std::mem::take(&mut self.declarations);
        let base = self.base.as_ref().unwrap();

        for (&id, &spec) in &old.declarations {
            if let Some((&other, _)) = fresh.iter().find(|(_, s)| **s == spec) {
                fresh.remove(&other);
            } else if old
                .base
                .as_ref()
                .is_some_and(|b| b.off_mesh_links().any(|s| s == spec))
                || base.resolve_link(spec).is_err()
            {
                continue;
            }
            self.declarations.insert(id, spec);
            if let Some(&motion) = old.motions.get(&id) {
                self.motions.insert(id, motion);
            }
            if let Some(&policy) = old.policies.get(&id) {
                self.policies.insert(id, policy);
            }
        }
        self.declarations.append(&mut fresh);
        self.topology = old.topology;
        if !self.set_carves(old.rings.clone()) {
            self.bump();
            self.reindex();
        }
    }
}

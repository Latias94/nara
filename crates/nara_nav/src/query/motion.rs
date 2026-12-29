use super::*;
use hodox::identity::SurfaceKey;
use std::collections::BTreeSet;

crate::traversal::motion_api!(
    NavMesh3dQuery,
    Vec3,
    DVec3,
    as_dvec3,
    as_vec3,
    |q: &NavMesh3dQuery| q.source_to_local,
    |q: &NavMesh3dQuery, id| !q.gangplanks.contains_key(&id)
);

impl NavMesh3dQuery {
    pub(crate) fn constrain_step(
        &self,
        start: DVec3,
        end: DVec3,
        filter: &NavQueryFilter,
        current: &mut Option<SurfaceKey>,
        finish: impl FnOnce(DVec3, hodox::SurfaceLocation3d, &[hodox::SurfaceVisit]),
    ) -> Option<(DVec3, bool)> {
        let point = to_h(start - self.source_to_local);
        let view = self.view();
        let f = self.runtime.filter(filter);
        let loc = match *current {
            Some(key) => hodox::SurfaceLocation3d { key, point },
            None => self.runtime.nearest(point, 0.001, filter)?,
        };
        let loc = if let Some(valid) = view.query().validate_location(loc, f) {
            valid
        } else {
            let hit = self.runtime.nearest(point, 1e-6, filter)?;
            if (
                hit.key.island,
                hit.key.incarnation,
                hit.key.tile,
                hit.key.sheet,
            ) != (
                loc.key.island,
                loc.key.incarnation,
                loc.key.tile,
                loc.key.sheet,
            ) {
                return None;
            }
            hit
        };
        self.runtime.walk(
            loc,
            to_h(end - start),
            hodox::SurfaceMotionMode::Stop,
            filter,
            |hit, visits| {
                *current = Some(hit.location.key);
                let point = from_h(hit.location.point) + self.source_to_local;
                finish(point, hit.location, visits);
                (
                    point,
                    hit.hit_wall.is_some() || hit.outcome != hodox::SurfaceMotionOutcome::Complete,
                )
            },
        )
    }
    pub(super) fn restore_links(&mut self, old: &Self) -> Result<(), NavQueryError> {
        let (Some(surface), Some(previous)) = (&mut self.surface, &old.surface) else {
            return Ok(());
        };
        let mut moving = Vec::new();
        let matches = crate::traversal::remap_authored(
            &previous.authored,
            &surface.authored,
            &mut self.motions,
            |d: &LinkDeclaration| {
                let spec = d.link;
                let [a, b] = [spec.start, spec.end].map(|v| v.as_dvec3().to_array());
                let snap = d.max_snap_distance;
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
            },
        );
        for (id, new) in matches {
            let spec = previous.authored[&id];
            let resolved = surface.links.unindex(new, &surface.asset).unwrap();
            let key = self.runtime.ids.remove(&new).unwrap();
            self.runtime.ids.insert(id, key);
            surface.authored.remove(&new);
            surface.authored.insert(id, spec);
            surface
                .links
                .insert(id, resolved, &surface.asset)
                .expect("same baked indices");
            if let Some(points) = old.motions.get(&id).and_then(|m| m.published) {
                moving.push((id, Some(points)));
            }
        }
        // A runtime link may occupy the original dock of a moving baked link.
        let moved = self
            .move_links(&moving)
            .ok_or(NavQueryError::LinkUnavailable)?;
        if moved.len() != moving.len() {
            return Err(NavQueryError::InvalidLinkEndpoints);
        }
        let surface = self.surface.as_mut().unwrap();
        for id in old.off_mesh_link_ids() {
            if old.gangplanks.contains_key(&id) {
                // The fresh asset cannot bind a runtime island from the outgoing world.
                return Err(NavQueryError::LinkUnavailable);
            }
            let authored = previous.authored.contains_key(&id);
            if authored {
                if !surface.authored.contains_key(&id) {
                    continue;
                }
            } else {
                let prior = previous.links.entries[&id];
                let link = prior
                    .declaration
                    .resolve_endpoints(surface.asset.surface_index(), prior.endpoints)?;
                surface.links.insert(id, link, &surface.asset)?;
                self.runtime
                    .insert(id, link.desc(), hodox::filter::OffMeshLinkPolicy::Open)?;
            }
            let requested = previous
                .links
                .policies
                .get(&id)
                .copied()
                .unwrap_or_default();
            if requested != OffMeshLinkPolicy::Open {
                surface.links.policies.insert(id, requested);
            }
            if let Some(mut motion) = old.motions.get(&id).copied() {
                if authored {
                    motion = motion.reloaded(self.motions.get(&id));
                }
                if !motion.ready {
                    surface.links.unavailable.insert(id);
                }
                self.motions.insert(id, motion);
            } else if let Some(motion) = self.motions.get_mut(&id) {
                motion.revision += 1;
            }
            if !self.runtime.set_policy(
                id,
                crate::traversal::effective_policy(
                    requested,
                    !surface.links.unavailable.contains(&id),
                ),
            ) {
                return Err(NavQueryError::LinkUnavailable);
            }
        }
        Ok(())
    }

    fn move_links(
        &mut self,
        changes: &crate::traversal::MotionChanges<DVec3>,
    ) -> Option<BTreeSet<OffMeshLinkId>> {
        let surface = self.surface.as_mut().unwrap();
        let links = &mut surface.links;
        let asset = &surface.asset;
        let mut batch = Vec::new();
        for &(id, points) in changes {
            let Some(endpoints) = points else { continue };
            let old = links.entries[&id];
            if let Ok(next) = old
                .declaration
                .resolve_endpoints(asset.surface_index(), endpoints)
                && next.start.position != next.end.position
            {
                batch.push((id, old, next));
            }
        }
        // Commit valid moves (including swaps) while isolating conflicting links.
        let (moved, _rejected) = crate::traversal::plan_link_batch(
            links,
            &batch,
            crate::asset::MAX_LINKS_PER_FACE,
            |link| crate::traversal::PlacementSpec {
                key: link.key(),
                faces: crate::traversal::PlacementFaces::from_iter(link.incident_faces()),
            },
            (
                links::OffMeshLinks::contains_key,
                links::OffMeshLinks::face_degree,
            ),
            |conflict| match conflict {
                crate::traversal::BatchConflict::Duplicate => NavQueryError::DuplicateLink,
                crate::traversal::BatchConflict::FaceDegree(face) => {
                    NavQueryError::LinkDegree(face)
                }
            },
        );
        self.runtime
            .publish_placements(
                changes,
                batch.iter().map(|&(id, _, next)| {
                    (
                        id,
                        next.desc(),
                        links.policies.get(&id).copied().unwrap_or_default(),
                    )
                }),
                &moved,
            )
            .ok()?;
        for &id in &moved {
            links.unindex(id, asset);
        }
        for (id, _, next) in batch {
            if moved.contains(&id) {
                links.insert(id, next, asset).expect("verified placement");
            }
        }
        Some(moved)
    }

    fn motions_published(&mut self, changes: &crate::traversal::MotionChanges<DVec3>) {
        for &(id, _) in changes {
            self.motion_changed(id);
        }
    }
    pub(super) fn motion_changed(&mut self, id: OffMeshLinkId) {
        let links = &mut self.surface.as_mut().unwrap().links;
        if self.motions[&id].ready {
            links.unavailable.remove(&id);
        } else {
            links.unavailable.insert(id);
        }
        self.removal_ancestors.clear();
        self.removal_revision = RemovalRevision::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NavLinkAnchor::World;
    use std::sync::Arc;

    fn strip_mesh(segments: usize) -> NavMesh3dAsset {
        let mut vertices = Vec::with_capacity(segments * 8);
        let mut faces = Vec::with_capacity(segments * 4);
        for seg in 0..segments {
            let z0 = (seg as f32) * 4.0;
            let z1 = z0 + 4.0;
            for x in [0.0_f32, 6.0_f32] {
                let base = vertices.len() as u32;
                vertices.extend_from_slice(&[
                    Vec3::new(x, 0.0, z0),
                    Vec3::new(x + 3.0, 0.0, z0),
                    Vec3::new(x + 3.0, 0.0, z1),
                    Vec3::new(x, 0.0, z1),
                ]);
                faces.push([base, base + 1, base + 2]);
                faces.push([base, base + 2, base + 3]);
            }
        }
        NavMesh3dAsset::new(vertices, faces).unwrap()
    }

    fn dock(z: f32) -> OffMeshLink3d {
        OffMeshLink3d {
            start: Vec3::new(2.0, 0.0, z),
            end: Vec3::new(8.0, 0.0, z),
            bidirectional: false,
            cost_multiplier: 1.0,
            area: NavAreaId(0),
            tag: 1,
        }
    }

    #[test]
    fn rejected_placement_preserves_host_indices_and_sample() {
        let mut nav = NavMesh3dQuery::new(Arc::new(strip_mesh(1))).unwrap();
        let id = nav.add_off_mesh_link(dock(1.), 0.).unwrap();
        let target = dock(2.);
        assert!(nav.set_off_mesh_link_anchors(id, World(target.start), World(target.end)));
        let old = nav.surface.as_ref().unwrap().links.entries[&id];
        let motion = nav.motions[&id];
        let token = nav.stage_connectivity(false).unwrap();
        assert!(!nav.update_link_anchors(|_, _| None));
        let links = &nav.surface.as_ref().unwrap().links;
        assert_eq!(links.entries[&id].endpoints, old.endpoints);
        assert!(links.contains_key(&old.key()));
        assert_eq!(nav.motions[&id], motion);
        nav.cancel_connectivity(&token).unwrap();
        assert!(nav.update_link_anchors(|_, _| None));
        assert_eq!(
            nav.surface.unwrap().links.entries[&id].endpoints[0],
            target.start.as_dvec3()
        );
    }

    #[test]
    fn reload_keeps_one_jump_registration_and_tiled_kind() {
        let mesh = strip_mesh(1)
            .with_navigation(
                vec![NavAreaId(0); 4],
                crate::filter::DEFAULT_AREA_COSTS,
                vec![LinkDeclaration {
                    link: dock(1.),
                    max_snap_distance: 0.,
                }],
            )
            .unwrap();
        let mut bundle = mesh.bundle().clone();
        bundle.links.values_mut().next().unwrap().traversal = hodox::filter::OffMeshKind(1);
        let mesh = Arc::new(NavMesh3dAsset::from_bundle(bundle).unwrap());
        let old = NavMesh3dQuery::new(mesh.clone()).unwrap();
        let id = old.off_mesh_link_ids()[0];
        let mut fresh = NavMesh3dQuery::new(mesh.clone()).unwrap();
        fresh.restore_links(&old).unwrap();
        assert_eq!(fresh.motions.keys().copied().collect::<Vec<_>>(), [id]);
        assert_eq!(
            fresh.off_mesh_link_kind(id),
            Some(crate::NavTraversalKind::Jump)
        );
        let grid = crate::TiledNavMesh3d::from_mesh(Default::default(), &mesh).unwrap();
        assert_eq!(
            grid.off_mesh_link_kind(grid.off_mesh_link_ids()[0]),
            Some(crate::NavTraversalKind::Jump)
        );
    }

    #[test]
    fn spatial_reload_preserves_only_explicit_kind_overrides() {
        use crate::NavTraversalKind::*;
        let mesh = strip_mesh(1)
            .with_navigation(
                vec![NavAreaId(0); 4],
                crate::filter::DEFAULT_AREA_COSTS,
                vec![LinkDeclaration {
                    link: dock(1.),
                    max_snap_distance: 0.,
                }],
            )
            .unwrap();
        let mut bundle = mesh.bundle().clone();
        bundle.links.values_mut().next().unwrap().traversal = hodox::filter::OffMeshKind(1);
        let mut old =
            NavMesh3dQuery::new(Arc::new(NavMesh3dAsset::from_bundle(bundle).unwrap())).unwrap();
        let id = old.off_mesh_link_ids()[0];
        for explicit in [false, true] {
            if explicit {
                assert!(old.set_off_mesh_link_kind(id, Jump));
            }
            let mut fresh = NavMesh3dQuery::new(Arc::new(mesh.clone())).unwrap();
            fresh.restore_links(&old).unwrap();
            assert_eq!(
                fresh.off_mesh_link_kind(id),
                Some(if explicit { Jump } else { Linear })
            );
            assert_eq!(fresh.off_mesh_link_revision(id), Some(u64::from(!explicit)));
        }
    }
    #[test]
    fn incomplete_connectivity_is_not_disconnection() {
        let mut nav = NavMesh3dQuery::new(Arc::new(strip_mesh(1))).unwrap();
        let link = dock(1.);
        nav.publish_connectivity(nav.prepare_connectivity(false))
            .unwrap();
        assert!(matches!(
            nav.reachability(link.start, link.end, 0.),
            crate::NavReachability::Unknown
        ));
        nav.publish_connectivity(nav.prepare_connectivity(true))
            .unwrap();
        assert!(matches!(
            nav.reachability(link.start, link.end, 0.),
            crate::NavReachability::Partial(_)
        ));
    }

    #[test]
    fn move_links_long_conflict_chain_commits_with_linear_inserts() {
        const CHAIN_LEN: usize = 256;
        let mesh = Arc::new(strip_mesh(32));
        let mut nav = NavMesh3dQuery::new(mesh).unwrap();
        let mut ids = Vec::with_capacity(CHAIN_LEN);
        for i in 0..CHAIN_LEN {
            let z = 0.25 + (i as f32) * 0.45;
            ids.push(nav.add_off_mesh_link(dock(z), 0.0).unwrap());
        }
        let stationary_z = 0.25 + (CHAIN_LEN as f32) * 0.45;
        let stationary = nav.add_off_mesh_link(dock(stationary_z), 0.0).unwrap();
        nav.set_off_mesh_link_policy(stationary, OffMeshLinkPolicy::Closed);

        // Verify the planner leaves the original entries in `OffMeshLinks`.
        let surface = nav.surface.as_mut().unwrap();
        let links = &mut surface.links;
        let asset = &surface.asset;
        let mut batch = Vec::with_capacity(CHAIN_LEN);
        for (i, &id) in ids.iter().enumerate() {
            let old = links.entries[&id];
            let target = dock(0.25 + ((i + 1) as f32) * 0.45);
            let next = old
                .declaration
                .resolve_endpoints(
                    asset.surface_index(),
                    [target.start.as_dvec3(), target.end.as_dvec3()],
                )
                .unwrap();
            batch.push((id, old, next));
        }
        let (moved, rejected) = crate::traversal::plan_link_batch(
            links,
            &batch,
            crate::asset::MAX_LINKS_PER_FACE,
            |link| crate::traversal::PlacementSpec {
                key: link.key(),
                faces: crate::traversal::PlacementFaces::from_iter(link.incident_faces()),
            },
            (
                links::OffMeshLinks::contains_key,
                links::OffMeshLinks::face_degree,
            ),
            |conflict| match conflict {
                crate::traversal::BatchConflict::Duplicate => NavQueryError::DuplicateLink,
                crate::traversal::BatchConflict::FaceDegree(face) => {
                    NavQueryError::LinkDegree(face)
                }
            },
        );
        assert!(moved.is_empty());
        assert_eq!(rejected.len(), CHAIN_LEN);
        assert_eq!(links.entries.len(), CHAIN_LEN + 1);

        // Also exercise public `update_link_anchors` end-to-end on the 256-link chain.
        for (i, &id) in ids.iter().enumerate() {
            let target = dock(0.25 + ((i + 1) as f32) * 0.45);
            nav.set_off_mesh_link_anchors(id, World(target.start), World(target.end));
        }
        assert!(nav.update_link_anchors(|_, _| None));
        assert!(ids.iter().all(|&id| !nav.motions[&id].ready));

        // Removing the stationary blocker unblocks the entire 256-link chain in one batch.
        assert!(nav.remove_off_mesh_link(stationary));
        assert!(nav.update_link_anchors(|_, _| None));
        assert!(ids.iter().all(|&id| nav.motions[&id].ready));
    }
}

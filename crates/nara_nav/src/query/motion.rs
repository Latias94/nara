use super::*;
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
    pub(super) fn restore_links(&mut self, old: &Self) {
        let (Some(surface), Some(previous)) = (&mut self.surface, &old.surface) else {
            return;
        };
        let mut moving = Vec::new();
        for (&id, &spec) in &previous.authored {
            let Some((&new, _)) = surface.authored.iter().find(|(_, v)| **v == spec) else {
                continue;
            };
            let resolved = surface.links.unindex(new, &surface.asset).unwrap();
            let key = self.runtime.ids.remove(&new).unwrap();
            self.runtime.ids.insert(id, key);
            surface.authored.remove(&new);
            surface.authored.insert(id, spec);
            surface
                .links
                .insert(id, resolved, &surface.asset)
                .expect("same baked indices");
            if let Some(&motion) = old.motions.get(&id)
                && motion.anchors.is_some()
            {
                moving.push((id, Some(previous.links.entries[&id].endpoints)));
            }
        }
        // A runtime link may occupy the original dock of a moving baked link.
        let moved = self.move_links(&moving);
        let surface = self.surface.as_mut().unwrap();
        for id in old.off_mesh_link_ids() {
            if old.gangplanks.contains_key(&id) {
                continue;
            }
            let authored = previous.authored.contains_key(&id);
            if authored {
                if !surface.authored.contains_key(&id) {
                    continue;
                }
            } else {
                let prior = previous.links.entries[&id];
                let Ok(link) = prior
                    .declaration
                    .resolve_endpoints(surface.asset.surface_index(), prior.endpoints)
                else {
                    continue;
                };
                if surface.links.insert(id, link, &surface.asset).is_err() {
                    continue;
                }
            }
            if !authored
                && self
                    .runtime
                    .insert(id, |tx, key| {
                        tx.upsert_link(
                            key,
                            surface.links.entries[&id].desc(),
                            hodox::filter::OffMeshLinkPolicy::Open,
                        )
                    })
                    .is_err()
            {
                surface.links.remove_link(id, &surface.asset);
                continue;
            }
            if let Some(&policy) = previous.links.policies.get(&id) {
                self.runtime.set_policy(id, policy);
                surface.links.policies.insert(id, policy);
            }
            if let Some(mut motion) = old.motions.get(&id).copied() {
                if authored && motion.anchors.is_some() && !moved.contains(&id) {
                    motion.ready = false;
                }
                if !motion.ready {
                    surface.links.unavailable.insert(id);
                    self.runtime.set_policy(id, OffMeshLinkPolicy::Closed);
                }
                self.motions.insert(id, motion);
            }
        }
    }

    fn move_links(
        &mut self,
        changes: &crate::traversal::MotionChanges<DVec3>,
    ) -> BTreeSet<OffMeshLinkId> {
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
                links.unindex(id, asset);
                batch.push((id, old, next));
            }
        }
        // Commit valid moves (including swaps) while isolating conflicting links.
        let (moved, _rejected) = crate::traversal::commit_link_batch(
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
            |links, id, next| links.insert(id, next, asset),
        );
        if !moved.is_empty() {
            let mut tx = self.runtime.tx();
            for &id in &moved {
                tx.upsert_link(
                    self.runtime.ids[&id],
                    links.entries[&id].desc(),
                    links.policies.get(&id).copied().unwrap_or_default().into(),
                );
            }
            if self.runtime.commit(tx).is_err() {
                return BTreeSet::new();
            }
        }
        moved
    }

    fn motion_changed(&mut self, id: OffMeshLinkId) {
        let links = &mut self.surface.as_mut().unwrap().links;
        if self.motions[&id].ready {
            links.unavailable.remove(&id);
        } else {
            links.unavailable.insert(id);
        }
        self.runtime.set_policy(
            id,
            if self.motions[&id].ready {
                links.policies.get(&id).copied().unwrap_or_default()
            } else {
                OffMeshLinkPolicy::Closed
            },
        );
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

        // Verify linear O(N) insert count directly against real `OffMeshLinks`.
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
            links.unindex(id, asset);
            batch.push((id, old, next));
        }
        let mut insert_calls = 0usize;
        let (moved, rejected) = crate::traversal::commit_link_batch(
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
            |links, id, next| {
                insert_calls += 1;
                links.insert(id, next, asset)
            },
        );
        assert!(moved.is_empty());
        assert_eq!(rejected.len(), CHAIN_LEN);
        assert_eq!(insert_calls, CHAIN_LEN);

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

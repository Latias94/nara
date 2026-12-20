use super::*;
use std::collections::BTreeSet;

crate::traversal::motion_api!(
    NavMesh3dQuery,
    Vec3,
    DVec3,
    as_dvec3,
    as_vec3,
    |q: &NavMesh3dQuery| q.source_to_local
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
            if let Some(&policy) = previous.links.policies.get(&id) {
                surface.links.policies.insert(id, policy);
            }
            if let Some(mut motion) = old.motions.get(&id).copied() {
                if authored && motion.anchors.is_some() && !moved.contains(&id) {
                    motion.ready = false;
                }
                if !motion.ready {
                    surface.links.unavailable.insert(id);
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
        // Validate the final layout, including swaps, before publishing any change.
        let mut moved = BTreeSet::new();
        for &(id, _, next) in &batch {
            if links.insert(id, next, asset).is_err() {
                for &key in &moved {
                    links.unindex(key, asset);
                }
                for (key, old, _) in batch {
                    links.insert(key, old, asset).expect("original indices");
                }
                return BTreeSet::new();
            }
            moved.insert(id);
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
        self.removal_ancestors.clear();
        self.removal_revision = RemovalRevision::default();
    }
}

use std::collections::HashMap;

use glam::DVec3;

use crate::asset::{LinkBudget, LinkKey};

use super::{NavMesh3dAsset, NavQueryError, OffMeshLink3d, OffMeshLinkId, ResolvedLink};

#[derive(Debug, Default)]
#[cfg_attr(feature = "rollback", derive(Clone))]
pub(super) struct OffMeshLinks {
    pub(super) unavailable: std::collections::HashSet<OffMeshLinkId>,
    pub(super) policies: HashMap<OffMeshLinkId, crate::OffMeshLinkPolicy>,
    // Count endpoints by connected component, including closed links. A zero
    // count proves no added shortcut can be reached from that component.
    endpoints: HashMap<usize, usize>,

    pub(super) entries: HashMap<OffMeshLinkId, ResolvedLink>,
    budget: LinkBudget<3>,
    presented_keys: HashMap<LinkKey<3>, usize>,
}

impl OffMeshLinks {
    pub(super) fn set_presentation_basis(&mut self, source_to_local: DVec3) {
        self.presented_keys.clear();
        for link in self.entries.values() {
            let key = declaration_key(link.local_declaration(source_to_local));
            *self.presented_keys.entry(key).or_default() += 1;
        }
    }

    pub(super) fn contains_declaration(&self, link: OffMeshLink3d) -> bool {
        self.presented_keys.contains_key(&declaration_key(link))
    }

    pub(super) fn touches(&self, component: usize) -> bool {
        self.endpoints.contains_key(&component)
    }

    pub(super) fn contains_key(&self, key: &LinkKey<3>) -> bool {
        self.budget.contains_key(key)
    }

    pub(super) fn face_degree(&self, face: u32) -> usize {
        self.budget.face_degree(face)
    }

    pub(super) fn add_link(
        &mut self,
        link: ResolvedLink,
        asset: &NavMesh3dAsset,
    ) -> Result<OffMeshLinkId, NavQueryError> {
        let id = OffMeshLinkId::allocate()?;
        self.insert(id, link, asset)?;
        Ok(id)
    }
    pub(super) fn insert(
        &mut self,
        id: OffMeshLinkId,
        link: ResolvedLink,
        asset: &NavMesh3dAsset,
    ) -> Result<(), NavQueryError> {
        self.budget.insert(link.key(), link.incident_faces())?;
        let key = declaration_key(link.local_declaration(asset.source_to_local()));
        *self.presented_keys.entry(key).or_default() += 1;
        for face in link.incident_faces() {
            *self.endpoints.entry(asset.component(face)).or_default() += 1;
        }
        self.entries.insert(id, link);
        Ok(())
    }

    pub(super) fn remove_link(&mut self, id: OffMeshLinkId, asset: &NavMesh3dAsset) -> bool {
        self.policies.remove(&id);
        self.unavailable.remove(&id);
        self.unindex(id, asset).is_some()
    }

    // Moving a link only replaces spatial indices. Admission state belongs to the handle.
    pub(super) fn unindex(
        &mut self,
        id: OffMeshLinkId,
        asset: &NavMesh3dAsset,
    ) -> Option<ResolvedLink> {
        let link = self.entries.remove(&id)?;
        self.budget.remove(link.key(), link.incident_faces());
        let key = declaration_key(link.local_declaration(asset.source_to_local()));
        if let std::collections::hash_map::Entry::Occupied(mut count) =
            self.presented_keys.entry(key)
        {
            *count.get_mut() -= 1;
            if *count.get() == 0 {
                count.remove();
            }
        }
        for triangle in link.incident_faces() {
            let component = asset.component(triangle);
            let count = self
                .endpoints
                .get_mut(&component)
                .expect("registered endpoint");
            *count -= 1;
            if *count == 0 {
                self.endpoints.remove(&component);
            }
        }
        Some(link)
    }

    pub(super) fn link(&self, id: OffMeshLinkId) -> Option<OffMeshLink3d> {
        self.entries.get(&id).map(|entry| entry.declaration.link)
    }
}

fn declaration_key(link: OffMeshLink3d) -> LinkKey<3> {
    LinkKey::new(
        [link.start, link.end].map(|point| (0, point.as_dvec3().to_array())),
        link.bidirectional,
        link.cost_multiplier,
        link.area,
        link.tag,
    )
}

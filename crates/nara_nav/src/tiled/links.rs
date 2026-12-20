use std::collections::{BTreeMap, BTreeSet};

use glam::DVec3;

use super::{NavTileCoord, TiledNavMesh3d, query::Projection, seam::FaceId};
use crate::{
    ActiveOffMeshLink3d, NavQueryError, NavQueryFilter, OffMeshLink3d, OffMeshLinkId,
    OffMeshLinkPolicy,
    asset::{MAX_LINKS_PER_FACE, MAX_ROWS},
    search::DirectedLink,
    traversal::Binding,
};

#[derive(Debug, Clone, Copy)]
pub(super) struct Link {
    pub(super) spec: OffMeshLink3d,
    pub(super) snap: f32,
    pub(super) ready: bool,
    pub(super) anchors: [Projection; 2],
    pub(super) policy: OffMeshLinkPolicy,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Links {
    pub(super) entries: BTreeMap<OffMeshLinkId, Link>,
    incident: BTreeMap<FaceId, Vec<OffMeshLinkId>>,
}

impl Links {
    fn faces([a, b]: [Projection; 2]) -> impl Iterator<Item = FaceId> {
        std::iter::once(a.face).chain((a.face != b.face).then_some(b.face))
    }

    fn insert(&mut self, id: OffMeshLinkId, link: Link) -> Result<(), NavQueryError> {
        for face in Self::faces(link.anchors) {
            if let Some(ids) = self.incident.get(&face) {
                for id in ids {
                    let other = self.entries[id];
                    if (other.anchors == link.anchors
                        || (link.spec.bidirectional
                            && other.anchors == [link.anchors[1], link.anchors[0]]))
                        && other.spec.bidirectional == link.spec.bidirectional
                        && other.spec.area == link.spec.area
                        && other.spec.tag == link.spec.tag
                        && other.spec.cost_multiplier == link.spec.cost_multiplier
                    {
                        return Err(NavQueryError::DuplicateLink);
                    }
                }
                if ids.len() >= MAX_LINKS_PER_FACE {
                    return Err(NavQueryError::LinkDegree(face.triangle));
                }
            }
        }
        for face in Self::faces(link.anchors) {
            let ids = self.incident.entry(face).or_default();
            ids.insert(ids.partition_point(|old| *old < id), id);
        }
        self.entries.insert(id, link);
        Ok(())
    }

    fn remove(&mut self, id: OffMeshLinkId) -> Option<Link> {
        let link = self.entries.remove(&id)?;
        for face in Self::faces(link.anchors) {
            if let Some(ids) = self.incident.get_mut(&face) {
                ids.retain(|&other| other != id);
                if ids.is_empty() {
                    self.incident.remove(&face);
                }
            }
        }
        Some(link)
    }

    pub(super) fn outgoing(&self, face: FaceId) -> impl Iterator<Item = DirectedLink> + '_ {
        self.incident
            .get(&face)
            .into_iter()
            .flatten()
            .flat_map(move |&id| {
                let link = self.entries[&id];
                [false, true].into_iter().filter_map(move |reverse| {
                    (link.ready
                        && link.policy == OffMeshLinkPolicy::Open
                        && (!reverse || link.spec.bidirectional)
                        && link.anchors[usize::from(reverse)].face == face)
                        .then_some(DirectedLink { id, reverse })
                })
            })
    }

    pub(super) fn traverse(&self, key: DirectedLink) -> (OffMeshLink3d, Projection, Projection) {
        let link = self.entries[&key.id];
        let [a, b] = link.anchors;
        if key.reverse {
            (link.spec, b, a)
        } else {
            (link.spec, a, b)
        }
    }
}

crate::traversal::motion_api!(
    TiledNavMesh3d,
    nara_core::Vec3,
    DVec3,
    as_dvec3,
    as_vec3,
    |q: &TiledNavMesh3d| q.source_to_local
);

impl TiledNavMesh3d {
    fn move_links(
        &mut self,
        changes: &crate::traversal::MotionChanges<DVec3>,
    ) -> BTreeSet<OffMeshLinkId> {
        let mut batch = Vec::new();
        for &(id, points) in changes {
            let Some(points) = points else { continue };
            let old = self.links.entries[&id];
            let [Some(a), Some(b)] =
                points.map(|p| self.project(p, old.snap, &NavQueryFilter::default(), false))
            else {
                continue;
            };
            if a.position != b.position {
                self.links.remove(id);
                batch.push((
                    id,
                    old,
                    Link {
                        anchors: [a, b],
                        ..old
                    },
                ));
            }
        }
        let mut moved = BTreeSet::new();
        for &(id, _, next) in &batch {
            if self.links.insert(id, next).is_err() {
                for &key in &moved {
                    self.links.remove(key);
                }
                for (key, old, _) in batch {
                    self.links.insert(key, old).expect("original indices");
                }
                return BTreeSet::new();
            }
            moved.insert(id);
        }
        for (_, old, _) in batch {
            self.link_changed(old.anchors);
        }
        moved
    }

    fn motion_changed(&mut self, id: OffMeshLinkId) {
        let link = self.links.entries.get_mut(&id).unwrap();
        link.ready = self.motions[&id].ready;
        let anchors = link.anchors;
        self.link_changed(anchors);
    }

    /// Endpoints use the current local basis. Unloading either endpoint retires the handle.
    pub fn add_off_mesh_link(
        &mut self,
        spec: OffMeshLink3d,
        max_snap_distance: f32,
    ) -> Result<OffMeshLinkId, NavQueryError> {
        spec.validate()?;
        if self.tiles.is_empty() {
            return Err(NavQueryError::NoMesh);
        }
        if self.links.entries.len() >= MAX_ROWS {
            return Err(NavQueryError::LinkLimit);
        }
        let snap = |point: nara_core::Vec3| {
            self.project(
                point.as_dvec3() - self.source_to_local,
                max_snap_distance,
                &NavQueryFilter::default(),
                false,
            )
            .ok_or(NavQueryError::InvalidLinkEndpoints)
        };
        let anchors = [snap(spec.start)?, snap(spec.end)?];
        if anchors[0].position == anchors[1].position {
            return Err(NavQueryError::InvalidLinkEndpoints);
        }
        let id = OffMeshLinkId::allocate()?;
        self.links.insert(
            id,
            Link {
                spec,
                snap: max_snap_distance,
                ready: true,
                anchors,
                policy: OffMeshLinkPolicy::Open,
            },
        )?;
        self.link_changed(anchors);
        Ok(id)
    }

    #[must_use]
    pub fn off_mesh_link_ids(&self) -> Vec<OffMeshLinkId> {
        self.links.entries.keys().copied().collect()
    }

    #[must_use]
    pub fn off_mesh_link_policy(&self, id: OffMeshLinkId) -> Option<OffMeshLinkPolicy> {
        Some(self.links.entries.get(&id)?.policy)
    }

    /// Returns false for an unknown or retired handle.
    pub fn set_off_mesh_link_policy(
        &mut self,
        id: OffMeshLinkId,
        policy: OffMeshLinkPolicy,
    ) -> bool {
        let Some(link) = self.links.entries.get_mut(&id) else {
            return false;
        };
        if link.policy != policy {
            link.policy = policy;
            let anchors = link.anchors;
            self.link_changed(anchors);
        }
        true
    }

    pub fn remove_off_mesh_link(&mut self, id: OffMeshLinkId) -> bool {
        let Some(link) = self.links.remove(id) else {
            return false;
        };
        self.motions.remove(&id);
        self.link_changed(link.anchors);
        true
    }

    fn link_changed(&mut self, [from, to]: [Projection; 2]) {
        self.record_surface_change(from.face.tile);
        if from.face.tile != to.face.tile {
            self.record_surface_change(to.face.tile);
        }
    }

    // Rebuilt tiles may renumber faces. Keep the ID only if the same precise
    // landing points still exist. Never snap a live crossing across a new gap.
    pub(super) fn refresh_link_endpoints(&mut self, tile: NavTileCoord) {
        let ids: std::collections::BTreeSet<_> = self
            .links
            .incident
            .range(
                FaceId { tile, triangle: 0 }..=FaceId {
                    tile,
                    triangle: u32::MAX,
                },
            )
            .flat_map(|(_, ids)| ids.iter().copied())
            .collect();
        for id in ids {
            let Some(mut link) = self.links.remove(id) else {
                continue;
            };
            let valid = link
                .anchors
                .iter_mut()
                .filter(|p| p.face.tile == tile)
                .all(|p| {
                    let Some(hit) = self.tile(tile).and_then(|t| {
                        t.mesh
                            .surface_index()
                            .project(p.position, 0., |_| Some(true))
                    }) else {
                        return false;
                    };
                    p.face.triangle = hit.triangle;
                    true
                });
            if !valid || self.links.insert(id, link).is_err() {
                self.motions.remove(&id);
                self.link_changed(link.anchors);
            }
        }
    }

    pub(crate) fn resolve_crossing(
        &self,
        saved: &ActiveOffMeshLink3d,
        bound: bool,
        filter: &NavQueryFilter,
    ) -> Option<Binding<DVec3>> {
        let entries = &self.links.entries;
        let points = |id, link: &Link| {
            self.in_transit(id)
                .unwrap_or_else(|| link.anchors.map(|a| a.position + self.source_to_local))
        };
        let id = saved.resolve_id(
            bound,
            entries.contains_key(&saved.id),
            entries.keys().copied(),
            |id| {
                let link = &entries[id];
                let [a, b] = points(*id, link);
                saved.matches(
                    a.as_vec3(),
                    b.as_vec3(),
                    link.spec.bidirectional,
                    link.spec.tag,
                    link.spec.area,
                )
            },
        )?;
        let link = entries.get(&id)?;
        if !bound && saved.start == saved.end && link.spec.bidirectional {
            return None;
        }
        let mut anchors = points(id, link);
        let reverse = anchors[0].as_vec3() != saved.start;
        if reverse {
            anchors.reverse();
        }
        let allowed = filter.area_mask.contains(link.spec.area)
            && link.anchors.iter().all(|a| self.walkable(a.face, filter));
        Some(Binding {
            id,
            reverse,
            anchors,
            allowed,
        })
    }
}

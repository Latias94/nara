use std::collections::{BTreeMap, BTreeSet};

use glam::DVec3;

use super::{NavTileCoord, TiledNavMesh3d, product::FaceId, query::Projection};
use crate::{
    ActiveOffMeshLink3d, NavQueryError, NavQueryFilter, OffMeshLink3d, OffMeshLinkId,
    OffMeshLinkPolicy,
    asset::{MAX_LINKS_PER_FACE, MAX_ROWS},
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct TiledLinkKey {
    anchors: [(FaceId, [u64; 3]); 2],
    bidirectional: bool,
    cost: u32,
    area: crate::NavAreaId,
    tag: u32,
}

impl TiledLinkKey {
    fn from_link(link: &Link) -> Self {
        let mut anchors = link.anchors.map(|anchor| {
            (
                anchor.face,
                anchor
                    .position
                    .to_array()
                    .map(|value| if value == 0.0 { 0 } else { value.to_bits() }),
            )
        });
        if link.spec.bidirectional {
            anchors.sort_unstable();
        }
        let cost = if link.spec.cost_multiplier == 0.0 {
            0
        } else {
            link.spec.cost_multiplier.to_bits()
        };
        Self {
            anchors,
            bidirectional: link.spec.bidirectional,
            cost,
            area: link.spec.area,
            tag: link.spec.tag,
        }
    }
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

    fn contains_key(&self, key: &TiledLinkKey) -> bool {
        self.incident.get(&key.anchors[0].0).is_some_and(|ids| {
            ids.iter()
                .any(|id| TiledLinkKey::from_link(&self.entries[id]) == *key)
        })
    }

    fn face_degree(&self, face: FaceId) -> usize {
        self.incident.get(&face).map_or(0, Vec::len)
    }

    pub(super) fn insert(&mut self, id: OffMeshLinkId, link: Link) -> Result<(), NavQueryError> {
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
}
impl Link {
    fn desc(self) -> hodox::OffMeshLinkDesc3d {
        let [a, b] = self.anchors;
        crate::query::desc(self.spec, a.position, b.position, self.snap)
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
    ) -> Option<BTreeSet<OffMeshLinkId>> {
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
        let (moved, _rejected) = crate::traversal::plan_link_batch(
            &self.links,
            &batch,
            MAX_LINKS_PER_FACE,
            |link| crate::traversal::PlacementSpec {
                key: TiledLinkKey::from_link(link),
                faces: crate::traversal::PlacementFaces::from_iter(Links::faces(link.anchors)),
            },
            (Links::contains_key, Links::face_degree),
            |conflict| match conflict {
                crate::traversal::BatchConflict::Duplicate => NavQueryError::DuplicateLink,
                crate::traversal::BatchConflict::FaceDegree(face) => {
                    NavQueryError::LinkDegree(face.triangle)
                }
            },
        );
        self.runtime
            .publish_placements(
                changes,
                batch
                    .iter()
                    .map(|&(id, _, next)| (id, next.desc(), next.policy)),
                &moved,
            )
            .ok()?;
        for &id in &moved {
            self.links.remove(id);
        }
        for (id, old, next) in batch {
            if moved.contains(&id) {
                self.links.insert(id, next).expect("verified placement");
                self.link_changed(old.anchors);
            }
        }
        Some(moved)
    }
    fn motions_published(&mut self, changes: &crate::traversal::MotionChanges<DVec3>) {
        for &(id, _) in changes {
            self.motion_changed(id);
        }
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
        let desc = self.links.entries[&id].desc();
        if let Err(error) = self
            .runtime
            .insert(id, desc, hodox::filter::OffMeshLinkPolicy::Open)
        {
            self.links.remove(id);
            return Err(error);
        }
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
            if !self
                .runtime
                .set_policy(id, crate::traversal::effective_policy(policy, link.ready))
            {
                return false;
            }
            link.policy = policy;
            let anchors = link.anchors;
            self.link_changed(anchors);
        }
        true
    }

    pub fn remove_off_mesh_link(&mut self, id: OffMeshLinkId) -> bool {
        if !self.links.entries.contains_key(&id) || !self.runtime.remove(id) {
            return false;
        }
        let link = self.links.remove(id).expect("registered link");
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
                    let Some(hit) = self.runtime.nearest(
                        crate::query::to_h(p.position),
                        0.,
                        &NavQueryFilter::default(),
                    ) else {
                        return false;
                    };
                    if hit.key.tile != tile.into() {
                        return false;
                    }
                    let view = self.view();
                    let Some(surface) = view.resolve_surface(hit.key) else {
                        return false;
                    };
                    p.face.triangle = surface.face;
                    true
                });
            if !valid || self.links.insert(id, link).is_err() {
                self.runtime.remove(id);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NavAreaId, NavLinkAnchor::World, NavMesh3dAsset, NavTileConfig};
    use nara_core::{Vec2, Vec3};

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
    fn requested_policy_cannot_bypass_unsampled_anchors() {
        let mut grid = TiledNavMesh3d::from_mesh(Default::default(), &strip_mesh(1)).unwrap();
        let link = dock(1.);
        let id = grid.add_off_mesh_link(link, 0.).unwrap();
        assert!(grid.set_off_mesh_link_anchors(id, World(link.start), World(link.end)));
        assert!(grid.set_off_mesh_link_policy(id, OffMeshLinkPolicy::Closed));
        assert!(grid.set_off_mesh_link_policy(id, OffMeshLinkPolicy::Open));
        assert!(matches!(
            grid.reachability(link.start, link.end, 0.),
            crate::NavReachability::Unreachable
        ));
        assert!(grid.update_link_anchors(|_, _| None));
        assert!(matches!(
            grid.reachability(link.start, link.end, 0.),
            crate::NavReachability::Reachable(_)
        ));
    }

    #[test]
    fn tiled_move_links_long_conflict_chain_commits_with_linear_inserts() {
        const CHAIN_LEN: usize = 256;
        let mesh = strip_mesh(32);
        let mut grid = TiledNavMesh3d::from_mesh(
            NavTileConfig {
                tile_size: 16.0,
                tile_border: 0.0,
                origin: Vec2::ZERO,
                ..Default::default()
            },
            &mesh,
        )
        .unwrap();
        let mut ids = Vec::with_capacity(CHAIN_LEN);
        for i in 0..CHAIN_LEN {
            let z = 0.25 + (i as f32) * 0.45;
            ids.push(grid.add_off_mesh_link(dock(z), 0.0).unwrap());
        }
        let stationary_z = 0.25 + (CHAIN_LEN as f32) * 0.45;
        let stationary = grid.add_off_mesh_link(dock(stationary_z), 0.0).unwrap();
        grid.set_off_mesh_link_policy(stationary, OffMeshLinkPolicy::Closed);

        // Verify the planner leaves the original entries in tiled `Links`.
        let mut batch = Vec::with_capacity(CHAIN_LEN);
        for (i, &id) in ids.iter().enumerate() {
            let old = grid.links.entries[&id];
            let target = dock(0.25 + ((i + 1) as f32) * 0.45);
            let a = grid
                .project(
                    target.start.as_dvec3(),
                    old.snap,
                    &NavQueryFilter::default(),
                    false,
                )
                .unwrap();
            let b = grid
                .project(
                    target.end.as_dvec3(),
                    old.snap,
                    &NavQueryFilter::default(),
                    false,
                )
                .unwrap();
            batch.push((
                id,
                old,
                Link {
                    anchors: [a, b],
                    ..old
                },
            ));
        }
        let (moved, rejected) = crate::traversal::plan_link_batch(
            &grid.links,
            &batch,
            MAX_LINKS_PER_FACE,
            |link| crate::traversal::PlacementSpec {
                key: TiledLinkKey::from_link(link),
                faces: crate::traversal::PlacementFaces::from_iter(Links::faces(link.anchors)),
            },
            (Links::contains_key, Links::face_degree),
            |conflict| match conflict {
                crate::traversal::BatchConflict::Duplicate => NavQueryError::DuplicateLink,
                crate::traversal::BatchConflict::FaceDegree(face) => {
                    NavQueryError::LinkDegree(face.triangle)
                }
            },
        );
        assert!(moved.is_empty());
        assert_eq!(rejected.len(), CHAIN_LEN);
        assert_eq!(grid.links.entries.len(), CHAIN_LEN + 1);

        // Also exercise public `update_link_anchors` end-to-end on the 256-link chain.
        for (i, &id) in ids.iter().enumerate() {
            let target = dock(0.25 + ((i + 1) as f32) * 0.45);
            grid.set_off_mesh_link_anchors(id, World(target.start), World(target.end));
        }
        assert!(grid.update_link_anchors(|_, _| None));
        assert!(ids.iter().all(|&id| !grid.motions[&id].ready));

        // Removing the stationary blocker unblocks the entire 256-link chain in one batch.
        assert!(grid.remove_off_mesh_link(stationary));
        assert!(grid.update_link_anchors(|_, _| None));
        assert!(ids.iter().all(|&id| grid.motions[&id].ready));
    }
}

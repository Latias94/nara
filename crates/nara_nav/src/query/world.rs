use super::*;
use hodox::{
    IslandPose3d, TilePackage3d, TransactionError,
    identity::{IslandId, TileCoord, TileVariantId},
    verim::DVec3 as H,
};
pub(crate) fn to_h(p: DVec3) -> H {
    H::new(p.x, p.y, p.z)
}
pub(crate) fn from_h(p: H) -> DVec3 {
    DVec3::new(p.x, p.y, p.z)
}
/// The first boundary of a connected walkable surface along an XZ segment.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NavRaycastHit3d {
    pub point: Vec3,
    /// Fraction along the segment in XZ, from zero to one.
    pub t: f32,
    /// The walkable triangle at the boundary, indexed as in [`crate::NavMesh3dAsset::triangles`].
    pub triangle: u32,
}

/// Result of tracing between two XZ positions on one connected walkable surface.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NavRaycastOutcome3d {
    /// The start has no usable walkable surface, or the segment is not finite.
    NoSurface,
    /// The trace reached the end's XZ position.
    Clear,
    /// The trace stopped at a walkability boundary before reaching the end.
    Hit(NavRaycastHit3d),
}

pub(crate) use crate::runtime::Carve;

impl NavMesh3dQuery {
    /// Traces a segment in XZ from the floor nearest `start.y` at the start's XZ position.
    /// A boundary hit carries the surface height there. Use [`Self::raycast_outcome`] to also
    /// distinguish a clear segment from an unavailable start surface.
    #[must_use]
    pub fn raycast(&self, start: Vec3, end: Vec3) -> Option<NavRaycastHit3d> {
        self.raycast_with_filter(start, end, &self.filter)
    }

    #[must_use]
    pub fn raycast_with_filter(
        &self,
        start: Vec3,
        end: Vec3,
        filter: &NavQueryFilter,
    ) -> Option<NavRaycastHit3d> {
        match self.raycast_outcome_with_filter(start, end, filter) {
            NavRaycastOutcome3d::Hit(hit) => Some(hit),
            NavRaycastOutcome3d::Clear | NavRaycastOutcome3d::NoSurface => None,
        }
    }

    /// Traces between XZ positions through shared portals on the floor nearest `start.y`.
    /// The trace uses `end.x` and `end.z`. An off-mesh link does not extend the surface.
    #[must_use]
    pub fn raycast_outcome(&self, start: Vec3, end: Vec3) -> NavRaycastOutcome3d {
        self.raycast_outcome_with_filter(start, end, &self.filter)
    }

    #[must_use]
    pub fn raycast_outcome_with_filter(
        &self,
        start: Vec3,
        end: Vec3,
        filter: &NavQueryFilter,
    ) -> NavRaycastOutcome3d {
        let view = self.view();
        let ray = view.query().nav_raycast(
            to_h(start.as_dvec3() - self.source_to_local),
            to_h(end.as_dvec3() - self.source_to_local),
            self.runtime.filter(filter),
        );
        match ray.outcome {
            hodox::NavRaycastOutcome::NoSurface => NavRaycastOutcome3d::NoSurface,
            hodox::NavRaycastOutcome::Clear => NavRaycastOutcome3d::Clear,
            hodox::NavRaycastOutcome::Hit => NavRaycastOutcome3d::Hit(NavRaycastHit3d {
                point: (from_h(ray.position) + self.source_to_local).as_vec3(),
                t: ray.t as f32,
                triangle: ray
                    .last
                    .and_then(|k| self.runtime.face_index(k))
                    .unwrap_or_default(),
            }),
        }
    }
    crate::runtime::local::local_queries!(Vec3, as_dvec3, as_vec3, source_to_local, NavPath3d);
    #[must_use]
    pub fn find_path_to_any_with_filter(
        &self,
        start: Vec3,
        goals: &[Vec3],
        snap: f32,
        filter: &NavQueryFilter,
    ) -> Option<(usize, NavPath3d)> {
        if !snap.is_finite() {
            return None;
        }
        self.surface.as_ref()?;
        let project = |p: Vec3| {
            self.runtime
                .endpoint(to_h(p.as_dvec3() - self.source_to_local), snap, filter)
        };
        let (index, output) =
            self.runtime
                .plan_any(project(start)?, goals.iter().copied().map(project), filter)?;
        Some((index, self.live_path(output)?))
    }
    fn areas_changed(&mut self) {
        self.revision = Arc::new(());
        let view = self.view();
        if let Some(surface) = &mut self.surface {
            let mut areas = surface.areas.iter_mut();
            for (&product, tile) in surface
                .asset
                .bundle()
                .tiles
                .iter()
                .filter(|(k, _)| k.variant.0 == 0)
            {
                for (face, area) in areas.by_ref().take(tile.triangles.len()).enumerate() {
                    if let Some(id) = view.base_face_area(hodox::identity::BaseFaceRef {
                        product,
                        face: face as u32,
                    }) {
                        *area = NavAreaId(id.index() as u8);
                    }
                }
            }
        }
    }
    pub fn begin_tick(&mut self, tick: u64) {
        self.runtime.history.tick = self.runtime.history.tick.max(tick);
    }
    /// Admission and area overrides for projecting the committed view in source coordinates.
    pub fn view_filter(&self) -> hodox::filter::NavQueryFilter {
        self.runtime.filter(self.filter())
    }
    pub fn view(&self) -> hodox::NavView3d {
        self.runtime.world.view()
    }
    pub fn publications(&self) -> &std::collections::VecDeque<crate::NavPublication> {
        &self.runtime.history.log
    }
    fn edit(
        &mut self,
        edit: impl FnOnce(&mut hodox::NavTransaction<H>),
    ) -> Result<(), TransactionError> {
        let mut tx = self.runtime.tx();
        edit(&mut tx);
        self.publish_surface(|runtime| runtime.commit(tx))?;
        self.revision = Arc::new(());
        Ok(())
    }
    pub(super) fn publish_surface<T>(
        &mut self,
        publish: impl FnOnce(&mut crate::runtime::Runtime<H>) -> Result<T, TransactionError>,
    ) -> Result<T, TransactionError> {
        if self.gangplanks.is_empty() {
            return publish(&mut self.runtime);
        }
        let previous = self.runtime.clone();
        let result = publish(&mut self.runtime)?;
        if let Err(error) = self.refresh_decks() {
            self.runtime = previous;
            return Err(error);
        }
        Ok(result)
    }
    pub fn mount_island(
        &mut self,
        id: IslandId,
        pose: IslandPose3d,
    ) -> Result<(), TransactionError> {
        self.edit(|tx| tx.mount_island(id, pose))
    }
    pub fn mount_tile_on_island(
        &mut self,
        id: IslandId,
        coord: TileCoord,
        tile: impl Into<TilePackage3d>,
    ) -> Result<(), TransactionError> {
        self.edit(|tx| tx.mount_tile_on_island(id, coord, tile))
    }
    pub fn unmount_island(&mut self, id: IslandId) -> Result<(), TransactionError> {
        self.publish_surface(|runtime| runtime.unmount_island(id))?;
        if let Some(surface) = &mut self.surface {
            surface.carves.retain(|o| o.island != id);
        }
        self.revision = Arc::new(());
        Ok(())
    }
    pub fn set_tile_variant(
        &mut self,
        coord: TileCoord,
        variant: TileVariantId,
    ) -> Result<(), TransactionError> {
        if self.view().tile_variant(coord) == Some(variant) {
            return Ok(());
        }
        self.edit(|tx| tx.set_tile_variant(coord, variant))
    }
    /// Compare against the last published pose so sub-threshold drift accumulates.
    pub fn set_island_pose(
        &mut self,
        id: IslandId,
        pose: IslandPose3d,
    ) -> Result<bool, TransactionError> {
        let old = self
            .view()
            .island(id)
            .ok_or(TransactionError::InvalidIsland)?
            .pose;
        let yaw = (pose.yaw_rad - old.yaw_rad).rem_euclid(std::f64::consts::TAU);
        if from_h(pose.translation - old.translation).length_squared() <= 1e-6
            && yaw.min(std::f64::consts::TAU - yaw) <= 1e-4
        {
            return Ok(false);
        }
        self.edit(|tx| tx.set_island_pose(id, pose))?;
        Ok(true)
    }
    pub(crate) fn source_point(&self, point: DVec3) -> H {
        to_h(point - self.source_to_local)
    }
    pub(crate) fn retained_after_carve(&self, path: &NavPath3d) -> bool {
        path.sequence != self.runtime.history.seq
            && matches!(
                path.corridor.revalidate(&self.view(), self.view_filter()),
                hodox::CorridorStatus::TopologyChanged
            )
    }
    pub(crate) fn live_path(
        &self,
        output: crate::runtime::Planned<hodox::verim::DVec3>,
    ) -> Option<NavPath3d> {
        NavPath3d::from_output(
            &self.runtime,
            output,
            self.source_to_local,
            self.surface.as_ref()?.generation.clone(),
            |id| self.off_mesh_link_revision(id),
        )
    }
    pub(crate) fn set_carves(&mut self, carves: Vec<Carve>) -> bool {
        self.update_carves(carves.into_iter(), &mut Vec::new())
    }
    pub(crate) fn update_carves(
        &mut self,
        carves: impl Iterator<Item = Carve> + Clone,
        masked: &mut Vec<bool>,
    ) -> bool {
        let Some(surface) = &self.surface else {
            return false;
        };
        let view = self.view();
        let carves = carves.filter(|c| c.island.0 == 0 || view.island(c.island).is_some());
        let unchanged = carves.clone().eq(surface.carves.iter().copied());
        let published = if unchanged {
            self.runtime.world.next_dirty_tile().is_some()
                && self
                    .publish_surface(|runtime| runtime.carve(32))
                    .is_ok_and(|report| !report.publications.is_empty())
        } else {
            let previous_count = surface.carves.len();
            let next = carves.collect::<Vec<_>>();
            let resolved = self
                .runtime
                .resolve_carves(&surface.carves, &next, DVec3::ZERO);
            let Ok(published) = self.publish_surface(|runtime| {
                let changed = runtime.replace_obstacles(resolved.into_iter())?;
                // Preserve the existing safety-mask tick for static round obstacles.
                // Rotated solids and deck attachments need the exact cut immediately.
                if !changed
                    || next.len() < previous_count
                    || next.iter().any(|c| c.yaw.is_some() || c.island.0 != 0)
                {
                    return Ok(!runtime.carve(32)?.publications.is_empty());
                }
                Ok(false)
            }) else {
                return false;
            };
            self.surface.as_mut().unwrap().carves = next;
            published
        };
        if unchanged && !published {
            return false;
        }
        self.carve_revision = Arc::new(());
        self.surface
            .as_mut()
            .unwrap()
            .update_mask(&self.runtime.world.view(), masked)
            || published
    }
}
impl SurfaceQuery {
    fn update_mask(&mut self, view: &hodox::NavView3d, masked: &mut Vec<bool>) -> bool {
        masked.clear();
        masked.resize(self.areas.len(), false);
        let mut offset = 0;
        for (key, tile) in self
            .asset
            .bundle()
            .tiles
            .iter()
            .filter(|(key, _)| key.variant.0 == 0)
        {
            for &i in view.masked_faces(key.coord) {
                if (i as usize) < tile.triangles.len() {
                    masked[offset + i as usize] = true;
                }
            }
            offset += tile.triangles.len();
        }
        let changed = self.carved != *masked;
        std::mem::swap(&mut self.carved, masked);
        changed
    }
}
impl NavMesh3dQuery {
    /// Stage a connectivity declaration without admitting it to ordinary readers.
    pub fn stage_connectivity(
        &mut self,
        complete: bool,
    ) -> Result<hodox::ProvisionalToken, TransactionError> {
        let mut tx = self.runtime.tx();
        tx.set_connectivity_complete(complete);
        self.runtime.world.publish_provisional(tx)
    }
    /// Reacquire decision authority for this query's active connectivity stage.
    /// Restores fork the branch, invalidating every previously issued token.
    pub fn connectivity_token(&self) -> Option<hodox::ProvisionalToken> {
        self.runtime.world.provisional_token()
    }
    /// Resolve a staged change on the current branch, recording its publication.
    pub fn finalize_connectivity(
        &mut self,
        token: &hodox::ProvisionalToken,
    ) -> Result<(), TransactionError> {
        let before = self.runtime.world.capture();
        let publication = self.runtime.world.finalize_provisional(token)?;
        self.runtime
            .history
            .record(publication, before, &self.runtime.world);
        Ok(())
    }
    pub fn cancel_connectivity(
        &mut self,
        token: &hodox::ProvisionalToken,
    ) -> Result<(), TransactionError> {
        self.runtime.world.cancel_provisional(token)
    }
    /// Prepare a branch-bound connectivity change for deferred publication.
    pub fn prepare_connectivity(&self, complete: bool) -> ConnectivityEdit3d {
        let mut tx = self.runtime.tx();
        tx.set_connectivity_complete(complete);
        ConnectivityEdit3d(tx)
    }
    pub fn publish_connectivity(
        &mut self,
        edit: ConnectivityEdit3d,
    ) -> Result<(), TransactionError> {
        self.runtime.commit(edit.0)
    }
}
pub struct ConnectivityEdit3d(hodox::NavTransaction<H>);

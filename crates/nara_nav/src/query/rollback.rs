use nara_asset::{AssetServer, Assets};
use nara_ecs::{Mut, World};
use nara_input::replay::CanonicalDigest;

use crate::{
    TiledNavMesh3d,
    rollback::{DigestResult, dvec3, optional},
};

use super::*;

impl NavMesh3dQuery {
    pub(crate) fn link_ordinal(&self, id: OffMeshLinkId) -> Option<usize> {
        let entries = &self.runtime.ids;
        entries
            .contains_key(&id)
            .then(|| entries.keys().filter(|&&key| key < id).count())
    }
    pub(crate) fn resolve_binding(world: &mut World) {
        if world.contains_resource::<Self>() {
            world.resource_scope(|world, mut query: Mut<Self>| {
                if let (Some(server), Some(assets)) = (
                    world.get_resource::<AssetServer>(),
                    world.get_resource::<Assets<NavMesh3dAsset>>(),
                ) {
                    let _ = query.refresh_bound(server, assets);
                }
            });
        }
    }

    pub(crate) fn checkpoint_eq(&self, other: &Self) -> bool {
        // Snapshot and publication history are restored independently of the host.
        self.runtime.ids == other.runtime.ids
            && self.surface.as_ref().map(|s| &s.links.policies)
                == other.surface.as_ref().map(|s| &s.links.policies)
            && self.gangplanks == other.gangplanks
            && self.motions == other.motions
            && self.binding == other.binding
            && self.source_to_local == other.source_to_local
            && Arc::ptr_eq(&self.revision, &other.revision)
            && Arc::ptr_eq(&self.removal_revision.token, &other.removal_revision.token)
            && Arc::ptr_eq(&self.carve_revision, &other.carve_revision)
            && self.surface.as_ref().map(|s| &s.carves) == other.surface.as_ref().map(|s| &s.carves)
    }

    pub(crate) fn write_digest(
        &self,
        digest: &mut CanonicalDigest,
        ordinal: &impl Fn(nara_ecs::Entity) -> Option<u64>,
    ) -> DigestResult {
        digest.push_bytes(&self.runtime.world.digest());
        digest.push_u64(self.gangplanks.len() as u64);
        for (id, plank) in &self.gangplanks {
            digest.push_f64(plank.settings.engage)?;
            digest.push_f64(plank.settings.release)?;
            digest.push_u64(plank.settings.min_dwell_ticks);
            digest.push_u64(plank.since);
            digest.push_u8(plank.gate.policy() as u8);
            crate::rollback::write_motion(digest, self.motions.get(id), ordinal, dvec3)?;
        }
        dvec3(digest, self.source_to_local)?;
        self.filter.write_digest(digest)?;
        optional(digest, self.surface.as_ref(), |digest, surface| {
            digest.push_bytes(&surface.asset.digest());
            digest.push_u64(surface.areas.len() as u64);
            for area in &surface.areas {
                digest.push_u8(area.0);
            }
            digest.push_u64(surface.carves.len() as u64);
            for carve in &surface.carves {
                dvec3(digest, carve.base)?;
                digest.push_f64(carve.radius)?;
                digest.push_f64(carve.height)?;
            }
            let mut links: Vec<_> = surface.links.entries.iter().collect();
            links.sort_unstable_by_key(|row| *row.0);
            digest.push_u64(links.len() as u64);
            for (id, link) in links {
                crate::rollback::write_motion(digest, self.motions.get(id), ordinal, dvec3)?;
                digest.push_u8(surface.links.policies.get(id).copied().unwrap_or_default() as u8);
                let declaration = link.declaration.link;
                digest.push_u32(declaration.tag);
                digest.push_u8(declaration.area.0);
                digest.push_bool(declaration.bidirectional);
                digest.push_f32(declaration.cost_multiplier)?;
                digest.push_f32(link.declaration.max_snap_distance)?;
                for point in link.endpoints {
                    dvec3(digest, point)?;
                }
                for anchor in [link.start, link.end] {
                    dvec3(digest, anchor.position)?;
                    digest.push_u32(anchor.triangle);
                }
            }
            Ok(())
        })
    }
}

impl NavPath3d {
    pub(crate) fn same_generation(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.surface_generation, &other.surface_generation)
            && self
                .tiled
                .as_ref()
                .zip(other.tiled.as_ref())
                .is_none_or(|(left, right)| left.same_publication(right))
    }

    pub(crate) fn write_digest(
        &self,
        query: Option<&NavMesh3dQuery>,
        tiled: Option<&TiledNavMesh3d>,
        digest: &mut CanonicalDigest,
    ) -> DigestResult {
        let surface = query
            .and_then(|query| query.surface.as_ref())
            .filter(|surface| surface.owns_path(self));
        digest.push_bool(surface.is_some());
        let tiled = tiled.filter(|grid| self.belongs_to(grid.identity()));
        digest.push_bool(tiled.is_some());
        dvec3(digest, self.source_to_local)?;
        digest.push_u64(self.source_points.len() as u64);
        for &point in self.source_points.iter() {
            dvec3(digest, point)?;
        }
        digest.push_u64(self.corridor.len() as u64);
        for key in self.corridor.surfaces() {
            crate::rollback::surface_key(digest, key)?;
        }
        digest.push_u64(self.links.len() as u64);
        for link in &self.links {
            digest.push_u64(link.start_index as u64);
            digest.push_u64(link.revision);
            digest.push_bool(link.reverse);
            digest.push_u32(link.tag);
            digest.push_u8(link.area.0);
            let index = surface.and_then(|surface| {
                let entries = &surface.links.entries;
                entries
                    .contains_key(&link.id)
                    .then(|| entries.keys().filter(|&&id| id < link.id).count())
            });
            let index = index.or_else(|| tiled.and_then(|grid| grid.link_ordinal(link.id)));
            digest.push_u64(index.map_or(u64::MAX, |index| index as u64));
        }
        digest.push_u64(self.tile_corridor.len() as u64);
        for tile in &self.tile_corridor {
            tile.coord.write_digest(digest);
            digest.push_u64(tile.generation);
        }
        optional(digest, self.tiled.as_ref(), |digest, corridor| {
            corridor.write_digest(tiled, digest)
        })
    }
}

use nara_ecs::{Entity, World};
use nara_input::replay::CanonicalDigest;

use crate::rollback::{DigestResult, dvec3};

use super::*;

/// Returns whether the tiled plugin has no host-timed bake work to restore. A grid used for
/// queries alone, or a plugin configured for inline deterministic bakes, can be checkpointed.
#[must_use]
pub fn tiled_bakes_are_checkpointable(world: &World) -> bool {
    dispatch::bakes_are_checkpointable(world)
}

impl TiledNavMesh3d {
    pub(crate) fn link_ordinal(&self, id: crate::OffMeshLinkId) -> Option<usize> {
        self.links.entries.keys().position(|&key| key == id)
    }

    pub(crate) fn checkpoint_clone(&self) -> Self {
        Self {
            source_config: self.source_config,
            source_to_local: self.source_to_local,
            tiles: self.tiles.clone(),
            links: self.links.clone(),
            motions: self.motions.clone(),
            slots: self.slots.clone(),
            coverage: self.coverage.clone(),
            dirty: self.dirty.clone(),
            obstacles: self.obstacles.clone(),
            baker: self.baker.clone(),
            baker_generation: self.baker_generation,
            minimum_area_costs: self.minimum_area_costs.clone(),
            filter: self.filter.clone(),
            identity: Arc::clone(&self.identity),
            filter_revision: Arc::clone(&self.filter_revision),
            tile_revision: self.tile_revision,
            surface_revision: self.surface_revision,
            surface_publication: Arc::clone(&self.surface_publication),
            surface_changes: self.surface_changes.clone(),
        }
    }

    pub(crate) fn restore_checkpoint(&self, world: &mut World) {
        let mut grid = self.checkpoint_clone();
        grid.dirty.renew_publication_epoch();
        world.insert_resource(grid);
    }

    pub(crate) fn write_digest(
        &self,
        digest: &mut CanonicalDigest,
        ordinal: &impl Fn(Entity) -> Option<u64>,
    ) -> DigestResult {
        let config = self.source_config;
        for value in [
            config.tile_size,
            config.tile_border,
            config.portal_edge_tolerance,
            config.portal_height_tolerance,
        ] {
            digest.push_f32(value)?;
        }
        digest.push_vec2(config.origin)?;
        dvec3(digest, self.source_to_local)?;
        self.filter.write_digest(digest)?;
        // Process-local IDs sort in registration order but never enter the digest.
        digest.push_u64(self.links.entries.len() as u64);
        for (id, link) in &self.links.entries {
            crate::rollback::write_motion(digest, self.motions.get(id), ordinal, dvec3)?;
            digest.push_f32(link.snap)?;
            digest.push_u8(link.policy as u8);
            digest.push_bool(link.spec.bidirectional);
            digest.push_u32(link.spec.tag);
            digest.push_u8(link.spec.area.0);
            digest.push_f32(link.spec.cost_multiplier)?;
            for anchor in link.anchors {
                anchor.face.tile.write_digest(digest);
                digest.push_u32(anchor.face.triangle);
                dvec3(digest, anchor.position)?;
            }
        }
        digest.push_bool(self.baker.is_some());
        digest.push_u64(self.baker_generation);
        if let Some(baker) = &self.baker {
            digest.push_f32(baker.0.obstacle_clearance_height())?;
            let fingerprint = baker.0.fingerprint();
            digest.push_bool(fingerprint.is_some());
            if let Some(fingerprint) = fingerprint {
                digest.push_bytes(&fingerprint);
            }
        }
        digest.push_u64(self.tile_revision);
        digest.push_u64(self.surface_revision);
        digest.push_u64(self.surface_changes.len() as u64);
        for (revision, coord) in &self.surface_changes {
            digest.push_u64(*revision);
            coord.write_digest(digest);
        }

        let mut tiles: Vec<_> = self.tiles().collect();
        tiles.sort_unstable_by_key(|tile| tile.0);
        digest.push_u64(tiles.len() as u64);
        let mut sources = Vec::new();
        for (coord, tile) in tiles {
            coord.write_digest(digest);
            tile.write_digest(digest, |source| {
                sources
                    .iter()
                    .position(|previous| Arc::ptr_eq(previous, source))
                    .unwrap_or_else(|| {
                        let index = sources.len();
                        sources.push(Arc::clone(source));
                        index
                    }) as u64
            })?;
        }
        let mut slots: Vec<_> = self.slots.iter().collect();
        slots.sort_unstable_by_key(|row| *row.0);
        digest.push_u64(slots.len() as u64);
        for (coord, slot) in slots {
            coord.write_digest(digest);
            digest.push_u64(slot.epoch);
            digest.push_bool(slot.loaded);
        }
        self.dirty.write_digest(digest)?;
        self.obstacles.write_digest(digest, ordinal)
    }
}

#[cfg(test)]
mod tests {
    use nara_core::Vec3;

    use super::*;
    use crate::{NavMesh3dAsset, rollback::NavCheckpoint3d};

    fn tile() -> NavMeshTile3d {
        NavMeshTile3d::new(
            NavMesh3dAsset::new(
                vec![Vec3::ZERO, Vec3::X * 4.0, Vec3::Z * 4.0],
                vec![[0, 1, 2]],
            )
            .unwrap(),
        )
    }

    #[test]
    fn a_discarded_dirty_ticket_cannot_publish_after_reissuing_its_generation() {
        let mut world = World::new();
        let coord = NavTileCoord::new(0, 0);
        world.insert_resource(TiledNavMesh3d::default());
        let pre_request = NavCheckpoint3d::capture(&world, |_| true);
        let discarded = world
            .resource_mut::<TiledNavMesh3d>()
            .mark_dirty(coord)
            .unwrap();

        pre_request.restore(&mut world);
        let fresh = world
            .resource_mut::<TiledNavMesh3d>()
            .mark_dirty(coord)
            .unwrap();
        assert_eq!(discarded.generation(), fresh.generation());
        let pending = NavCheckpoint3d::capture(&world, |_| true);
        {
            let mut grid = world.resource_mut::<TiledNavMesh3d>();
            assert!(
                !grid
                    .publish_dirty_tile(coord, &discarded, Some(tile()))
                    .unwrap()
            );
            assert!(grid.tile(coord).is_none());
            assert!(
                grid.publish_dirty_tile(coord, &fresh, Some(tile()))
                    .unwrap()
            );
        }

        pending.restore(&mut world);
        let mut grid = world.resource_mut::<TiledNavMesh3d>();
        let restored = grid.dirty_tiles().pending_ticket(coord).unwrap();
        assert_eq!(restored.generation(), fresh.generation());
        assert!(!grid.publish_dirty_tile(coord, &fresh, None).unwrap());
        assert!(
            grid.publish_dirty_tile(coord, &restored, Some(tile()))
                .unwrap()
        );
    }

    #[cfg(feature = "bake-3d")]
    #[test]
    fn digest_distinguishes_baker_geometry_and_agent_radius_on_identical_tiles() {
        use crate::{
            RerecastTileBaker,
            bake::{NavBake3dGeometry, NavBake3dSettings},
        };

        let digest = |extent, agent_radius| {
            let mut geometry = NavBake3dGeometry::default();
            geometry
                .extend_triangles(
                    &[Vec3::ZERO, Vec3::Z * extent, Vec3::X * extent],
                    &[[0, 1, 2]],
                    nara_core::Affine3A::IDENTITY,
                )
                .unwrap();
            let mut grid = TiledNavMesh3d::default().with_baker(
                RerecastTileBaker::new(
                    geometry,
                    NavBake3dSettings {
                        agent_radius,
                        ..Default::default()
                    },
                )
                .unwrap(),
            );
            grid.insert_tile(NavTileCoord::new(0, 0), tile()).unwrap();
            let mut digest = CanonicalDigest::new("tiled-test");
            grid.write_digest(&mut digest, &|_| None).unwrap();
            digest.finish()
        };
        let initial = digest(4.0, 0.3);
        assert_eq!(initial, digest(4.0, 0.3));
        assert_ne!(initial, digest(5.0, 0.3));
        assert_ne!(initial, digest(4.0, 0.4));
    }
}

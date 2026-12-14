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
        digest.push_bool(self.baker.is_some());
        digest.push_u64(self.baker_generation);
        if let Some(baker) = &self.baker {
            digest.push_f32(baker.0.obstacle_clearance_height())?;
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

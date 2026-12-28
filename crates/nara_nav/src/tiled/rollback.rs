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
            runtime: self.runtime.clone(),
            staged: self.staged.clone(),
            completed: self.completed.clone(),
            carve_budget: self.carve_budget,
            next_border: self.next_border,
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

    pub(crate) fn restore_checkpoint(
        &self,
        world: &mut World,
        snapshot: &Arc<hodox::NavSnapshot3d>,
    ) {
        let mut grid = self.checkpoint_clone();
        grid.runtime.world.restore(snapshot);
        grid.dirty.renew_publication_epoch();
        world.insert_resource(grid);
    }

    pub(crate) fn write_digest(
        &self,
        digest: &mut CanonicalDigest,
        ordinal: &impl Fn(Entity) -> Option<u64>,
    ) -> DigestResult {
        digest.push_bytes(&self.runtime.world.digest());
        digest.push_u64(self.next_border);
        let (count, b) = self.carve_budget;
        for n in [
            count,
            b.max_pieces_per_face,
            b.max_output_faces,
            b.max_limbs,
        ] {
            digest.push_u64(n as u64);
        }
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
}
use crate::portable::{
    PortableNavError::{Bundle, Invalid},
    Reader, Result as WireResult, Wire, Writer, check, record,
};
record!(
    NavTileConfig,
    tile_size,
    tile_border,
    origin,
    portal_edge_tolerance,
    portal_height_tolerance
);
record!(NavTileBounds, min, max);
record!(NavTileCoord, x, z);
record!(NavTileRevision, coord, generation);
record!(product::FaceId, tile, triangle);
record!(links::Link, spec, snap, ready, anchors, policy);
record!(TileSlot, epoch, loaded);
record!(TileBatch, items, next_border, revision);
impl TiledNavMesh3d {
    pub(crate) fn baker_signature(&self) -> Option<(Option<[u8; 32]>, f32)> {
        self.baker
            .as_ref()
            .map(|b| (b.0.fingerprint(), b.0.obstacle_clearance_height()))
    }
    fn grid_spec(&self) -> hodox_cook::TileGridSpec {
        hodox_cook::TileGridSpec::new(
            self.source_config.origin.as_dvec2().to_array(),
            self.source_config.tile_size.into(),
        )
    }
    pub fn portable_checkpoint(&self) -> WireResult<hodox_cook::PortableCheckpoint> {
        self.runtime.portable_root(None, Some(self.grid_spec()))
    }
    pub fn world_digest(&self) -> [u8; 32] {
        self.runtime.world.digest()
    }
    pub(crate) fn bind_installed(&mut self, installed: &Self, r: &Reader<'_>) -> WireResult<()> {
        if self.source_config != installed.source_config
            || self.tiles.len() != installed.tiles.len()
            || self.tiles.iter().any(|(c, t)| {
                installed
                    .tiles
                    .get(c)
                    .is_none_or(|v| t.mesh.digest() != v.mesh.digest())
            })
        {
            return Err(Bundle);
        }
        if self.tiles.is_empty() {
            self.runtime.verify_binding(r, None)?;
        } else {
            let bundle = installed.portable_checkpoint()?.meta.bundle_digest;
            self.runtime.verify_binding(r, Some(bundle))?;
            if self.portable_checkpoint()?.meta.bundle_digest != bundle {
                return Err(Bundle);
            }
        }
        check(self.runtime.profile == installed.runtime.profile || self.tiles.is_empty())?;
        self.baker = installed.baker.clone();
        Ok(())
    }
}
impl Wire for TiledNavMesh3d {
    fn write(&self, w: &mut Writer) -> WireResult<()> {
        check(self.completed.is_empty())?;
        w.put(&self.source_config)?;
        w.put(&self.source_to_local)?;
        w.put(&self.next_border)?;
        w.put(&self.carve_budget)?;
        w.put(&self.baker_generation)?;
        self.runtime.write_root(w, None, Some(self.grid_spec()))?;
        w.put(
            &self
                .tiles
                .iter()
                .map(|(&c, t)| (c, t.clone()))
                .collect::<BTreeMap<_, _>>(),
        )?;
        w.put(&self.staged)?;
        w.put(&self.links.entries)?;
        w.put(&self.motions)?;
        w.put(
            &self
                .slots
                .iter()
                .map(|(&c, &s)| (c, s))
                .collect::<BTreeMap<_, _>>(),
        )?;
        w.put(&self.dirty)?;
        w.put(&self.obstacles)?;
        w.put(&self.filter)?;
        w.put(&self.identity)?;
        w.put(&self.filter_revision)?;
        w.put(&self.tile_revision)?;
        w.put(&self.surface_revision)?;
        w.put(&self.surface_publication)?;
        w.put(&self.surface_changes)?;
        w.put(&self.baker_signature())
    }
    fn read(r: &mut Reader<'_>) -> WireResult<Self> {
        let mut g = Self::new(r.get()?).map_err(|_| Invalid)?;
        g.source_to_local = r.get()?;
        g.next_border = r.get()?;
        g.carve_budget = r.get()?;
        g.baker_generation = r.get()?;
        g.runtime = crate::runtime::Runtime::<hodox::verim::DVec3>::read_root(r)?;
        check(*g.view().origin() == crate::query::to_h(-g.source_to_local))?;
        let prepare = |c: NavTileCoord, t: &mut Arc<NavMeshTile3d>| -> WireResult<()> {
            let bounds = g.source_config.tile_bounds(c).ok_or(Invalid)?;
            let tile = Arc::make_mut(t);
            tile.prepare(
                c,
                bounds,
                None,
                g.source_config.portal_edge_tolerance,
                DVec3::ZERO,
            )
            .map_err(|_| Invalid)?;
            tile.set_source_to_local(g.source_to_local);
            Ok(())
        };
        let mut tiles = r.get::<BTreeMap<NavTileCoord, Arc<NavMeshTile3d>>>()?;
        for (&c, t) in &mut tiles {
            prepare(c, t)?;
        }
        g.staged = r.get()?;
        if let Some(batch) = &mut g.staged {
            for (&c, t) in &mut batch.items {
                if let Some(t) = t {
                    prepare(c, t)?;
                }
            }
        }
        check(g.staged.is_some() == g.runtime.world.provisional_token().is_some())?;
        for (c, t) in tiles {
            g.adjust_costs(&t, true);
            g.tiles.insert(c, t);
        }
        for (id, l) in r.get::<BTreeMap<_, links::Link>>()? {
            check(g.runtime.ids.contains_key(&id))?;
            l.spec.validate().map_err(|_| Invalid)?;
            g.links.insert(id, l).map_err(|_| Invalid)?;
        }
        g.motions = r.get()?;
        check(
            g.links.entries.len() == g.runtime.ids.len()
                && g.motions.keys().all(|id| g.runtime.ids.contains_key(id))
                && g.links.entries.values().all(|link| {
                    link.snap >= 0.
                        && link.anchors.iter().all(|a| {
                            g.tiles.get(&a.face.tile).is_some_and(|t| {
                                (a.face.triangle as usize) < t.mesh.triangles().len()
                            })
                        })
                }),
        )?;
        for (c, s) in r.get::<BTreeMap<_, _>>()? {
            g.set_slot(c, s);
        }
        g.dirty = r.get()?;
        g.dirty.rebuild(g.source_config);
        g.obstacles = r.get()?;
        g.filter = r.get()?;
        g.identity = r.get()?;
        g.filter_revision = r.get()?;
        g.tile_revision = r.get()?;
        g.surface_revision = r.get()?;
        g.surface_publication = r.get()?;
        g.surface_changes = r.get()?;
        check(
            g.surface_changes.len() as u64 == g.surface_revision.min(256)
                && g.surface_revision < u64::MAX
                && g.surface_changes
                    .iter()
                    .rev()
                    .enumerate()
                    .all(|(i, (rev, _))| *rev == g.surface_revision - i as u64),
        )?;
        Ok(g)
    }
}
record!(
    hodox::CarveBudget,
    max_pieces_per_face,
    max_output_faces,
    max_limbs
);

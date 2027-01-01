use nara_ecs::{Entity, World};
use nara_input::replay::CanonicalDigest;

use crate::rollback::{DigestResult, dvec3};

use super::*;

/// Returns whether the tiled plugin has no host-timed bake work to restore. A grid used for
/// queries alone, or a plugin configured for inline deterministic bakes, can be checkpointed.
#[must_use]
pub fn tiled_bakes_are_checkpointable(world: &World) -> bool {
    admit_world(world, false).is_ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BakeCheckpointError {
    #[error("tile baking must use deterministic fixed steps and valid settings")]
    Settings,
    #[error("tile workers or unpublished completions cannot be checkpointed")]
    Unsettled,
    #[error("portable navigation requires a stable tile baker fingerprint")]
    MissingFingerprint,
}

pub(crate) fn admit_world(world: &World, portable: bool) -> Result<(), BakeCheckpointError> {
    if !dispatch::executor_idle(world) {
        return Err(BakeCheckpointError::Unsettled);
    }
    admit(world.get_resource(), world.get_resource(), portable)
}

pub(crate) fn admit(
    grid: Option<&TiledNavMesh3d>,
    settings: Option<&TiledNavMeshBakeSettings>,
    portable: bool,
) -> Result<(), BakeCheckpointError> {
    if settings.is_some_and(|s| {
        !s.deterministic || !s.obstacle_change_epsilon.is_finite() || s.obstacle_change_epsilon < 0.
    }) {
        return Err(BakeCheckpointError::Settings);
    }
    if let Some(grid) = grid {
        if !grid.completed.is_empty() || !grid.dirty.running.is_empty() {
            return Err(BakeCheckpointError::Unsettled);
        }
        if portable && matches!(grid.baker_signature(), Some((None, _))) {
            return Err(BakeCheckpointError::MissingFingerprint);
        }
    }
    Ok(())
}

impl TiledNavMesh3d {
    pub(crate) fn link_ordinal(&self, id: crate::OffMeshLinkId) -> Option<usize> {
        self.runtime.ids.ordinal(id)
    }

    pub(crate) fn checkpoint_clone(&self) -> Self {
        Self {
            runtime: self.runtime.clone(),
            profile_bound: self.profile_bound,
            staged: self.staged.clone(),
            completed: self.completed.clone(),
            carve_budget: self.carve_budget,
            next_border: self.next_border,
            source_config: self.source_config,
            source_to_local: self.source_to_local,
            tiles: self.tiles.clone(),
            failure_watch: Default::default(),
            links: self.links.clone(),
            motions: self.motions.clone(),
            slots: self.slots.clone(),
            coverage: self.coverage.clone(),
            dirty: self.dirty.clone(),
            obstacles: self.obstacles.clone(),
            baker: self.baker.clone(),
            baker_generation: self.baker_generation,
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
        self.runtime.write_digest(digest, |w| w.digest())?;
        digest.push_bool(self.profile_bound);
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
        digest.push_f32(self.bake_config().tile_border)?;
        if let Some(baker) = &self.baker {
            digest.push_f32(baker.baker.obstacle_clearance_height())?;
            let fingerprint = baker.baker.fingerprint();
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
        let mut sources = HashMap::new();
        let mut source_index = |source: &Arc<()>| {
            let next = sources.len() as u64;
            *sources.entry(Arc::as_ptr(source)).or_insert(next)
        };
        for (coord, tile) in tiles {
            coord.write_digest(digest);
            tile.write_digest(digest, &mut source_index)?;
        }
        // The Hodox root contains candidate geometry, but the host also assigns
        // generations, shared seam sources and the next border on acceptance.
        crate::rollback::optional(digest, self.staged.as_ref(), |digest, batch| {
            digest.push_u64(batch.next_border);
            digest.push_u64(batch.revision);
            digest.push_u64(batch.items.len() as u64);
            for (coord, tile) in &batch.items {
                coord.write_digest(digest);
                crate::rollback::optional(digest, tile.as_ref(), |digest, tile| {
                    tile.write_digest(digest, &mut source_index)
                })?;
            }
            Ok(())
        })?;
        let mut slots: Vec<_> = self.slots.iter().collect();
        slots.sort_unstable_by_key(|row| *row.0);
        digest.push_u64(slots.len() as u64);
        for (coord, slot) in slots {
            coord.write_digest(digest);
            digest.push_u64(slot.epoch);
            digest.push_bool(slot.loaded);
            if let SlotOwnership::External(owner) = slot.ownership {
                digest.push_bool(true);
                digest.push_u64(owner.region);
                digest.push_u64(owner.instance);
                digest.push_u64(owner.generation);
            } else {
                digest.push_bool(false);
            }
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
record!(hodox::TileOwner, region, instance, generation);
impl Wire for SlotOwnership {
    fn write(&self, w: &mut Writer) -> WireResult<()> {
        w.put(&match self {
            Self::Anonymous => None,
            Self::External(owner) => Some(*owner),
        })
    }
    fn read(r: &mut Reader<'_>) -> WireResult<Self> {
        Ok(r.get::<Option<_>>()?
            .map_or(Self::Anonymous, Self::External))
    }
}
record!(TileSlot, epoch, loaded, ownership);
record!(TileBatch, items, next_border, revision, owner, profile);
impl TiledNavMesh3d {
    pub(crate) fn baker_signature(&self) -> Option<(Option<[u8; 32]>, f32)> {
        self.baker
            .as_ref()
            .map(|b| (b.baker.fingerprint(), b.baker.obstacle_clearance_height()))
    }
    fn grid_spec(&self) -> hodox_cook::TileGridSpec {
        hodox_cook::TileGridSpec::new(
            self.source_config.origin.as_dvec2().to_array(),
            self.source_config.tile_size.into(),
        )
    }
    pub fn portable_checkpoint(&self) -> WireResult<hodox_cook::PortableCheckpoint> {
        admit(Some(self), None, true)?;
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
            let hodox_cook::ProductBinding::Bundle { digest: bundle } =
                installed.portable_checkpoint()?.meta.binding
            else {
                return Err(Bundle);
            };
            self.runtime.verify_binding(r, Some(bundle))?;
            if self.portable_checkpoint()?.meta.binding
                != (hodox_cook::ProductBinding::Bundle { digest: bundle })
            {
                return Err(Bundle);
            }
        }
        check(
            !installed.profile_bound
                || (self.profile_bound && self.runtime.profile == installed.runtime.profile),
        )?;
        self.baker = installed.baker.clone();
        Ok(())
    }
}
impl Wire for TiledNavMesh3d {
    fn write(&self, w: &mut Writer) -> WireResult<()> {
        admit(Some(self), None, true)?;
        w.put(&self.source_config)?;
        w.put(&self.source_to_local)?;
        w.put(&self.profile_bound)?;
        w.put(&self.next_border)?;
        w.put(&self.carve_budget)?;
        // In-flight job stamps are process-local. Preserve the wire slot.
        w.put(&0u64)?;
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
        g.profile_bound = r.get()?;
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
            check(
                g.profile_bound
                    && g.runtime.profile == g.product_profile(t.mesh.agent_profile())
                    && g.view()
                        .tile(c.into())
                        .is_some_and(|v| v.profile() == g.runtime.profile),
            )?;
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
                            g.view()
                                .tile(a.face.tile.into())
                                .is_some_and(|t| (a.face.triangle as usize) < t.triangles().len())
                        })
                }),
        )?;
        for (c, s) in r.get::<BTreeMap<_, _>>()? {
            g.set_slot(c, s);
        }
        check(g.tiles.keys().all(|c| {
            g.slots.get(c).is_some_and(|slot| {
                slot.loaded && g.view().tile_owner((*c).into()) == Some(slot.product_owner())
            })
        }))?;
        if let Some(batch) = &g.staged {
            let candidate = g.provisional_view().ok_or(Invalid)?;
            check(!g.profile_bound || batch.profile == g.runtime.profile)?;
            for (&coord, tile) in &batch.items {
                let Some(tile) = tile else {
                    check(candidate.tile(coord.into()).is_none() && g.slots.contains_key(&coord))?;
                    continue;
                };
                check(
                    batch.profile == g.product_profile(tile.mesh.agent_profile())
                        && candidate.tile_owner(coord.into()) == Some(batch.owner)
                        && candidate
                            .tile(coord.into())
                            .is_some_and(|v| v.profile() == batch.profile),
                )?;
            }
        }
        check(!g.profile_bound || g.runtime.profile == g.product_profile(g.runtime.profile))?;
        g.dirty = r.get()?;
        admit(Some(&g), None, true)?;
        check(
            g.dirty
                .coordinates()
                .all(|c| g.dirty.pending(c).is_some_and(|e| g.slot_matches(c, e))),
        )?;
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

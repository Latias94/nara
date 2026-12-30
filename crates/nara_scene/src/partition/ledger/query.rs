use super::*;

/// Look up a partition by full 3D [`RegionId`], 2D `(ChunkCoord2d, AssetId)`, or unique
/// `ChunkCoord2d`.
pub enum ChunkLookup {
    Region(RegionId),
    Coord2d {
        chunk: ChunkCoord2d,
        scene: Option<AssetId>,
    },
}

impl From<RegionId> for ChunkLookup {
    fn from(region: RegionId) -> Self {
        Self::Region(region)
    }
}

impl From<ChunkCoord2d> for ChunkLookup {
    fn from(chunk: ChunkCoord2d) -> Self {
        Self::Coord2d { chunk, scene: None }
    }
}

impl From<(ChunkCoord2d, AssetId)> for ChunkLookup {
    fn from((chunk, scene): (ChunkCoord2d, AssetId)) -> Self {
        Self::Coord2d {
            chunk,
            scene: Some(scene),
        }
    }
}

impl PartitionChunkLedger {
    pub(super) fn resolve_lookup(&self, lookup: ChunkLookup) -> Option<RegionId> {
        let (chunk, scene) = match lookup {
            ChunkLookup::Region(region) => return Some(region),
            ChunkLookup::Coord2d { chunk, scene } => (chunk, scene),
        };
        if let Some(scene) = scene {
            let planar = chunk.to_region_id(scene);
            if self.regions.contains_key(&planar) {
                return Some(planar);
            }
        }
        let mut matches =
            self.regions.keys().copied().filter(|r| {
                scene.is_none_or(|id| r.scene == id) && r.x == chunk.x && r.y == chunk.y
            });
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    }

    pub(super) fn resolve_2d_write_region(&self, chunk: ChunkCoord2d, scene: AssetId) -> RegionId {
        self.resolve_lookup((chunk, scene).into())
            .unwrap_or_else(|| chunk.to_region_id(scene))
    }

    fn record(&self, lookup: impl Into<ChunkLookup>) -> Option<&RegionLedgerRecord> {
        let region = self.resolve_lookup(lookup.into())?;
        self.regions.get(&region)
    }

    #[must_use]
    pub fn chunk_visit_count(&self, chunk: impl Into<ChunkLookup>) -> u64 {
        self.record(chunk).map_or(0, |record| record.visit_count)
    }

    #[must_use]
    pub fn active_instance(&self, chunk: impl Into<ChunkLookup>) -> Option<SceneInstanceId> {
        self.record(chunk)?
            .active_instance
            .map(|(instance, _)| instance)
    }

    #[must_use]
    pub fn active_generation(&self, chunk: impl Into<ChunkLookup>) -> Option<u64> {
        self.record(chunk)?
            .active_instance
            .map(|(_, generation)| generation)
    }

    #[must_use]
    pub fn live_entity(&self, chunk: impl Into<ChunkLookup>, entity: EntityUuid) -> Option<Entity> {
        self.record(chunk)?.live_entities.get(&entity).copied()
    }

    #[must_use]
    pub fn live_entity_count(&self, chunk: impl Into<ChunkLookup>) -> usize {
        self.record(chunk)
            .map_or(0, |record| record.live_entities.len())
    }

    #[must_use]
    pub fn entity_state(
        &self,
        chunk: impl Into<ChunkLookup>,
        entity: EntityUuid,
    ) -> Option<&ChunkEntityState> {
        self.record(chunk)?.persisted_entities.get(&entity)
    }

    #[must_use]
    pub fn is_despawned(&self, chunk: impl Into<ChunkLookup>, entity: EntityUuid) -> bool {
        matches!(
            self.entity_state(chunk, entity),
            Some(ChunkEntityState::Despawned)
        )
    }

    #[must_use]
    pub fn active_placement(&self, placement: PersistentPlacementId) -> Option<ActivePlacement> {
        self.active_placements.get(&placement).copied()
    }

    #[must_use]
    pub fn live_placement_entity(&self, placement: PersistentPlacementId) -> Option<Entity> {
        self.active_placements.get(&placement).map(|p| p.entity)
    }

    #[must_use]
    pub fn inbound_record(
        &self,
        region: RegionId,
        placement: PersistentPlacementId,
    ) -> Option<&MigratedInboundRecord> {
        self.regions.get(&region)?.inbound_entities.get(&placement)
    }

    pub fn inbound_records(
        &self,
        region: RegionId,
    ) -> impl Iterator<Item = &MigratedInboundRecord> {
        self.regions
            .get(&region)
            .into_iter()
            .flat_map(|record| record.inbound_entities.values())
    }

    #[must_use]
    pub fn persistent_world_record(
        &self,
        placement: PersistentPlacementId,
    ) -> Option<&MigratedInboundRecord> {
        self.persistent_world.get(&placement)
    }

    pub fn persistent_world_records(&self) -> impl Iterator<Item = &MigratedInboundRecord> {
        self.persistent_world.values()
    }

    #[must_use]
    pub fn placement_persisted_state(
        &self,
        placement: PersistentPlacementId,
    ) -> Option<PersistedEntityState> {
        self.persisted_fields(placement)
            .map(|(revision, state)| PersistedEntityState {
                revision,
                state: state.clone(),
            })
    }

    pub(super) fn persisted_fields(
        &self,
        placement: PersistentPlacementId,
    ) -> Option<(u64, &BTreeMap<String, String>)> {
        match self.entity_state(placement.home_region, placement.entity)? {
            ChunkEntityState::Despawned => None,
            ChunkEntityState::Mutated { revision, state } => Some((*revision, state)),
            ChunkEntityState::Migrated { destination } => {
                let inbound = match destination {
                    OwnershipTarget::Region(region) => self.inbound_record(*region, placement),
                    OwnershipTarget::PersistentWorld => self.persistent_world_record(placement),
                }?;
                let persisted = inbound.persisted_state.as_ref()?;
                Some((persisted.revision, &persisted.state))
            }
        }
    }

    #[must_use]
    pub const fn duplicate_spawns_prevented(&self) -> u64 {
        self.duplicate_spawns_prevented
    }

    #[must_use]
    pub const fn despawned_entities_suppressed(&self) -> u64 {
        self.despawned_entities_suppressed
    }

    #[must_use]
    pub const fn migrated_entities_suppressed(&self) -> u64 {
        self.migrated_entities_suppressed
    }

    #[must_use]
    pub const fn mutated_entities_restored(&self) -> u64 {
        self.mutated_entities_restored
    }

    #[must_use]
    pub const fn inbound_entities_spawned(&self) -> u64 {
        self.inbound_entities_spawned
    }
}

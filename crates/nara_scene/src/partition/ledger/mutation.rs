use super::*;

// Exact NPL1 wire costs. Live handles do not occupy any save bytes.
#[derive(Clone, Copy, Debug)]
pub(super) struct LedgerUsage {
    pub(super) bytes: usize,
    pub(super) entities: usize,
}

impl Default for LedgerUsage {
    fn default() -> Self {
        Self {
            bytes: 16,
            entities: 0,
        }
    }
}

impl LedgerUsage {
    pub(super) fn add_entity(&mut self, bytes: usize) -> Result<(), PartitionLedgerError> {
        self.entities = self
            .entities
            .checked_add(1)
            .filter(|&n| n <= MAX_TOTAL_ENTITIES)
            .ok_or(PartitionLedgerError::LimitExceeded("total entities"))?;
        add_payload_bytes(&mut self.bytes, bytes)
    }
}

impl PartitionChunkLedger {
    pub(super) fn with_region(
        &self,
        region: RegionId,
    ) -> Result<LedgerUsage, PartitionLedgerError> {
        let mut usage = self.usage;
        if !self.regions.contains_key(&region) {
            if self.regions.len() >= MAX_LEDGER_CHUNKS {
                return Err(PartitionLedgerError::LimitExceeded("chunk count"));
            }
            add_payload_bytes(&mut usage.bytes, 44)?;
        }
        Ok(usage)
    }

    pub(super) fn with_placement(
        &self,
        p: PersistentPlacementId,
    ) -> Result<LedgerUsage, PartitionLedgerError> {
        let mut usage = self.with_region(p.home_region)?;
        let record = self.regions.get(&p.home_region);
        if !record.is_some_and(|r| r.persisted_entities.contains_key(&p.entity)) {
            if record.is_some_and(|r| r.persisted_entities.len() >= MAX_ENTITIES_PER_CHUNK) {
                return Err(PartitionLedgerError::LimitExceeded("entities per chunk"));
            }
            usage.add_entity(17)?;
        }
        Ok(usage)
    }

    fn state_map(&self, p: PersistentPlacementId) -> Option<&BTreeMap<String, String>> {
        match self.entity_state(p.home_region, p.entity)? {
            ChunkEntityState::Mutated { state, .. } => Some(state),
            ChunkEntityState::Migrated { destination } => match destination {
                OwnershipTarget::Region(r) => self.inbound_record(*r, p),
                OwnershipTarget::PersistentWorld => self.persistent_world_record(p),
            }?
            .persisted_state
            .as_ref()
            .map(|s| &s.state),
            ChunkEntityState::Despawned => None,
        }
    }

    fn resolve_placement_for_region(
        &self,
        region: RegionId,
        entity: EntityUuid,
    ) -> PersistentPlacementId {
        if let Some(record) = self.regions.get(&region)
            && let Some(&placement) = record
                .inbound_entities
                .keys()
                .find(|placement| placement.entity == entity)
        {
            return placement;
        }
        if let Some(&placement) = self
            .active_placements
            .iter()
            .find_map(|(placement, active)| {
                (placement.entity == entity && active.owner == OwnershipTarget::Region(region))
                    .then_some(placement)
            })
        {
            return placement;
        }
        PersistentPlacementId::new(region, entity)
    }

    fn resolve_placement_in_world(
        &self,
        world: &World,
        region: RegionId,
        entity: EntityUuid,
    ) -> PersistentPlacementId {
        if let Some(live) = self
            .regions
            .get(&region)
            .and_then(|record| record.live_entities.get(&entity).copied())
            && let Some(&PersistentPlacement(placement)) = world.get::<PersistentPlacement>(live)
        {
            return placement;
        }
        self.resolve_placement_for_region(region, entity)
    }

    /// Marks an entity as permanently consumed/despawned in `region`.
    pub fn record_region_despawned(&mut self, region: RegionId, entity: EntityUuid) {
        let placement = self.resolve_placement_for_region(region, entity);
        self.record_placement_despawned(placement);
    }

    /// Marks a persistent placement as permanently despawned across both its home region and any
    /// destination region or `PersistentWorld` inbound record.
    pub fn record_placement_despawned(&mut self, placement: PersistentPlacementId) {
        let _ = self.try_record_placement_despawned(placement);
    }

    pub fn try_record_placement_despawned(
        &mut self,
        placement: PersistentPlacementId,
    ) -> Result<(), PartitionLedgerError> {
        let mut usage = self.with_placement(placement)?;
        if let Some(state) = self.state_map(placement) {
            let mut removed = 0;
            measure_state_map(&mut removed, state)?;
            usage.bytes -= removed;
        }
        let previous_dest = self
            .regions
            .get(&placement.home_region)
            .and_then(|r| r.persisted_entities.get(&placement.entity))
            .and_then(|state| match state {
                ChunkEntityState::Migrated { destination } => Some(*destination),
                _ => None,
            });
        if let Some(dest) = previous_dest {
            usage.bytes -= migration_bytes(dest);
            usage.entities -= 1;
            self.remove_inbound_from_target(dest, placement);
        }
        if let Some(active) = self.active_placements.remove(&placement)
            && let OwnershipTarget::Region(owner_region) = active.owner
            && let Some(owner_record) = self.regions.get_mut(&owner_region)
        {
            owner_record.live_entities.remove(&placement.entity);
        }
        let record = self.regions.entry(placement.home_region).or_default();
        record.live_entities.remove(&placement.entity);
        record.inbound_entities.remove(&placement);
        record
            .persisted_entities
            .insert(placement.entity, ChunkEntityState::Despawned);
        self.persistent_world.remove(&placement);
        self.usage = usage;
        self.bump_revision();
        Ok(())
    }

    /// Marks an entity as permanently consumed/despawned in this 2D chunk (bridging to 3D `RegionId`).
    pub fn record_despawned(&mut self, chunk: ChunkCoord2d, scene: AssetId, entity: EntityUuid) {
        let region = self.resolve_2d_write_region(chunk, scene);
        self.record_region_despawned(region, entity);
    }

    /// Despawns the entity from `world` if currently resident and persists its despawned state.
    pub fn despawn_and_record_region(
        &mut self,
        world: &mut World,
        region: RegionId,
        entity: EntityUuid,
    ) -> bool {
        let placement = self.resolve_placement_in_world(world, region, entity);
        let prev_active = self.active_placements.get(&placement).copied();
        let live = prev_active.map(|active| active.entity).or_else(|| {
            self.regions
                .get(&region)
                .and_then(|record| record.live_entities.get(&entity).copied())
        });
        let mut despawned_descendants = Vec::new();
        if let Some(live_entity) = live {
            let mut stack = Vec::new();
            if let Some(children) = world.get::<Children>(live_entity) {
                stack.extend(children.iter().copied());
            }
            let mut visited = BTreeSet::from([live_entity]);
            while let Some(child) = stack.pop() {
                if !visited.insert(child) {
                    continue;
                }
                if let Some(&PersistentPlacement(child_placement)) =
                    world.get::<PersistentPlacement>(child)
                {
                    despawned_descendants.push((child_placement, child));
                }
                if let Some(children) = world.get::<Children>(child) {
                    stack.extend(children.iter().copied());
                }
            }
        }
        if self.try_record_placement_despawned(placement).is_err() {
            return false;
        }
        for (child_placement, child_entity) in despawned_descendants {
            if let Some(active) = self.active_placements.get(&child_placement).copied()
                && active.entity == child_entity
            {
                self.active_placements.remove(&child_placement);
                if let OwnershipTarget::Region(owner_region) = active.owner
                    && let Some(owner_record) = self.regions.get_mut(&owner_region)
                    && owner_record.live_entities.get(&child_placement.entity)
                        == Some(&child_entity)
                {
                    owner_record.live_entities.remove(&child_placement.entity);
                }
            }
        }
        if let Some(mut manager) = world.get_resource_mut::<SceneManager>() {
            manager.release_migrated_placement_lease(
                placement,
                prev_active.and_then(|active| active.instance),
            );
        }
        live.is_some_and(|live_entity| world.despawn(live_entity))
    }

    /// Despawns the entity from `world` if currently resident and persists its despawned state.
    pub fn despawn_and_record(
        &mut self,
        world: &mut World,
        chunk: ChunkCoord2d,
        scene: AssetId,
        entity: EntityUuid,
    ) -> bool {
        let region = self.resolve_2d_write_region(chunk, scene);
        self.despawn_and_record_region(world, region, entity)
    }

    /// Records a key-value mutation for a persistent placement regardless of whether it currently
    /// resides in its home region, a migrated destination region, or `PersistentWorld`.
    /// Returns zero without changing the ledger when admission fails. Use
    /// [Self::try_record_placement_mutated] for the specific error.
    pub fn record_placement_mutated(
        &mut self,
        placement: PersistentPlacementId,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> u64 {
        self.try_record_placement_mutated(placement, key, value)
            .unwrap_or(0)
    }

    fn apply_mutation(
        &mut self,
        placement: PersistentPlacementId,
        key: String,
        value: String,
    ) -> u64 {
        let existing_dest = self
            .regions
            .get(&placement.home_region)
            .and_then(|record| record.persisted_entities.get(&placement.entity))
            .and_then(|state| match state {
                ChunkEntityState::Migrated { destination } => Some(*destination),
                _ => None,
            });
        if let Some(dest) = existing_dest {
            let inbound_opt = match dest {
                OwnershipTarget::Region(dest_region) => self
                    .regions
                    .get_mut(&dest_region)
                    .and_then(|r| r.inbound_entities.get_mut(&placement)),
                OwnershipTarget::PersistentWorld => self.persistent_world.get_mut(&placement),
            };
            if let Some(inbound) = inbound_opt {
                let persisted = inbound
                    .persisted_state
                    .get_or_insert_with(PersistedEntityState::default);
                persisted.revision = persisted.revision.saturating_add(1);
                persisted.state.insert(key, value);
                let rev = persisted.revision;
                self.bump_revision();
                return rev;
            }
        }
        let record = self.regions.entry(placement.home_region).or_default();
        let entry = record
            .persisted_entities
            .entry(placement.entity)
            .or_insert_with(|| ChunkEntityState::Mutated {
                revision: 0,
                state: BTreeMap::new(),
            });
        let rev = match entry {
            ChunkEntityState::Mutated { revision, state } => {
                *revision = revision.saturating_add(1);
                state.insert(key, value);
                *revision
            }
            ChunkEntityState::Despawned | ChunkEntityState::Migrated { .. } => {
                let mut state = BTreeMap::new();
                state.insert(key, value);
                *entry = ChunkEntityState::Mutated { revision: 1, state };
                1
            }
        };
        self.bump_revision();
        rev
    }

    pub fn record_region_mutated(
        &mut self,
        region: RegionId,
        entity: EntityUuid,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> u64 {
        let placement = self.resolve_placement_for_region(region, entity);
        self.record_placement_mutated(placement, key, value)
    }

    /// Records a key-value mutation for an entity and returns its updated monotonic revision.
    pub fn record_mutated(
        &mut self,
        chunk: ChunkCoord2d,
        scene: AssetId,
        entity: EntityUuid,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> u64 {
        let region = self.resolve_2d_write_region(chunk, scene);
        self.record_region_mutated(region, entity, key, value)
    }

    /// Validates codec bounds before recording a key-value mutation for a persistent placement.
    pub fn try_record_placement_mutated(
        &mut self,
        placement: PersistentPlacementId,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<u64, PartitionLedgerError> {
        let key = key.into();
        let value = value.into();
        if key.len() > MAX_STRING_BYTES || value.len() > MAX_STRING_BYTES {
            return Err(PartitionLedgerError::LimitExceeded("string length"));
        }
        let mut usage = self.with_placement(placement)?;
        let state = self.state_map(placement);
        if let Some(old) = state.and_then(|map| map.get(&key)) {
            usage.bytes -= old.len();
        } else {
            if state.is_some_and(|map| map.len() >= MAX_STATE_PAIRS_PER_ENTITY) {
                return Err(PartitionLedgerError::LimitExceeded(
                    "state pairs per entity",
                ));
            }
            if state.is_none() {
                add_payload_bytes(&mut usage.bytes, 12)?;
            }
            add_payload_bytes(&mut usage.bytes, 8 + key.len())?;
        }
        add_payload_bytes(&mut usage.bytes, value.len())?;
        self.usage = usage;
        Ok(self.apply_mutation(placement, key, value))
    }

    /// Validates codec bounds before recording a key-value mutation.
    pub fn try_record_region_mutated(
        &mut self,
        region: RegionId,
        entity: EntityUuid,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<u64, PartitionLedgerError> {
        let placement = self.resolve_placement_for_region(region, entity);
        self.try_record_placement_mutated(placement, key, value)
    }

    /// Validates codec bounds before recording a key-value mutation (2D bridge).
    pub fn try_record_mutated(
        &mut self,
        chunk: ChunkCoord2d,
        scene: AssetId,
        entity: EntityUuid,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<u64, PartitionLedgerError> {
        let region = self.resolve_2d_write_region(chunk, scene);
        self.try_record_region_mutated(region, entity, key, value)
    }

    pub fn record_placement_mutated_in_world(
        &mut self,
        world: &mut World,
        placement: PersistentPlacementId,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> u64 {
        let revision = self.record_placement_mutated(placement, key, value);
        if revision != 0 {
            self.sync_live_placement_component(world, placement, revision);
        }
        revision
    }

    pub fn record_region_mutated_in_world(
        &mut self,
        world: &mut World,
        region: RegionId,
        entity: EntityUuid,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> u64 {
        let placement = self.resolve_placement_in_world(world, region, entity);
        self.record_placement_mutated_in_world(world, placement, key, value)
    }

    /// Records a mutation and updates [`ChunkEntityPersistedState`] on the live ECS entity.
    pub fn record_mutated_in_world(
        &mut self,
        world: &mut World,
        chunk: ChunkCoord2d,
        scene: AssetId,
        entity: EntityUuid,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> u64 {
        let region = self.resolve_2d_write_region(chunk, scene);
        self.record_region_mutated_in_world(world, region, entity, key, value)
    }

    /// Validated counterpart to [`Self::record_mutated_in_world`].
    pub fn try_record_mutated_in_world(
        &mut self,
        world: &mut World,
        chunk: ChunkCoord2d,
        scene: AssetId,
        entity: EntityUuid,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<u64, PartitionLedgerError> {
        let region = self.resolve_2d_write_region(chunk, scene);
        let placement = self.resolve_placement_in_world(world, region, entity);
        let revision = self.try_record_placement_mutated(placement, key, value)?;
        self.sync_live_placement_component(world, placement, revision);
        Ok(revision)
    }

    fn sync_live_placement_component(
        &self,
        world: &mut World,
        placement: PersistentPlacementId,
        revision: u64,
    ) {
        let live = self
            .active_placements
            .get(&placement)
            .map(|active| (active.entity, active.owner))
            .or_else(|| {
                self.regions
                    .get(&placement.home_region)
                    .and_then(|record| record.live_entities.get(&placement.entity).copied())
                    .map(|entity| (entity, OwnershipTarget::Region(placement.home_region)))
            });
        let Some((live_entity, owner)) = live else {
            return;
        };
        let Some(persisted) = self.placement_persisted_state(placement) else {
            return;
        };
        let region = match owner {
            OwnershipTarget::Region(region) => region,
            OwnershipTarget::PersistentWorld => placement.home_region,
        };
        let component = ChunkEntityPersistedState {
            chunk: ChunkCoord2d::from_grid_coord(region.coord()),
            region,
            entity: placement.entity,
            revision,
            state: persisted.state,
        };
        if let Ok(mut target) = world.get_entity_mut(live_entity) {
            target.insert(component);
        }
    }
}

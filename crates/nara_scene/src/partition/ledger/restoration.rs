use super::*;

/// One immutable placement per row, including independently mutated descendants.
#[derive(Default)]
pub(crate) struct PlacementRestore {
    pub(crate) rows: Vec<(PersistentPlacementId, Entity)>,
}

impl PlacementRestore {
    pub(crate) fn add_subtree(
        &mut self,
        record: &MigratedInboundRecord,
        entities: &BTreeMap<EntityUuid, Entity>,
    ) {
        self.rows.extend(entities.iter().map(|(&uuid, &live)| {
            let placement = if uuid == record.template_entity {
                record.placement
            } else {
                PersistentPlacementId::new(record.placement.home_region, uuid)
            };
            (placement, live)
        }));
    }

    pub(crate) fn apply(
        &self,
        world: &mut World,
        region: Option<RegionId>,
        instance: SceneInstanceId,
    ) -> Result<usize, String> {
        // Bind the complete graph before any state applier can traverse a relationship.
        let mut callbacks = Vec::new();
        for &(placement, entity) in &self.rows {
            let region = region.unwrap_or(placement.home_region);
            let persisted = world
                .get_resource::<PartitionChunkLedger>()
                .and_then(|ledger| ledger.placement_persisted_state(placement));
            let mut target = world.get_entity_mut(entity).map_err(|e| e.to_string())?;
            target.insert(PersistentPlacement(placement));
            if let Some(persisted) = persisted {
                target.insert(ChunkEntityPersistedState {
                    chunk: ChunkCoord2d::from_grid_coord(region.coord()),
                    region,
                    entity: placement.entity,
                    revision: persisted.revision,
                    state: persisted.state.clone(),
                });
                callbacks.push((entity, region, placement, persisted));
            }
        }
        let restored = callbacks.len();
        for (entity, region, placement, persisted) in callbacks {
            PartitionEntityStateAppliers::apply_for_entity(
                world,
                entity,
                &PartitionApplyContext {
                    region,
                    placement,
                    instance,
                    revision: persisted.revision,
                    state: &persisted.state,
                },
            )?;
        }
        Ok(restored)
    }

    pub(crate) fn valid(&self, world: &World) -> bool {
        let ledger = world.get_resource::<PartitionChunkLedger>();
        let mut seen = BTreeSet::new();
        self.rows.iter().all(|&(p, e)| {
            seen.insert(p)
                && world.get::<PersistentPlacement>(e) == Some(&PersistentPlacement(p))
                && ledger.is_none_or(|l| !l.active_placements.contains_key(&p))
        })
    }
}

pub(crate) struct RegionPublish {
    stamp: LedgerStamp,
    key: crate::SceneActivationKey,
    usage: LedgerUsage,
}

impl PartitionChunkLedger {
    /// Computes authored entity UUIDs that must be suppressed off-world during `Preparing` for
    /// `region` (`Despawned`, outbound `Migrated`, or already live via `active_placements`).
    pub(crate) fn suppressed_authored_for_region(
        &self,
        region: RegionId,
    ) -> (BTreeSet<EntityUuid>, usize, usize) {
        let mut suppressed = BTreeSet::new();
        let mut despawned = 0usize;
        let mut migrated = 0usize;
        if let Some(record) = self.regions.get(&region) {
            for (&uuid, state) in &record.persisted_entities {
                match state {
                    ChunkEntityState::Despawned => {
                        if suppressed.insert(uuid) {
                            despawned += 1;
                        }
                    }
                    ChunkEntityState::Migrated { .. } => {
                        if suppressed.insert(uuid) {
                            migrated += 1;
                        }
                    }
                    ChunkEntityState::Mutated { .. } => {}
                }
            }
        }
        for &placement in self.active_placements.keys() {
            if placement.home_region == region {
                suppressed.insert(placement.entity);
            }
        }
        (suppressed, despawned, migrated)
    }

    /// Returns durable inbound records owned by `region` that are not already live in `world`.
    pub(crate) fn pending_inbound_for_region(
        &self,
        region: RegionId,
    ) -> Vec<MigratedInboundRecord> {
        let Some(record) = self.regions.get(&region) else {
            return Vec::new();
        };
        record
            .inbound_entities
            .values()
            .filter(|inbound| !self.active_placements.contains_key(&inbound.placement))
            .cloned()
            .collect()
    }

    pub(crate) fn activate_persistent(&mut self, placements: &PlacementRestore) {
        for &(placement, entity) in &placements.rows {
            self.active_placements.insert(
                placement,
                ActivePlacement {
                    owner: OwnershipTarget::PersistentWorld,
                    instance: None,
                    generation: 0,
                    entity,
                },
            );
        }
        self.bump_revision();
    }

    pub(crate) fn prepare_region_publish(
        &self,
        key: crate::SceneActivationKey,
    ) -> Result<RegionPublish, PartitionLedgerError> {
        if self.regions.get(&key.region).is_some_and(|record| {
            record.active_instance.is_some()
                || key.generation <= record.last_generation
                || !record.live_entities.is_empty()
        }) {
            return Err(PartitionLedgerError::DuplicateEntry("active region"));
        }
        Ok(RegionPublish {
            stamp: self.stamp(),
            key,
            usage: self.with_region(key.region)?,
        })
    }

    pub(crate) fn commit_region_publish(
        &mut self,
        plan: RegionPublish,
        placements: &PlacementRestore,
        inbound_count: usize,
        suppressed_despawned: usize,
        suppressed_migrated: usize,
        restored_mutated: usize,
    ) -> Result<(), PartitionLedgerError> {
        if self.stamp() != plan.stamp {
            return Err(PartitionLedgerError::InvalidActivation);
        }
        let crate::SceneActivationKey {
            region,
            instance,
            generation,
        } = plan.key;
        let record = self.regions.entry(region).or_default();
        self.usage = plan.usage;
        record.last_generation = generation;
        record.active_instance = Some((instance, generation));
        record.visit_count = record.visit_count.saturating_add(1);
        for &(placement, entity) in &placements.rows {
            record.live_entities.insert(placement.entity, entity);
            self.active_placements.insert(
                placement,
                ActivePlacement {
                    owner: OwnershipTarget::Region(region),
                    instance: Some(instance),
                    generation,
                    entity,
                },
            );
        }
        self.bump_revision();
        self.despawned_entities_suppressed = self
            .despawned_entities_suppressed
            .saturating_add(suppressed_despawned as u64);
        self.migrated_entities_suppressed = self
            .migrated_entities_suppressed
            .saturating_add(suppressed_migrated as u64);
        self.mutated_entities_restored = self
            .mutated_entities_restored
            .saturating_add(restored_mutated as u64);
        self.inbound_entities_spawned = self
            .inbound_entities_spawned
            .saturating_add(inbound_count as u64);
        Ok(())
    }
}

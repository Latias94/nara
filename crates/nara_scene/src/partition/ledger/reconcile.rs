use super::*;

/// Summary produced when reconciling a resident partition chunk against the ledger.
#[must_use = "check refusal before treating the activation as reconciled"]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReconcileChunkReport {
    /// Full identity of the attempted activation, including its Z coordinate and generation.
    pub activation: SceneActivationKey,
    /// XY projection for 2D callers.
    pub chunk: ChunkCoord2d,
    /// Admission failure. A refused activation leaves the ledger and its entities unchanged.
    pub refusal: Option<PartitionLedgerError>,
    pub already_reconciled: bool,
    pub spawned_fresh: usize,
    pub restored_mutated: usize,
    pub suppressed_despawned: usize,
    pub duplicates_prevented: usize,
}

impl ReconcileChunkReport {
    fn new(activation: SceneActivationKey) -> Self {
        Self {
            chunk: ChunkCoord2d::from_grid_coord(activation.region.coord()),
            activation,
            refusal: None,
            already_reconciled: false,
            spawned_fresh: 0,
            restored_mutated: 0,
            suppressed_despawned: 0,
            duplicates_prevented: 0,
        }
    }

    fn invalid_activation(attempt: SceneActivationKey) -> Self {
        Self {
            refusal: Some(PartitionLedgerError::InvalidActivation),
            ..Self::new(attempt)
        }
    }
}

impl PartitionChunkLedger {
    /// Clears live handles on chunk unload while retaining persisted entity states and visit count.
    pub fn on_chunk_unloaded(&mut self, chunk: impl Into<ChunkLookup>) {
        if let Some(region) = self.resolve_lookup(chunk.into())
            && let Some(record) = self.regions.get_mut(&region)
        {
            if let Some((instance, generation)) = record.active_instance.take() {
                self.active_placements
                    .retain(|_, active| !active.belongs_to(region, instance, generation));
            }
            record.live_entities.clear();
            self.bump_revision();
        }
    }

    /// Reconciles one newly ready chunk instance against live entities and persisted state.
    ///
    /// Note: `WorldPartitionPlugin` now performs ledger suppression, inbound restoration, and
    /// typed appliers **pre-`Ready`** during atomic publish so live streaming has zero pop-in.
    /// A matching ready instance supplies its full region and generation. Standalone 2D
    /// chunks occupy the XY plane and use generation zero. Use IDs outside the manager's
    /// issued range for standalone chunks. Retired IDs remain reserved.
    pub fn reconcile_chunk(
        &mut self,
        world: &mut World,
        chunk: ChunkCoord2d,
        scene: AssetId,
        instance: SceneInstanceId,
        spawned: &[(EntityUuid, Entity)],
    ) -> ReconcileChunkReport {
        let region = chunk.to_region_id(scene);
        let manual = SceneActivationKey::new(region, instance, 0);
        if let Some(manager) = world.get_resource::<SceneManager>()
            && manager.issued_instance_id(instance)
        {
            let Some(key) = manager.ready_region_activation(instance).filter(|key| {
                key.region.scene == scene && key.region.x == chunk.x && key.region.y == chunk.y
            }) else {
                return ReconcileChunkReport::invalid_activation(manual);
            };
            return self.reconcile_activation(world, key, spawned);
        }
        if self
            .active_generation(region)
            .is_some_and(|generation| generation != 0)
        {
            return ReconcileChunkReport::invalid_activation(manual);
        }
        self.reconcile_activation(world, manual, spawned)
    }

    fn is_reconciled(&self, key: SceneActivationKey) -> bool {
        self.regions
            .get(&key.region)
            .and_then(|record| record.active_instance)
            == Some((key.instance, key.generation))
    }

    pub(super) fn reconcile_activation(
        &mut self,
        world: &mut World,
        key: SceneActivationKey,
        spawned: &[(EntityUuid, Entity)],
    ) -> ReconcileChunkReport {
        let SceneActivationKey {
            region,
            instance,
            generation,
        } = key;
        let mut report = ReconcileChunkReport::new(key);
        let chunk = report.chunk;
        report.already_reconciled = self.is_reconciled(key);
        if report.already_reconciled {
            return report;
        }
        if generation != 0
            && self
                .regions
                .get(&region)
                .is_some_and(|r| generation <= r.last_generation)
        {
            return ReconcileChunkReport::invalid_activation(key);
        }
        self.usage = match self.with_region(region) {
            Ok(usage) => usage,
            Err(error) => {
                report.refusal = Some(error);
                return report;
            }
        };
        self.bump_revision();
        let record = self.regions.entry(region).or_default();
        let mut stale_entities = std::mem::take(&mut record.live_entities);
        if let Some((old_instance, old_gen)) = record.active_instance.take() {
            if old_instance == instance {
                // A manual binding may predate the manager's generation. Keep its live rows.
                let retained: BTreeSet<_> = spawned.iter().map(|&(_, entity)| entity).collect();
                stale_entities.retain(|_, entity| !retained.contains(entity));
            } else if old_gen != 0
                && let Some(mut manager) = world.get_resource_mut::<SceneManager>()
            {
                manager.despawn_scene(old_instance);
            }
            self.active_placements
                .retain(|_, active| !active.belongs_to(region, old_instance, old_gen));
        }
        for stale in stale_entities.into_values() {
            if world.despawn(stale) {
                report.duplicates_prevented += 1;
                self.duplicate_spawns_prevented = self.duplicate_spawns_prevented.saturating_add(1);
            }
        }

        let mut actions = Vec::with_capacity(spawned.len());
        let mut seen_in_batch = BTreeMap::new();
        // A linked despawn removes the entire hierarchy, even through unmarked relays.
        let mut suppressed = BTreeSet::new();
        let mut pending: Vec<_> = spawned
            .iter()
            .filter_map(|&(uuid, e)| {
                matches!(
                    record.persisted_entities.get(&uuid),
                    Some(ChunkEntityState::Despawned | ChunkEntityState::Migrated { .. })
                )
                .then_some(e)
            })
            .collect();
        while let Some(entity) = pending.pop() {
            if suppressed.insert(entity)
                && let Some(children) = world.get::<Children>(entity)
            {
                pending.extend(children.iter().copied());
            }
        }
        {
            record.active_instance = Some((instance, generation));
            record.last_generation = record.last_generation.max(generation);
            record.visit_count = record.visit_count.saturating_add(1);
            for &(entity_uuid, entity) in spawned {
                if let Some(&previous) = seen_in_batch.get(&entity_uuid) {
                    if previous == entity {
                        continue;
                    }
                    actions.push(ReconcileAction::DespawnDuplicate(entity));
                    continue;
                }
                seen_in_batch.insert(entity_uuid, entity);
                if suppressed.contains(&entity) {
                    actions.push(ReconcileAction::SuppressDespawned(entity));
                    continue;
                }
                if world.get_entity(entity).is_err() {
                    continue;
                }
                match record.persisted_entities.get(&entity_uuid) {
                    Some(ChunkEntityState::Despawned | ChunkEntityState::Migrated { .. }) => {
                        actions.push(ReconcileAction::SuppressDespawned(entity));
                        continue;
                    }
                    Some(ChunkEntityState::Mutated { revision, state }) => {
                        actions.push(ReconcileAction::RestoreMutated(
                            entity,
                            ChunkEntityPersistedState {
                                chunk,
                                region,
                                entity: entity_uuid,
                                revision: *revision,
                                state: state.clone(),
                            },
                        ));
                    }
                    None => report.spawned_fresh += 1,
                }
                record.live_entities.insert(entity_uuid, entity);
                self.active_placements.insert(
                    PersistentPlacementId::new(region, entity_uuid),
                    ActivePlacement {
                        owner: OwnershipTarget::Region(region),
                        instance: Some(instance),
                        generation,
                        entity,
                    },
                );
            }
        }

        for action in actions {
            match action {
                ReconcileAction::DespawnDuplicate(entity) => {
                    world.despawn(entity);
                    report.duplicates_prevented += 1;
                    self.duplicate_spawns_prevented =
                        self.duplicate_spawns_prevented.saturating_add(1);
                }
                ReconcileAction::SuppressDespawned(entity) => {
                    world.despawn(entity);
                    report.suppressed_despawned += 1;
                    self.despawned_entities_suppressed =
                        self.despawned_entities_suppressed.saturating_add(1);
                }
                ReconcileAction::RestoreMutated(entity, component) => {
                    if let Ok(mut target) = world.get_entity_mut(entity) {
                        target.insert(component);
                        report.restored_mutated += 1;
                        self.mutated_entities_restored =
                            self.mutated_entities_restored.saturating_add(1);
                    }
                }
            }
        }

        report
    }

    /// Reconciles any ready partition chunks not yet bound in this ledger.
    ///
    /// With pre-`Ready` atomic restoration active on `SceneManager`, chunks loaded through
    /// `WorldPartitionPlugin` are already reconciled before `Ready`, so calling this returns an
    /// empty vector unless chunks were loaded before the ledger resource was inserted.
    /// Each attempted activation has its own report, including any admission refusal.
    pub fn reconcile_world(world: &mut World) -> Vec<ReconcileChunkReport> {
        if !world.contains_resource::<PartitionChunkLedger>()
            || !world.contains_resource::<SceneManager>()
        {
            return Vec::new();
        }
        let mut reports = Vec::new();
        world.resource_scope(|world, mut ledger: Mut<PartitionChunkLedger>| {
            let manager = world.resource::<SceneManager>();
            let ready: Vec<_> = manager
                .ready_region_activations()
                .filter(|&key| !ledger.is_reconciled(key))
                .collect();
            // Leave replacements intact until admission succeeds and the old rows can be retired.
            let replacements: BTreeSet<_> = ready.iter().map(|key| key.region).collect();
            let stale: Vec<_> = ledger
                .regions
                .iter()
                .filter_map(|(&region, record)| {
                    let (instance, generation) = record.active_instance?;
                    (!replacements.contains(&region)
                        && manager.state(instance) != Some(&SceneLoadState::Ready))
                    .then_some(SceneActivationKey::new(region, instance, generation))
                })
                .collect();
            for key in stale {
                ledger.on_region_retiring(world, key.region, key.instance, key.generation);
            }
            for key in ready {
                let entities: Vec<_> = world
                    .resource::<SceneManager>()
                    .live_entities_after(world, Some(key.instance), None)
                    .map(|(address, entity)| (address.entity, entity))
                    .collect();
                reports.push(ledger.reconcile_activation(world, key, &entities));
            }
        });
        reports
    }
}

enum ReconcileAction {
    DespawnDuplicate(Entity),
    SuppressDespawned(Entity),
    RestoreMutated(Entity, ChunkEntityPersistedState),
}

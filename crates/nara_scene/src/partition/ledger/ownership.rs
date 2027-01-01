use super::*;

pub(crate) struct OwnershipTransferPlan {
    stamp: LedgerStamp,
    usage: LedgerUsage,
    destination: OwnershipTarget,
    inbound: MigratedInboundRecord,
}

pub(super) fn migration_bytes(owner: OwnershipTarget) -> usize {
    MIN_INBOUND_BYTES
        + match owner {
            OwnershipTarget::Region(_) => 29,
            OwnershipTarget::PersistentWorld => 1,
        }
}

impl PartitionChunkLedger {
    pub(super) fn remove_inbound_from_target(
        &mut self,
        target: OwnershipTarget,
        placement: PersistentPlacementId,
    ) {
        match target {
            OwnershipTarget::Region(region) => {
                if let Some(record) = self.regions.get_mut(&region) {
                    record.inbound_entities.remove(&placement);
                }
            }
            OwnershipTarget::PersistentWorld => {
                self.persistent_world.remove(&placement);
            }
        }
    }

    pub(crate) fn plan_migration(
        &self,
        destination: OwnershipTarget,
        mut inbound: MigratedInboundRecord,
    ) -> Result<OwnershipTransferPlan, PartitionLedgerError> {
        if !inbound.has_valid_pose() {
            return Err(PartitionLedgerError::InvalidPose);
        }
        let p = inbound.placement;
        let mut usage = self.with_placement(p)?;
        // The state map moves intact. Only the outbound pointer and inbound frame change.
        inbound.persisted_state = self.placement_persisted_state(p);
        if let Some(ChunkEntityState::Migrated {
            destination: previous,
        }) = self.entity_state(p.home_region, p.entity)
        {
            usage.bytes -= migration_bytes(*previous);
            usage.entities -= 1;
        }
        match destination {
            OwnershipTarget::Region(region) => {
                if let Some(dest) = self.regions.get(&region) {
                    if !dest.inbound_entities.contains_key(&p)
                        && dest.inbound_entities.len() >= MAX_ENTITIES_PER_CHUNK
                    {
                        return Err(PartitionLedgerError::LimitExceeded(
                            "inbound entities per chunk",
                        ));
                    }
                } else if region != p.home_region {
                    if self.regions.len() + usize::from(!self.regions.contains_key(&p.home_region))
                        >= MAX_LEDGER_CHUNKS
                    {
                        return Err(PartitionLedgerError::LimitExceeded("chunk count"));
                    }
                    add_payload_bytes(&mut usage.bytes, 44)?;
                }
            }
            OwnershipTarget::PersistentWorld
                if !self.persistent_world.contains_key(&p)
                    && self.persistent_world.len() >= MAX_ENTITIES_PER_CHUNK =>
            {
                return Err(PartitionLedgerError::LimitExceeded(
                    "persistent world entities",
                ));
            }
            OwnershipTarget::PersistentWorld => {}
        }
        usage.add_entity(migration_bytes(destination))?;
        Ok(OwnershipTransferPlan {
            stamp: self.stamp(),
            usage,
            destination,
            inbound,
        })
    }

    pub(crate) fn migrate_subtree(
        &mut self,
        root: Entity,
        plan: Option<OwnershipTransferPlan>,
        owner: OwnershipTarget,
        destination: Option<(SceneInstanceId, u64)>,
        descendants: &[(PersistentPlacementId, Entity)],
        independent: Vec<(Entity, MigratedInboundRecord)>,
    ) -> Result<(), PartitionLedgerError> {
        let Some(plan) = plan else {
            if independent.is_empty() {
                return Ok(());
            }
            let placements: Vec<_> = independent
                .iter()
                .map(|(_, record)| record.placement)
                .collect();
            return self.transaction(placements, Some(owner), |ledger| {
                for (entity, record) in independent {
                    let next = ledger.plan_migration(owner, record)?;
                    ledger.record_migration(next, entity, destination, &[]);
                }
                Ok(())
            });
        };
        let owner = plan.destination;
        if independent.is_empty() {
            let plan = self.revalidate_migration(plan)?;
            self.record_migration(plan, root, destination, descendants);
            return Ok(());
        }
        let placements =
            std::iter::once(plan.inbound.placement).chain(descendants.iter().map(|&(p, _)| p));
        self.transaction(placements, Some(owner), |ledger| {
            let plan = ledger.revalidate_migration(plan)?;
            ledger.record_migration(plan, root, destination, descendants);
            for (entity, record) in independent {
                let next = ledger.plan_migration(owner, record)?;
                ledger.record_migration(next, entity, destination, &[]);
            }
            Ok(())
        })
    }

    pub(crate) fn revalidate_migration(
        &self,
        plan: OwnershipTransferPlan,
    ) -> Result<OwnershipTransferPlan, PartitionLedgerError> {
        if plan.stamp == self.stamp() {
            return Ok(plan);
        }
        let p = plan.inbound.placement;
        if matches!(
            self.entity_state(p.home_region, p.entity),
            Some(ChunkEntityState::Despawned)
        ) {
            // A synchronous observer consumed this placement. Do not resurrect it.
            return Err(PartitionLedgerError::InconsistentMigrationState);
        }
        self.plan_migration(plan.destination, plan.inbound)
    }

    pub(crate) fn record_migration(
        &mut self,
        plan: OwnershipTransferPlan,
        live_entity: Entity,
        dest_instance: Option<(SceneInstanceId, u64)>,
        descendants: &[(PersistentPlacementId, Entity)],
    ) {
        let OwnershipTransferPlan {
            usage,
            destination,
            inbound,
            stamp,
        } = plan;
        debug_assert_eq!(stamp, self.stamp());
        let placement = inbound.placement;
        self.usage = usage;
        // Remove any previous inbound record at prior owner.
        let prev_dest = self
            .regions
            .get(&placement.home_region)
            .and_then(|r| r.persisted_entities.get(&placement.entity))
            .and_then(|state| match state {
                ChunkEntityState::Migrated { destination } => Some(*destination),
                _ => None,
            });
        if let Some(prev) = prev_dest {
            self.remove_inbound_from_target(prev, placement);
        }
        if let Some(prev_active) = self.active_placements.remove(&placement)
            && let OwnershipTarget::Region(prev_region) = prev_active.owner
            && let Some(prev_record) = self.regions.get_mut(&prev_region)
            && prev_record.live_entities.get(&placement.entity) == Some(&prev_active.entity)
        {
            prev_record.live_entities.remove(&placement.entity);
        } else if let Some(home_record) = self.regions.get_mut(&placement.home_region)
            && home_record.live_entities.get(&placement.entity) == Some(&live_entity)
        {
            home_record.live_entities.remove(&placement.entity);
        }

        // Home region records outbound migration pointer so authored row is suppressed on reload.
        let home_record = self.regions.entry(placement.home_region).or_default();
        home_record
            .persisted_entities
            .insert(placement.entity, ChunkEntityState::Migrated { destination });

        // Store durable inbound record at destination owner.
        match destination {
            OwnershipTarget::Region(dest_region) => {
                let dest_record = self.regions.entry(dest_region).or_default();
                dest_record.inbound_entities.insert(placement, inbound);
                dest_record
                    .live_entities
                    .insert(placement.entity, live_entity);
            }
            OwnershipTarget::PersistentWorld => {
                self.persistent_world.insert(placement, inbound);
            }
        }
        let (instance, generation) = match dest_instance {
            Some((id, gen_id)) => (Some(id), gen_id),
            None => (None, 0),
        };
        self.active_placements.insert(
            placement,
            ActivePlacement {
                owner: destination,
                instance,
                generation,
                entity: live_entity,
            },
        );

        // Move descendant live bindings so they never linger pointing at the source region.
        for &(desc_placement, desc_entity) in descendants {
            if let Some(prev_active) = self.active_placements.remove(&desc_placement)
                && let OwnershipTarget::Region(prev_region) = prev_active.owner
                && let Some(prev_record) = self.regions.get_mut(&prev_region)
                && prev_record.live_entities.get(&desc_placement.entity)
                    == Some(&prev_active.entity)
            {
                prev_record.live_entities.remove(&desc_placement.entity);
            } else if let Some(home_record) = self.regions.get_mut(&desc_placement.home_region)
                && home_record.live_entities.get(&desc_placement.entity) == Some(&desc_entity)
            {
                home_record.live_entities.remove(&desc_placement.entity);
            }
            if let OwnershipTarget::Region(dest_region) = destination {
                let dest_record = self.regions.entry(dest_region).or_default();
                dest_record
                    .live_entities
                    .insert(desc_placement.entity, desc_entity);
            }
            self.active_placements.insert(
                desc_placement,
                ActivePlacement {
                    owner: destination,
                    instance,
                    generation,
                    entity: desc_entity,
                },
            );
        }

        self.bump_revision();
    }

    /// Updates saved world poses of any live `PersistentWorld` or inbound migrated entities owned by
    /// `region` right before `instance` detaches and begins retiring, guarding against stale
    /// `(instance, generation)` notifications.
    pub(crate) fn on_region_retiring(
        &mut self,
        world: &World,
        region: RegionId,
        instance: SceneInstanceId,
        generation: u64,
    ) {
        let Some(record) = self.regions.get_mut(&region) else {
            return;
        };
        // Stale generation guard: never clear a newer activation at the same RegionId.
        if record.active_instance != Some((instance, generation)) {
            return;
        }
        let origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        for (&placement, inbound) in &mut record.inbound_entities {
            if let Some(active) = self.active_placements.get(&placement)
                && active.belongs_to(region, instance, generation)
            {
                inbound.refresh_pose(world, active.entity, origin);
            }
        }
        self.active_placements
            .retain(|_, active| !active.belongs_to(region, instance, generation));
        record.active_instance = None;
        record.live_entities.clear();
        self.bump_revision();
    }

    /// Refreshes world poses of all currently live migrated/persistent-world entities from `world`
    /// before taking a save snapshot (useful when saving while regions are still loaded!).
    pub fn refresh_live_poses(&mut self, world: &World) {
        let origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        let mut changed = false;
        for (&placement, active) in &self.active_placements {
            let target = match active.owner {
                OwnershipTarget::Region(region) => self
                    .regions
                    .get_mut(&region)
                    .and_then(|r| r.inbound_entities.get_mut(&placement)),
                OwnershipTarget::PersistentWorld => self.persistent_world.get_mut(&placement),
            };
            if let Some(inbound) = target {
                changed |= inbound.refresh_pose(world, active.entity, origin);
            }
        }
        if changed {
            self.bump_revision();
        }
    }
}

impl MigratedInboundRecord {
    fn refresh_pose(&mut self, world: &World, entity: Entity, origin: WorldOriginOffset3d) -> bool {
        let Ok((transform, exempt)) = extract_local_origin_pose(world, entity) else {
            return false;
        };
        let position = if exempt {
            transform.translation.as_dvec3().to_array()
        } else {
            origin.local_to_world_f64(transform.translation)
        };
        let length = transform.rotation.length_squared();
        if !position.into_iter().all(f64::is_finite)
            || !transform.scale.is_finite()
            || !length.is_finite()
            || length <= 0.0
        {
            return false;
        }
        let rotation = transform.rotation.normalize();
        if !rotation.is_normalized() {
            return false;
        }
        let translation = WorldPoint3d::from_array(position);
        if (self.absolute_translation, self.rotation, self.scale)
            == (translation, rotation, transform.scale)
        {
            return false;
        }
        self.absolute_translation = translation;
        self.rotation = rotation;
        self.scale = transform.scale;
        true
    }
}

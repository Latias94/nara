use super::*;

/// Canonical serializable state for one entity inside a partition region.
#[derive(Clone, Debug, PartialEq, Eq, nara_reflect::SchemaValue)]
#[schema(crate = "nara_reflect")]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChunkEntityStateSnapshot {
    pub entity: EntityUuid,
    pub state: ChunkEntityState,
}

/// Canonical serializable state for one visited 3D partition region.
#[derive(Clone, Debug, PartialEq, nara_reflect::SchemaValue)]
#[schema(crate = "nara_reflect")]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChunkStateSnapshot {
    pub region: RegionId,
    pub visit_count: u64,
    pub entities: Vec<ChunkEntityStateSnapshot>,
    pub inbound: Vec<MigratedInboundRecord>,
}

/// Errors returned during partition ledger persistence and reconciliation.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum PartitionLedgerError {
    #[error("chunk does not match the current ready region activation")]
    InvalidActivation,
    #[error("partition ledger payload is missing its header magic")]
    InvalidHeader,
    #[error("unsupported partition ledger snapshot version {0}")]
    UnsupportedVersion(u32),
    #[error("unexpected end of partition ledger payload")]
    UnexpectedEof,
    #[error("partition ledger payload contains a nil or invalid UUID")]
    InvalidUuid,
    #[error("partition ledger payload contains invalid UTF-8")]
    InvalidUtf8,
    #[error("partition ledger payload contains unknown entity state tag {0}")]
    InvalidStateTag(u8),
    #[error("partition ledger payload contains unknown ownership target tag {0}")]
    InvalidOwnershipTag(u8),
    #[error("partition ledger payload contains a non-finite or singular transform pose")]
    InvalidPose,
    #[error("partition ledger payload has {0} trailing byte(s)")]
    TrailingBytes(usize),
    #[error("partition ledger payload exceeds limit for {0}")]
    LimitExceeded(&'static str),
    #[error("partition ledger payload contains duplicate {0}")]
    DuplicateEntry(&'static str),
    #[error("partition ledger migration pointers and inbound records are inconsistent")]
    InconsistentMigrationState,
    #[error("partition ledger allocation failed")]
    AllocationFailed,
}

/// Schema-derivable save/load snapshot of 3D cross-region partition entity states, durable
/// migrations, and `PersistentWorld` records compatible with `NSAV v1`.
#[derive(Clone, Debug, PartialEq, nara_reflect::Schema)]
#[schema(
    crate = "nara_reflect",
    id = "nara.PartitionLedgerSnapshot",
    version = 1,
    validate = Self::validate_schema
)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PartitionLedgerSnapshot {
    pub version: u32,
    pub regions: Vec<ChunkStateSnapshot>,
    pub persistent_world: Vec<MigratedInboundRecord>,
}

impl Default for PartitionLedgerSnapshot {
    fn default() -> Self {
        Self {
            version: Self::CURRENT_VERSION,
            regions: Vec::new(),
            persistent_world: Vec::new(),
        }
    }
}

impl PartitionLedgerSnapshot {
    pub const CURRENT_VERSION: u32 = 1;

    fn validate_schema(&self) -> Result<(), nara_reflect::ComponentCodecError> {
        self.validate_and_measure().map(|_| ()).map_err(|error| {
            nara_reflect::ComponentCodecError::invalid_field("snapshot", error.to_string())
        })
    }

    /// Validates all codec and referential invariants without allocating an output byte buffer.
    pub fn validate(&self) -> Result<(), PartitionLedgerError> {
        self.validate_and_measure().map(|_| ())
    }

    pub(super) fn validate_and_measure(&self) -> Result<usize, PartitionLedgerError> {
        if self.version != Self::CURRENT_VERSION {
            return Err(PartitionLedgerError::UnsupportedVersion(self.version));
        }
        if self.regions.len() > MAX_LEDGER_CHUNKS {
            return Err(PartitionLedgerError::LimitExceeded("chunk count"));
        }
        // Header: magic (4) + version (4) + region_count (4) + persistent_world_count (4) = 16.
        let mut total_bytes = 16usize;
        // Minimum region header: x(4)+y(4)+z(4)+scene(16)+visit_count(8)+entities(4)+inbound(4) = 44.
        let min_region_bytes = self
            .regions
            .len()
            .checked_mul(44)
            .ok_or(PartitionLedgerError::LimitExceeded("payload bytes"))?;
        if total_bytes
            .checked_add(min_region_bytes)
            .is_none_or(|min_total| min_total > MAX_LEDGER_PAYLOAD_BYTES)
        {
            return Err(PartitionLedgerError::LimitExceeded("payload bytes"));
        }

        let mut seen_regions = BTreeSet::new();
        let mut total_entities = 0usize;
        for region in &self.regions {
            if !seen_regions.insert(region.region) {
                return Err(PartitionLedgerError::DuplicateEntry("chunk record"));
            }
            if region.entities.len() > MAX_ENTITIES_PER_CHUNK {
                return Err(PartitionLedgerError::LimitExceeded("entities per chunk"));
            }
            if region.inbound.len() > MAX_ENTITIES_PER_CHUNK {
                return Err(PartitionLedgerError::LimitExceeded(
                    "inbound entities per chunk",
                ));
            }
            total_entities = total_entities
                .checked_add(region.entities.len())
                .and_then(|n| n.checked_add(region.inbound.len()))
                .filter(|&total| total <= MAX_TOTAL_ENTITIES)
                .ok_or(PartitionLedgerError::LimitExceeded("total entities"))?;

            add_payload_bytes(&mut total_bytes, 44)?;
            let min_entity_bytes = region
                .entities
                .len()
                .checked_mul(17)
                .ok_or(PartitionLedgerError::LimitExceeded("payload bytes"))?;
            if total_bytes
                .checked_add(min_entity_bytes)
                .is_none_or(|min_total| min_total > MAX_LEDGER_PAYLOAD_BYTES)
            {
                return Err(PartitionLedgerError::LimitExceeded("payload bytes"));
            }

            let mut seen_entities = BTreeSet::new();
            for entry in &region.entities {
                if !seen_entities.insert(entry.entity) {
                    return Err(PartitionLedgerError::DuplicateEntry("chunk entity"));
                }
                add_payload_bytes(&mut total_bytes, 17)?;
                match &entry.state {
                    ChunkEntityState::Despawned => {}
                    ChunkEntityState::Mutated { state, .. } => {
                        measure_state_map(&mut total_bytes, state)?;
                    }
                    ChunkEntityState::Migrated { destination } => {
                        let dest_bytes = match destination {
                            OwnershipTarget::Region(_) => 1 + 28,
                            OwnershipTarget::PersistentWorld => 1,
                        };
                        add_payload_bytes(&mut total_bytes, dest_bytes)?;
                    }
                }
            }
            for inbound in &region.inbound {
                measure_inbound_record(&mut total_bytes, inbound)?;
            }
        }
        if self.persistent_world.len() > MAX_ENTITIES_PER_CHUNK {
            return Err(PartitionLedgerError::LimitExceeded(
                "persistent world entities",
            ));
        }
        total_entities
            .checked_add(self.persistent_world.len())
            .filter(|&total| total <= MAX_TOTAL_ENTITIES)
            .ok_or(PartitionLedgerError::LimitExceeded("total entities"))?;
        for record in &self.persistent_world {
            measure_inbound_record(&mut total_bytes, record)?;
        }
        validate_migration_bijection(&self.regions, &self.persistent_world)?;
        Ok(total_bytes)
    }
}

pub(super) fn validate_migration_bijection(
    regions: &[ChunkStateSnapshot],
    persistent_world: &[MigratedInboundRecord],
) -> Result<(), PartitionLedgerError> {
    let mut expected = BTreeMap::new();
    let mut actual = BTreeMap::new();
    for region in regions {
        for entry in &region.entities {
            if let ChunkEntityState::Migrated { destination } = entry.state {
                let placement = PersistentPlacementId::new(region.region, entry.entity);
                expected.insert(placement, destination);
            }
        }
        for inbound in &region.inbound {
            if actual
                .insert(inbound.placement, OwnershipTarget::Region(region.region))
                .is_some()
            {
                return Err(PartitionLedgerError::DuplicateEntry("migrated placement"));
            }
        }
    }
    for record in persistent_world {
        if actual
            .insert(record.placement, OwnershipTarget::PersistentWorld)
            .is_some()
        {
            return Err(PartitionLedgerError::DuplicateEntry("migrated placement"));
        }
    }
    if expected != actual {
        return Err(PartitionLedgerError::InconsistentMigrationState);
    }
    Ok(())
}

// Minimum wire size for MigratedInboundRecord:
// placement(28 + 16) + template_scene(16) + template_entity(16) + pos(24) + rot(16) + scale(12) + has_state(1) = 129
pub(super) const MIN_INBOUND_BYTES: usize = 129;

pub(super) fn measure_state_map(
    total_bytes: &mut usize,
    state: &BTreeMap<String, String>,
) -> Result<(), PartitionLedgerError> {
    if state.len() > MAX_STATE_PAIRS_PER_ENTITY {
        return Err(PartitionLedgerError::LimitExceeded(
            "state pairs per entity",
        ));
    }
    add_payload_bytes(total_bytes, 12)?;
    let min_pair_bytes = state
        .len()
        .checked_mul(8)
        .ok_or(PartitionLedgerError::LimitExceeded("payload bytes"))?;
    if total_bytes
        .checked_add(min_pair_bytes)
        .is_none_or(|min_total| min_total > MAX_LEDGER_PAYLOAD_BYTES)
    {
        return Err(PartitionLedgerError::LimitExceeded("payload bytes"));
    }
    for (key, value) in state {
        if key.len() > MAX_STRING_BYTES || value.len() > MAX_STRING_BYTES {
            return Err(PartitionLedgerError::LimitExceeded("string length"));
        }
        add_payload_bytes(total_bytes, 4)?;
        add_payload_bytes(total_bytes, key.len())?;
        add_payload_bytes(total_bytes, 4)?;
        add_payload_bytes(total_bytes, value.len())?;
    }
    Ok(())
}

fn measure_inbound_record(
    total_bytes: &mut usize,
    record: &MigratedInboundRecord,
) -> Result<(), PartitionLedgerError> {
    if !record.has_valid_pose() {
        return Err(PartitionLedgerError::InvalidPose);
    }
    add_payload_bytes(total_bytes, MIN_INBOUND_BYTES)?;
    if let Some(persisted) = &record.persisted_state {
        measure_state_map(total_bytes, &persisted.state)?;
    }
    Ok(())
}

pub(super) fn add_payload_bytes(
    total_bytes: &mut usize,
    additional: usize,
) -> Result<(), PartitionLedgerError> {
    let next = total_bytes
        .checked_add(additional)
        .filter(|&len| len <= MAX_LEDGER_PAYLOAD_BYTES)
        .ok_or(PartitionLedgerError::LimitExceeded("payload bytes"))?;
    *total_bytes = next;
    Ok(())
}

impl PartitionChunkLedger {
    /// Reconstructs a validated ledger from a serialized save/load snapshot.
    pub fn try_from_snapshot(
        snapshot: PartitionLedgerSnapshot,
    ) -> Result<Self, PartitionLedgerError> {
        let bytes = snapshot.validate_and_measure()?;
        let mut ledger = Self::new();
        ledger.usage.bytes = bytes;
        ledger.usage.entities = snapshot.persistent_world.len();
        for chunk in snapshot.regions {
            ledger.usage.entities += chunk.entities.len() + chunk.inbound.len();
            let mut persisted_entities = BTreeMap::new();
            for entry in chunk.entities {
                persisted_entities.insert(entry.entity, entry.state);
            }
            let mut inbound_entities = BTreeMap::new();
            for inbound in chunk.inbound {
                inbound_entities.insert(inbound.placement, inbound);
            }
            ledger.regions.insert(
                chunk.region,
                RegionLedgerRecord {
                    last_generation: 0,
                    visit_count: chunk.visit_count,
                    active_instance: None,
                    live_entities: BTreeMap::new(),
                    persisted_entities,
                    inbound_entities,
                },
            );
        }
        for record in snapshot.persistent_world {
            ledger.persistent_world.insert(record.placement, record);
        }
        Ok(ledger)
    }

    /// Exports all tracked 3D regions, entity states, inbound migration records, and
    /// `PersistentWorld` records in canonical sorted order.
    #[must_use]
    pub fn snapshot(&self) -> PartitionLedgerSnapshot {
        let regions = self
            .regions
            .iter()
            .map(|(&region, record)| ChunkStateSnapshot {
                region,
                visit_count: record.visit_count,
                entities: record
                    .persisted_entities
                    .iter()
                    .map(|(&entity, state)| ChunkEntityStateSnapshot {
                        entity,
                        state: state.clone(),
                    })
                    .collect(),
                inbound: record.inbound_entities.values().cloned().collect(),
            })
            .collect();
        let persistent_world = self.persistent_world.values().cloned().collect();
        PartitionLedgerSnapshot {
            version: PartitionLedgerSnapshot::CURRENT_VERSION,
            regions,
            persistent_world,
        }
    }
}

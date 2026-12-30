use super::*;

use super::snapshot::validate_migration_bijection;
use uuid::Uuid;

impl PartitionLedgerSnapshot {
    /// Encodes this snapshot into a deterministic, self-framing little-endian byte stream.
    pub fn try_encode_bytes(&self) -> Result<Vec<u8>, PartitionLedgerError> {
        let exact_bytes = self.validate_and_measure()?;
        let mut writer = BoundedWriter::with_capacity(exact_bytes)?;
        writer.write_bytes(LEDGER_MAGIC)?;
        writer.write_u32(self.version)?;
        writer.write_len(self.regions.len(), "chunk count")?;
        for region in &self.regions {
            write_region_id(&mut writer, region.region)?;
            writer.write_u64(region.visit_count)?;
            writer.write_len(region.entities.len(), "entity count")?;
            for entry in &region.entities {
                writer.write_bytes(entry.entity.as_uuid().as_bytes())?;
                match &entry.state {
                    ChunkEntityState::Despawned => writer.write_u8(0)?,
                    ChunkEntityState::Mutated { revision, state } => {
                        writer.write_u8(1)?;
                        write_state_map(&mut writer, *revision, state)?;
                    }
                    ChunkEntityState::Migrated { destination } => {
                        writer.write_u8(2)?;
                        match destination {
                            OwnershipTarget::Region(dest) => {
                                writer.write_u8(0)?;
                                write_region_id(&mut writer, *dest)?;
                            }
                            OwnershipTarget::PersistentWorld => writer.write_u8(1)?,
                        }
                    }
                }
            }
            writer.write_len(region.inbound.len(), "inbound count")?;
            for inbound in &region.inbound {
                write_inbound_record(&mut writer, inbound)?;
            }
        }
        writer.write_len(self.persistent_world.len(), "persistent world count")?;
        for record in &self.persistent_world {
            write_inbound_record(&mut writer, record)?;
        }
        let bytes = writer.into_bytes();
        debug_assert_eq!(bytes.len(), exact_bytes);
        Ok(bytes)
    }

    pub fn encode_bytes(&self) -> Result<Vec<u8>, PartitionLedgerError> {
        self.try_encode_bytes()
    }

    /// Decodes a snapshot previously produced by [`Self::encode_bytes`].
    pub fn decode_bytes(bytes: &[u8]) -> Result<Self, PartitionLedgerError> {
        if bytes.len() > MAX_LEDGER_PAYLOAD_BYTES {
            return Err(PartitionLedgerError::LimitExceeded("payload bytes"));
        }
        let mut reader = ByteReader::new(bytes);
        let magic = reader.read_array::<4>()?;
        if &magic != LEDGER_MAGIC {
            return Err(PartitionLedgerError::InvalidHeader);
        }
        let version = reader.read_u32()?;
        if version != Self::CURRENT_VERSION {
            return Err(PartitionLedgerError::UnsupportedVersion(version));
        }
        let region_count = usize::try_from(reader.read_u32()?)
            .map_err(|_| PartitionLedgerError::LimitExceeded("chunk count"))?;
        if region_count > MAX_LEDGER_CHUNKS {
            return Err(PartitionLedgerError::LimitExceeded("chunk count"));
        }
        if region_count
            .checked_mul(44)
            .is_none_or(|min_bytes| min_bytes > reader.remaining())
        {
            return Err(PartitionLedgerError::UnexpectedEof);
        }
        let mut regions = Vec::new();
        regions
            .try_reserve_exact(region_count)
            .map_err(|_| PartitionLedgerError::AllocationFailed)?;
        let mut seen_regions = BTreeSet::new();
        let mut total_entities = 0usize;
        for _ in 0..region_count {
            let region = read_region_id(&mut reader)?;
            if !seen_regions.insert(region) {
                return Err(PartitionLedgerError::DuplicateEntry("chunk record"));
            }
            let visit_count = reader.read_u64()?;
            let entity_count = usize::try_from(reader.read_u32()?)
                .map_err(|_| PartitionLedgerError::LimitExceeded("entity count"))?;
            if entity_count > MAX_ENTITIES_PER_CHUNK {
                return Err(PartitionLedgerError::LimitExceeded("entities per chunk"));
            }
            total_entities = total_entities
                .checked_add(entity_count)
                .filter(|&total| total <= MAX_TOTAL_ENTITIES)
                .ok_or(PartitionLedgerError::LimitExceeded("total entities"))?;
            if entity_count
                .checked_mul(17)
                .is_none_or(|min_bytes| min_bytes > reader.remaining())
            {
                return Err(PartitionLedgerError::UnexpectedEof);
            }
            let mut entities = Vec::new();
            entities
                .try_reserve_exact(entity_count)
                .map_err(|_| PartitionLedgerError::AllocationFailed)?;
            let mut seen_entities = BTreeSet::new();
            for _ in 0..entity_count {
                let entity = read_entity_uuid(&mut reader)?;
                if !seen_entities.insert(entity) {
                    return Err(PartitionLedgerError::DuplicateEntry("chunk entity"));
                }
                let tag = reader.read_u8()?;
                let state = match tag {
                    0 => ChunkEntityState::Despawned,
                    1 => {
                        let persisted = read_state_map(&mut reader)?;
                        ChunkEntityState::Mutated {
                            revision: persisted.revision,
                            state: persisted.state,
                        }
                    }
                    2 => {
                        let dest_tag = reader.read_u8()?;
                        let destination = match dest_tag {
                            0 => OwnershipTarget::Region(read_region_id(&mut reader)?),
                            1 => OwnershipTarget::PersistentWorld,
                            other => return Err(PartitionLedgerError::InvalidOwnershipTag(other)),
                        };
                        ChunkEntityState::Migrated { destination }
                    }
                    other => return Err(PartitionLedgerError::InvalidStateTag(other)),
                };
                entities.push(ChunkEntityStateSnapshot { entity, state });
            }
            let inbound =
                reader.read_inbound_batch(&mut total_entities, "inbound entities per chunk")?;
            regions.push(ChunkStateSnapshot {
                region,
                visit_count,
                entities,
                inbound,
            });
        }
        let persistent_world =
            reader.read_inbound_batch(&mut total_entities, "persistent world entities")?;
        if reader.remaining() != 0 {
            return Err(PartitionLedgerError::TrailingBytes(reader.remaining()));
        }
        validate_migration_bijection(&regions, &persistent_world)?;
        Ok(Self {
            version,
            regions,
            persistent_world,
        })
    }
}

fn write_region_id(
    writer: &mut BoundedWriter,
    region: RegionId,
) -> Result<(), PartitionLedgerError> {
    writer.write_i32(region.x)?;
    writer.write_i32(region.y)?;
    writer.write_i32(region.z)?;
    writer.write_bytes(region.scene.as_uuid().as_bytes())
}

fn read_region_id(reader: &mut ByteReader<'_>) -> Result<RegionId, PartitionLedgerError> {
    let x = reader.read_i32()?;
    let y = reader.read_i32()?;
    let z = reader.read_i32()?;
    let scene = AssetId::try_from_uuid(Uuid::from_bytes(reader.read_array::<16>()?))
        .map_err(|_| PartitionLedgerError::InvalidUuid)?;
    Ok(RegionId::new(scene, [x, y, z]))
}

fn read_entity_uuid(reader: &mut ByteReader<'_>) -> Result<EntityUuid, PartitionLedgerError> {
    EntityUuid::try_from_uuid(Uuid::from_bytes(reader.read_array::<16>()?))
        .map_err(|_| PartitionLedgerError::InvalidUuid)
}

fn write_state_map(
    writer: &mut BoundedWriter,
    revision: u64,
    state: &BTreeMap<String, String>,
) -> Result<(), PartitionLedgerError> {
    writer.write_u64(revision)?;
    writer.write_len(state.len(), "state pair count")?;
    for (key, value) in state {
        writer.write_str(key)?;
        writer.write_str(value)?;
    }
    Ok(())
}

fn read_state_map(
    reader: &mut ByteReader<'_>,
) -> Result<PersistedEntityState, PartitionLedgerError> {
    let revision = reader.read_u64()?;
    let pair_count = usize::try_from(reader.read_u32()?)
        .map_err(|_| PartitionLedgerError::LimitExceeded("state pair count"))?;
    if pair_count > MAX_STATE_PAIRS_PER_ENTITY {
        return Err(PartitionLedgerError::LimitExceeded(
            "state pairs per entity",
        ));
    }
    if pair_count
        .checked_mul(8)
        .is_none_or(|min_bytes| min_bytes > reader.remaining())
    {
        return Err(PartitionLedgerError::UnexpectedEof);
    }
    let mut state = BTreeMap::new();
    for _ in 0..pair_count {
        let key = reader.read_string()?;
        let value = reader.read_string()?;
        if state.insert(key, value).is_some() {
            return Err(PartitionLedgerError::DuplicateEntry("entity state key"));
        }
    }
    Ok(PersistedEntityState { revision, state })
}

fn write_inbound_record(
    writer: &mut BoundedWriter,
    record: &MigratedInboundRecord,
) -> Result<(), PartitionLedgerError> {
    write_region_id(writer, record.placement.home_region)?;
    writer.write_bytes(record.placement.entity.as_uuid().as_bytes())?;
    writer.write_bytes(record.template_scene.as_uuid().as_bytes())?;
    writer.write_bytes(record.template_entity.as_uuid().as_bytes())?;
    writer.write_f64(record.absolute_translation.x)?;
    writer.write_f64(record.absolute_translation.y)?;
    writer.write_f64(record.absolute_translation.z)?;
    writer.write_f32(record.rotation.x)?;
    writer.write_f32(record.rotation.y)?;
    writer.write_f32(record.rotation.z)?;
    writer.write_f32(record.rotation.w)?;
    writer.write_f32(record.scale.x)?;
    writer.write_f32(record.scale.y)?;
    writer.write_f32(record.scale.z)?;
    match &record.persisted_state {
        None => writer.write_u8(0),
        Some(persisted) => {
            writer.write_u8(1)?;
            write_state_map(writer, persisted.revision, &persisted.state)
        }
    }
}

fn read_inbound_record(
    reader: &mut ByteReader<'_>,
) -> Result<MigratedInboundRecord, PartitionLedgerError> {
    let home_region = read_region_id(reader)?;
    let entity = read_entity_uuid(reader)?;
    let template_scene = AssetId::try_from_uuid(Uuid::from_bytes(reader.read_array::<16>()?))
        .map_err(|_| PartitionLedgerError::InvalidUuid)?;
    let template_entity = read_entity_uuid(reader)?;
    let absolute_translation =
        WorldPoint3d::new(reader.read_f64()?, reader.read_f64()?, reader.read_f64()?);
    let rotation = Quat::from_xyzw(
        reader.read_f32()?,
        reader.read_f32()?,
        reader.read_f32()?,
        reader.read_f32()?,
    );
    let scale = Vec3::new(reader.read_f32()?, reader.read_f32()?, reader.read_f32()?);
    let has_state = reader.read_u8()?;
    let persisted_state = match has_state {
        0 => None,
        1 => Some(read_state_map(reader)?),
        other => return Err(PartitionLedgerError::InvalidStateTag(other)),
    };
    let record = MigratedInboundRecord {
        placement: PersistentPlacementId::new(home_region, entity),
        template_scene,
        template_entity,
        absolute_translation,
        rotation,
        scale,
        persisted_state,
    };
    if !record.has_valid_pose() {
        return Err(PartitionLedgerError::InvalidPose);
    }
    Ok(record)
}

struct BoundedWriter {
    out: Vec<u8>,
}

impl BoundedWriter {
    fn with_capacity(exact_bytes: usize) -> Result<Self, PartitionLedgerError> {
        if exact_bytes > MAX_LEDGER_PAYLOAD_BYTES {
            return Err(PartitionLedgerError::LimitExceeded("payload bytes"));
        }
        let mut out = Vec::new();
        out.try_reserve_exact(exact_bytes)
            .map_err(|_| PartitionLedgerError::AllocationFailed)?;
        Ok(Self { out })
    }

    fn reserve_for(&mut self, additional: usize) -> Result<(), PartitionLedgerError> {
        let next_len = self
            .out
            .len()
            .checked_add(additional)
            .filter(|&len| len <= MAX_LEDGER_PAYLOAD_BYTES)
            .ok_or(PartitionLedgerError::LimitExceeded("payload bytes"))?;
        let needed = next_len - self.out.len();
        self.out
            .try_reserve(needed)
            .map_err(|_| PartitionLedgerError::AllocationFailed)
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), PartitionLedgerError> {
        self.reserve_for(bytes.len())?;
        self.out.extend_from_slice(bytes);
        Ok(())
    }

    fn write_u8(&mut self, value: u8) -> Result<(), PartitionLedgerError> {
        self.write_bytes(&[value])
    }

    fn write_u32(&mut self, value: u32) -> Result<(), PartitionLedgerError> {
        self.write_bytes(&value.to_le_bytes())
    }

    fn write_i32(&mut self, value: i32) -> Result<(), PartitionLedgerError> {
        self.write_bytes(&value.to_le_bytes())
    }

    fn write_u64(&mut self, value: u64) -> Result<(), PartitionLedgerError> {
        self.write_bytes(&value.to_le_bytes())
    }

    fn write_f32(&mut self, value: f32) -> Result<(), PartitionLedgerError> {
        self.write_bytes(&value.to_le_bytes())
    }

    fn write_f64(&mut self, value: f64) -> Result<(), PartitionLedgerError> {
        self.write_bytes(&value.to_le_bytes())
    }

    fn write_len(&mut self, len: usize, field: &'static str) -> Result<(), PartitionLedgerError> {
        let count = u32::try_from(len).map_err(|_| PartitionLedgerError::LimitExceeded(field))?;
        self.write_u32(count)
    }

    fn write_str(&mut self, text: &str) -> Result<(), PartitionLedgerError> {
        if text.len() > MAX_STRING_BYTES {
            return Err(PartitionLedgerError::LimitExceeded("string length"));
        }
        let field_bytes = 4usize
            .checked_add(text.len())
            .ok_or(PartitionLedgerError::LimitExceeded("payload bytes"))?;
        self.reserve_for(field_bytes)?;
        self.write_len(text.len(), "string length")?;
        self.out.extend_from_slice(text.as_bytes());
        Ok(())
    }

    fn into_bytes(self) -> Vec<u8> {
        self.out
    }
}

struct ByteReader<'a> {
    bytes: &'a [u8],
    cursor: usize,
}

impl<'a> ByteReader<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, cursor: 0 }
    }

    const fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.cursor)
    }

    fn read_slice(&mut self, len: usize) -> Result<&'a [u8], PartitionLedgerError> {
        let end = self
            .cursor
            .checked_add(len)
            .ok_or(PartitionLedgerError::UnexpectedEof)?;
        let slice = self
            .bytes
            .get(self.cursor..end)
            .ok_or(PartitionLedgerError::UnexpectedEof)?;
        self.cursor = end;
        Ok(slice)
    }

    fn read_array<const N: usize>(&mut self) -> Result<[u8; N], PartitionLedgerError> {
        let slice = self.read_slice(N)?;
        let mut out = [0; N];
        out.copy_from_slice(slice);
        Ok(out)
    }

    fn read_u8(&mut self) -> Result<u8, PartitionLedgerError> {
        Ok(self.read_array::<1>()?[0])
    }

    fn read_u32(&mut self) -> Result<u32, PartitionLedgerError> {
        Ok(u32::from_le_bytes(self.read_array::<4>()?))
    }

    fn read_i32(&mut self) -> Result<i32, PartitionLedgerError> {
        Ok(i32::from_le_bytes(self.read_array::<4>()?))
    }

    fn read_u64(&mut self) -> Result<u64, PartitionLedgerError> {
        Ok(u64::from_le_bytes(self.read_array::<8>()?))
    }

    fn read_f32(&mut self) -> Result<f32, PartitionLedgerError> {
        Ok(f32::from_le_bytes(self.read_array::<4>()?))
    }

    fn read_f64(&mut self) -> Result<f64, PartitionLedgerError> {
        Ok(f64::from_le_bytes(self.read_array::<8>()?))
    }

    fn read_inbound_batch(
        &mut self,
        total: &mut usize,
        field: &'static str,
    ) -> Result<Vec<MigratedInboundRecord>, PartitionLedgerError> {
        let count = usize::try_from(self.read_u32()?)
            .map_err(|_| PartitionLedgerError::LimitExceeded(field))?;
        if count > MAX_ENTITIES_PER_CHUNK {
            return Err(PartitionLedgerError::LimitExceeded(field));
        }
        *total = total
            .checked_add(count)
            .filter(|&n| n <= MAX_TOTAL_ENTITIES)
            .ok_or(PartitionLedgerError::LimitExceeded("total entities"))?;
        if count > self.remaining() / MIN_INBOUND_BYTES {
            return Err(PartitionLedgerError::UnexpectedEof);
        }
        let mut rows = Vec::new();
        rows.try_reserve_exact(count)
            .map_err(|_| PartitionLedgerError::AllocationFailed)?;
        for _ in 0..count {
            rows.push(read_inbound_record(self)?);
        }
        Ok(rows)
    }

    fn read_string(&mut self) -> Result<String, PartitionLedgerError> {
        let len = usize::try_from(self.read_u32()?)
            .map_err(|_| PartitionLedgerError::LimitExceeded("string length"))?;
        if len > MAX_STRING_BYTES {
            return Err(PartitionLedgerError::LimitExceeded("string length"));
        }
        let slice = self.read_slice(len)?;
        std::str::from_utf8(slice)
            .map(str::to_owned)
            .map_err(|_| PartitionLedgerError::InvalidUtf8)
    }
}

#[test]
fn writer_rejects_oversized_reservation_before_allocation() {
    let mut writer = BoundedWriter::with_capacity(0).unwrap();
    assert_eq!(
        writer.reserve_for(MAX_LEDGER_PAYLOAD_BYTES + 1),
        Err(PartitionLedgerError::LimitExceeded("payload bytes"))
    );
    assert_eq!(writer.out.capacity(), 0);
}

use std::collections::{BTreeMap, BTreeSet};

use nara_core::{AssetId, EntityUuid};
use nara_ecs::{Component, Entity, Mut, Resource, World};
use thiserror::Error;
use uuid::Uuid;

use crate::{SceneInstanceId, SceneLoadState, SceneManager, WorldPartitionState};

const LEDGER_MAGIC: &[u8; 4] = b"NPL1";
const MAX_CROSSED_CHUNKS: i64 = 65_536;
const MAX_LEDGER_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
const MAX_LEDGER_CHUNKS: usize = 1_048_576;
const MAX_ENTITIES_PER_CHUNK: usize = 262_144;
const MAX_TOTAL_ENTITIES: usize = 4_194_304;
const MAX_STATE_PAIRS_PER_ENTITY: usize = 4_096;
const MAX_STRING_BYTES: usize = 65_536;

/// Signed 2D chunk coordinate on the XY plane, using Euclidean division for negative coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChunkCoord2d {
    pub x: i32,
    pub y: i32,
}

impl ChunkCoord2d {
    #[must_use]
    pub const fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }

    #[must_use]
    pub const fn to_grid_coord(self) -> [i32; 3] {
        [self.x, self.y, 0]
    }

    #[must_use]
    pub const fn from_grid_coord(coord: [i32; 3]) -> Self {
        Self {
            x: coord[0],
            y: coord[1],
        }
    }

    /// Maps a signed global cell to `(chunk, [local_x, local_y])` via Euclidean division.
    ///
    /// Negative cells map to negative chunks with non-negative local indices in `0..chunk_size`
    /// (for example, cell `-1` with width `16` maps to chunk `-1`, local `15`).
    #[must_use]
    pub fn from_cell(
        cell_x: i32,
        cell_y: i32,
        chunk_width: u32,
        chunk_height: u32,
    ) -> Option<(Self, [u32; 2])> {
        if chunk_width == 0 || chunk_height == 0 {
            return None;
        }
        let width = i64::from(chunk_width);
        let height = i64::from(chunk_height);
        let cx = i32::try_from(i64::from(cell_x).div_euclid(width)).ok()?;
        let cy = i32::try_from(i64::from(cell_y).div_euclid(height)).ok()?;
        let lx = i64::from(cell_x).rem_euclid(width) as u32;
        let ly = i64::from(cell_y).rem_euclid(height) as u32;
        Some((Self { x: cx, y: cy }, [lx, ly]))
    }

    /// Maps an absolute 2D world coordinate to its owning chunk using floored Euclidean division.
    #[must_use]
    pub fn from_world_pos(world_x: f64, world_y: f64, chunk_world_size: f64) -> Option<Self> {
        if !world_x.is_finite()
            || !world_y.is_finite()
            || !chunk_world_size.is_finite()
            || chunk_world_size <= 0.0
        {
            return None;
        }
        let fx = (world_x / chunk_world_size).floor();
        let fy = (world_y / chunk_world_size).floor();
        let bounds = f64::from(i32::MIN)..=f64::from(i32::MAX);
        if !bounds.contains(&fx) || !bounds.contains(&fy) {
            return None;
        }
        Some(Self {
            x: fx as i32,
            y: fy as i32,
        })
    }

    /// Returns the signed global cell origin `(min_cell_x, min_cell_y)` for this chunk.
    #[must_use]
    pub fn cell_origin(self, chunk_width: u32, chunk_height: u32) -> Option<[i32; 2]> {
        if chunk_width == 0 || chunk_height == 0 {
            return None;
        }
        let origin_x = i32::try_from(i64::from(self.x) * i64::from(chunk_width)).ok()?;
        let origin_y = i32::try_from(i64::from(self.y) * i64::from(chunk_height)).ok()?;
        Some([origin_x, origin_y])
    }

    /// Returns absolute `(min, max)` world bounds for this chunk.
    #[must_use]
    pub fn world_bounds(self, chunk_world_size: f64) -> Option<([f64; 2], [f64; 2])> {
        if !chunk_world_size.is_finite() || chunk_world_size <= 0.0 {
            return None;
        }
        let min_x = f64::from(self.x) * chunk_world_size;
        let min_y = f64::from(self.y) * chunk_world_size;
        let max_x = min_x + chunk_world_size;
        let max_y = min_y + chunk_world_size;
        if ![min_x, min_y, max_x, max_y].into_iter().all(f64::is_finite) {
            return None;
        }
        Some(([min_x, min_y], [max_x, max_y]))
    }

    /// Returns the ordered sequence of distinct chunks intersected by the 2D segment `start..=end`.
    #[must_use]
    pub fn crossed_chunks_along(
        start: [f64; 2],
        end: [f64; 2],
        chunk_world_size: f64,
    ) -> Option<Vec<Self>> {
        let first = Self::from_world_pos(start[0], start[1], chunk_world_size)?;
        let last = Self::from_world_pos(end[0], end[1], chunk_world_size)?;
        if first == last {
            return Some(vec![first]);
        }
        let span_x = (i64::from(last.x) - i64::from(first.x)).abs();
        let span_y = (i64::from(last.y) - i64::from(first.y)).abs();
        if span_x + span_y > MAX_CROSSED_CHUNKS {
            return None;
        }
        let mut breaks = vec![0.0_f64, 1.0_f64];
        let dx = end[0] - start[0];
        if dx != 0.0 {
            let (lo, hi) = if first.x < last.x {
                (first.x + 1, last.x)
            } else {
                (last.x + 1, first.x)
            };
            for line in lo..=hi {
                let t = (f64::from(line) * chunk_world_size - start[0]) / dx;
                if t > 0.0 && t < 1.0 {
                    breaks.push(t);
                }
            }
        }
        let dy = end[1] - start[1];
        if dy != 0.0 {
            let (lo, hi) = if first.y < last.y {
                (first.y + 1, last.y)
            } else {
                (last.y + 1, first.y)
            };
            for line in lo..=hi {
                let t = (f64::from(line) * chunk_world_size - start[1]) / dy;
                if t > 0.0 && t < 1.0 {
                    breaks.push(t);
                }
            }
        }
        breaks.sort_by(f64::total_cmp);
        let mut visited = vec![first];
        for pair in breaks.windows(2) {
            let mid = pair[0].midpoint(pair[1]);
            let x = start[0] + dx * mid;
            let y = start[1] + dy * mid;
            let chunk = Self::from_world_pos(x, y, chunk_world_size)?;
            if visited.last() != Some(&chunk) {
                visited.push(chunk);
            }
        }
        if visited.last() != Some(&last) {
            visited.push(last);
        }
        Some(visited)
    }
}

/// Persisted cross-chunk entity state retained across unload/reload and save/load cycles.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ChunkEntityState {
    /// Entity was permanently consumed or despawned and must be suppressed when the chunk reloads.
    Despawned,
    /// Entity remains live on reload with persisted key-value state and monotonic revision.
    Mutated {
        revision: u64,
        state: BTreeMap<String, String>,
    },
}

/// Component attached to live partition entities whose mutated state was recorded or restored.
#[derive(Component, Clone, Debug, PartialEq, Eq)]
pub struct ChunkEntityPersistedState {
    pub chunk: ChunkCoord2d,
    pub entity: EntityUuid,
    pub revision: u64,
    pub state: BTreeMap<String, String>,
}

/// Canonical serializable state for one entity inside a partition chunk.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChunkEntityStateSnapshot {
    pub entity: EntityUuid,
    pub state: ChunkEntityState,
}

/// Canonical serializable state for one visited partition chunk.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ChunkStateSnapshot {
    pub chunk: ChunkCoord2d,
    pub scene: AssetId,
    pub visit_count: u64,
    pub entities: Vec<ChunkEntityStateSnapshot>,
}

/// Errors returned while encoding or decoding a binary [`PartitionLedgerSnapshot`].
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum PartitionLedgerError {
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
    #[error("partition ledger payload has {0} trailing byte(s)")]
    TrailingBytes(usize),
    #[error("partition ledger payload exceeds limit for {0}")]
    LimitExceeded(&'static str),
    #[error("partition ledger payload contains duplicate {0}")]
    DuplicateEntry(&'static str),
    #[error("partition ledger allocation failed")]
    AllocationFailed,
}

/// Serializable save/load snapshot of cross-chunk partition entity states.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PartitionLedgerSnapshot {
    pub version: u32,
    pub chunks: Vec<ChunkStateSnapshot>,
}

impl Default for PartitionLedgerSnapshot {
    fn default() -> Self {
        Self {
            version: Self::CURRENT_VERSION,
            chunks: Vec::new(),
        }
    }
}

impl PartitionLedgerSnapshot {
    pub const CURRENT_VERSION: u32 = 1;

    /// Validates all codec invariants and returns the exact encoded byte length without
    /// allocating the output byte buffer.
    fn validate_and_measure(&self) -> Result<usize, PartitionLedgerError> {
        if self.version != Self::CURRENT_VERSION {
            return Err(PartitionLedgerError::UnsupportedVersion(self.version));
        }
        if self.chunks.len() > MAX_LEDGER_CHUNKS {
            return Err(PartitionLedgerError::LimitExceeded("chunk count"));
        }
        // Header: 4-byte magic + 4-byte version + 4-byte chunk_count.
        let mut total_bytes = 12usize;
        // Reject impossible chunk counts upfront before iterating or allocating dedup sets.
        let min_chunk_bytes = self
            .chunks
            .len()
            .checked_mul(36)
            .ok_or(PartitionLedgerError::LimitExceeded("payload bytes"))?;
        if total_bytes
            .checked_add(min_chunk_bytes)
            .is_none_or(|min_total| min_total > MAX_LEDGER_PAYLOAD_BYTES)
        {
            return Err(PartitionLedgerError::LimitExceeded("payload bytes"));
        }

        let mut seen_chunks = BTreeSet::new();
        let mut total_entities = 0usize;
        for chunk in &self.chunks {
            if !seen_chunks.insert((chunk.chunk, chunk.scene)) {
                return Err(PartitionLedgerError::DuplicateEntry("chunk record"));
            }
            if chunk.entities.len() > MAX_ENTITIES_PER_CHUNK {
                return Err(PartitionLedgerError::LimitExceeded("entities per chunk"));
            }
            total_entities = total_entities
                .checked_add(chunk.entities.len())
                .filter(|&total| total <= MAX_TOTAL_ENTITIES)
                .ok_or(PartitionLedgerError::LimitExceeded("total entities"))?;

            // Chunk header: x (4) + y (4) + scene UUID (16) + visit_count (8) + entity_count (4) = 36 bytes.
            add_payload_bytes(&mut total_bytes, 36)?;
            let min_entity_bytes = chunk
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
            for entry in &chunk.entities {
                if !seen_entities.insert(entry.entity) {
                    return Err(PartitionLedgerError::DuplicateEntry("chunk entity"));
                }
                // Entity prefix: entity UUID (16) + state tag (1) = 17 bytes.
                add_payload_bytes(&mut total_bytes, 17)?;
                if let ChunkEntityState::Mutated { state, .. } = &entry.state {
                    if state.len() > MAX_STATE_PAIRS_PER_ENTITY {
                        return Err(PartitionLedgerError::LimitExceeded(
                            "state pairs per entity",
                        ));
                    }
                    // Mutated header: revision (8) + pair_count (4) = 12 bytes.
                    add_payload_bytes(&mut total_bytes, 12)?;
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
                        add_payload_bytes(&mut total_bytes, 4)?;
                        add_payload_bytes(&mut total_bytes, key.len())?;
                        add_payload_bytes(&mut total_bytes, 4)?;
                        add_payload_bytes(&mut total_bytes, value.len())?;
                    }
                }
            }
        }
        Ok(total_bytes)
    }

    /// Encodes this snapshot into a deterministic, self-framing little-endian byte stream,
    /// returning a typed error if the version is unsupported, counts/strings/payload size exceed
    /// codec bounds, duplicate chunk/entity entries are present, or allocation fails.
    pub fn try_encode_bytes(&self) -> Result<Vec<u8>, PartitionLedgerError> {
        let exact_bytes = self.validate_and_measure()?;
        let mut writer = BoundedWriter::with_capacity(exact_bytes)?;
        writer.write_bytes(LEDGER_MAGIC)?;
        writer.write_u32(self.version)?;
        writer.write_len(self.chunks.len(), "chunk count")?;
        for chunk in &self.chunks {
            writer.write_i32(chunk.chunk.x)?;
            writer.write_i32(chunk.chunk.y)?;
            writer.write_bytes(chunk.scene.as_uuid().as_bytes())?;
            writer.write_u64(chunk.visit_count)?;
            writer.write_len(chunk.entities.len(), "entity count")?;
            for entry in &chunk.entities {
                writer.write_bytes(entry.entity.as_uuid().as_bytes())?;
                match &entry.state {
                    ChunkEntityState::Despawned => writer.write_u8(0)?,
                    ChunkEntityState::Mutated { revision, state } => {
                        writer.write_u8(1)?;
                        writer.write_u64(*revision)?;
                        writer.write_len(state.len(), "state pair count")?;
                        for (key, value) in state {
                            writer.write_str(key)?;
                            writer.write_str(value)?;
                        }
                    }
                }
            }
        }
        let bytes = writer.into_bytes();
        debug_assert_eq!(bytes.len(), exact_bytes);
        Ok(bytes)
    }

    /// Encodes this snapshot into a deterministic, self-framing little-endian byte stream.
    ///
    /// Returns a typed [`PartitionLedgerError`] instead of panicking if the snapshot exceeds
    /// binary codec limits, carries an unsupported version, or contains duplicate records.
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
        let chunk_count = usize::try_from(reader.read_u32()?)
            .map_err(|_| PartitionLedgerError::LimitExceeded("chunk count"))?;
        if chunk_count > MAX_LEDGER_CHUNKS {
            return Err(PartitionLedgerError::LimitExceeded("chunk count"));
        }
        // Each chunk record is at least 36 bytes on wire; reject impossible counts upfront.
        if chunk_count
            .checked_mul(36)
            .is_none_or(|min_bytes| min_bytes > reader.remaining())
        {
            return Err(PartitionLedgerError::UnexpectedEof);
        }
        let mut chunks = Vec::new();
        chunks
            .try_reserve_exact(chunk_count)
            .map_err(|_| PartitionLedgerError::AllocationFailed)?;
        let mut seen_chunks = BTreeSet::new();
        let mut total_entities = 0usize;
        for _ in 0..chunk_count {
            let x = reader.read_i32()?;
            let y = reader.read_i32()?;
            let scene = AssetId::try_from_uuid(Uuid::from_bytes(reader.read_array::<16>()?))
                .map_err(|_| PartitionLedgerError::InvalidUuid)?;
            let coord = ChunkCoord2d::new(x, y);
            if !seen_chunks.insert((coord, scene)) {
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
                let entity =
                    EntityUuid::try_from_uuid(Uuid::from_bytes(reader.read_array::<16>()?))
                        .map_err(|_| PartitionLedgerError::InvalidUuid)?;
                if !seen_entities.insert(entity) {
                    return Err(PartitionLedgerError::DuplicateEntry("chunk entity"));
                }
                let tag = reader.read_u8()?;
                let state = match tag {
                    0 => ChunkEntityState::Despawned,
                    1 => {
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
                        let mut map = BTreeMap::new();
                        for _ in 0..pair_count {
                            let key = reader.read_string()?;
                            let value = reader.read_string()?;
                            if map.insert(key, value).is_some() {
                                return Err(PartitionLedgerError::DuplicateEntry(
                                    "entity state key",
                                ));
                            }
                        }
                        ChunkEntityState::Mutated {
                            revision,
                            state: map,
                        }
                    }
                    other => return Err(PartitionLedgerError::InvalidStateTag(other)),
                };
                entities.push(ChunkEntityStateSnapshot { entity, state });
            }
            chunks.push(ChunkStateSnapshot {
                chunk: coord,
                scene,
                visit_count,
                entities,
            });
        }
        if reader.remaining() != 0 {
            return Err(PartitionLedgerError::TrailingBytes(reader.remaining()));
        }
        Ok(Self { version, chunks })
    }
}

fn add_payload_bytes(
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

/// Summary produced when reconciling a resident partition chunk against the ledger.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReconcileChunkReport {
    pub chunk: ChunkCoord2d,
    pub already_reconciled: bool,
    pub spawned_fresh: usize,
    pub restored_mutated: usize,
    pub suppressed_despawned: usize,
    pub duplicates_prevented: usize,
}

#[derive(Default)]
struct ChunkLedgerRecord {
    visit_count: u64,
    active_instance: Option<SceneInstanceId>,
    live_entities: BTreeMap<EntityUuid, Entity>,
    persisted_entities: BTreeMap<EntityUuid, ChunkEntityState>,
}

/// Look up a partition by (coordinate, scene). A coordinate alone matches only
/// when exactly one scene has been tracked there, including saved records.
pub struct ChunkLookup(ChunkCoord2d, Option<AssetId>);

impl From<ChunkCoord2d> for ChunkLookup {
    fn from(chunk: ChunkCoord2d) -> Self {
        Self(chunk, None)
    }
}

impl From<(ChunkCoord2d, AssetId)> for ChunkLookup {
    fn from((chunk, scene): (ChunkCoord2d, AssetId)) -> Self {
        Self(chunk, Some(scene))
    }
}

/// Opt-in per-chunk entity identity tracker and cross-chunk state ledger.
///
/// When inserted as a resource alongside [`crate::WorldPartitionPlugin`], partition residency
/// updates automatically reconcile newly loaded chunks against recorded despawn/mutation state
/// and guard against duplicate live spawns during boundary crossings and backtracking.
#[derive(Default, Resource)]
pub struct PartitionChunkLedger {
    chunks: BTreeMap<ChunkCoord2d, BTreeMap<AssetId, ChunkLedgerRecord>>,
    duplicate_spawns_prevented: u64,
    despawned_entities_suppressed: u64,
    mutated_entities_restored: u64,
}

impl PartitionChunkLedger {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Reconstructs a fresh ledger from a serialized save/load snapshot.
    #[must_use]
    pub fn from_snapshot(snapshot: PartitionLedgerSnapshot) -> Self {
        let mut ledger = Self::new();
        for chunk in snapshot.chunks {
            let mut persisted_entities = BTreeMap::new();
            for entry in chunk.entities {
                persisted_entities.insert(entry.entity, entry.state);
            }
            ledger.chunks.entry(chunk.chunk).or_default().insert(
                chunk.scene,
                ChunkLedgerRecord {
                    visit_count: chunk.visit_count,
                    active_instance: None,
                    live_entities: BTreeMap::new(),
                    persisted_entities,
                },
            );
        }
        ledger
    }

    /// Exports all tracked chunks and entity state in canonical coordinate and UUID order.
    #[must_use]
    pub fn snapshot(&self) -> PartitionLedgerSnapshot {
        let chunks = self
            .chunks
            .iter()
            .flat_map(|(&chunk, scenes)| {
                scenes
                    .iter()
                    .map(move |(&scene, record)| ChunkStateSnapshot {
                        chunk,
                        scene,
                        visit_count: record.visit_count,
                        entities: record
                            .persisted_entities
                            .iter()
                            .map(|(&entity, state)| ChunkEntityStateSnapshot {
                                entity,
                                state: state.clone(),
                            })
                            .collect(),
                    })
            })
            .collect();
        PartitionLedgerSnapshot {
            version: PartitionLedgerSnapshot::CURRENT_VERSION,
            chunks,
        }
    }

    fn key(&self, lookup: ChunkLookup) -> Option<(ChunkCoord2d, AssetId)> {
        let ChunkLookup(chunk, scene) = lookup;
        let scene = match scene {
            Some(scene) => scene,
            None => {
                let records = self.chunks.get(&chunk)?;
                if records.len() != 1 {
                    return None;
                }
                *records.first_key_value()?.0
            }
        };
        Some((chunk, scene))
    }

    fn record(&self, lookup: impl Into<ChunkLookup>) -> Option<&ChunkLedgerRecord> {
        let (chunk, scene) = self.key(lookup.into())?;
        self.chunks.get(&chunk)?.get(&scene)
    }

    #[must_use]
    pub fn chunk_visit_count(&self, chunk: impl Into<ChunkLookup>) -> u64 {
        self.record(chunk).map_or(0, |record| record.visit_count)
    }

    #[must_use]
    pub fn active_instance(&self, chunk: impl Into<ChunkLookup>) -> Option<SceneInstanceId> {
        self.record(chunk)?.active_instance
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
    pub const fn duplicate_spawns_prevented(&self) -> u64 {
        self.duplicate_spawns_prevented
    }

    #[must_use]
    pub const fn despawned_entities_suppressed(&self) -> u64 {
        self.despawned_entities_suppressed
    }

    #[must_use]
    pub const fn mutated_entities_restored(&self) -> u64 {
        self.mutated_entities_restored
    }

    /// Marks an entity as permanently consumed/despawned in this chunk.
    pub fn record_despawned(&mut self, chunk: ChunkCoord2d, scene: AssetId, entity: EntityUuid) {
        let record = self.entry_mut(chunk, scene);
        record.live_entities.remove(&entity);
        record
            .persisted_entities
            .insert(entity, ChunkEntityState::Despawned);
    }

    /// Despawns the entity from `world` if currently resident and persists its despawned state.
    pub fn despawn_and_record(
        &mut self,
        world: &mut World,
        chunk: ChunkCoord2d,
        scene: AssetId,
        entity: EntityUuid,
    ) -> bool {
        let live = self
            .chunks
            .get_mut(&chunk)
            .and_then(|scenes| scenes.get_mut(&scene))
            .and_then(|record| record.live_entities.remove(&entity));
        self.record_despawned(chunk, scene, entity);
        live.is_some_and(|live_entity| world.despawn(live_entity))
    }

    /// Records a key-value mutation for an entity and returns its updated monotonic revision.
    ///
    /// Note that values exceeding [`PartitionLedgerSnapshot`]'s binary codec bounds (for example,
    /// strings over 64 KiB or more than 4,096 distinct keys on one entity) are surfaced as a typed
    /// [`PartitionLedgerError`] when encoding the snapshot via
    /// [`PartitionLedgerSnapshot::encode_bytes`] / [`PartitionLedgerSnapshot::try_encode_bytes`].
    /// Use [`Self::try_record_mutated`] to reject out-of-bound writes immediately before mutating
    /// the ledger.
    pub fn record_mutated(
        &mut self,
        chunk: ChunkCoord2d,
        scene: AssetId,
        entity: EntityUuid,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> u64 {
        let record = self.entry_mut(chunk, scene);
        let entry =
            record
                .persisted_entities
                .entry(entity)
                .or_insert_with(|| ChunkEntityState::Mutated {
                    revision: 0,
                    state: BTreeMap::new(),
                });
        match entry {
            ChunkEntityState::Mutated { revision, state } => {
                *revision = revision.saturating_add(1);
                state.insert(key.into(), value.into());
                *revision
            }
            ChunkEntityState::Despawned => {
                let mut state = BTreeMap::new();
                state.insert(key.into(), value.into());
                *entry = ChunkEntityState::Mutated { revision: 1, state };
                1
            }
        }
    }

    /// Validates codec bounds (`<= 64 KiB` per string, `<= 4,096` state pairs per entity, and
    /// chunk/entity counts) before recording a key-value mutation. On error, the ledger is left
    /// completely unchanged.
    pub fn try_record_mutated(
        &mut self,
        chunk: ChunkCoord2d,
        scene: AssetId,
        entity: EntityUuid,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<u64, PartitionLedgerError> {
        let key = key.into();
        let value = value.into();
        if key.len() > MAX_STRING_BYTES || value.len() > MAX_STRING_BYTES {
            return Err(PartitionLedgerError::LimitExceeded("string length"));
        }
        let existing_record = self
            .chunks
            .get(&chunk)
            .and_then(|scenes| scenes.get(&scene));
        if existing_record.is_none() {
            let chunk_count: usize = self.chunks.values().map(BTreeMap::len).sum();
            if chunk_count >= MAX_LEDGER_CHUNKS {
                return Err(PartitionLedgerError::LimitExceeded("chunk count"));
            }
        }
        let existing_entity = existing_record.and_then(|rec| rec.persisted_entities.get(&entity));
        if existing_entity.is_none() {
            if let Some(rec) = existing_record
                && rec.persisted_entities.len() >= MAX_ENTITIES_PER_CHUNK
            {
                return Err(PartitionLedgerError::LimitExceeded("entities per chunk"));
            }
            let total_entities: usize = self
                .chunks
                .values()
                .flat_map(BTreeMap::values)
                .map(|rec| rec.persisted_entities.len())
                .sum();
            if total_entities >= MAX_TOTAL_ENTITIES {
                return Err(PartitionLedgerError::LimitExceeded("total entities"));
            }
        } else if let Some(ChunkEntityState::Mutated { state, .. }) = existing_entity
            && !state.contains_key(&key)
            && state.len() >= MAX_STATE_PAIRS_PER_ENTITY
        {
            return Err(PartitionLedgerError::LimitExceeded(
                "state pairs per entity",
            ));
        }
        Ok(self.record_mutated(chunk, scene, entity, key, value))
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
        let revision = self.record_mutated(chunk, scene, entity, key, value);
        self.sync_live_entity_component(world, chunk, scene, entity, revision);
        revision
    }

    /// Validated counterpart to [`Self::record_mutated_in_world`] that rejects writes exceeding
    /// codec bounds without mutating either the ledger or the live ECS entity.
    pub fn try_record_mutated_in_world(
        &mut self,
        world: &mut World,
        chunk: ChunkCoord2d,
        scene: AssetId,
        entity: EntityUuid,
        key: impl Into<String>,
        value: impl Into<String>,
    ) -> Result<u64, PartitionLedgerError> {
        let revision = self.try_record_mutated(chunk, scene, entity, key, value)?;
        self.sync_live_entity_component(world, chunk, scene, entity, revision);
        Ok(revision)
    }

    fn sync_live_entity_component(
        &self,
        world: &mut World,
        chunk: ChunkCoord2d,
        scene: AssetId,
        entity: EntityUuid,
        revision: u64,
    ) {
        if let Some(live) = self.live_entity((chunk, scene), entity)
            && let Some(ChunkEntityState::Mutated { state, .. }) =
                self.entity_state((chunk, scene), entity)
        {
            let component = ChunkEntityPersistedState {
                chunk,
                entity,
                revision,
                state: state.clone(),
            };
            if let Ok(mut target) = world.get_entity_mut(live) {
                target.insert(component);
            }
        }
    }

    /// Clears live handles on chunk unload while retaining persisted entity states and visit count.
    pub fn on_chunk_unloaded(&mut self, chunk: impl Into<ChunkLookup>) {
        if let Some((coord, scene)) = self.key(chunk.into())
            && let Some(record) = self.chunks.get_mut(&coord).and_then(|r| r.get_mut(&scene))
        {
            record.active_instance = None;
            record.live_entities.clear();
        }
    }

    /// Reconciles one newly ready chunk instance against live entities and persisted state.
    pub fn reconcile_chunk(
        &mut self,
        world: &mut World,
        chunk: ChunkCoord2d,
        scene: AssetId,
        instance: SceneInstanceId,
        spawned: &[(EntityUuid, Entity)],
    ) -> ReconcileChunkReport {
        if self.active_instance((chunk, scene)) == Some(instance) {
            return ReconcileChunkReport {
                chunk,
                already_reconciled: true,
                ..Default::default()
            };
        }

        let mut report = ReconcileChunkReport {
            chunk,
            ..Default::default()
        };

        // If a previous instance of the same chunk is still present, retire its live entities
        // before admitting the replacement so backtracking can never leave duplicate entities.
        let stale_entities: Vec<Entity> = self
            .chunks
            .get_mut(&chunk)
            .and_then(|scenes| scenes.get_mut(&scene))
            .map(|record| {
                if let Some(old_instance) = record.active_instance.take()
                    && old_instance != instance
                    && let Some(mut manager) = world.get_resource_mut::<SceneManager>()
                {
                    manager.despawn_scene(old_instance);
                }
                std::mem::take(&mut record.live_entities)
                    .into_values()
                    .collect()
            })
            .unwrap_or_default();
        for stale in stale_entities {
            if world.despawn(stale) {
                report.duplicates_prevented += 1;
                self.duplicate_spawns_prevented = self.duplicate_spawns_prevented.saturating_add(1);
            }
        }

        let mut actions = Vec::with_capacity(spawned.len());
        let mut seen_in_batch = BTreeSet::new();
        {
            let record = self.entry_mut(chunk, scene);
            record.active_instance = Some(instance);
            record.visit_count = record.visit_count.saturating_add(1);
            for &(entity_uuid, entity) in spawned {
                if !seen_in_batch.insert(entity_uuid) {
                    actions.push(ReconcileAction::DespawnDuplicate(entity));
                    continue;
                }
                match record.persisted_entities.get(&entity_uuid) {
                    Some(ChunkEntityState::Despawned) => {
                        actions.push(ReconcileAction::SuppressDespawned(entity));
                    }
                    Some(ChunkEntityState::Mutated { revision, state }) => {
                        record.live_entities.insert(entity_uuid, entity);
                        actions.push(ReconcileAction::RestoreMutated(
                            entity,
                            ChunkEntityPersistedState {
                                chunk,
                                entity: entity_uuid,
                                revision: *revision,
                                state: state.clone(),
                            },
                        ));
                    }
                    None => {
                        record.live_entities.insert(entity_uuid, entity);
                        report.spawned_fresh += 1;
                    }
                }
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

    /// Reconciles all ready partition chunks currently tracked by [`WorldPartitionState`].
    pub fn reconcile_world(world: &mut World) -> Vec<ReconcileChunkReport> {
        reconcile_world_partition_ledger(world)
    }

    fn entry_mut(&mut self, chunk: ChunkCoord2d, scene: AssetId) -> &mut ChunkLedgerRecord {
        self.chunks
            .entry(chunk)
            .or_default()
            .entry(scene)
            .or_default()
    }
}

enum ReconcileAction {
    DespawnDuplicate(Entity),
    SuppressDespawned(Entity),
    RestoreMutated(Entity, ChunkEntityPersistedState),
}

pub(super) fn reconcile_world_partition_ledger(world: &mut World) -> Vec<ReconcileChunkReport> {
    if !world.contains_resource::<PartitionChunkLedger>()
        || !world.contains_resource::<WorldPartitionState>()
        || !world.contains_resource::<SceneManager>()
    {
        return Vec::new();
    }

    let mut reports = Vec::new();
    world.resource_scope(|world, mut ledger: Mut<PartitionChunkLedger>| {
        let state = world.resource::<WorldPartitionState>();
        let manager = world.resource::<SceneManager>();
        let ready: BTreeMap<_, _> = state
            .resident_scenes()
            .filter_map(|(scene, instance)| {
                let coord = ChunkCoord2d::from_grid_coord(state.chunk_coord(scene)?);
                (manager.state(instance) == Some(&SceneLoadState::Ready))
                    .then_some(((coord, scene), instance))
            })
            .collect();
        for (&coord, scenes) in &mut ledger.chunks {
            for (&scene, record) in scenes {
                if record.active_instance.is_some() && !ready.contains_key(&(coord, scene)) {
                    record.active_instance = None;
                    record.live_entities.clear();
                }
            }
        }
        for ((coord, scene), instance) in ready {
            if ledger.active_instance((coord, scene)) == Some(instance) {
                continue;
            }
            let entities: Vec<_> = world
                .resource::<SceneManager>()
                .entities(instance)
                .map(|map| map.iter().map(|(&uuid, &entity)| (uuid, entity)).collect())
                .unwrap_or_default();
            reports.push(ledger.reconcile_chunk(world, coord, scene, instance, &entities));
        }
    });
    reports
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asset_id(n: u8) -> AssetId {
        format!("0193f200-2222-7000-8000-0000000000{n:02x}")
            .parse()
            .unwrap()
    }

    fn entity_id(n: u8) -> EntityUuid {
        format!("0193f200-3333-7000-8000-0000000000{n:02x}")
            .parse()
            .unwrap()
    }

    fn push_str(out: &mut Vec<u8>, text: &str) {
        out.extend_from_slice(&(text.len() as u32).to_le_bytes());
        out.extend_from_slice(text.as_bytes());
    }

    #[test]
    fn decode_rejects_duplicate_state_keys_entities_and_chunks() {
        let scene_a = asset_id(1);
        let scene_b = asset_id(2);
        let entity_a = entity_id(1);

        // 1. Duplicate state key inside a mutated entity.
        let mut dup_key = Vec::new();
        dup_key.extend_from_slice(LEDGER_MAGIC);
        dup_key.extend_from_slice(&PartitionLedgerSnapshot::CURRENT_VERSION.to_le_bytes());
        dup_key.extend_from_slice(&1u32.to_le_bytes()); // 1 chunk
        dup_key.extend_from_slice(&0i32.to_le_bytes());
        dup_key.extend_from_slice(&0i32.to_le_bytes());
        dup_key.extend_from_slice(scene_a.as_uuid().as_bytes());
        dup_key.extend_from_slice(&1u64.to_le_bytes()); // visits
        dup_key.extend_from_slice(&1u32.to_le_bytes()); // 1 entity
        dup_key.extend_from_slice(entity_a.as_uuid().as_bytes());
        dup_key.push(1); // Mutated
        dup_key.extend_from_slice(&1u64.to_le_bytes()); // revision
        dup_key.extend_from_slice(&2u32.to_le_bytes()); // 2 pairs with duplicate key
        push_str(&mut dup_key, "door");
        push_str(&mut dup_key, "open");
        push_str(&mut dup_key, "door");
        push_str(&mut dup_key, "closed");
        assert_eq!(
            PartitionLedgerSnapshot::decode_bytes(&dup_key),
            Err(PartitionLedgerError::DuplicateEntry("entity state key"))
        );

        // 2. Duplicate entity UUID inside a single chunk.
        let mut dup_entity = Vec::new();
        dup_entity.extend_from_slice(LEDGER_MAGIC);
        dup_entity.extend_from_slice(&PartitionLedgerSnapshot::CURRENT_VERSION.to_le_bytes());
        dup_entity.extend_from_slice(&1u32.to_le_bytes()); // 1 chunk
        dup_entity.extend_from_slice(&0i32.to_le_bytes());
        dup_entity.extend_from_slice(&0i32.to_le_bytes());
        dup_entity.extend_from_slice(scene_a.as_uuid().as_bytes());
        dup_entity.extend_from_slice(&1u64.to_le_bytes());
        dup_entity.extend_from_slice(&2u32.to_le_bytes()); // 2 entries for same entity
        dup_entity.extend_from_slice(entity_a.as_uuid().as_bytes());
        dup_entity.push(0);
        dup_entity.extend_from_slice(entity_a.as_uuid().as_bytes());
        dup_entity.push(0);
        assert_eq!(
            PartitionLedgerSnapshot::decode_bytes(&dup_entity),
            Err(PartitionLedgerError::DuplicateEntry("chunk entity"))
        );

        // 3. Duplicate (chunk, scene) pair rejected, while distinct scenes on the same chunk pass.
        let mut dup_chunk = Vec::new();
        dup_chunk.extend_from_slice(LEDGER_MAGIC);
        dup_chunk.extend_from_slice(&PartitionLedgerSnapshot::CURRENT_VERSION.to_le_bytes());
        dup_chunk.extend_from_slice(&2u32.to_le_bytes());
        for _ in 0..2 {
            dup_chunk.extend_from_slice(&(-1i32).to_le_bytes());
            dup_chunk.extend_from_slice(&2i32.to_le_bytes());
            dup_chunk.extend_from_slice(scene_a.as_uuid().as_bytes());
            dup_chunk.extend_from_slice(&1u64.to_le_bytes());
            dup_chunk.extend_from_slice(&0u32.to_le_bytes());
        }
        assert_eq!(
            PartitionLedgerSnapshot::decode_bytes(&dup_chunk),
            Err(PartitionLedgerError::DuplicateEntry("chunk record"))
        );

        let distinct_scenes = PartitionLedgerSnapshot {
            version: PartitionLedgerSnapshot::CURRENT_VERSION,
            chunks: vec![
                ChunkStateSnapshot {
                    chunk: ChunkCoord2d::new(-1, 2),
                    scene: scene_a,
                    visit_count: 1,
                    entities: Vec::new(),
                },
                ChunkStateSnapshot {
                    chunk: ChunkCoord2d::new(-1, 2),
                    scene: scene_b,
                    visit_count: 2,
                    entities: Vec::new(),
                },
            ],
        };
        let encoded = distinct_scenes.try_encode_bytes().unwrap();
        assert_eq!(
            PartitionLedgerSnapshot::decode_bytes(&encoded).unwrap(),
            distinct_scenes
        );
    }

    #[test]
    fn codec_enforces_count_and_string_limits() {
        let scene = asset_id(1);
        let entity = entity_id(1);

        // Chunk count past MAX_LEDGER_CHUNKS is rejected immediately with LimitExceeded.
        let mut huge_chunks = Vec::new();
        huge_chunks.extend_from_slice(LEDGER_MAGIC);
        huge_chunks.extend_from_slice(&PartitionLedgerSnapshot::CURRENT_VERSION.to_le_bytes());
        huge_chunks.extend_from_slice(&((MAX_LEDGER_CHUNKS as u32) + 1).to_le_bytes());
        assert_eq!(
            PartitionLedgerSnapshot::decode_bytes(&huge_chunks),
            Err(PartitionLedgerError::LimitExceeded("chunk count"))
        );

        // Entity count past MAX_ENTITIES_PER_CHUNK is rejected.
        let mut huge_entities = Vec::new();
        huge_entities.extend_from_slice(LEDGER_MAGIC);
        huge_entities.extend_from_slice(&PartitionLedgerSnapshot::CURRENT_VERSION.to_le_bytes());
        huge_entities.extend_from_slice(&1u32.to_le_bytes());
        huge_entities.extend_from_slice(&0i32.to_le_bytes());
        huge_entities.extend_from_slice(&0i32.to_le_bytes());
        huge_entities.extend_from_slice(scene.as_uuid().as_bytes());
        huge_entities.extend_from_slice(&1u64.to_le_bytes());
        huge_entities.extend_from_slice(&((MAX_ENTITIES_PER_CHUNK as u32) + 1).to_le_bytes());
        assert_eq!(
            PartitionLedgerSnapshot::decode_bytes(&huge_entities),
            Err(PartitionLedgerError::LimitExceeded("entities per chunk"))
        );

        // State pair count past MAX_STATE_PAIRS_PER_ENTITY is rejected.
        let mut huge_pairs = Vec::new();
        huge_pairs.extend_from_slice(LEDGER_MAGIC);
        huge_pairs.extend_from_slice(&PartitionLedgerSnapshot::CURRENT_VERSION.to_le_bytes());
        huge_pairs.extend_from_slice(&1u32.to_le_bytes());
        huge_pairs.extend_from_slice(&0i32.to_le_bytes());
        huge_pairs.extend_from_slice(&0i32.to_le_bytes());
        huge_pairs.extend_from_slice(scene.as_uuid().as_bytes());
        huge_pairs.extend_from_slice(&1u64.to_le_bytes());
        huge_pairs.extend_from_slice(&1u32.to_le_bytes());
        huge_pairs.extend_from_slice(entity.as_uuid().as_bytes());
        huge_pairs.push(1);
        huge_pairs.extend_from_slice(&1u64.to_le_bytes());
        huge_pairs.extend_from_slice(&((MAX_STATE_PAIRS_PER_ENTITY as u32) + 1).to_le_bytes());
        assert_eq!(
            PartitionLedgerSnapshot::decode_bytes(&huge_pairs),
            Err(PartitionLedgerError::LimitExceeded(
                "state pairs per entity"
            ))
        );

        // Oversized string length is rejected on both decode and try_encode_bytes.
        let mut huge_str = Vec::new();
        huge_str.extend_from_slice(LEDGER_MAGIC);
        huge_str.extend_from_slice(&PartitionLedgerSnapshot::CURRENT_VERSION.to_le_bytes());
        huge_str.extend_from_slice(&1u32.to_le_bytes());
        huge_str.extend_from_slice(&0i32.to_le_bytes());
        huge_str.extend_from_slice(&0i32.to_le_bytes());
        huge_str.extend_from_slice(scene.as_uuid().as_bytes());
        huge_str.extend_from_slice(&1u64.to_le_bytes());
        huge_str.extend_from_slice(&1u32.to_le_bytes());
        huge_str.extend_from_slice(entity.as_uuid().as_bytes());
        huge_str.push(1);
        huge_str.extend_from_slice(&1u64.to_le_bytes());
        huge_str.extend_from_slice(&1u32.to_le_bytes());
        huge_str.extend_from_slice(&((MAX_STRING_BYTES as u32) + 1).to_le_bytes());
        huge_str.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            PartitionLedgerSnapshot::decode_bytes(&huge_str),
            Err(PartitionLedgerError::LimitExceeded("string length"))
        );

        let oversized_snapshot = PartitionLedgerSnapshot {
            version: PartitionLedgerSnapshot::CURRENT_VERSION,
            chunks: vec![ChunkStateSnapshot {
                chunk: ChunkCoord2d::new(0, 0),
                scene,
                visit_count: 1,
                entities: vec![ChunkEntityStateSnapshot {
                    entity,
                    state: ChunkEntityState::Mutated {
                        revision: 1,
                        state: [("k".to_owned(), "x".repeat(MAX_STRING_BYTES + 1))]
                            .into_iter()
                            .collect(),
                    },
                }],
            }],
        };
        assert_eq!(
            oversized_snapshot.try_encode_bytes(),
            Err(PartitionLedgerError::LimitExceeded("string length"))
        );
    }

    #[test]
    fn default_snapshot_roundtrips_and_invalid_version_fails_encode_before_writing() {
        let default_snapshot = PartitionLedgerSnapshot::default();
        assert_eq!(
            default_snapshot.version,
            PartitionLedgerSnapshot::CURRENT_VERSION
        );
        let encoded = default_snapshot.try_encode_bytes().unwrap();
        assert_eq!(default_snapshot.encode_bytes().unwrap(), encoded);
        assert_eq!(
            PartitionLedgerSnapshot::decode_bytes(&encoded).unwrap(),
            default_snapshot
        );

        for bad_version in [0_u32, 2, 99, u32::MAX] {
            let invalid = PartitionLedgerSnapshot {
                version: bad_version,
                chunks: Vec::new(),
            };
            assert_eq!(
                invalid.try_encode_bytes(),
                Err(PartitionLedgerError::UnsupportedVersion(bad_version))
            );
            assert_eq!(
                invalid.encode_bytes(),
                Err(PartitionLedgerError::UnsupportedVersion(bad_version))
            );
        }
    }

    #[test]
    fn encode_rejects_payload_budget_overflow_before_allocating_output_buffer() {
        let scene = asset_id(1);
        let entity = entity_id(1);

        // Single entity with 1,050 pairs of 64 KiB values (~68.8 MiB wire payload):
        // every individual string and pair count is within per-field limits, yet the aggregate
        // payload exceeds MAX_LEDGER_PAYLOAD_BYTES (64 MiB). `validate_and_measure` must reject
        // it before any output byte buffer is allocated.
        let value = "v".repeat(MAX_STRING_BYTES);
        let state: BTreeMap<String, String> = (0..1_050)
            .map(|i| (format!("k{i:04}"), value.clone()))
            .collect();
        let oversized_entity = PartitionLedgerSnapshot {
            version: PartitionLedgerSnapshot::CURRENT_VERSION,
            chunks: vec![ChunkStateSnapshot {
                chunk: ChunkCoord2d::new(0, 0),
                scene,
                visit_count: 1,
                entities: vec![ChunkEntityStateSnapshot {
                    entity,
                    state: ChunkEntityState::Mutated { revision: 1, state },
                }],
            }],
        };
        assert_eq!(
            oversized_entity.validate_and_measure(),
            Err(PartitionLedgerError::LimitExceeded("payload bytes"))
        );
        assert_eq!(
            oversized_entity.try_encode_bytes(),
            Err(PartitionLedgerError::LimitExceeded("payload bytes"))
        );

        // BoundedWriter itself also refuses writes exceeding the 64 MiB budget upfront.
        let mut writer = BoundedWriter::with_capacity(0).unwrap();
        assert_eq!(
            writer.reserve_for(MAX_LEDGER_PAYLOAD_BYTES + 1),
            Err(PartitionLedgerError::LimitExceeded("payload bytes"))
        );
        assert_eq!(writer.out.capacity(), 0);
    }

    #[test]
    fn record_mutated_oversized_value_returns_typed_save_error_and_try_record_guards_writes() {
        let chunk = ChunkCoord2d::new(0, 0);
        let scene = asset_id(1);
        let entity = entity_id(1);

        // End-to-end: recording a 65,537 B value via `record_mutated` and saving via
        // `snapshot().encode_bytes()` must return a typed error instead of panicking.
        let mut ledger = PartitionChunkLedger::new();
        assert_eq!(
            ledger.record_mutated(
                chunk,
                scene,
                entity,
                "note",
                "x".repeat(MAX_STRING_BYTES + 1)
            ),
            1
        );
        assert_eq!(
            ledger.snapshot().encode_bytes(),
            Err(PartitionLedgerError::LimitExceeded("string length"))
        );

        // `try_record_mutated` rejects oversized strings and > MAX_STATE_PAIRS_PER_ENTITY keys
        // without mutating revision or state, while permitting in-place updates at the cap.
        let mut guarded = PartitionChunkLedger::new();
        assert_eq!(
            guarded
                .try_record_mutated(chunk, scene, entity, "k", "x".repeat(MAX_STRING_BYTES + 1),),
            Err(PartitionLedgerError::LimitExceeded("string length"))
        );
        assert!(guarded.entity_state((chunk, scene), entity).is_none());

        for i in 0..MAX_STATE_PAIRS_PER_ENTITY {
            assert_eq!(
                guarded
                    .try_record_mutated(chunk, scene, entity, format!("k{i:04}"), "ok")
                    .unwrap(),
                (i + 1) as u64
            );
        }
        assert_eq!(
            guarded.try_record_mutated(chunk, scene, entity, "overflow_key", "no"),
            Err(PartitionLedgerError::LimitExceeded(
                "state pairs per entity"
            ))
        );
        // Updating an existing key at the cap succeeds and still encodes cleanly.
        assert_eq!(
            guarded
                .try_record_mutated(chunk, scene, entity, "k0000", "updated")
                .unwrap(),
            (MAX_STATE_PAIRS_PER_ENTITY + 1) as u64
        );
        let bytes = guarded.snapshot().encode_bytes().unwrap();
        let decoded = PartitionLedgerSnapshot::decode_bytes(&bytes).unwrap();
        assert_eq!(decoded, guarded.snapshot());
    }
}

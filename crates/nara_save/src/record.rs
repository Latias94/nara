use std::collections::VecDeque;

use nara_reflect::Schema;

use super::{
    LoadedSaveSlot, MAX_SAVE_BYTES, SaveCapabilities, SaveCommitReceipt, SaveCommitRequest,
    SaveDurability, SaveError, SaveLocation, SaveMutation, SaveOperationId, SaveRecoverySource,
    SaveRevision, SaveSlotKey,
    wire::{self, SaveFile, SaveSchema},
};

const MAGIC: &[u8; 4] = b"NSAC";
const VERSION: u16 = 1;
const PREFIX_BYTES: usize = 32;
const DIGEST_BYTES: usize = 32;
const RECEIPT_BYTES: usize = 25;
const RECEIPT_LIMIT: usize = 16;
const MIGRATION_EVIDENCE_BYTES: usize = 2 + DIGEST_BYTES;

impl SaveCommitRequest {
    pub fn new(
        key: SaveSlotKey,
        expected_revision: Option<SaveRevision>,
        operation_id: SaveOperationId,
        mutation: SaveMutation,
    ) -> Self {
        Self {
            key,
            expected_revision,
            operation_id,
            mutation,
            initial_backup: None,
            validate_previous: None,
        }
    }

    /// Encodes the snapshot and enables typed backup rotation for copies of this schema.
    pub fn put<T: Schema>(
        key: SaveSlotKey,
        expected_revision: Option<SaveRevision>,
        operation_id: SaveOperationId,
        value: &T,
    ) -> Result<Self, SaveError> {
        let bytes = wire::encode(SaveSchema::of::<T>()?, &value.encode_postcard()?)?;
        let mut request = Self::new(
            key,
            expected_revision,
            operation_id,
            SaveMutation::Put(bytes),
        );
        request.validate_previous = Some(valid_postcard::<T>);
        Ok(request)
    }

    pub fn import_typed<T: Schema>(
        key: SaveSlotKey,
        expected_revision: Option<SaveRevision>,
        operation_id: SaveOperationId,
        bytes: Vec<u8>,
    ) -> Result<Self, SaveError> {
        SaveFile::parse(&bytes, || key.location())?
            .decode::<T>(SaveSchema::of::<T>()?, || key.location())?;
        let mut request = Self::new(
            key,
            expected_revision,
            operation_id,
            SaveMutation::Put(bytes),
        );
        request.validate_previous = Some(valid_postcard::<T>);
        Ok(request)
    }

    pub(super) fn from_migration<T: Schema>(
        key: SaveSlotKey,
        expected_revision: SaveRevision,
        operation_id: SaveOperationId,
        value: &T,
        verified_source: Vec<u8>,
        source: SaveRecoverySource,
        primary: Option<blake3::Hash>,
    ) -> Result<Self, SaveError> {
        let mut request = Self::put(key, Some(expected_revision), operation_id, value)?;
        // Expected-revision backups are private migration evidence. Legacy import backups
        // use no expected revision and contain a standalone NSAV envelope.
        let mut evidence = Vec::with_capacity(MIGRATION_EVIDENCE_BYTES + verified_source.len());
        evidence.push(u8::from(source == SaveRecoverySource::Backup));
        evidence.push(u8::from(primary.is_some()));
        let primary_digest = primary
            .as_ref()
            .map_or(&[0; DIGEST_BYTES], blake3::Hash::as_bytes);
        evidence.extend_from_slice(primary_digest);
        evidence.extend(verified_source);
        request.initial_backup = Some(evidence);
        Ok(request)
    }

    /// Creates a one-time import request. Any existing revision, including a tombstone,
    /// conflicts. The source copies belong to the caller and this operation never removes them.
    pub fn from_legacy(
        key: SaveSlotKey,
        operation_id: SaveOperationId,
        primary: Result<Option<Vec<u8>>, SaveError>,
        backup: Result<Option<Vec<u8>>, SaveError>,
    ) -> Result<Option<Self>, SaveError> {
        let verify = |copy: Result<Option<Vec<u8>>, SaveError>| {
            copy.and_then(|copy| {
                if let Some(bytes) = &copy {
                    SaveFile::parse(bytes, || key.location())?;
                }
                Ok(copy)
            })
        };
        let primary = verify(primary);
        if let Err(error @ SaveError::UnsupportedFormatVersion(_)) = primary {
            return Err(error);
        }
        let backup = match verify(backup) {
            Err(SaveError::Corrupt { .. } | SaveError::UnsupportedFormatVersion(_))
                if matches!(primary, Ok(Some(_))) =>
            {
                None
            }
            result => result?,
        };
        let (primary, backup) = match (primary, backup) {
            (Ok(Some(primary)), backup) => (primary, backup),
            (Ok(None) | Err(SaveError::Corrupt { .. }), Some(backup)) => (backup, None),
            (Ok(None), None) => return Ok(None),
            (Err(error), _) => return Err(error),
        };
        let mut request = Self::new(key, None, operation_id, SaveMutation::Put(primary));
        request.initial_backup = backup;
        Ok(Some(request))
    }

    /// Validates caller-supplied bytes before a backend opens a write transaction.
    pub fn prepare(self) -> Result<PreparedSaveCommit, SaveError> {
        if let SaveMutation::Put(bytes) = &self.mutation {
            if bytes.len() > MAX_SAVE_BYTES {
                return Err(SaveError::PayloadTooLarge(bytes.len() - wire::HEADER_BYTES));
            }
            SaveFile::parse(bytes, || self.key.location())?;
        }
        Ok(PreparedSaveCommit(self))
    }
}

fn valid_postcard<T: Schema>(file: &SaveFile<'_>) -> bool {
    SaveSchema::of::<T>()
        .is_ok_and(|schema| file.schema == schema && T::decode_postcard(file.payload()).is_ok())
}

/// A commit whose incoming NSAV envelope has been verified.
#[derive(Debug)]
pub struct PreparedSaveCommit(SaveCommitRequest);

impl PreparedSaveCommit {
    pub fn key(&self) -> &SaveSlotKey {
        &self.0.key
    }

    pub fn may_rotate_primary(&self) -> bool {
        matches!(self.0.mutation, SaveMutation::Put(_))
            && self.0.initial_backup.is_none()
            && self
                .0
                .expected_revision
                .is_some_and(|revision| revision.revision != 0)
    }

    /// Validates a prospective backup before a write transaction starts.
    pub fn verify_previous(&self, record: &SaveSlotRecord) -> Option<VerifiedSavePrimary> {
        if !self.may_rotate_primary() || self.0.expected_revision != Some(record.revision) {
            return None;
        }
        let previous = record.primary.as_deref()?;
        let location = || self.key().location();
        let file = SaveFile::parse(previous, location).ok()?;
        let rotate = match self.0.validate_previous {
            Some(validate) => validate(&file),
            None => !record
                .backup
                .as_deref()
                .is_some_and(|bytes| SaveFile::parse(bytes, location).is_ok()),
        };
        rotate.then(|| VerifiedSavePrimary {
            revision: record.revision,
            digest: blake3::hash(previous),
        })
    }
}

/// Evidence that a particular revision and primary byte sequence can be rotated.
pub struct VerifiedSavePrimary {
    revision: SaveRevision,
    digest: blake3::Hash,
}

/// The versioned storage record shared by transactional save backends.
///
/// The container checksum covers revision metadata and the receipt ring. Each copy keeps its
/// independent NSAV checksum so corruption of one copy does not prevent recovery of the other.
#[derive(Debug, Clone)]
pub struct SaveSlotRecord {
    revision: SaveRevision,
    primary: Option<Vec<u8>>,
    backup: Option<Vec<u8>>,
    receipts: VecDeque<SaveCommitReceipt>,
}

impl SaveSlotRecord {
    pub const MAX_ENCODED_BYTES: usize =
        PREFIX_BYTES + RECEIPT_LIMIT * RECEIPT_BYTES + DIGEST_BYTES + 2 * MAX_SAVE_BYTES;

    /// Applies a validated request under the caller's lock or storage transaction. An error
    /// leaves the current record intact. Publish the updated record before acknowledging it.
    pub fn apply(
        current: &mut Option<Self>,
        incarnation: u64,
        prepared: PreparedSaveCommit,
        durability: SaveDurability,
    ) -> Result<SaveCommitReceipt, SaveError> {
        let verified = current
            .as_ref()
            .and_then(|record| prepared.verify_previous(record));
        Self::apply_verified(current, incarnation, prepared, durability, verified)
    }

    /// Applies CAS and checks backup evidence using only bounded byte operations.
    pub fn apply_verified(
        current: &mut Option<Self>,
        incarnation: u64,
        prepared: PreparedSaveCommit,
        durability: SaveDurability,
        verified: Option<VerifiedSavePrimary>,
    ) -> Result<SaveCommitReceipt, SaveError> {
        let mut request = prepared.0;
        let previous_revision = current.as_ref().map(Self::revision);
        let empty_revision = SaveRevision {
            incarnation,
            revision: 0,
        };
        let current_revision = Some(previous_revision.unwrap_or(empty_revision));
        let matches = match request.expected_revision {
            Some(revision) => Some(revision) == current_revision,
            None => previous_revision.is_none(),
        };
        if !matches {
            return Err(SaveError::Conflict { current_revision });
        }
        if let Some(evidence) = request.initial_backup.as_mut()
            && evidence.first().is_some_and(|tag| *tag <= 1)
        {
            if evidence.len() < MIGRATION_EVIDENCE_BYTES || request.expected_revision.is_none() {
                return Err(SaveError::Conflict { current_revision });
            }
            let Some(record) = current.as_ref() else {
                return Err(SaveError::Conflict { current_revision });
            };
            let primary = record.primary.as_deref().map(blake3::hash);
            let same_primary = match primary {
                Some(hash) => {
                    evidence[1] == 1 && hash.as_bytes() == &evidence[2..MIGRATION_EVIDENCE_BYTES]
                }
                None => evidence[1] == 0,
            };
            let copy = if evidence[0] == 0 {
                &record.primary
            } else {
                &record.backup
            };
            if !same_primary || copy.as_deref() != Some(&evidence[MIGRATION_EVIDENCE_BYTES..]) {
                return Err(SaveError::Conflict { current_revision });
            }
            evidence.drain(..MIGRATION_EVIDENCE_BYTES);
        }
        let rotate = if let Some(verified) = verified {
            if previous_revision != Some(verified.revision)
                || !current
                    .as_ref()
                    .and_then(|record| record.primary.as_deref())
                    .is_some_and(|bytes| blake3::hash(bytes) == verified.digest)
            {
                return Err(SaveError::Conflict { current_revision });
            }
            true
        } else {
            false
        };
        if current
            .as_ref()
            .and_then(|record| record.inspect_operation(request.operation_id))
            .is_some()
        {
            return Err(SaveError::OperationAlreadyCommitted(request.operation_id));
        }
        let revision = SaveRevision {
            incarnation: previous_revision.map_or(incarnation, |previous| previous.incarnation),
            revision: previous_revision
                .map_or(0, |previous| previous.revision)
                .checked_add(1)
                .ok_or(SaveError::RevisionExhausted)?,
        };

        let record = current.get_or_insert_with(|| Self {
            revision,
            primary: None,
            backup: None,
            receipts: VecDeque::new(),
        });
        match request.mutation {
            SaveMutation::Put(bytes) => {
                let previous = record.primary.replace(bytes);
                if let Some(backup) = request.initial_backup {
                    record.backup = Some(backup);
                } else if rotate {
                    record.backup = previous;
                }
            }
            SaveMutation::Delete => {
                record.primary = None;
                record.backup = None;
            }
        }
        let receipt = SaveCommitReceipt {
            operation_id: request.operation_id,
            revision,
            durability,
        };
        record.revision = revision;
        if record.receipts.len() == RECEIPT_LIMIT {
            record.receipts.pop_front();
        }
        record.receipts.push_back(receipt);
        Ok(receipt)
    }

    pub const fn revision(&self) -> SaveRevision {
        self.revision
    }

    pub fn inspect_operation(&self, operation_id: SaveOperationId) -> Option<SaveCommitReceipt> {
        self.receipts
            .iter()
            .find(|receipt| receipt.operation_id == operation_id)
            .copied()
    }

    pub fn into_loaded(
        self,
        capabilities: SaveCapabilities,
        location: SaveLocation,
    ) -> LoadedSaveSlot {
        LoadedSaveSlot::new(
            self.revision,
            capabilities,
            self.primary,
            self.backup,
            location,
        )
    }

    /// Encodes backend metadata separately from the two byte-exact NSAV copies.
    pub fn encode(&self) -> Vec<u8> {
        let primary = self.primary.as_deref().unwrap_or_default();
        let backup = self.backup.as_deref().unwrap_or_default();
        let mut bytes = Vec::with_capacity(
            PREFIX_BYTES
                + self.receipts.len() * RECEIPT_BYTES
                + DIGEST_BYTES
                + primary.len()
                + backup.len(),
        );
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&VERSION.to_le_bytes());
        bytes.push(u8::from(self.primary.is_none()));
        bytes.push(self.receipts.len() as u8);
        bytes.extend_from_slice(&self.revision.incarnation.to_le_bytes());
        bytes.extend_from_slice(&self.revision.revision.to_le_bytes());
        bytes.extend_from_slice(&(primary.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&(backup.len() as u32).to_le_bytes());
        for receipt in &self.receipts {
            bytes.extend_from_slice(&receipt.operation_id.0.to_le_bytes());
            bytes.extend_from_slice(&receipt.revision.revision.to_le_bytes());
            bytes.push(match receipt.durability {
                SaveDurability::Strict => 0,
                SaveDurability::Relaxed => 1,
                SaveDurability::Unknown => 2,
                SaveDurability::Volatile => 3,
            });
        }
        bytes.extend_from_slice(blake3::hash(&bytes).as_bytes());
        bytes.extend_from_slice(primary);
        bytes.extend_from_slice(backup);
        bytes
    }

    /// Decodes bounded record metadata. Copy integrity is checked separately to allow recovery.
    pub fn decode(bytes: &[u8], location: SaveLocation) -> Result<Self, SaveError> {
        let corrupt = |reason| SaveError::Corrupt {
            path: location.clone(),
            reason,
        };
        let mut cursor = bytes;
        let magic = take(&mut cursor).ok_or_else(|| corrupt("truncated save container"))?;
        if &magic != MAGIC {
            return Err(corrupt("invalid save container magic"));
        }
        let version = take(&mut cursor)
            .map(u16::from_le_bytes)
            .ok_or_else(|| corrupt("truncated save container version"))?;
        if version != VERSION {
            return Err(SaveError::UnsupportedContainerVersion(version));
        }
        let (revision, tombstone, count, primary_len, backup_len) =
            decode_prefix(&mut cursor).ok_or_else(|| corrupt("invalid save container header"))?;
        let metadata_len = PREFIX_BYTES + count * RECEIPT_BYTES;
        if bytes.len() < metadata_len + DIGEST_BYTES
            || bytes.len() > metadata_len + DIGEST_BYTES + primary_len + backup_len
        {
            return Err(corrupt("save container lengths do not match its size"));
        }
        let (metadata, body) = bytes.split_at(metadata_len);
        let (digest, copies) = body.split_at(DIGEST_BYTES);
        if blake3::hash(metadata).as_bytes() != digest {
            return Err(corrupt("save container metadata checksum mismatch"));
        }

        let mut receipts = VecDeque::with_capacity(count);
        for sequence in revision.revision - count as u64 + 1..=revision.revision {
            let receipt = decode_receipt(&mut cursor, revision.incarnation)
                .filter(|receipt| receipt.revision.revision == sequence)
                .ok_or_else(|| corrupt("invalid save container receipt"))?;
            if receipts
                .iter()
                .any(|entry: &SaveCommitReceipt| entry.operation_id == receipt.operation_id)
            {
                return Err(corrupt("duplicate save container operation ID"));
            }
            receipts.push_back(receipt);
        }
        let primary = copies.get(..primary_len).unwrap_or(copies);
        let backup = copies.get(primary_len..primary_len + backup_len);
        Ok(Self {
            revision,
            primary: (!tombstone).then(|| primary.to_vec()),
            backup: backup.filter(|_| backup_len != 0).map(<[u8]>::to_vec),
            receipts,
        })
    }
}

fn take<const SIZE: usize>(cursor: &mut &[u8]) -> Option<[u8; SIZE]> {
    let (field, rest) = cursor.split_first_chunk()?;
    *cursor = rest;
    Some(*field)
}

fn decode_prefix(cursor: &mut &[u8]) -> Option<(SaveRevision, bool, usize, usize, usize)> {
    let [flags, count] = take(cursor)?;
    let count = usize::from(count);
    let revision = SaveRevision {
        incarnation: u64::from_le_bytes(take(cursor)?),
        revision: u64::from_le_bytes(take(cursor)?),
    };
    let primary = u32::from_le_bytes(take(cursor)?) as usize;
    let backup = u32::from_le_bytes(take(cursor)?) as usize;
    if !(1..=RECEIPT_LIMIT).contains(&count) || count as u64 > revision.revision {
        return None;
    }
    let tombstone = match flags {
        0 if wire::valid_size(primary) && (backup == 0 || wire::valid_size(backup)) => false,
        1 if primary == 0 && backup == 0 => true,
        _ => return None,
    };
    Some((revision, tombstone, count, primary, backup))
}

fn decode_receipt(cursor: &mut &[u8], incarnation: u64) -> Option<SaveCommitReceipt> {
    let operation_id = SaveOperationId(u128::from_le_bytes(take(cursor)?));
    let revision = u64::from_le_bytes(take(cursor)?);
    let durability = match take(cursor)? {
        [0] => SaveDurability::Strict,
        [1] => SaveDurability::Relaxed,
        [2] => SaveDurability::Unknown,
        [3] => SaveDurability::Volatile,
        _ => return None,
    };
    Some(SaveCommitReceipt {
        operation_id,
        revision: SaveRevision {
            incarnation,
            revision,
        },
        durability,
    })
}

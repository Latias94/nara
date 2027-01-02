use nara_core::wire::{ByteReader, WireError};
use std::collections::VecDeque;

use nara_reflect::Schema;

use super::{
    LoadedSaveSlot, MAX_SAVE_BYTES, SaveCapabilities, SaveCommitReceipt, SaveCommitRequest,
    SaveDurability, SaveError, SaveLimits, SaveLocation, SaveMutation, SaveOperationId,
    SaveRecoverySource, SaveRevision, SaveSlotKey,
    wire::{self, SaveFile, SaveSchema},
};

const MAGIC: &[u8; 4] = b"NSAC";
const VERSION: u16 = 1;
const PREFIX_BYTES: usize = 32;
const DIGEST_BYTES: usize = blake3::OUT_LEN;
const RECEIPT_BYTES: usize = 25;
pub(crate) const RECEIPT_LIMIT: usize = 16;

#[derive(Debug, Clone)]
pub(super) struct MigrationEvidence {
    pub(super) verified_source: Vec<u8>,
    pub(super) source: SaveRecoverySource,
    pub(super) primary_digest: Option<blake3::Hash>,
}

impl MigrationEvidence {
    fn matches_record(&self, record: &SaveSlotRecord) -> bool {
        let copy = match self.source {
            SaveRecoverySource::Primary => &record.primary,
            SaveRecoverySource::Backup(1) => &record.backup,
            SaveRecoverySource::Backup(_) => return false,
        };
        record.primary.as_deref().map(blake3::hash) == self.primary_digest
            && copy.as_deref() == Some(self.verified_source.as_slice())
    }
}

#[derive(Debug, Clone)]
pub(super) struct TypedPayload {
    schema: SaveSchema,
    digest: [u8; 32],
    limits: SaveLimits,
    validate: fn(&SaveFile<'_>, SaveSchema, SaveLimits, &SaveSlotKey) -> Result<(), SaveError>,
}

impl TypedPayload {
    fn of<T: Schema>(schema: SaveSchema, bytes: &[u8], limits: SaveLimits) -> Box<Self> {
        Box::new(Self {
            schema,
            digest: wire::stored_digest(bytes),
            limits: limits.bounded(),
            validate: |file, schema, limits, key| {
                file.decode_with_limits::<T>(schema, limits, || key.location())
                    .map(drop)
            },
        })
    }
}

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
            limits: SaveLimits::default(),
            migration_evidence: None,
            typed: None,
        }
    }

    #[must_use]
    pub fn with_limits(mut self, limits: SaveLimits) -> Self {
        self.limits = limits.bounded();
        self
    }

    /// Encodes the snapshot and enables typed backup rotation for copies of this schema.
    pub fn put<T: Schema>(
        key: SaveSlotKey,
        expected_revision: Option<SaveRevision>,
        operation_id: SaveOperationId,
        value: &T,
    ) -> Result<Self, SaveError> {
        Self::put_with_limits(
            key,
            expected_revision,
            operation_id,
            value,
            SaveLimits::default(),
        )
    }

    pub fn put_with_limits<T: Schema>(
        key: SaveSlotKey,
        expected_revision: Option<SaveRevision>,
        operation_id: SaveOperationId,
        value: &T,
        limits: SaveLimits,
    ) -> Result<Self, SaveError> {
        Self::put_with_schema(
            key,
            expected_revision,
            operation_id,
            value,
            SaveSchema::of::<T>()?,
            limits,
        )
    }

    pub(super) fn put_with_schema<T: Schema>(
        key: SaveSlotKey,
        expected_revision: Option<SaveRevision>,
        operation_id: SaveOperationId,
        value: &T,
        schema: SaveSchema,
        limits: SaveLimits,
    ) -> Result<Self, SaveError> {
        let bytes = wire::encode(
            schema,
            &value.encode_postcard_with_limits(limits.postcard())?,
            limits,
        )?;
        let typed = TypedPayload::of::<T>(schema, &bytes, limits);
        let mut request = Self::new(
            key,
            expected_revision,
            operation_id,
            SaveMutation::Put(bytes),
        )
        .with_limits(limits);
        request.typed = Some(typed);
        Ok(request)
    }

    pub fn import_typed<T: Schema>(
        key: SaveSlotKey,
        expected_revision: Option<SaveRevision>,
        operation_id: SaveOperationId,
        bytes: Vec<u8>,
    ) -> Result<Self, SaveError> {
        Self::import_typed_with_limits::<T>(
            key,
            expected_revision,
            operation_id,
            bytes,
            SaveLimits::default(),
        )
    }

    pub fn import_typed_with_limits<T: Schema>(
        key: SaveSlotKey,
        expected_revision: Option<SaveRevision>,
        operation_id: SaveOperationId,
        bytes: Vec<u8>,
        limits: SaveLimits,
    ) -> Result<Self, SaveError> {
        Self::verified_import::<T>(key, expected_revision, operation_id, bytes, limits)
            .map(|(request, _)| request)
    }

    pub(crate) fn verified_import<T: Schema>(
        key: SaveSlotKey,
        expected_revision: Option<SaveRevision>,
        operation_id: SaveOperationId,
        bytes: Vec<u8>,
        limits: SaveLimits,
    ) -> Result<(Self, T), SaveError> {
        let file = SaveFile::parse_with_limits(&bytes, limits, || key.location())?;
        let schema = SaveSchema::of::<T>()?;
        let value = file.decode_with_limits::<T>(schema, limits, || key.location())?;
        let typed = TypedPayload::of::<T>(schema, &bytes, limits);
        let mut request = Self::new(
            key,
            expected_revision,
            operation_id,
            SaveMutation::Put(bytes),
        )
        .with_limits(limits);
        request.typed = Some(typed);
        Ok((request, value))
    }

    pub(super) fn from_migration<T: Schema>(
        key: SaveSlotKey,
        expected_revision: SaveRevision,
        operation_id: SaveOperationId,
        value: &T,
        schema: SaveSchema,
        limits: SaveLimits,
        evidence: MigrationEvidence,
    ) -> Result<Self, SaveError> {
        let mut request = Self::put_with_schema(
            key,
            Some(expected_revision),
            operation_id,
            value,
            schema,
            limits,
        )?;
        request.migration_evidence = Some(Box::new(evidence));
        Ok(request)
    }

    pub(super) fn prepare_for(
        mut self,
        storage: SaveLimits,
    ) -> Result<PreparedSaveCommit, SaveError> {
        self.limits.max_payload_bytes =
            self.limits.max_payload_bytes.min(storage.max_payload_bytes);
        self.limits.max_collection_elements = self
            .limits
            .max_collection_elements
            .min(storage.max_collection_elements);
        self.prepare()
    }

    /// Validates caller-supplied bytes before a backend opens a write transaction.
    pub fn prepare(self) -> Result<PreparedSaveCommit, SaveError> {
        if let SaveMutation::Put(bytes) = &self.mutation {
            if bytes.len() > self.limits.max_save_bytes() {
                return Err(SaveError::PayloadTooLarge(bytes.len() - wire::HEADER_BYTES));
            }
            let file = SaveFile::parse_with_limits(bytes, self.limits, || self.key.location())?;
            // A caller may replace the public mutation or narrow the policy after encoding.
            if let Some(typed) = &self.typed
                && (self.limits.max_collection_elements < typed.limits.max_collection_elements
                    || wire::stored_digest(bytes) != typed.digest)
            {
                (typed.validate)(&file, typed.schema, self.limits, &self.key)?;
            }
        }
        Ok(PreparedSaveCommit(self))
    }
}

/// A commit whose incoming NSAV envelope has been verified.
#[derive(Debug)]
pub struct PreparedSaveCommit(SaveCommitRequest);

impl PreparedSaveCommit {
    #[cfg(any(unix, windows))]
    pub(super) fn rotates_file_primary(&self, verified: Option<&VerifiedSavePrimary>) -> bool {
        verified.is_some()
            || self
                .0
                .migration_evidence
                .as_ref()
                .is_some_and(|evidence| evidence.source == SaveRecoverySource::Primary)
    }

    // Rolling file history can preserve earlier generations externally. Never
    // promote a same-schema primary that just failed typed validation.
    #[cfg(any(unix, windows))]
    pub(super) fn raw_file_history(&self, record: &SaveSlotRecord) -> Option<VerifiedSavePrimary> {
        if !self.may_rotate_primary() || self.0.expected_revision != Some(record.revision) {
            return None;
        }
        let bytes = record.primary.as_deref()?;
        let file =
            SaveFile::parse_with_limits(bytes, self.0.limits, || self.key().location()).ok()?;
        if self
            .0
            .typed
            .as_ref()
            .is_some_and(|typed| typed.schema == file.schema)
        {
            return None;
        }
        Some(VerifiedSavePrimary {
            revision: record.revision,
            digest: blake3::hash(bytes),
        })
    }

    pub fn key(&self) -> &SaveSlotKey {
        &self.0.key
    }

    pub fn may_rotate_primary(&self) -> bool {
        matches!(self.0.mutation, SaveMutation::Put(_))
            && self.0.migration_evidence.is_none()
            && self
                .0
                .expected_revision
                .is_some_and(|revision| revision.revision != 0)
    }

    /// Validates a prospective backup before a write transaction starts.
    pub fn verify_previous(
        &self,
        record: &SaveSlotRecord,
    ) -> Result<Option<VerifiedSavePrimary>, SaveError> {
        if !self.may_rotate_primary() || self.0.expected_revision != Some(record.revision) {
            return Ok(None);
        }
        let Some(previous) = record.primary.as_deref() else {
            return Ok(None);
        };
        let location = || self.key().location();
        let file = match SaveFile::parse_with_limits(previous, self.0.limits, location) {
            Ok(file) => file,
            Err(SaveError::Corrupt { .. }) => return Ok(None),
            Err(error) => return Err(error),
        };
        let rotate = match &self.0.typed {
            Some(typed) => match (typed.validate)(&file, typed.schema, self.0.limits, self.key()) {
                Ok(()) => true,
                Err(error @ SaveError::ElementBudgetExceeded { .. }) => return Err(error),
                Err(_) => false,
            },
            None => !record.backup.as_deref().is_some_and(|bytes| {
                SaveFile::parse_with_limits(bytes, self.0.limits, location).is_ok()
            }),
        };
        Ok(rotate.then(|| VerifiedSavePrimary {
            revision: record.revision,
            digest: blake3::hash(previous),
        }))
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
    #[cfg(any(unix, windows))]
    pub(super) fn copies(&self) -> (Option<&[u8]>, Option<&[u8]>) {
        (self.primary.as_deref(), self.backup.as_deref())
    }

    pub const MAX_ENCODED_BYTES: usize =
        PREFIX_BYTES + RECEIPT_LIMIT * RECEIPT_BYTES + DIGEST_BYTES + 2 * MAX_SAVE_BYTES;

    #[must_use]
    pub fn max_encoded_bytes(limits: SaveLimits) -> usize {
        PREFIX_BYTES + RECEIPT_LIMIT * RECEIPT_BYTES + DIGEST_BYTES + 2 * limits.max_save_bytes()
    }

    pub(super) fn check_size(&self, limits: SaveLimits) -> Result<(), SaveError> {
        for bytes in self.primary.iter().chain(&self.backup) {
            check_copy_size(bytes.len(), limits)?;
        }
        Ok(())
    }

    /// Applies a request to an exclusively owned record. This can run user codecs.
    /// Shared backends must verify outside the transaction and use [Self::apply_verified].
    pub fn apply(
        current: &mut Option<Self>,
        incarnation: u64,
        prepared: PreparedSaveCommit,
        durability: SaveDurability,
    ) -> Result<SaveCommitReceipt, SaveError> {
        let verified = current
            .as_ref()
            .map(|record| prepared.verify_previous(record))
            .transpose()?
            .flatten();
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
        let request = prepared.0;
        if current
            .as_ref()
            .and_then(|record| record.inspect_operation(request.operation_id))
            .is_some()
        {
            return Err(SaveError::OperationAlreadyCommitted(request.operation_id));
        }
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
        if let Some(evidence) = &request.migration_evidence
            && !current
                .as_ref()
                .is_some_and(|record| evidence.matches_record(record))
        {
            return Err(SaveError::Conflict { current_revision });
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
                if let Some(evidence) = request.migration_evidence {
                    record.backup = Some(evidence.verified_source);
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
        Self::decode_with_limits(bytes, location, SaveLimits::default())
    }

    pub fn decode_with_limits(
        bytes: &[u8],
        location: SaveLocation,
        limits: SaveLimits,
    ) -> Result<Self, SaveError> {
        let corrupt = |reason| SaveError::Corrupt {
            path: location.clone(),
            reason,
        };
        let mut cursor = ByteReader::new(bytes);
        cursor
            .expect_header(MAGIC, VERSION)
            .map_err(|error| match error {
                WireError::InvalidMagic => corrupt("invalid save container magic"),
                WireError::UnsupportedVersion(version) => {
                    SaveError::UnsupportedContainerVersion(version)
                }
                _ if bytes.len() < MAGIC.len() => corrupt("truncated save container"),
                _ => corrupt("truncated save container version"),
            })?;
        let (revision, tombstone, count, primary_len, backup_len) =
            decode_prefix(&mut cursor).ok_or_else(|| corrupt("invalid save container header"))?;
        check_copy_size(primary_len, limits)?;
        check_copy_size(backup_len, limits)?;
        let metadata_len = PREFIX_BYTES + count * RECEIPT_BYTES;
        if bytes.len() < metadata_len + DIGEST_BYTES
            || bytes.len() > metadata_len + DIGEST_BYTES + primary_len + backup_len
        {
            return Err(corrupt("save container lengths do not match its size"));
        }
        let mut container = ByteReader::new(bytes);
        let truncated = |_| corrupt("truncated save metadata");
        let metadata = container.take(metadata_len).map_err(truncated)?;
        let digest = container.take(DIGEST_BYTES).map_err(truncated)?;
        let copies = container.as_slice();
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
        let primary = copies
            .get(..primary_len)
            .ok_or_else(|| corrupt("truncated save primary"))?;
        let backup = copies.get(primary_len..primary_len + backup_len);
        Ok(Self {
            revision,
            primary: (!tombstone).then(|| primary.to_vec()),
            backup: backup.filter(|_| backup_len != 0).map(<[u8]>::to_vec),
            receipts,
        })
    }
}

fn check_copy_size(size: usize, limits: SaveLimits) -> Result<(), SaveError> {
    if size > limits.max_save_bytes() {
        return Err(SaveError::PayloadTooLarge(size - wire::HEADER_BYTES));
    }
    Ok(())
}

fn decode_prefix(cursor: &mut ByteReader<'_>) -> Option<(SaveRevision, bool, usize, usize, usize)> {
    let [flags, count] = cursor.array().ok()?;
    let count = usize::from(count);
    let revision = SaveRevision {
        incarnation: cursor.u64().ok()?,
        revision: cursor.u64().ok()?,
    };
    let primary = cursor.u32().ok()? as usize;
    let backup = cursor.u32().ok()? as usize;
    if !(1..=RECEIPT_LIMIT).contains(&count) || count as u64 > revision.revision {
        return None;
    }
    let tombstone = match flags {
        0 if primary >= wire::HEADER_BYTES && (backup == 0 || backup >= wire::HEADER_BYTES) => {
            false
        }
        1 if primary == 0 && backup == 0 => true,
        _ => return None,
    };
    Some((revision, tombstone, count, primary, backup))
}

fn decode_receipt(cursor: &mut ByteReader<'_>, incarnation: u64) -> Option<SaveCommitReceipt> {
    let operation_id = SaveOperationId(u128::from_le_bytes(cursor.array().ok()?));
    let revision = cursor.u64().ok()?;
    let durability = match cursor.u8().ok()? {
        0 => SaveDurability::Strict,
        1 => SaveDurability::Relaxed,
        2 => SaveDurability::Unknown,
        3 => SaveDurability::Volatile,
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

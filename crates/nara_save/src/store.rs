#[cfg(any(unix, windows))]
use std::sync::{Arc, Mutex};
use std::{
    any::{Any, TypeId},
    collections::BTreeMap,
};

use nara_reflect::Schema;

use super::{
    SaveBackend, SaveCapabilities, SaveCommitReceipt, SaveCommitRequest, SaveError, SaveLimits,
    SaveLocation, SaveMutation, SaveOperationId, SaveRecoverySource, SaveRevision, SaveSlotKey,
    record::MigrationEvidence,
    wire::{self, SaveFile, SaveSchema},
};

// One fresh ID beyond the full receipt window suffices for a sequential allocator.
pub(crate) const ID_RETRIES: usize = crate::record::RECEIPT_LIMIT;

/// The raw copies and the baseline of a slot, including tombstones.
#[derive(Debug)]
pub struct LoadedSaveSlot {
    limits: SaveLimits,
    pub revision: SaveRevision,
    pub capabilities: SaveCapabilities,
    primary: Option<Vec<u8>>,
    backup: Option<Vec<u8>>,
    location: SaveLocation,
}

/// A single storage observation. Only an unversioned absence has no incarnation.
#[derive(Debug)]
pub enum VerifiedExport<T> {
    Empty {
        revision: Option<SaveRevision>,
    },
    Tombstone {
        revision: SaveRevision,
    },
    Snapshot {
        bytes: Vec<u8>,
        revision: SaveRevision,
        source: SaveRecoverySource,
        content_digest: [u8; 32],
        value: T,
    },
}

impl LoadedSaveSlot {
    pub fn into_verified_export<T: Schema>(self) -> Result<VerifiedExport<T>, SaveError> {
        let revision = self.revision;
        let schema = SaveSchema::of::<T>()?;
        let selected = self.select_copy(true, |file| {
            file.decode_with_limits(schema, self.limits, || self.location.clone())
        })?;
        let Some((value, source)) = selected else {
            return Ok(if self.is_tombstone() {
                VerifiedExport::Tombstone { revision }
            } else {
                VerifiedExport::Empty {
                    revision: Some(revision),
                }
            });
        };
        let bytes = match source {
            SaveRecoverySource::Primary => self.primary,
            SaveRecoverySource::Backup => self.backup,
        }
        .ok_or(SaveError::NotFound(self.location))?;
        Ok(VerifiedExport::Snapshot {
            content_digest: blake3::hash(&bytes).into(),
            bytes,
            revision,
            source,
            value,
        })
    }

    pub fn empty(incarnation: u64, capabilities: SaveCapabilities, location: SaveLocation) -> Self {
        Self::new(
            SaveRevision {
                incarnation,
                revision: 0,
            },
            capabilities,
            None,
            None,
            location,
        )
    }

    pub fn new(
        revision: SaveRevision,
        capabilities: SaveCapabilities,
        primary: Option<Vec<u8>>,
        backup: Option<Vec<u8>>,
        location: SaveLocation,
    ) -> Self {
        Self {
            limits: SaveLimits::default(),
            revision,
            capabilities,
            primary,
            backup,
            location,
        }
    }

    #[must_use]
    pub fn with_limits(mut self, limits: SaveLimits) -> Self {
        self.limits = limits.bounded();
        self
    }

    pub fn primary(&self) -> Option<&[u8]> {
        self.primary.as_deref()
    }

    pub fn backup(&self) -> Option<&[u8]> {
        self.backup.as_deref()
    }

    pub fn is_tombstone(&self) -> bool {
        self.revision.revision != 0 && self.has_no_copies()
    }

    pub fn is_empty(&self) -> bool {
        self.revision.revision == 0
    }

    fn has_no_copies(&self) -> bool {
        self.primary.is_none() && self.backup.is_none()
    }

    /// Identifies the envelope-valid copy. Typed decoding can still reject its payload.
    pub fn recovery_source(&self) -> Option<SaveRecoverySource> {
        self.select_copy(true, |_| Ok(()))
            .ok()
            .flatten()
            .map(|(_, source)| source)
    }

    pub fn decode<T: Schema>(&self) -> Result<LoadedSave<Option<T>>, SaveError> {
        self.decode_snapshot(true)
    }

    fn decode_snapshot<T: Schema>(
        &self,
        recover: bool,
    ) -> Result<LoadedSave<Option<T>>, SaveError> {
        self.decode_with_schema(recover, SaveSchema::of::<T>()?)
    }

    pub(super) fn decode_with_schema<T: Schema>(
        &self,
        recover: bool,
        schema: SaveSchema,
    ) -> Result<LoadedSave<Option<T>>, SaveError> {
        let selected = self.select_copy(recover, |file| {
            file.decode_with_limits(schema, self.limits, || self.location.clone())
        })?;
        Ok(self.loaded(selected))
    }

    /// Converts a snapshot matching `Old`'s version, hash, and codec into a CAS request.
    /// Use the key this slot was loaded from. Keep the request's baseline and operation ID
    /// to reconcile an indeterminate result. An empty or current slot needs no migration.
    pub fn migration_request<T: Schema, Old: Schema>(
        self,
        key: SaveSlotKey,
        operation_id: SaveOperationId,
        migrate: impl FnOnce(Old) -> Result<T, SaveError>,
    ) -> Result<Option<SaveCommitRequest>, SaveError> {
        self.migration_request_with_schema(key, operation_id, migrate, SaveSchema::of::<T>()?)
    }

    pub(super) fn migration_request_with_schema<T: Schema, Old: Schema>(
        self,
        key: SaveSlotKey,
        operation_id: SaveOperationId,
        migrate: impl FnOnce(Old) -> Result<T, SaveError>,
        schema: SaveSchema,
    ) -> Result<Option<SaveCommitRequest>, SaveError> {
        let Some((MigrationCandidate::Old(old), source)) =
            self.select_typed_migration::<T, Old>(schema)?
        else {
            return Ok(None);
        };
        let value = migrate(old)?;
        let primary = self.primary().map(blake3::hash);
        let bytes = match source {
            SaveRecoverySource::Primary => self.primary,
            SaveRecoverySource::Backup => self.backup,
        }
        .ok_or(SaveError::NotFound(self.location))?;
        SaveCommitRequest::from_migration(
            key,
            self.revision,
            operation_id,
            &value,
            schema,
            self.limits,
            MigrationEvidence {
                verified_source: bytes,
                source,
                primary_digest: primary,
            },
        )
        .map(Some)
    }

    fn select_copy<'a, T>(
        &'a self,
        recover: bool,
        decode: impl Fn(SaveFile<'a>) -> Result<T, SaveError>,
    ) -> Result<SelectedCopy<T>, SaveError> {
        if self.has_no_copies() {
            return Ok(None);
        }
        let read = |bytes: &'a [u8]| {
            SaveFile::parse_with_limits(bytes, self.limits, || self.location.clone())
                .and_then(&decode)
        };
        let primary = self
            .primary()
            .ok_or_else(|| SaveError::NotFound(self.location.clone()))
            .and_then(read);
        // A tighter policy does not invalidate a newer revision. Only damaged
        // or missing copies allow recovery from a stale backup.
        match primary {
            Ok(value) => Ok(Some((value, SaveRecoverySource::Primary))),
            Err(
                error @ (SaveError::NotFound(_)
                | SaveError::Corrupt { .. }
                | SaveError::Decode { .. }),
            ) if recover => {
                let backup = self.backup().ok_or(error)?;
                read(backup).map(|value| Some((value, SaveRecoverySource::Backup)))
            }
            Err(error) => Err(error),
        }
    }

    fn select_typed_migration<T: Schema, Old: Schema>(
        &self,
        schema: SaveSchema,
    ) -> Result<SelectedCopy<MigrationCandidate<T, Old>>, SaveError> {
        self.select_copy(true, |file| {
            let location = || self.location.clone();
            if file.schema == schema || file.schema.version > schema.version {
                return file
                    .decode_with_limits(schema, self.limits, location)
                    .map(MigrationCandidate::Current);
            }
            let old = SaveSchema::of::<Old>()?;
            if file.schema.version == schema.version && file.schema != old {
                return Err(SaveError::SchemaHashMismatch);
            }
            file.decode_with_limits(old, self.limits, location)
                .map(MigrationCandidate::Old)
        })
    }

    fn finish_migration<T, Old>(
        &self,
        selected: SelectedCopy<MigrationCandidate<T, Old>>,
        migrate: impl FnOnce(Old) -> Result<T, SaveError>,
    ) -> Result<LoadedSave<Option<T>>, SaveError> {
        let decoded = match selected {
            Some((MigrationCandidate::Current(value), source)) => Some((value, source)),
            Some((MigrationCandidate::Old(value), source)) => Some((migrate(value)?, source)),
            None => None,
        };
        Ok(self.loaded(decoded))
    }

    fn loaded<T>(&self, selected: SelectedCopy<T>) -> LoadedSave<Option<T>> {
        let (value, recovered) = match selected {
            Some((value, source)) => (Some(value), source == SaveRecoverySource::Backup),
            None => (None, false),
        };
        LoadedSave {
            value,
            revision: Some(self.revision),
            recovered,
            capabilities: self.capabilities,
        }
    }

    pub fn into_verified_bytes(self) -> Result<Option<Vec<u8>>, SaveError> {
        Ok(match self.select_copy(true, |_| Ok(()))? {
            Some(((), SaveRecoverySource::Primary)) => self.primary,
            Some(((), SaveRecoverySource::Backup)) => self.backup,
            None => None,
        })
    }
}

type SelectedCopy<T> = Option<(T, SaveRecoverySource)>;

enum MigrationCandidate<T, Old> {
    Current(T),
    Old(Old),
}

/// A decoded snapshot and the revision to use on the next commit. In an async load the
/// value is optional. A missing value with a positive revision represents a tombstone.
#[derive(Debug)]
pub struct LoadedSave<T> {
    pub value: T,
    pub revision: Option<SaveRevision>,
    pub recovered: bool,
    pub capabilities: SaveCapabilities,
}

impl<T> LoadedSave<Option<T>> {
    pub fn require_value(self, key: &SaveSlotKey) -> Result<LoadedSave<T>, SaveError> {
        Ok(LoadedSave {
            value: self
                .value
                .ok_or_else(|| SaveError::NotFound(key.location()))?,
            revision: self.revision,
            recovered: self.recovered,
            capabilities: self.capabilities,
        })
    }
}

type HistoricalMigration<T> =
    Box<dyn Fn(SaveFile<'_>, SaveLimits, &SaveLocation) -> Result<T, SaveError> + Send + Sync>;

/// Owns NSAV encoding, schema validation, migration, and typed recovery over byte storage.
#[derive(Debug)]
pub struct SaveStore<B> {
    limits: SaveLimits,
    backend: B,
    historical: BTreeMap<(TypeId, SaveSchema), Box<dyn Any + Send + Sync>>,
    #[cfg(any(unix, windows))]
    blocking_baselines: Mutex<BTreeMap<SaveSlotKey, Arc<turn::Slot>>>,
}

enum OperationRecovery {
    Confirmed(SaveCommitReceipt),
    ReceiptPresentButUnconfirmed,
    AbsentWithUnchangedBaseline,
    Conflict(Option<SaveRevision>),
}

impl OperationRecovery {
    fn into_result(self, operation_id: SaveOperationId) -> Result<SaveCommitReceipt, SaveError> {
        match self {
            Self::Confirmed(receipt) => Ok(receipt),
            Self::ReceiptPresentButUnconfirmed | Self::AbsentWithUnchangedBaseline => {
                Err(SaveError::Indeterminate { operation_id })
            }
            Self::Conflict(current_revision) => Err(SaveError::Conflict { current_revision }),
        }
    }
}

#[cfg(any(unix, windows))]
#[derive(Debug, Default)]
struct BlockingBaseline {
    revision: Option<SaveRevision>,
    unresolved: Option<SaveCommitRequest>,
}

#[cfg(any(unix, windows))]
impl BlockingBaseline {
    fn confirmed(revision: SaveRevision) -> Self {
        Self {
            revision: Some(revision),
            unresolved: None,
        }
    }
}

impl<B: SaveBackend> SaveStore<B> {
    #[must_use]
    pub const fn with_backend(backend: B) -> Self {
        Self {
            limits: SaveLimits::DEFAULT,
            backend,
            historical: BTreeMap::new(),
            #[cfg(any(unix, windows))]
            blocking_baselines: Mutex::new(BTreeMap::new()),
        }
    }

    /// Select the same policy for storage, typed snapshots, migrations and backup rotation.
    #[must_use]
    pub fn with_limits(mut self, limits: SaveLimits) -> Self {
        self.limits = limits.bounded();
        self.backend.set_limits(self.limits);
        self
    }

    pub const fn limits(&self) -> SaveLimits {
        self.limits
    }

    async fn load_raw(&self, key: &SaveSlotKey) -> Result<Option<LoadedSaveSlot>, SaveError> {
        Ok(self
            .backend
            .load_slot(key)
            .await?
            .map(|slot| slot.with_limits(self.limits)))
    }

    pub const fn backend(&self) -> &B {
        &self.backend
    }

    /// Registers an exact historical version and hash for ordinary loads of `T`.
    /// Conversion is read-only. Use `commit_migration_async` to publish it with CAS.
    pub fn register_same_version_migration<Old: Schema, T: Schema>(
        &mut self,
        migrate: impl Fn(Old) -> Result<T, SaveError> + Send + Sync + 'static,
    ) -> Result<(), SaveError> {
        let source = SaveSchema::of::<Old>()?;
        let target = SaveSchema::of::<T>()?;
        if source.version != target.version
            || source == target
            || Old::COMPONENT_ID != T::COMPONENT_ID
        {
            return Err(SaveError::Migration(
                "expected the same schema ID and version with a distinct historical hash".into(),
            ));
        }
        let key = (TypeId::of::<T>(), source);
        let std::collections::btree_map::Entry::Vacant(entry) = self.historical.entry(key) else {
            return Err(SaveError::Migration("duplicate historical schema".into()));
        };
        let convert: HistoricalMigration<T> = Box::new(move |file, limits, location| {
            migrate(file.decode_with_limits(source, limits, || location.clone())?)
        });
        entry.insert(Box::new(convert));
        Ok(())
    }

    fn decode_registered<T: Schema>(
        &self,
        slot: &LoadedSaveSlot,
        recover: bool,
    ) -> Result<LoadedSave<Option<T>>, SaveError> {
        let schema = SaveSchema::of::<T>()?;
        self.decode_with_history(slot, recover, schema, |found, _| {
            Err(SaveError::SchemaVersionMismatch {
                expected: schema.version,
                found,
            })
        })
    }

    fn decode_with_history<T: Schema>(
        &self,
        slot: &LoadedSaveSlot,
        recover: bool,
        schema: SaveSchema,
        older: impl FnOnce(u16, &[u8]) -> Result<T, SaveError>,
    ) -> Result<LoadedSave<Option<T>>, SaveError> {
        let selected = slot.select_copy(recover, |file| {
            if file.schema != schema && file.schema.version <= schema.version {
                return Ok(MigrationCandidate::Old(file));
            }
            file.decode_with_limits(schema, slot.limits, || slot.location.clone())
                .map(MigrationCandidate::Current)
        })?;
        // A conversion error must never select a stale replica or run the hook twice.
        slot.finish_migration(selected, |file| {
            if file.schema.version < schema.version {
                return older(file.schema.version, file.payload());
            }
            let migrate = self
                .historical
                .get(&(TypeId::of::<T>(), file.schema))
                .and_then(|convert| convert.downcast_ref::<HistoricalMigration<T>>())
                .ok_or(SaveError::SchemaHashMismatch)?;
            migrate(file, slot.limits, &slot.location)
        })
    }

    pub async fn load_async<T: Schema>(
        &self,
        key: &SaveSlotKey,
    ) -> Result<LoadedSave<Option<T>>, SaveError> {
        match self.load_raw(key).await? {
            Some(slot) => self.decode_registered(&slot, true),
            None => Ok(self.missing()),
        }
    }

    /// Passes the selected older NSAV envelope's version and intact payload to the game's hook.
    /// The hook runs once and owns validation of the old payload. For typed validation, use
    /// [`Self::load_with_typed_migration_async`] or [`Self::commit_migration_async`].
    pub async fn load_with_migration_async<T: Schema>(
        &self,
        key: &SaveSlotKey,
        migrate: impl FnOnce(u16, &[u8]) -> Result<T, SaveError>,
    ) -> Result<LoadedSave<Option<T>>, SaveError> {
        let Some(slot) = self.load_raw(key).await? else {
            return Ok(self.missing());
        };
        self.decode_with_history(&slot, true, SaveSchema::of::<T>()?, migrate)
    }

    /// Reads the current schema or migrates a snapshot matching `Old`'s version, hash, and codec.
    /// The conversion runs after replica selection and leaves storage untouched.
    pub async fn load_with_typed_migration_async<T: Schema, Old: Schema>(
        &self,
        key: &SaveSlotKey,
        migrate: impl FnOnce(Old) -> Result<T, SaveError>,
    ) -> Result<LoadedSave<Option<T>>, SaveError> {
        let Some(slot) = self.load_raw(key).await? else {
            return Ok(self.missing());
        };
        slot.finish_migration(
            slot.select_typed_migration(SaveSchema::of::<T>()?)?,
            migrate,
        )
    }

    /// Converts an older snapshot and publishes it with the verified source bytes as its backup.
    /// The commit checks both the loaded revision and the presence of the verified source bytes.
    /// Returns `None` when the slot is empty, deleted, or already readable with the current schema.
    /// Use [`LoadedSaveSlot::migration_request`] to retain the original CAS baseline for recovery.
    pub async fn commit_migration_async<T: Schema, Old: Schema>(
        &self,
        key: &SaveSlotKey,
        operation_id: SaveOperationId,
        migrate: impl FnOnce(Old) -> Result<T, SaveError>,
    ) -> Result<Option<SaveCommitReceipt>, SaveError> {
        let Some(slot) = self.load_raw(key).await? else {
            return Ok(None);
        };
        let Some(request) = slot.migration_request(key.clone(), operation_id, migrate)? else {
            return Ok(None);
        };
        self.backend.commit(request).await.map(Some)
    }

    pub async fn commit_async<T: Schema>(
        &self,
        key: &SaveSlotKey,
        expected_revision: Option<SaveRevision>,
        operation_id: SaveOperationId,
        value: &T,
    ) -> Result<SaveCommitReceipt, SaveError> {
        self.backend
            .commit(SaveCommitRequest::put_with_limits(
                key.clone(),
                expected_revision,
                operation_id,
                value,
                self.limits,
            )?)
            .await
    }

    pub async fn delete_async(
        &self,
        key: &SaveSlotKey,
        expected_revision: Option<SaveRevision>,
        operation_id: SaveOperationId,
    ) -> Result<SaveCommitReceipt, SaveError> {
        self.backend
            .commit(SaveCommitRequest::new(
                key.clone(),
                expected_revision,
                operation_id,
                SaveMutation::Delete,
            ))
            .await
    }

    pub async fn inspect_operation_async(
        &self,
        key: &SaveSlotKey,
        operation_id: SaveOperationId,
    ) -> Result<Option<SaveCommitReceipt>, SaveError> {
        match self.backend.inspect_operation(key, operation_id).await {
            Err(SaveError::ReceiptPresentButUnconfirmed { operation_id }) => {
                Err(SaveError::Indeterminate { operation_id })
            }
            result => result,
        }
    }

    /// Resolves an indeterminate operation using its original CAS baseline and operation ID.
    /// A stored receipt confirms publication. If the receipt is absent, a changed baseline
    /// reports a conflict for the caller to reload and reconcile. An unchanged baseline leaves
    /// the outcome indeterminate, since publication may still be in flight. Supply an observed
    /// revision-zero baseline for new slots when the backend exposes its storage incarnation.
    pub async fn recover_commit_async(
        &self,
        key: &SaveSlotKey,
        expected_revision: Option<SaveRevision>,
        operation_id: SaveOperationId,
    ) -> Result<SaveCommitReceipt, SaveError> {
        self.observe_operation(key, expected_revision, operation_id)
            .await?
            .into_result(operation_id)
    }

    async fn observe_operation(
        &self,
        key: &SaveSlotKey,
        expected_revision: Option<SaveRevision>,
        operation_id: SaveOperationId,
    ) -> Result<OperationRecovery, SaveError> {
        let inspect = || async {
            match self.backend.inspect_operation(key, operation_id).await {
                Ok(receipt) => Ok(receipt.map(OperationRecovery::Confirmed)),
                Err(SaveError::ReceiptPresentButUnconfirmed { .. }) => {
                    Ok(Some(OperationRecovery::ReceiptPresentButUnconfirmed))
                }
                Err(error) => Err(error),
            }
        };
        if let Some(recovery) = inspect().await? {
            return Ok(recovery);
        }
        let current_revision = self.backend.load_slot(key).await?.map(|slot| slot.revision);
        let unchanged = match expected_revision {
            Some(expected) => current_revision == Some(expected),
            None => current_revision.is_none_or(|current| current.revision == 0),
        };
        if unchanged {
            Ok(OperationRecovery::AbsentWithUnchangedBaseline)
        } else {
            // The original publication may have landed between the lookup and revision read.
            Ok(inspect()
                .await?
                .unwrap_or(OperationRecovery::Conflict(current_revision)))
        }
    }

    pub(crate) async fn recover_request(
        &self,
        request: &SaveCommitRequest,
    ) -> Result<SaveCommitReceipt, SaveError> {
        let recover = || {
            self.observe_operation(
                &request.key,
                request.expected_revision,
                request.operation_id,
            )
        };
        match recover().await? {
            OperationRecovery::AbsentWithUnchangedBaseline => {
                // Publication can race this retry. The original ID and CAS protect both attempts.
                match self.backend.commit(request.clone()).await {
                    Err(SaveError::Conflict { .. } | SaveError::OperationAlreadyCommitted(_)) => {
                        recover().await?.into_result(request.operation_id)
                    }
                    result => result,
                }
            }
            recovery => recovery.into_result(request.operation_id),
        }
    }

    pub async fn export_verified_async<T: Schema>(
        &self,
        key: &SaveSlotKey,
    ) -> Result<VerifiedExport<T>, SaveError> {
        match self.load_raw(key).await? {
            Some(slot) => slot.into_verified_export(),
            None => Ok(VerifiedExport::Empty { revision: None }),
        }
    }

    /// Exports a standalone NSAV v1 envelope, with no storage-specific metadata.
    pub async fn export_async(&self, key: &SaveSlotKey) -> Result<Option<Vec<u8>>, SaveError> {
        match self.load_raw(key).await? {
            Some(slot) => slot.into_verified_bytes(),
            None => Ok(None),
        }
    }

    /// Imports a portable NSAV v1 envelope with the same CAS rules as a typed commit.
    pub async fn import_async(
        &self,
        key: &SaveSlotKey,
        expected_revision: Option<SaveRevision>,
        operation_id: SaveOperationId,
        bytes: Vec<u8>,
    ) -> Result<SaveCommitReceipt, SaveError> {
        self.backend
            .commit(
                SaveCommitRequest::new(
                    key.clone(),
                    expected_revision,
                    operation_id,
                    SaveMutation::Put(bytes),
                )
                .with_limits(self.limits),
            )
            .await
    }

    /// Imports byte-exact NSAV v1 data after validating its schema and Postcard payload.
    pub async fn import_typed_async<T: Schema>(
        &self,
        key: &SaveSlotKey,
        expected_revision: Option<SaveRevision>,
        operation_id: SaveOperationId,
        bytes: Vec<u8>,
    ) -> Result<SaveCommitReceipt, SaveError> {
        self.backend
            .commit(SaveCommitRequest::import_typed_with_limits::<T>(
                key.clone(),
                expected_revision,
                operation_id,
                bytes,
                self.limits,
            )?)
            .await
    }

    /// Encodes a snapshot for export even when a storage backend is unavailable.
    pub fn encode_snapshot<T: Schema>(value: &T) -> Result<Vec<u8>, SaveError> {
        Self::encode_snapshot_with_limits(value, SaveLimits::default())
    }

    pub fn encode_snapshot_with_limits<T: Schema>(
        value: &T,
        limits: SaveLimits,
    ) -> Result<Vec<u8>, SaveError> {
        wire::encode(
            SaveSchema::of::<T>()?,
            &value.encode_postcard_with_limits(limits.postcard())?,
            limits,
        )
    }

    fn missing<T>(&self) -> LoadedSave<Option<T>> {
        LoadedSave {
            value: None,
            revision: None,
            recovered: false,
            capabilities: self.backend.capabilities(),
        }
    }
}

#[cfg(any(unix, windows))]
impl<B: SaveBackend> SaveStore<B> {
    pub fn export_verified_blocking<T: Schema>(
        &self,
        key: &SaveSlotKey,
    ) -> Result<VerifiedExport<T>, SaveError> {
        match self.backend.load_slot_blocking(key)? {
            Some(slot) => slot.with_limits(self.limits).into_verified_export(),
            None => Ok(VerifiedExport::Empty { revision: None }),
        }
    }
}

#[cfg(any(unix, windows))]
mod turn;

#[cfg(any(unix, windows))]
impl<B: SaveBackend + Sync> SaveStore<B> {
    /// The blocking convenience methods remember the baseline of their last successful load
    /// or commit on this store. Without a baseline, `save` can only create a new slot.
    /// After an indeterminate write they recover or retry the original request before a new write.
    pub fn save<T: Schema>(&self, slot: &str, value: &T) -> Result<SaveCommitReceipt, SaveError> {
        let key = SaveSlotKey::new(slot)?;
        self.save_key(key, value, false)
    }

    /// Writes a snapshot, observing storage first if this store has no baseline for `slot`.
    /// Concurrent changes after the observation still produce a CAS conflict.
    pub fn overwrite<T: Schema>(
        &self,
        slot: &str,
        value: &T,
    ) -> Result<SaveCommitReceipt, SaveError> {
        self.save_key(SaveSlotKey::new(slot)?, value, true)
    }

    fn save_key<T: Schema>(
        &self,
        key: SaveSlotKey,
        value: &T,
        observe_if_unknown: bool,
    ) -> Result<SaveCommitReceipt, SaveError> {
        self.blocking_write(key, observe_if_unknown, |key, revision| {
            SaveCommitRequest::put_with_limits(
                key,
                revision,
                SaveOperationId::generate()?,
                value,
                self.limits,
            )
        })
    }

    /// Blocks on a commit using an explicit baseline and operation ID.
    pub fn commit<T: Schema>(
        &self,
        key: &SaveSlotKey,
        expected_revision: Option<SaveRevision>,
        operation_id: SaveOperationId,
        value: &T,
    ) -> Result<SaveCommitReceipt, SaveError> {
        let request = SaveCommitRequest::put_with_limits(
            key.clone(),
            expected_revision,
            operation_id,
            value,
            self.limits,
        )?;
        self.backend.commit_blocking(request)
    }

    /// Reads and validates the primary snapshot.
    pub fn load<T: Schema>(&self, slot: &str) -> Result<T, SaveError> {
        self.blocking_load(slot, false).map(|loaded| loaded.value)
    }

    /// Reads a snapshot, falling back to the backup if the primary is missing or corrupt.
    pub fn load_with_backup<T: Schema>(&self, slot: &str) -> Result<LoadedSave<T>, SaveError> {
        self.blocking_load(slot, true)
    }

    /// Publishes a tombstone using the blocking session's baseline.
    pub fn delete(&self, slot: &str) -> Result<SaveCommitReceipt, SaveError> {
        let key = SaveSlotKey::new(slot)?;
        self.blocking_write(key, false, |key, revision| {
            Ok(SaveCommitRequest::new(
                key,
                revision,
                SaveOperationId::generate()?,
                SaveMutation::Delete,
            ))
        })
    }

    fn blocking_load<T: Schema>(
        &self,
        slot: &str,
        recover: bool,
    ) -> Result<LoadedSave<T>, SaveError> {
        let key = SaveSlotKey::new(slot)?;
        let baseline = self.slot_baseline(&key)?;
        crate::wait_for_io(async {
            let mut turn = baseline.acquire().await;
            let baseline = &mut turn.value;
            let loaded = match if self.backend.supports_direct_blocking() {
                self.backend.load_slot_blocking(&key)
            } else {
                self.backend.load_slot(&key).await
            }? {
                Some(raw) => self.decode_registered(&raw.with_limits(self.limits), recover)?,
                None => self.missing(),
            };
            baseline.revision = loaded.revision;
            loaded.require_value(&key)
        })
    }

    fn slot_baseline(&self, key: &SaveSlotKey) -> Result<Arc<turn::Slot>, SaveError> {
        let mut baselines = self
            .blocking_baselines
            .lock()
            .map_err(|_| SaveError::Aborted)?;
        Ok(Arc::clone(baselines.entry(key.clone()).or_default()))
    }

    fn blocking_write(
        &self,
        key: SaveSlotKey,
        observe_if_unknown: bool,
        request: impl FnOnce(SaveSlotKey, Option<SaveRevision>) -> Result<SaveCommitRequest, SaveError>
        + Send,
    ) -> Result<SaveCommitReceipt, SaveError> {
        let baseline = self.slot_baseline(&key)?;
        crate::wait_for_io(async {
            let mut turn = baseline.acquire().await;
            let baseline = &mut turn.value;
            let direct = self.backend.supports_direct_blocking();
            if observe_if_unknown
                && baseline.revision.is_none()
                && baseline.unresolved.is_none()
                && let Some(raw) = if direct {
                    self.backend.load_slot_blocking(&key)
                } else {
                    self.backend.load_slot(&key).await
                }?
            {
                baseline.revision = Some(raw.revision);
            }
            if baseline.unresolved.is_some() {
                self.recover_baseline(baseline).await?;
            }
            let mut request = request(key, baseline.revision)?;
            let commit = |request| async move {
                if direct {
                    self.backend.commit_blocking(request)
                } else {
                    self.backend.commit(request).await
                }
            };
            let mut result = commit(request.clone()).await;
            for _ in 0..ID_RETRIES {
                if !matches!(result, Err(SaveError::OperationAlreadyCommitted(_))) {
                    break;
                }
                request.operation_id = SaveOperationId::generate()?;
                result = commit(request.clone()).await;
            }
            match result {
                Err(SaveError::Indeterminate { .. }) => {
                    baseline.unresolved = Some(request);
                    self.recover_baseline(baseline).await
                }
                result => {
                    let receipt = result?;
                    baseline.revision = Some(receipt.revision);
                    Ok(receipt)
                }
            }
        })
    }

    async fn recover_baseline(
        &self,
        baseline: &mut BlockingBaseline,
    ) -> Result<SaveCommitReceipt, SaveError> {
        let request = baseline.unresolved.as_ref().expect("pending save request");
        let result = if self.backend.supports_direct_blocking() {
            self.recover_request_blocking(request)
        } else {
            self.recover_request(request).await
        };
        match &result {
            Ok(receipt) => {
                let latest = match baseline.revision {
                    Some(observed)
                        if observed.incarnation == receipt.revision.incarnation
                            && observed.revision > receipt.revision.revision =>
                    {
                        observed
                    }
                    Some(observed) if observed.incarnation != receipt.revision.incarnation => {
                        observed
                    }
                    _ => receipt.revision,
                };
                *baseline = BlockingBaseline::confirmed(latest);
            }
            Err(SaveError::Conflict { .. }) => baseline.unresolved = None,
            Err(_) => {}
        }
        result
    }
}

#[cfg(any(unix, windows))]
impl<B: SaveBackend> SaveStore<B> {
    pub(crate) fn recover_request_blocking(
        &self,
        request: &SaveCommitRequest,
    ) -> Result<SaveCommitReceipt, SaveError> {
        let recover = || {
            self.observe_operation_blocking(
                &request.key,
                request.expected_revision,
                request.operation_id,
            )
        };
        match recover()? {
            OperationRecovery::AbsentWithUnchangedBaseline => {
                match self.backend.commit_blocking(request.clone()) {
                    Err(SaveError::Conflict { .. } | SaveError::OperationAlreadyCommitted(_)) => {
                        recover()?.into_result(request.operation_id)
                    }
                    result => result,
                }
            }
            recovery => recovery.into_result(request.operation_id),
        }
    }

    pub(crate) fn recover_commit_blocking(
        &self,
        key: &SaveSlotKey,
        expected: Option<SaveRevision>,
        id: SaveOperationId,
    ) -> Result<SaveCommitReceipt, SaveError> {
        self.observe_operation_blocking(key, expected, id)?
            .into_result(id)
    }

    fn observe_operation_blocking(
        &self,
        key: &SaveSlotKey,
        expected_revision: Option<SaveRevision>,
        operation_id: SaveOperationId,
    ) -> Result<OperationRecovery, SaveError> {
        let inspect = || -> Result<Option<OperationRecovery>, SaveError> {
            match self.backend.inspect_operation_blocking(key, operation_id) {
                Ok(Some(receipt)) => Ok(Some(OperationRecovery::Confirmed(receipt))),
                Ok(None) => Ok(None),
                Err(SaveError::ReceiptPresentButUnconfirmed { .. }) => {
                    Ok(Some(OperationRecovery::ReceiptPresentButUnconfirmed))
                }
                Err(error) => Err(error),
            }
        };
        if let Some(recovery) = inspect()? {
            return Ok(recovery);
        }
        let current_revision = self
            .backend
            .load_slot_blocking(key)?
            .map(|slot| slot.revision);
        let unchanged = match expected_revision {
            Some(expected) => current_revision == Some(expected),
            None => current_revision.is_none_or(|current| current.revision == 0),
        };
        if unchanged {
            Ok(OperationRecovery::AbsentWithUnchangedBaseline)
        } else {
            Ok(inspect()?.unwrap_or(OperationRecovery::Conflict(current_revision)))
        }
    }
}

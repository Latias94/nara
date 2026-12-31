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
    #[cfg(any(unix, windows))]
    reservations: std::sync::OnceLock<Arc<std::sync::atomic::AtomicUsize>>,
}

mod recovery;
pub use recovery::SaveRecoveryCause;
pub(crate) use recovery::{CommitIo, Recovery};

#[cfg(any(unix, windows))]
#[derive(Debug, Default)]
struct BlockingBaseline {
    revision: Option<SaveRevision>,
    unresolved: Option<(SaveCommitRequest, Reservation, SaveRecoveryCause)>,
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
            #[cfg(any(unix, windows))]
            reservations: std::sync::OnceLock::new(),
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

    #[cfg(not(any(unix, windows)))]
    pub(crate) fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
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
        CommitIo::new(&self.backend, false)
            .recover(key, expected_revision, operation_id, None)
            .await
            .into_result()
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
#[derive(Debug)]
struct Reservation(Arc<std::sync::atomic::AtomicUsize>);
#[cfg(any(unix, windows))]
impl Drop for Reservation {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(any(unix, windows))]
struct Lease<'a> {
    slots: &'a Mutex<BTreeMap<SaveSlotKey, Arc<turn::Slot>>>,
    key: SaveSlotKey,
    slot: Option<Arc<turn::Slot>>,
}
#[cfg(any(unix, windows))]
impl Lease<'_> {
    async fn acquire(&self) -> turn::Turn<'_> {
        self.slot.as_ref().expect("live lease").acquire().await
    }
}
#[cfg(any(unix, windows))]
impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        // Release the reference inside the same lock as the last-user check.
        drop(self.slot.take());
        let slot = &slots[&self.key];
        if Arc::strong_count(slot) == 1 && slot.releasable(false) {
            slots.remove(&self.key);
        }
    }
}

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
            let io = CommitIo::new(&self.backend, self.backend.supports_direct_blocking());
            let loaded = match io.load(&key).await? {
                Some(raw) => self.decode_registered(&raw.with_limits(self.limits), recover)?,
                None => self.missing(),
            };
            baseline.revision = loaded.revision;
            loaded.require_value(&key)
        })
    }

    /// End a blocking CAS session, including a revision-zero or tombstone observation.
    /// A subsequent save is create-only until a new load. Active and unresolved slots
    /// cannot be released. At most 4096 sessions and 8 replay payloads can be resident.
    pub fn release_baseline(&self, slot: &str) -> Result<(), SaveError> {
        let key = SaveSlotKey::new(slot)?;
        let mut slots = self
            .blocking_baselines
            .lock()
            .map_err(|_| SaveError::Aborted)?;
        if let Some(slot) = slots.get(&key)
            && (Arc::strong_count(slot) != 1 || !slot.releasable(true))
        {
            return Err(SaveError::SlotBusy);
        }
        slots.remove(&key);
        Ok(())
    }

    fn slot_baseline(&self, key: &SaveSlotKey) -> Result<Lease<'_>, SaveError> {
        let mut slots = self
            .blocking_baselines
            .lock()
            .map_err(|_| SaveError::Aborted)?;
        if slots.len() >= 4096 && !slots.contains_key(key) {
            return Err(SaveError::BaselineLimit);
        }
        Ok(Lease {
            slots: &self.blocking_baselines,
            key: key.clone(),
            slot: Some(slots.entry(key.clone()).or_default().clone()),
        })
    }

    fn existing_baseline(&self, slot: &str) -> Result<Option<Lease<'_>>, SaveError> {
        let key = SaveSlotKey::new(slot)?;
        let slots = self
            .blocking_baselines
            .lock()
            .map_err(|_| SaveError::Aborted)?;
        Ok(slots.get(&key).map(|slot| Lease {
            slots: &self.blocking_baselines,
            key,
            slot: Some(slot.clone()),
        }))
    }

    /// Wait for the current turn and inspect its retained identity and last failure without I/O.
    pub fn pending_operation(
        &self,
        slot: &str,
    ) -> Result<Option<(SaveOperationId, SaveRecoveryCause)>, SaveError> {
        let Some(lease) = self.existing_baseline(slot)? else {
            return Ok(None);
        };
        Ok(crate::wait_for_io(async {
            let turn = lease.acquire().await;
            turn.value
                .unresolved
                .as_ref()
                .map(|(request, _, cause)| (request.operation_id, *cause))
        }))
    }

    /// Resolve a retained request without submitting a successor or reserving another slot.
    pub fn recover_pending(&self, slot: &str) -> Result<Option<SaveCommitReceipt>, SaveError> {
        let Some(lease) = self.existing_baseline(slot)? else {
            return Ok(None);
        };
        crate::wait_for_io(async {
            let mut turn = lease.acquire().await;
            if turn.value.unresolved.is_none() {
                return Ok(None);
            }
            self.recover_baseline(&mut turn.value).await.map(Some)
        })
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
            let io = CommitIo::new(&self.backend, self.backend.supports_direct_blocking());
            if observe_if_unknown
                && baseline.revision.is_none()
                && baseline.unresolved.is_none()
                && let Some(raw) = io.load(&key).await?
            {
                baseline.revision = Some(raw.revision);
            }
            if baseline.unresolved.is_some() {
                self.recover_baseline(baseline).await?;
            }
            // Reserve before submitting. No uncertain commit can be evicted by a later write.
            use std::sync::atomic::Ordering::Relaxed;
            let count = self.reservations.get_or_init(Default::default);
            count
                .try_update(Relaxed, Relaxed, |n| (n < 8).then_some(n + 1))
                .map_err(|_| SaveError::RecoveryLimit)?;
            let reservation = Reservation(count.clone());
            // Turn restores this entry on unwind. Collision retries mutate the retained ID in place.
            let request = request(key, baseline.revision)?;
            let (request, _, _) = baseline.unresolved.insert((
                request,
                reservation,
                SaveRecoveryCause::AwaitingReceipt,
            ));
            let decision = io
                .fresh(request, |_| SaveOperationId::generate(), false)
                .await;
            if matches!(
                decision,
                Recovery::AwaitingReceipt { .. } | Recovery::Indeterminate { .. }
            ) {
                return self.recover_baseline(baseline).await;
            }
            baseline.unresolved = None;
            let receipt = decision.into_result()?;
            baseline.revision = Some(receipt.revision);
            Ok(receipt)
        })
    }

    async fn recover_baseline(
        &self,
        baseline: &mut BlockingBaseline,
    ) -> Result<SaveCommitReceipt, SaveError> {
        let (request, _, cause) = baseline.unresolved.as_mut().expect("pending save request");
        let decision = CommitIo::new(&self.backend, self.backend.supports_direct_blocking())
            .resume(request, true)
            .await;
        match &decision {
            Recovery::Committed(receipt) => {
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
            Recovery::DefinitivelyRejected(_) => baseline.unresolved = None,
            _ => *cause = decision.cause(),
        }
        decision.into_result()
    }
}

#[cfg(all(test, any(unix, windows)))]
#[test]
fn blocking_residency_preserves_observed_incarnations_and_bounds_probes() {
    use crate::{MemorySaveBackend, memory_tests::Progress};
    let store = SaveStore::with_backend(MemorySaveBackend::default());
    let value = Progress { checkpoint: 1 };
    for i in 0..4096 {
        let key = format!("slot{i}");
        assert!(matches!(
            store.load::<Progress>(&key),
            Err(SaveError::NotFound(_))
        ));
    }
    assert!(matches!(
        store.load::<Progress>("overflow"),
        Err(SaveError::BaselineLimit)
    ));
    store.backend().wipe().unwrap();
    assert!(matches!(
        store.save("slot0", &value),
        Err(SaveError::Conflict { .. })
    ));
    for i in 0..4096 {
        store.release_baseline(&format!("slot{i}")).unwrap();
    }
    for i in 0..2048 {
        let key = format!("deleted{i}");
        store.delete(&key).unwrap();
        assert!(matches!(
            store.load::<Progress>(&key),
            Err(SaveError::NotFound(_))
        ));
        store.release_baseline(&key).unwrap();
        let lease = store
            .slot_baseline(&SaveSlotKey::new(&key).unwrap())
            .unwrap();
        assert!(matches!(
            store.release_baseline(&key),
            Err(SaveError::SlotBusy)
        ));
        drop(lease);
        assert!(store.blocking_baselines.lock().unwrap().is_empty());
    }
}

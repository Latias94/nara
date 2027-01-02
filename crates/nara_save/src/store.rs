#[cfg(any(unix, windows))]
use std::sync::{Arc, Mutex};
use std::{
    any::{Any, TypeId},
    collections::BTreeMap,
};

use nara_reflect::Schema;

use super::{
    SaveBackend, SaveCommitReceipt, SaveCommitRequest, SaveError, SaveLimits, SaveLocation,
    SaveMutation, SaveOperationId, SaveRevision, SaveSlotKey,
    wire::{self, SaveFile, SaveSchema},
};

// One fresh ID beyond the full receipt window suffices for a sequential allocator.
pub(crate) const ID_RETRIES: usize = crate::record::RECEIPT_LIMIT;

mod loaded;
use loaded::MigrationCandidate;
pub use loaded::{LoadedSave, LoadedSaveSlot, VerifiedExport};

#[cfg(any(unix, windows))]
mod blocking;
#[cfg(any(unix, windows))]
use blocking::Reservation;
#[cfg(any(unix, windows))]
mod turn;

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

    pub(crate) async fn load_raw(
        &self,
        key: &SaveSlotKey,
    ) -> Result<Option<LoadedSaveSlot>, SaveError> {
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

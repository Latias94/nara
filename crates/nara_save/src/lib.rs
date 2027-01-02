//! Explicit checkpoint commits for game-defined NSAV v1 snapshots.
//!
//! A load establishes a baseline. Pass that revision and a fresh operation ID on commit.
//! After an indeterminate commit, inspect that ID before deciding how to proceed.

use std::{borrow::Borrow, fmt, future::Future, pin::Pin, str::FromStr};
#[cfg(any(unix, windows))]
use std::{io, path::PathBuf};

use nara_core::vfs::VfsPath;
use nara_reflect::ComponentCodecError;

mod backup;
#[cfg(any(unix, windows))]
mod file;
#[cfg(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"))]
mod indexed_db;
pub mod manager;
mod memory;
mod migration;
mod record;
#[cfg(any(
    all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"),
    all(test, not(target_arch = "wasm32"))
))]
mod resilient_web;
mod settings;
mod slot_class;
mod snapshot;
mod store;
mod wire;

pub use backup::{RecoveredSave, RollingBackupPolicy};
#[cfg(any(unix, windows))]
pub use file::FileSaveBackend;
#[cfg(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"))]
pub use indexed_db::IndexedDbSaveBackend;
pub use manager::{
    ManagedImportPolicy, ManagedImportRequest, ManagedImportStatus, SaveCloseOutcome, SaveFailure,
    SaveLifecycleEvent, SaveManager, SaveManagerConfig, SaveReadiness,
};
pub use memory::{MemorySaveBackend, MemorySaveFault};
pub use migration::{
    MigrationError, MigrationOutcome, MigrationReport, SaveMigrationChain, SaveMigrationStep,
};
pub use record::{PreparedSaveCommit, SaveSlotRecord, VerifiedSavePrimary};
#[cfg(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"))]
pub use resilient_web::{
    ResilientWebSaveBackend, WebSaveBackendKind, WebSaveInstallError, WebSaveStatus,
    install_web_save_backend,
};
pub use settings::{
    EffectiveSetting, SettingClampReason, SettingConstraint, SettingDescriptor, SettingValue,
    SettingsError, SettingsGroup, SettingsLayer, SettingsRegistry, SettingsSnapshot,
};
pub use slot_class::{SaveSlotClass, ScopedSlotId, list_by_class};
pub use snapshot::{
    SnapshotRecord, SnapshotRecords, decode_typed_snapshot, decode_typed_snapshot_with_limits,
    round_trip_typed_snapshot,
};
pub use store::{LoadedSave, LoadedSaveSlot, SaveRecoveryCause, SaveStore, VerifiedExport};
pub use wire::{
    DEFAULT_MAX_COLLECTION_ELEMENTS, DEFAULT_MAX_PAYLOAD_BYTES, HARD_MAX_COLLECTION_ELEMENTS,
    HARD_MAX_PAYLOAD_BYTES, MAX_SAVE_BYTES, SaveLimits,
};

/// Snapshot storage and platform save-slot management.
pub mod prelude {
    pub use crate::manager::{
        LastWriteWins, ManagedSaveSlot, RegisterSaveSlotError, ReplacedSaveSlot, SaveAppExt,
        SaveCloseOutcome, SaveFailure, SaveLifecycleEvent, SaveManager, SaveManagerConfig,
        SaveMerge, SavePersistence, SavePlugin, SaveReadiness, SaveRequestState, SaveSlotStatus,
        SaveStorageIdentity,
    };
    pub use crate::settings::*;
    #[cfg(any(unix, windows))]
    pub use crate::{FileSaveBackend, manager::DesktopSaveSlot};
    #[cfg(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"))]
    pub use crate::{
        IndexedDbSaveBackend,
        manager::{WebSaveSlot, notify_web_save_status},
    };
    pub use crate::{
        LoadedSave, SaveBackend, SaveCommitReceipt, SaveError, SaveLimits, SaveRevision,
        SaveSlotKey, SaveStore, SnapshotRecord, SnapshotRecords, decode_typed_snapshot,
        round_trip_typed_snapshot,
    };
    pub use crate::{
        ManagedImportPolicy, ManagedImportRequest, ManagedImportStatus, VerifiedExport,
        decode_typed_snapshot_with_limits,
    };
    pub use crate::{
        MigrationError, MigrationOutcome, MigrationReport, RecoveredSave, RollingBackupPolicy,
        SaveMigrationChain, SaveMigrationStep, SaveRecoverySource, SaveSlotClass, ScopedSlotId,
        list_by_class,
    };
}

#[cfg(not(target_arch = "wasm32"))]
pub type SaveFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
#[cfg(target_arch = "wasm32")]
pub type SaveFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// A portable slot name within the backend's application namespace.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SaveSlotKey(String);

impl SaveSlotKey {
    /// Accepts a portable name or a canonical [ScopedSlotId]. Names contain
    /// up to 246 ASCII letters, digits, underscores, and hyphens.
    /// Windows device names are reserved on every platform.
    pub fn new(slot: &str) -> Result<Self, SaveError> {
        if slot.contains('/') {
            return slot.parse::<ScopedSlotId>().map(Into::into);
        }
        Self::component(slot)
    }

    fn component(slot: &str) -> Result<Self, SaveError> {
        Self::validate_component(slot)?;
        Ok(Self(slot.to_owned()))
    }

    fn validate_component(slot: &str) -> Result<(), SaveError> {
        if slot.len() > 246 || !is_portable_id(slot, b"_-") {
            return Err(SaveError::InvalidSlot(slot.to_owned()));
        }
        Ok(())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn location(&self) -> SaveLocation {
        SaveLocation::Slot(self.0.clone())
    }
}

impl fmt::Display for SaveSlotKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.as_str(), formatter)
    }
}

impl FromStr for SaveSlotKey {
    type Err = SaveError;

    fn from_str(slot: &str) -> Result<Self, Self::Err> {
        Self::new(slot)
    }
}

impl TryFrom<&str> for SaveSlotKey {
    type Error = SaveError;

    fn try_from(slot: &str) -> Result<Self, Self::Error> {
        Self::new(slot)
    }
}

impl AsRef<str> for SaveSlotKey {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Borrow<str> for SaveSlotKey {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SaveRevision {
    pub incarnation: u64,
    pub revision: u64,
}

/// Caller-chosen identity of a single attempted commit. Use a fresh ID for each new mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SaveOperationId(pub u128);

impl SaveOperationId {
    #[cfg(any(unix, windows))]
    pub fn generate() -> Result<Self, SaveError> {
        nara_core::identity::try_uuid_v7()
            .map(|uuid| Self(uuid.as_u128()))
            .map_err(|error| SaveError::Backend {
                location: SaveLocation::Slot("operation ID".into()),
                message: error.to_string(),
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveRecoverySource {
    Primary,
    /// One-based generation, newest first. The embedded replica is generation one.
    Backup(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveDurability {
    /// The platform confirmed a strict flush policy for the commit.
    Strict,
    Relaxed,
    Unknown,
    Volatile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SavePersistence {
    /// Raw backend cross-session capabilities.
    Persistent,
    Ephemeral,
    Unknown,
    /// Effective manager states, accounting for all registered slots.
    Durable,
    SessionOnly,
    ReadOnly,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SaveCapabilities {
    /// The backend supports writes. Individual writes can still be denied by the platform.
    pub writable: bool,
    /// The backend's advertised policy. A receipt reports the policy for that commit.
    pub durability: SaveDurability,
    pub cross_session_persistence: SavePersistence,
}

#[derive(Debug, Clone)]
pub enum SaveMutation {
    Put(Vec<u8>),
    Delete,
}

#[derive(Debug, Clone)]
pub struct SaveCommitRequest {
    limits: SaveLimits,
    pub key: SaveSlotKey,
    /// `None` explicitly creates a never-written slot without an incarnation check.
    /// Revision zero binds a never-written slot to an observed storage incarnation.
    /// A tombstone always has a positive revision.
    pub expected_revision: Option<SaveRevision>,
    pub operation_id: SaveOperationId,
    pub mutation: SaveMutation,
    /// The verified source snapshot to keep as the backup after a typed schema migration.
    migration_evidence: Option<Box<record::MigrationEvidence>>,
    typed: Option<Box<record::TypedPayload>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SaveCommitReceipt {
    pub operation_id: SaveOperationId,
    pub revision: SaveRevision,
    pub durability: SaveDurability,
}

/// Transactional storage for NSAV copies and slot metadata.
///
/// A commit publishes the copies, revision, and receipt together. A successful receipt
/// acknowledges publication. Dropping an in-flight future need not cancel publication.
pub trait SaveBackend {
    /// Native backends can perform the complete operation directly on an I/O worker.
    #[cfg(any(unix, windows))]
    fn supports_direct_blocking(&self) -> bool {
        false
    }

    /// Configure storage reads on this handle before allocating or copying slot data.
    /// Backends with no buffered reads may use the default implementation.
    fn set_limits(&mut self, _limits: SaveLimits) {}

    fn capabilities(&self) -> SaveCapabilities;

    /// Durable namespace and role, if this backend has a platform identity.
    #[cfg(any(unix, windows))]
    fn storage_coordinates(&self) -> Option<(&str, &str)> {
        None
    }

    /// Verify initial access when opening a managed store. A read-only backend
    /// can also advertise its capabilities and let the session open read-only.
    #[cfg(any(unix, windows))]
    fn verify_access(&self) -> Result<(), SaveError> {
        Ok(())
    }

    /// Stable backend kind identifier used in [`manager::SaveStorageIdentity`].
    fn backend_name(&self) -> &'static str {
        "custom"
    }

    /// An empty slot can carry revision zero when its storage incarnation is known.
    /// `None` means no slot and no observed incarnation. A tombstone has a positive revision.
    fn load_slot<'a>(
        &'a self,
        key: &'a SaveSlotKey,
    ) -> SaveFuture<'a, Result<Option<LoadedSaveSlot>, SaveError>>;

    /// External generations in addition to the transactional embedded replica.
    fn rolling_backup_policy(&self) -> RollingBackupPolicy {
        RollingBackupPolicy::new(0)
    }

    /// Read one external generation by its one-based index. The recovery reader
    /// verifies the NSAV envelope before returning it to the caller.
    fn load_backup<'a>(
        &'a self,
        _key: &'a SaveSlotKey,
        _index: usize,
    ) -> SaveFuture<'a, Result<Option<Vec<u8>>, SaveError>> {
        Box::pin(async { Ok(None) })
    }

    /// Read a verified NSAV envelope, trying intact backups on corruption only.
    fn load_with_recovery<'a>(
        &'a self,
        key: &'a SaveSlotKey,
    ) -> SaveFuture<'a, Result<RecoveredSave, SaveError>>
    where
        Self: Sync,
    {
        Box::pin(backup::recover(self, key, None, move |bytes, limits| {
            backup::envelope(key, bytes, limits)
        }))
    }

    fn commit(
        &self,
        request: SaveCommitRequest,
    ) -> SaveFuture<'_, Result<SaveCommitReceipt, SaveError>>;

    /// Looks up a recent receipt by ID. Absence is inconclusive after eviction, a storage wipe,
    /// or while the original operation is still in flight.
    /// Return `ReceiptPresentButUnconfirmed` when the receipt exists but its durability cannot
    /// yet be confirmed.
    fn inspect_operation<'a>(
        &'a self,
        key: &'a SaveSlotKey,
        operation_id: SaveOperationId,
    ) -> SaveFuture<'a, Result<Option<SaveCommitReceipt>, SaveError>>;

    /// Executes [`Self::load_slot`] synchronously on the caller's thread when supported,
    /// avoiding re-entering the I/O task pool from blocking callers.
    #[cfg(any(unix, windows))]
    fn load_slot_blocking(&self, key: &SaveSlotKey) -> Result<Option<LoadedSaveSlot>, SaveError> {
        wait_for_io(self.load_slot(key))
    }

    /// Executes [`Self::commit`] synchronously on the caller's thread when supported.
    #[cfg(any(unix, windows))]
    fn commit_blocking(&self, request: SaveCommitRequest) -> Result<SaveCommitReceipt, SaveError> {
        wait_for_io(self.commit(request))
    }

    /// Executes [`Self::inspect_operation`] synchronously on the caller's thread when supported.
    #[cfg(any(unix, windows))]
    fn inspect_operation_blocking(
        &self,
        key: &SaveSlotKey,
        operation_id: SaveOperationId,
    ) -> Result<Option<SaveCommitReceipt>, SaveError> {
        wait_for_io(self.inspect_operation(key, operation_id))
    }
}

/// A logical storage key or a filesystem path used in save diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SaveLocation {
    Slot(String),
    #[cfg(any(unix, windows))]
    File(PathBuf),
}

impl fmt::Display for SaveLocation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Slot(key) => formatter.write_str(key),
            #[cfg(any(unix, windows))]
            Self::File(path) => path.display().fmt(formatter),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[cfg_attr(target_arch = "wasm32", derive(Clone))]
#[non_exhaustive]
pub enum SaveError {
    #[error("invalid save slot {0:?}")]
    InvalidSlot(String),
    #[error("invalid save application ID {0:?}")]
    InvalidAppId(String),
    #[error("save namespace {actual:?} does not match the manager namespace {expected:?}")]
    WrongNamespace { expected: String, actual: String },
    #[error("save slot {slot:?} requires role {expected:?}, requested {actual:?}")]
    WrongSlotRole {
        slot: String,
        expected: String,
        actual: String,
    },
    #[error("save slot {0:?} is already registered")]
    SlotAlreadyRegistered(String),
    #[error("the platform user data directory could not be determined")]
    UserDataDirectoryUnavailable,
    #[error("save at {0} does not exist")]
    NotFound(SaveLocation),
    #[error("save revision conflict (current: {current_revision:?})")]
    Conflict {
        current_revision: Option<SaveRevision>,
    },
    #[error(
        "the save snapshot at {revision:?} is quarantined until storage publishes a new revision"
    )]
    Quarantined { revision: SaveRevision },
    #[error("save revision counter exhausted")]
    RevisionExhausted,
    #[error("operation {0:?} already committed; inspect its receipt")]
    OperationAlreadyCommitted(SaveOperationId),
    #[error("managed save slot is busy or has no verified baseline")]
    SlotBusy,
    #[error("blocking save baseline limit reached, release an idle slot")]
    BaselineLimit,
    #[error("blocking save recovery capacity exhausted, recover a pending slot")]
    RecoveryLimit,
    #[error("save admission closed")]
    Closing,

    #[error("save transaction aborted")]
    Aborted,
    #[error("save storage quota exceeded")]
    QuotaExceeded {
        required_bytes: Option<u64>,
        available_bytes: Option<u64>,
    },
    #[error("save storage permission denied")]
    PermissionDenied,
    #[error("save database open blocked by another connection")]
    Blocked,
    #[error("save database initialization timed out")]
    InitializationTimedOut,
    #[error("save database version changed")]
    VersionChange,
    #[error("save database was created by a newer version of the application")]
    UnsupportedDatabaseVersion,
    #[error("outcome of save operation {operation_id:?} is indeterminate")]
    Indeterminate { operation_id: SaveOperationId },
    #[error("receipt for save operation {operation_id:?} is present but unconfirmed")]
    ReceiptPresentButUnconfirmed { operation_id: SaveOperationId },
    #[cfg(any(unix, windows))]
    #[error("save path {} has an unexpected filesystem entry", .0.display())]
    UnsafePath(PathBuf),
    #[cfg(any(unix, windows))]
    #[error("could not access save path {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("could not access save storage at {location}: {message}")]
    Backend {
        location: SaveLocation,
        message: String,
    },
    #[error("corrupt save at {path}: {reason}")]
    Corrupt {
        path: SaveLocation,
        reason: &'static str,
    },
    #[error("unsupported NSAV format version {0}")]
    UnsupportedFormatVersion(u16),
    #[error("unsupported NSAV flags {flags:#010x}")]
    UnsupportedFlags { flags: u32 },
    #[error("unsupported save container version {0}")]
    UnsupportedContainerVersion(u16),
    #[error("save limits exceed the hard payload or collection ceiling")]
    InvalidLimits,
    #[error("save payload of {0} bytes exceeds the configured limit")]
    PayloadTooLarge(usize),
    #[error("save container at {0} exceeds the configured size limit")]
    ContainerTooLarge(SaveLocation),
    #[error("save collection budget exceeded at {path}: {source}")]
    ElementBudgetExceeded {
        path: SaveLocation,
        #[source]
        source: ComponentCodecError,
    },
    #[error("schema version {0} is outside the NSAV range of 1..=65535")]
    InvalidSchemaVersion(u32),
    #[error("snapshot record at index {0} does not have a strictly increasing ID")]
    InvalidRecordOrder(usize),
    #[error("save schema version {found} does not match expected version {expected}")]
    SchemaVersionMismatch { expected: u16, found: u16 },
    #[error("save schema hash does not match the requested Postcard schema")]
    SchemaHashMismatch,
    #[error("save schema or Postcard encoder failed: {0}")]
    Codec(#[from] ComponentCodecError),
    #[error("invalid Postcard payload at {path}: {source}")]
    Decode {
        path: SaveLocation,
        #[source]
        source: ComponentCodecError,
    },
    #[error("save migration failed: {0}")]
    Migration(String),
    #[error(transparent)]
    MigrationChain(#[from] MigrationError),
}

fn normalize_app_id(app: &str) -> Result<String, SaveError> {
    if app.len() > 246 || !is_portable_id(app, b"_-.") {
        return Err(SaveError::InvalidAppId(app.to_owned()));
    }
    Ok(app.to_ascii_lowercase())
}

fn is_portable_id(value: &str, punctuation: &[u8]) -> bool {
    !value.starts_with('.')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || punctuation.contains(&byte))
        && VfsPath::new(value).is_ok()
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod memory_tests;
#[cfg(all(test, any(unix, windows)))]
mod tests;

// Bevy scopes also drive the global executor on the waiting thread. An async-only
// backend may itself submit to io_pool even when all of its workers are flushing.
#[cfg(any(unix, windows))]
fn wait_for_io<T: Send + 'static>(future: impl Future<Output = T> + Send) -> T {
    nara_app::tasks::io_pool()
        .scope(|scope| scope.spawn(future))
        .pop()
        .expect("one scoped save operation")
}

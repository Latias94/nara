//! Read-only recovery. An older snapshot never establishes a new CAS baseline.
use crate::{
    SaveBackend, SaveError, SaveLimits, SaveMigrationChain, SaveRecoverySource, SaveSlotKey,
    SaveStore,
    migration::Candidate,
    wire::{SaveFile, SaveSchema},
};
use nara_reflect::Schema;

/// Number of external desktop generations. Zero disables rolling backups.
/// Values above [Self::MAX_BACKUPS] are capped, including struct literals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RollingBackupPolicy {
    pub max_backups: usize,
}

impl RollingBackupPolicy {
    pub const MAX_BACKUPS: usize = 16;
    pub fn new(max_backups: usize) -> Self {
        Self {
            max_backups: max_backups.min(Self::MAX_BACKUPS),
        }
    }
}

impl Default for RollingBackupPolicy {
    fn default() -> Self {
        Self::new(3)
    }
}

/// Backend reads return a portable, verified NSAV envelope. Store and manager
/// reads return the decoded game value. Neither operation repairs storage.
#[derive(Debug)]
pub struct RecoveredSave<T = Vec<u8>> {
    pub payload: T,
    pub source: SaveRecoverySource,
    pub primary_error: Option<SaveError>,
}

fn damaged_primary(error: &SaveError) -> bool {
    matches!(error, SaveError::Corrupt { .. } | SaveError::Decode { .. })
}

// A historical generation may be from another schema or storage policy.
// Filesystem failures must remain visible to the caller.
pub(crate) fn unusable_backup(error: &SaveError) -> bool {
    damaged_primary(error)
        || matches!(
            error,
            SaveError::ContainerTooLarge(_)
                | SaveError::PayloadTooLarge(_)
                | SaveError::ElementBudgetExceeded { .. }
                | SaveError::UnsupportedFormatVersion(_)
                | SaveError::UnsupportedFlags { .. }
                | SaveError::SchemaVersionMismatch { .. }
                | SaveError::SchemaHashMismatch
                | SaveError::MigrationChain(
                    crate::MigrationError::NewerThanSupported { .. }
                        | crate::MigrationError::PayloadTooLarge { .. }
                )
        )
}

pub(crate) async fn recover<B: SaveBackend + ?Sized, T>(
    backend: &B,
    key: &SaveSlotKey,
    limits: Option<SaveLimits>,
    decode: impl Fn(&[u8], SaveLimits) -> Result<T, SaveError>,
) -> Result<RecoveredSave<T>, SaveError> {
    let (embedded, primary_error, limits) = match backend.load_slot(key).await {
        Ok(Some(slot)) if slot.is_empty() || slot.is_tombstone() => {
            return Err(SaveError::NotFound(key.location()));
        }
        Ok(Some(slot)) => {
            let limits = limits.unwrap_or(slot.limits);
            let primary = slot
                .primary()
                .ok_or_else(|| SaveError::NotFound(key.location()))
                .and_then(|bytes| decode(bytes, limits));
            match primary {
                Ok(payload) => {
                    return Ok(RecoveredSave {
                        payload,
                        source: SaveRecoverySource::Primary,
                        primary_error: None,
                    });
                }
                Err(error) if damaged_primary(&error) => (slot.into_backup(), error, limits),
                Err(error) => return Err(error),
            }
        }
        Ok(None) | Err(SaveError::NotFound(_)) => return Err(SaveError::NotFound(key.location())),
        Err(error) if damaged_primary(&error) => (None, error, limits.unwrap_or_default()),
        Err(error) => return Err(error),
    };
    let count = backend
        .rolling_backup_policy()
        .max_backups
        .min(RollingBackupPolicy::MAX_BACKUPS);
    // The embedded replica publishes atomically with the primary. Sidecars can
    // still describe the previous commit after an interruption.
    let mut embedded = embedded;
    for index in 0..=count {
        let bytes = if index == 0 {
            embedded.take()
        } else {
            match backend.load_backup(key, index).await {
                Ok(bytes) => bytes,
                Err(SaveError::NotFound(_)) => continue,
                Err(error) if unusable_backup(&error) => continue,
                Err(error) => return Err(error),
            }
        };
        let Some(bytes) = bytes else { continue };
        match decode(&bytes, limits) {
            Ok(payload) => {
                return Ok(RecoveredSave {
                    payload,
                    source: SaveRecoverySource::Backup(index.max(1)),
                    primary_error: Some(primary_error),
                });
            }
            Err(error) if unusable_backup(&error) => continue,
            Err(error) => return Err(error),
        }
    }
    Err(primary_error)
}

pub(crate) fn envelope(
    key: &SaveSlotKey,
    bytes: &[u8],
    limits: SaveLimits,
) -> Result<Vec<u8>, SaveError> {
    SaveFile::parse_with_limits(bytes, limits, || key.location())?;
    Ok(bytes.to_vec())
}

impl<B: SaveBackend + Sync> SaveStore<B> {
    /// Read without updating any blocking session or accepting a stale revision for writes.
    pub async fn load_with_recovery_async<T: Schema>(
        &self,
        key: &SaveSlotKey,
    ) -> Result<RecoveredSave<T>, SaveError> {
        self.recover_typed(key, None).await
    }

    /// Recover a typed snapshot, upgrading historical envelopes in memory only.
    pub async fn load_with_recovery_and_chain_async<T: Schema>(
        &self,
        key: &SaveSlotKey,
        chain: &SaveMigrationChain,
    ) -> Result<RecoveredSave<T>, SaveError> {
        self.recover_typed(key, Some(chain)).await
    }

    async fn recover_typed<T: Schema>(
        &self,
        key: &SaveSlotKey,
        chain: Option<&SaveMigrationChain>,
    ) -> Result<RecoveredSave<T>, SaveError> {
        let schema = SaveSchema::of::<T>()?;
        let location = key.location();
        recover(self.backend(), key, Some(self.limits()), |bytes, limits| {
            let file = SaveFile::parse_with_limits(bytes, limits, || location.clone())?;
            if let Some(chain) = chain {
                let candidate = Candidate::select(file, schema, limits, &location)?;
                return candidate
                    .decode(chain, u32::from(schema.version), limits, &location)
                    .map(|(value, _)| value);
            }
            file.decode_with_limits(schema, limits, || location.clone())
        })
        .await
    }

    #[cfg(any(unix, windows))]
    pub fn load_with_recovery_and_chain<T: Schema>(
        &self,
        slot: &str,
        chain: &SaveMigrationChain,
    ) -> Result<RecoveredSave<T>, SaveError> {
        crate::wait_for_io(self.load_with_recovery_and_chain_async(&SaveSlotKey::new(slot)?, chain))
    }

    #[cfg(any(unix, windows))]
    pub fn load_with_recovery<T: Schema>(&self, slot: &str) -> Result<RecoveredSave<T>, SaveError> {
        crate::wait_for_io(self.load_with_recovery_async(&SaveSlotKey::new(slot)?))
    }
}

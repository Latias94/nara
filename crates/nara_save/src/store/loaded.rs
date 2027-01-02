use crate::{
    SaveCapabilities, SaveCommitRequest, SaveError, SaveLimits, SaveLocation, SaveOperationId,
    SaveRecoverySource, SaveRevision, SaveSlotKey,
    record::MigrationEvidence,
    wire::{SaveFile, SaveSchema},
};
use nara_reflect::Schema;

/// The raw copies and the baseline of a slot, including tombstones.
#[derive(Debug)]
pub struct LoadedSaveSlot {
    pub(crate) limits: SaveLimits,
    pub revision: SaveRevision,
    pub capabilities: SaveCapabilities,
    primary: Option<Vec<u8>>,
    backup: Option<Vec<u8>>,
    pub(crate) location: SaveLocation,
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
            SaveRecoverySource::Backup(_) => self.backup,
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

    pub(crate) fn into_backup(self) -> Option<Vec<u8>> {
        self.backup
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

    pub(crate) fn decode_with_schema<T: Schema>(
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

    pub(crate) fn migration_request_with_schema<T: Schema, Old: Schema>(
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
        self.prepare_migration(key, operation_id, value, schema, source)
            .map(Some)
    }

    pub(crate) fn prepare_migration<T: Schema>(
        self,
        key: SaveSlotKey,
        operation_id: SaveOperationId,
        value: T,
        schema: SaveSchema,
        source: SaveRecoverySource,
    ) -> Result<SaveCommitRequest, SaveError> {
        let primary = self.primary().map(blake3::hash);
        let bytes = match source {
            SaveRecoverySource::Primary => self.primary,
            SaveRecoverySource::Backup(_) => self.backup,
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
    }

    pub(crate) fn select_copy<'a, T>(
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
                read(backup).map(|value| Some((value, SaveRecoverySource::Backup(1))))
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn select_typed_migration<T: Schema, Old: Schema>(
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

    pub(super) fn finish_migration<T, Old>(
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
            Some((value, source)) => (Some(value), matches!(source, SaveRecoverySource::Backup(_))),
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
            Some(((), SaveRecoverySource::Backup(_))) => self.backup,
            None => None,
        })
    }
}

type SelectedCopy<T> = Option<(T, SaveRecoverySource)>;

pub(super) enum MigrationCandidate<T, Old> {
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

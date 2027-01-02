//! Forward-only migrations of game payloads. The NSAV format version stays fixed.
use crate::{
    LoadedSaveSlot, SaveBackend, SaveCommitReceipt, SaveCommitRequest, SaveError, SaveLimits,
    SaveLocation, SaveOperationId, SaveRecoverySource, SaveSlotKey, SaveStore,
    wire::{SaveFile, SaveSchema},
};
use nara_reflect::Schema;
use std::collections::{BTreeMap, btree_map::Entry};

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum MigrationError {
    #[error("save version {found} is newer than supported version {supported}")]
    NewerThanSupported { found: u32, supported: u32 },
    #[error("migration {from_version} -> {to_version} must advance the version")]
    InvalidStep { from_version: u32, to_version: u32 },
    #[error("duplicate migration from version {from_version}")]
    DuplicateStep { from_version: u32 },
    #[error("no migration from version {from_version} to reach {target_version}")]
    Gap {
        from_version: u32,
        target_version: u32,
    },
    #[error("migration exceeds the limit of {limit} steps")]
    StepLimit { limit: usize },
    #[error("migration {from_version} -> {to_version} failed: {message}")]
    StepFailed {
        from_version: u32,
        to_version: u32,
        message: String,
    },
    #[error("migration payload of {size} bytes exceeds the limit of {limit}")]
    PayloadTooLarge { size: usize, limit: usize },
}

type Transform = dyn Fn(Vec<u8>) -> Result<Vec<u8>, SaveError> + Send + Sync;

/// A deterministic transform of Postcard bytes. The game validates the historical
/// payload in the transform. Do not perform I/O or commit side effects here.
pub struct SaveMigrationStep {
    from_version: u32,
    to_version: u32,
    transform: Box<Transform>,
}

impl SaveMigrationStep {
    pub fn new(
        from_version: u32,
        to_version: u32,
        transform: impl Fn(Vec<u8>) -> Result<Vec<u8>, SaveError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            from_version,
            to_version,
            transform: Box::new(transform),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationOutcome {
    pub payload: Vec<u8>,
    pub from_version: u32,
    pub to_version: u32,
    pub steps_applied: Vec<(u32, u32)>,
}

/// The typed result of reading a checkpoint through a migration chain.
#[derive(Debug)]
pub struct MigrationReport<T> {
    pub loaded: crate::LoadedSave<T>,
    pub from_version: u32,
    pub to_version: u32,
    pub steps_applied: Vec<(u32, u32)>,
}

#[derive(Default)]
pub struct SaveMigrationChain {
    steps: BTreeMap<u32, SaveMigrationStep>,
}

impl SaveMigrationChain {
    pub const MAX_STEPS: usize = 256;

    pub fn new() -> Self {
        Self::default()
    }

    /// Register in any order. Directed edges may skip versions. Use
    /// [Self::validate_coverage] to check every supported starting version.
    pub fn register(&mut self, step: SaveMigrationStep) -> Result<(), MigrationError> {
        let SaveMigrationStep {
            from_version,
            to_version,
            ..
        } = step;
        if to_version <= from_version {
            return Err(MigrationError::InvalidStep {
                from_version,
                to_version,
            });
        }
        let Entry::Vacant(entry) = self.steps.entry(from_version) else {
            return Err(MigrationError::DuplicateStep { from_version });
        };
        entry.insert(step);
        Ok(())
    }

    fn path(
        &self,
        mut version: u32,
        target_version: u32,
    ) -> Result<Vec<&SaveMigrationStep>, MigrationError> {
        if version > target_version {
            return Err(MigrationError::NewerThanSupported {
                found: version,
                supported: target_version,
            });
        }
        let mut path = Vec::new();
        while version < target_version {
            if path.len() == Self::MAX_STEPS {
                return Err(MigrationError::StepLimit {
                    limit: Self::MAX_STEPS,
                });
            }
            let step = self
                .steps
                .get(&version)
                .filter(|step| step.to_version <= target_version)
                .ok_or(MigrationError::Gap {
                    from_version: version,
                    target_version,
                })?;
            path.push(step);
            version = step.to_version;
        }
        Ok(path)
    }

    /// Verify every path without executing game code, including versions bypassed by a jump.
    pub fn validate_coverage(
        &self,
        min_version: u32,
        target_version: u32,
    ) -> Result<(), MigrationError> {
        self.path(min_version, target_version)?;
        for version in min_version.saturating_add(1)..target_version {
            self.path(version, target_version)?;
        }
        Ok(())
    }

    pub fn migrate(
        &self,
        version: u32,
        payload: Vec<u8>,
        target_version: u32,
    ) -> Result<MigrationOutcome, MigrationError> {
        self.run(
            version,
            payload,
            target_version,
            crate::HARD_MAX_PAYLOAD_BYTES,
        )
    }

    fn run(
        &self,
        version: u32,
        mut payload: Vec<u8>,
        target_version: u32,
        limit: usize,
    ) -> Result<MigrationOutcome, MigrationError> {
        let path = self.path(version, target_version)?;
        let check = |size| {
            if size > limit {
                Err(MigrationError::PayloadTooLarge { size, limit })
            } else {
                Ok(())
            }
        };
        check(payload.len())?;
        let mut steps_applied = Vec::with_capacity(path.len());
        for step in path {
            payload = (step.transform)(payload).map_err(|error| MigrationError::StepFailed {
                from_version: step.from_version,
                to_version: step.to_version,
                message: error.to_string(),
            })?;
            check(payload.len())?;
            steps_applied.push((step.from_version, step.to_version));
        }
        Ok(MigrationOutcome {
            payload,
            from_version: version,
            to_version: target_version,
            steps_applied,
        })
    }
}

// Select an envelope before running game transforms. Ordinary slot reads must
// not invoke conversion twice when a transform produces undecodable output.
type DecodedMigration<T> = (T, Vec<(u32, u32)>);

pub(crate) enum Candidate<'a, T> {
    Current(T),
    Historical(SaveFile<'a>),
}

impl<'a, T: Schema> Candidate<'a, T> {
    pub(crate) fn select(
        file: SaveFile<'a>,
        schema: SaveSchema,
        limits: SaveLimits,
        location: &SaveLocation,
    ) -> Result<Self, SaveError> {
        if file.schema.version == schema.version {
            return file
                .decode_with_limits(schema, limits, || location.clone())
                .map(Self::Current);
        }
        if file.schema.version > schema.version {
            return Err(MigrationError::NewerThanSupported {
                found: file.schema.version.into(),
                supported: schema.version.into(),
            }
            .into());
        }
        Ok(Self::Historical(file))
    }

    pub(crate) fn decode(
        self,
        chain: &SaveMigrationChain,
        target: u32,
        limits: SaveLimits,
        location: &SaveLocation,
    ) -> Result<DecodedMigration<T>, SaveError> {
        match self {
            Self::Current(value) => Ok((value, Vec::new())),
            Self::Historical(file) => {
                let outcome = chain.run(
                    u32::from(file.schema.version),
                    file.payload().to_vec(),
                    target,
                    limits.max_payload_bytes,
                )?;
                let value =
                    SaveFile::decode_payload(&outcome.payload, limits, || location.clone())?;
                Ok((value, outcome.steps_applied))
            }
        }
    }
}

impl LoadedSaveSlot {
    /// Verify the source envelope before running any transform. Current snapshots
    /// still have to match the exact schema hash. Conversion never writes storage.
    pub fn decode_with_chain<T: Schema>(
        &self,
        chain: &SaveMigrationChain,
    ) -> Result<Option<MigrationReport<T>>, SaveError> {
        let schema = SaveSchema::of::<T>()?;
        let target = u32::from(schema.version);
        let selected = self.select_copy(true, |file| {
            Candidate::select(file, schema, self.limits, &self.location)
        })?;
        let Some((candidate, source)) = selected else {
            return Ok(None);
        };
        let (value, steps_applied) =
            candidate.decode(chain, target, self.limits, &self.location)?;
        Ok(Some(MigrationReport {
            loaded: crate::LoadedSave {
                value,
                revision: Some(self.revision),
                recovered: matches!(source, SaveRecoverySource::Backup(_)),
                capabilities: self.capabilities,
            },
            from_version: steps_applied.first().map_or(target, |edge| edge.0),
            to_version: target,
            steps_applied,
        }))
    }

    /// Prepare a single CAS migration with the exact selected source bytes. Keep
    /// the request to reconcile an indeterminate publication by operation ID.
    pub fn migration_chain_request<T: Schema>(
        self,
        key: SaveSlotKey,
        operation_id: SaveOperationId,
        chain: &SaveMigrationChain,
    ) -> Result<Option<SaveCommitRequest>, SaveError> {
        let Some(report) = self.decode_with_chain::<T>(chain)? else {
            return Ok(None);
        };
        if report.steps_applied.is_empty() {
            return Ok(None);
        }
        let source = if report.loaded.recovered {
            SaveRecoverySource::Backup(1)
        } else {
            SaveRecoverySource::Primary
        };
        self.prepare_migration(
            key,
            operation_id,
            report.loaded.value,
            SaveSchema::of::<T>()?,
            source,
        )
        .map(Some)
    }
}

impl<B: SaveBackend> SaveStore<B> {
    /// Commit the entire upgrade once, retaining the verified source as the
    /// embedded backup. Empty, deleted and current slots need no commit.
    pub async fn commit_with_chain_async<T: Schema>(
        &self,
        key: &SaveSlotKey,
        operation_id: SaveOperationId,
        chain: &SaveMigrationChain,
    ) -> Result<Option<SaveCommitReceipt>, SaveError> {
        let Some(slot) = self.load_raw(key).await? else {
            return Ok(None);
        };
        let Some(request) = slot.migration_chain_request::<T>(key.clone(), operation_id, chain)?
        else {
            return Ok(None);
        };
        self.backend().commit(request).await.map(Some)
    }

    pub async fn load_with_chain_async<T: Schema>(
        &self,
        key: &SaveSlotKey,
        chain: &SaveMigrationChain,
    ) -> Result<Option<MigrationReport<T>>, SaveError> {
        match self.load_raw(key).await? {
            Some(slot) => slot.decode_with_chain(chain),
            None => Ok(None),
        }
    }
}

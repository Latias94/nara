//! Player saves for game-defined Schema snapshots.
//!
//! The store owns the NSAV envelope, schema validation, migration, and backup recovery.
//! Implement [`SaveBackend`] with platform storage to reuse those rules. A browser backend
//! can use a namespaced `localStorage` key for each copy and an encoding for the NSAV bytes.

use std::{
    collections::BTreeMap,
    fmt,
    sync::{Mutex, PoisonError},
};
#[cfg(any(unix, windows))]
use std::{io, path::PathBuf};

use nara_core::vfs::AssetPath;
use nara_reflect::{ComponentCodecError, Schema};

#[cfg(any(unix, windows))]
mod file;
mod wire;

#[cfg(any(unix, windows))]
pub use file::FileSaveBackend;
pub use wire::MAX_SAVE_BYTES;
use wire::{SaveFile, SaveSchema};

const BACKUP_SUFFIX: &str = ".nsav.bak";
const MAX_SLOT_BYTES: usize = 255 - BACKUP_SUFFIX.len();

/// A validated portable name for a player save slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SaveSlotName<'a>(&'a str);

impl<'a> SaveSlotName<'a> {
    /// Accepts up to 246 bytes of ASCII letters, digits, underscores, and hyphens.
    /// Windows device names are reserved on every platform.
    pub fn new(slot: &'a str) -> Result<Self, SaveError> {
        if slot.len() > MAX_SLOT_BYTES || !is_portable_id(slot, b"_-") {
            return Err(SaveError::InvalidSlot(slot.to_owned()));
        }
        Ok(Self(slot))
    }

    pub const fn as_str(self) -> &'a str {
        self.0
    }
}

/// Selects one of the two independent copies of a save slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SaveCopy {
    Primary,
    Backup,
}

impl SaveCopy {
    /// Returns the conventional NSAV name for the given copy.
    pub fn file_name(self, slot: SaveSlotName<'_>) -> String {
        let suffix = match self {
            Self::Primary => ".nsav",
            Self::Backup => BACKUP_SUFFIX,
        };
        format!("{}{suffix}", slot.as_str())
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

/// Byte storage for the primary and backup copies of named save slots.
pub trait SaveBackend {
    /// Reads a complete copy. Report a missing copy as [`SaveError::NotFound`].
    /// Bound allocation for untrusted data to [`MAX_SAVE_BYTES`].
    fn read(&self, slot: SaveSlotName<'_>, copy: SaveCopy) -> Result<Vec<u8>, SaveError>;

    /// Replaces one copy atomically, keeping the old bytes if the write fails.
    fn write_atomic(
        &self,
        slot: SaveSlotName<'_>,
        copy: SaveCopy,
        bytes: &[u8],
    ) -> Result<(), SaveError>;

    /// Removes one copy. A missing copy is accepted.
    fn remove(&self, slot: SaveSlotName<'_>, copy: SaveCopy) -> Result<(), SaveError>;

    /// Checks that a copy is safe to replace, including when backup rotation skips writing it.
    fn check_replace(&self, _slot: SaveSlotName<'_>, _copy: SaveCopy) -> Result<(), SaveError> {
        Ok(())
    }

    /// Describes a copy in errors raised by the store.
    fn location(&self, slot: SaveSlotName<'_>, copy: SaveCopy) -> SaveLocation {
        SaveLocation::Slot(copy.file_name(slot))
    }
}

/// Keeps save copies in memory for the lifetime of the backend.
#[derive(Debug, Default)]
pub struct MemorySaveBackend {
    copies: Mutex<BTreeMap<String, Vec<u8>>>,
}

impl SaveBackend for MemorySaveBackend {
    fn read(&self, slot: SaveSlotName<'_>, copy: SaveCopy) -> Result<Vec<u8>, SaveError> {
        let key = copy.file_name(slot);
        self.copies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .cloned()
            .ok_or(SaveError::NotFound(SaveLocation::Slot(key)))
    }

    fn write_atomic(
        &self,
        slot: SaveSlotName<'_>,
        copy: SaveCopy,
        bytes: &[u8],
    ) -> Result<(), SaveError> {
        if bytes.len() > MAX_SAVE_BYTES {
            return Err(SaveError::PayloadTooLarge(bytes.len() - wire::HEADER_BYTES));
        }
        self.copies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(copy.file_name(slot), bytes.to_vec());
        Ok(())
    }

    fn remove(&self, slot: SaveSlotName<'_>, copy: SaveCopy) -> Result<(), SaveError> {
        self.copies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&copy.file_name(slot));
        Ok(())
    }
}

/// Stores player snapshots as NSAV bytes in a [`SaveBackend`].
///
/// Each copy is replaced atomically. Mutations through one store are serialized so the backup
/// records the previous usable snapshot. Coordinate separate stores that share storage.
#[derive(Debug)]
pub struct SaveStore<B> {
    backend: B,
    keep_backup: bool,
    writes: Mutex<()>,
}

/// The value loaded from a save slot and whether it came from the backup copy.
#[derive(Debug)]
pub struct LoadedSave<T> {
    pub value: T,
    pub recovered: bool,
}

impl<B: SaveBackend> SaveStore<B> {
    /// Uses the supplied backend with backup rotation enabled.
    #[must_use]
    pub const fn with_backend(backend: B) -> Self {
        Self {
            backend,
            keep_backup: true,
            writes: Mutex::new(()),
        }
    }

    /// Returns the underlying backend for direct access to the encoded copies.
    /// Coordinate raw mutations with other users of the store.
    pub const fn backend(&self) -> &B {
        &self.backend
    }

    /// Enables or disables saving a copy of the previous snapshot before each replacement.
    /// Existing backups remain available to [`Self::load_with_backup`].
    #[must_use]
    pub fn with_backup(mut self, enabled: bool) -> Self {
        self.keep_backup = enabled;
        self
    }

    /// Writes a snapshot after validating the slot name with [`SaveSlotName::new`].
    pub fn save<T: Schema>(&self, slot: &str, value: &T) -> Result<(), SaveError> {
        let slot = SaveSlotName::new(slot)?;
        let schema = SaveSchema::of::<T>()?;
        let bytes = wire::encode(schema, &value.encode_postcard()?)?;

        let _write = self.writes.lock().unwrap_or_else(PoisonError::into_inner);
        if self.keep_backup {
            self.backend.check_replace(slot, SaveCopy::Backup)?;
            match self.read_save(slot, SaveCopy::Primary) {
                Ok(previous)
                    if previous.schema != schema
                        || T::decode_postcard(previous.payload()).is_ok() =>
                {
                    self.backend
                        .write_atomic(slot, SaveCopy::Backup, &previous.bytes)?;
                }
                Ok(_) | Err(SaveError::NotFound(_) | SaveError::Corrupt { .. }) => {}
                Err(error) => return Err(error),
            }
        }
        self.backend.write_atomic(slot, SaveCopy::Primary, &bytes)
    }

    /// Reads the primary copy and requires an exact Postcard schema match.
    pub fn load<T: Schema>(&self, slot: &str) -> Result<T, SaveError> {
        let slot = SaveSlotName::new(slot)?;
        self.read_save(slot, SaveCopy::Primary)?
            .decode(SaveSchema::of::<T>()?, || {
                self.backend.location(slot, SaveCopy::Primary)
            })
    }

    /// Tries the backup when the primary copy is missing or corrupt.
    ///
    /// Recovery returns the backup value in memory. Both copies stay available for inspection
    /// or for a subsequent explicit save. A missing backup returns the primary error.
    pub fn load_with_backup<T: Schema>(&self, slot: &str) -> Result<LoadedSave<T>, SaveError> {
        let slot = SaveSlotName::new(slot)?;
        let schema = SaveSchema::of::<T>()?;
        let primary_error = match self
            .read_save(slot, SaveCopy::Primary)
            .and_then(|file| file.decode(schema, || self.backend.location(slot, SaveCopy::Primary)))
        {
            Ok(value) => {
                return Ok(LoadedSave {
                    value,
                    recovered: false,
                });
            }
            Err(
                error @ (SaveError::NotFound(_)
                | SaveError::Corrupt { .. }
                | SaveError::Decode { .. }),
            ) => error,
            Err(error) => return Err(error),
        };

        let file = match self.read_save(slot, SaveCopy::Backup) {
            Err(SaveError::NotFound(_)) => return Err(primary_error),
            result => result?,
        };
        let value = file.decode(schema, || self.backend.location(slot, SaveCopy::Backup))?;
        Ok(LoadedSave {
            value,
            recovered: true,
        })
    }

    /// Reads the primary copy and invokes `migrate` for a different schema version after
    /// validating the envelope. A same-version copy must match the current schema hash.
    /// Save the returned value explicitly to publish the migrated snapshot.
    pub fn load_with_migration<T: Schema>(
        &self,
        slot: &str,
        migrate: impl FnOnce(u16, &[u8]) -> Result<T, SaveError>,
    ) -> Result<T, SaveError> {
        let slot = SaveSlotName::new(slot)?;
        let file = self.read_save(slot, SaveCopy::Primary)?;
        let schema = SaveSchema::of::<T>()?;
        if file.schema.version != schema.version {
            migrate(file.schema.version, file.payload())
        } else {
            file.decode(schema, || self.backend.location(slot, SaveCopy::Primary))
        }
    }

    /// Removes both copies of a slot. A missing slot is accepted.
    /// The backup is removed first so a partial deletion keeps the primary loadable.
    pub fn delete(&self, slot: &str) -> Result<(), SaveError> {
        let slot = SaveSlotName::new(slot)?;
        let _write = self.writes.lock().unwrap_or_else(PoisonError::into_inner);
        self.backend.remove(slot, SaveCopy::Backup)?;
        self.backend.remove(slot, SaveCopy::Primary)
    }

    fn read_save(&self, slot: SaveSlotName<'_>, copy: SaveCopy) -> Result<SaveFile, SaveError> {
        let bytes = self.backend.read(slot, copy)?;
        SaveFile::parse(bytes, || self.backend.location(slot, copy))
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SaveError {
    #[error("invalid save slot {0:?}")]
    InvalidSlot(String),
    #[error("invalid save application ID {0:?}")]
    InvalidAppId(String),
    #[error("the platform user data directory could not be determined")]
    UserDataDirectoryUnavailable,
    #[error("save path {0} does not exist")]
    NotFound(SaveLocation),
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
    #[error("save payload has {0} bytes and exceeds 16 MiB")]
    PayloadTooLarge(usize),
    #[error("schema version {0} is outside the NSAV range of 1..=65535")]
    InvalidSchemaVersion(u32),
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
}

fn is_portable_id(value: &str, punctuation: &[u8]) -> bool {
    !value.starts_with('.')
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || punctuation.contains(&byte))
        && AssetPath::new(value).is_ok()
}

#[cfg(test)]
mod memory_tests;
#[cfg(all(test, any(unix, windows)))]
mod tests;

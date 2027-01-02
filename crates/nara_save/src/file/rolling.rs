use super::{
    FileSaveBackend, SafeDir, SaveError, SaveLocation, check_file_entry, entry_name, io,
    parent_directory, path_error, verify_opened,
};
use crate::{RollingBackupPolicy, backup::unusable_backup, wire::SaveFile};
use nara_core::fs::StagedFile;

use std::{
    io::Write as _,
    path::{Path, PathBuf},
};

pub(super) struct StagedBackups<'a> {
    files: Vec<(PathBuf, StagedFile<'a>)>,
    retain: usize,
}

fn generation(primary: &Path, index: usize) -> PathBuf {
    primary.with_added_extension(format!("bak{index}"))
}

impl FileSaveBackend {
    /// All writers to the same slot should use the same retention policy.
    #[must_use]
    pub fn with_backup_policy(mut self, policy: RollingBackupPolicy) -> Self {
        self.backup_policy = RollingBackupPolicy::new(policy.max_backups);
        self
    }

    pub(super) fn read_backup(
        &self,
        primary: &Path,
        index: usize,
    ) -> Result<Option<Vec<u8>>, SaveError> {
        if !(1..=self.backup_policy.max_backups).contains(&index) {
            return Ok(None);
        }
        let directory = match self.prepare_directory(false) {
            Err(SaveError::NotFound(_)) => return Ok(None),
            result => result?,
        };
        let path = generation(primary, index);
        let bytes = self.read_bytes(&directory, &path, self.limits.max_save_bytes())?;
        verify_opened(parent_directory(primary), &directory)?;
        Ok(bytes)
    }

    /// Prepare every file under the writer lock without changing live entries.
    /// Dropping the plan before primary publication abandons the entire shift.
    pub(super) fn stage_backups<'a>(
        &self,
        directory: &'a SafeDir,
        primary: &Path,
        reset: bool,
        previous: Option<&[u8]>,
    ) -> Result<StagedBackups<'a>, SaveError> {
        let count = if reset {
            0
        } else {
            self.backup_policy.max_backups
        };
        // Reject unsafe pruning targets before exposing the new primary.
        for index in count + 1..=RollingBackupPolicy::MAX_BACKUPS {
            check_file_entry(&generation(primary, index))?;
        }
        let mut plan = StagedBackups {
            files: Vec::with_capacity(count),
            retain: count,
        };
        let Some(previous) = previous else {
            return Ok(plan);
        };
        // Stage the contiguous prefix before publishing any generation. A missing
        // or damaged entry ends the shift, preserving older usable generations.
        let mut source = None;
        for index in 1..=count {
            let path = generation(primary, index);
            check_file_entry(&path)?;
            let failure = |error| path_error(&path, error);
            let mut stage = directory.stage_file(false).map_err(failure)?;
            let bytes = source.as_deref().unwrap_or(previous);
            #[cfg(test)]
            if self.fault == Some(super::WriteFault::BackupPartial(index)) {
                stage
                    .file()
                    .write_all(&bytes[..bytes.len() / 2])
                    .map_err(failure)?;
                return Err(failure(io::ErrorKind::StorageFull.into()));
            }
            stage.file().write_all(bytes).map_err(failure)?;
            stage.file().sync_all().map_err(failure)?;
            plan.files.push((path.clone(), stage));
            if index == count {
                break;
            }
            let next = self
                .read_bytes(directory, &path, self.limits.max_save_bytes())
                .and_then(|bytes| {
                    if let Some(bytes) = &bytes {
                        SaveFile::parse_with_limits(bytes, self.limits, || {
                            SaveLocation::File(path)
                        })?;
                    }
                    Ok(bytes)
                });
            match next {
                Ok(Some(bytes)) => source = Some(bytes),
                Ok(None) => break,
                Err(error) if unusable_backup(&error) => break,
                Err(error) => return Err(error),
            }
        }
        Ok(plan)
    }

    /// The primary and its receipt are already visible. Publish oldest first so
    /// interruption leaves a usable source for every uncompleted shift.
    pub(super) fn commit_backups(
        &self,
        directory: &SafeDir,
        primary: &Path,
        backups: StagedBackups<'_>,
    ) -> Result<(), SaveError> {
        let parent = parent_directory(primary);
        verify_opened(parent, directory)?;
        for (path, mut stage) in backups.files.into_iter().rev() {
            #[cfg(test)]
            if self.fault == Some(super::WriteFault::BackupPublish) {
                return Err(path_error(&path, io::ErrorKind::StorageFull.into()));
            }
            stage
                .publish(entry_name(&path)?, true)
                .map_err(|error| path_error(&path, error))?;
        }

        // Clear stale history on delete, recreation, or a reduced retention limit.
        for index in backups.retain + 1..=RollingBackupPolicy::MAX_BACKUPS {
            let path = generation(primary, index);
            let name = entry_name(&path)?;
            let entry = match directory.file_entry(name) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                result => result.map_err(|error| path_error(&path, error))?,
            };
            check_file_entry(&path)?;
            if !directory
                .remove_file_entry(name, entry, false)
                .map_err(|error| path_error(&path, error))?
            {
                return Err(SaveError::UnsafePath(path));
            }
        }
        self.sync_verified_directory(parent, directory)
    }
}

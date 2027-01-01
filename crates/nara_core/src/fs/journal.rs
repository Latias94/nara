//! Multi-file crash-recovery journal commits over a confined [`SafeDir`].

use std::{
    fs::File,
    io::{self, Read as _, Seek as _, Write as _},
};

use super::{FileIdentity, SafeDir, StagedFile};
mod ownership;
use ownership::Ownership;

mod record;
pub use record::RecoveryConflict;
use record::*;

/// Static descriptor for a multi-file journaled directory commit.
#[derive(Clone, Copy, Debug)]
pub struct JournalSpec<'a> {
    /// Four-byte format magic written at the start of the journal record.
    pub magic: &'a [u8; 4],
    /// Filename of the durable pending-commit marker inside the directory.
    pub pending_name: &'a str,
    /// `(published_name, backup_name)` for each slot in commit order.
    pub entries: &'a [(&'a str, &'a str)],
    /// Whether backup copies use ordinary creation permissions (`true`) or private (`false`).
    pub public_backups: bool,
    /// When `true`, records expected target digests alongside previous digests so crash recovery
    /// can roll forward if every target already matches the new generation.
    pub record_next_digests: bool,
}

/// Both outcomes are durable. A later recovery pass can retry leftover backup removal.
#[derive(Debug)]
pub enum JournalOutcome<E = io::Error> {
    Complete,
    CleanupPending(E),
}

impl<E> JournalOutcome<E> {
    #[must_use]
    pub fn phase(&self) -> crate::vfs::CommitPhase {
        match self {
            Self::Complete => crate::vfs::CommitPhase::Durable,
            Self::CleanupPending(_) => crate::vfs::CommitPhase::CleanupPending,
        }
    }
}

/// Phase of a journal operation reported to custom error mappers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JournalOp {
    OpenJournal,
    StageJournal,
    WriteJournal,
    ReadJournal,
    PublishJournal,
    RemoveJournal,
    OpenTarget,
    BackupTarget,
    RestoreTarget,
    RemoveBackup,
    SyncDirectory,
}

/// Crash-recoverable multi-file publisher operating on a single [`SafeDir`].
pub struct JournaledDirCommit<'dir, 'spec> {
    directory: &'dir SafeDir,
    spec: JournalSpec<'spec>,
}

/// An active, durable journal transaction whose pending record has been published to disk.
///
/// Dropping a `PendingJournal` without calling [`Self::finish`] leaves the pending record on disk
/// so the next caller recovers cleanly.
pub struct PendingJournal<'dir, 'spec> {
    directory: &'dir SafeDir,
    spec: JournalSpec<'spec>,
    previous: Vec<Option<blake3::Hash>>,
    slots: Vec<Slot>,
    state: JournalState,
    journal: StagedFile<'dir>,
    owner: Ownership,
    _lock: File,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JournalState {
    Active,
    RollbackRequired,
    RolledBack,
}

impl<'dir, 'spec> JournaledDirCommit<'dir, 'spec> {
    #[must_use]
    pub const fn new(directory: &'dir SafeDir, spec: JournalSpec<'spec>) -> Self {
        Self { directory, spec }
    }

    /// Returns whether an unfinished commit record exists in the directory.
    pub fn has_pending(&self) -> io::Result<bool> {
        self.spec.validate_names()?;
        Ok(optional_not_found(self.directory.open_file(self.spec.pending_name))?.is_some())
    }

    /// Recovers an interrupted commit (rolling forward if `record_next_digests` matches, or
    /// rolling back to verified backups) and cleans up stale backup files.
    pub fn recover(&self) -> io::Result<()> {
        self.recover_with(|_, _, error| error)
    }

    /// Like [`Self::recover`], mapping each I/O failure with its phase and optional slot index.
    pub fn recover_with<E>(
        &self,
        map_io: impl FnMut(JournalOp, Option<usize>, io::Error) -> E,
    ) -> Result<(), E> {
        self.recover_outcome_with(map_io).map(|_| ())
    }

    /// Preserve post-durability cleanup diagnostics for callers that own dynamic slot names.
    /// With no pending record, recovery is solely a cleanup retry and propagates its errors.
    pub fn recover_outcome_with<E>(
        &self,
        mut map_io: impl FnMut(JournalOp, Option<usize>, io::Error) -> E,
    ) -> Result<JournalOutcome<E>, E> {
        let _lock = self
            .lock()
            .map_err(|e| map_io(JournalOp::OpenJournal, None, e))?;
        let Some(mut journal) =
            optional_not_found(self.directory.open_publish_file(self.spec.pending_name))
                .map_err(|error| map_io(JournalOp::OpenJournal, None, error))?
        else {
            return self
                .remove_backups_with(&mut map_io)
                .map(|()| JournalOutcome::Complete);
        };
        let owner = Ownership::read(self.directory, &self.spec)
            .map_err(|e| map_io(JournalOp::ReadJournal, None, e))?;
        let owner = owner.ok_or_else(|| map_io(JournalOp::ReadJournal, None, invalid()))?;
        let slots = read_journal(journal.file(), &self.spec, &owner)
            .map_err(|error| map_io(JournalOp::ReadJournal, None, error))?;
        for (i, slot) in slots.iter().enumerate() {
            recover_quarantine(self.directory, self.spec.entries[i].0, i, slot)
                .map_err(|e| map_io(JournalOp::RestoreTarget, Some(i), e))?;
        }
        if !self.spec.record_next_digests
            || !matches_publication(self.directory, &self.spec, &slots)
                .map_err(|e| map_io(JournalOp::ReadJournal, None, e))?
        {
            rollback(
                self.directory,
                &self.spec,
                &slots,
                &owner,
                (!self.spec.record_next_digests).then_some(slots.len()),
                &mut map_io,
            )?;
        }
        finish_commit_with(
            self.directory,
            &self.spec,
            journal,
            &mut map_io,
            SafeDir::sync_entries,
        )
    }

    /// Backs up existing target files and publishes the durable pending journal record.
    pub fn begin(
        &self,
        next: Option<&[Option<blake3::Hash>]>,
    ) -> io::Result<PendingJournal<'dir, 'spec>> {
        self.begin_with(next, |_, _| Ok(()), |_, _, error| error)
    }

    /// Like [`Self::begin`], invoking `check_prior(slot_index, exists)` after opening each
    /// existing target file and before backing it up.
    pub fn begin_with<E>(
        &self,
        next: Option<&[Option<blake3::Hash>]>,
        check_prior: impl FnMut(usize, bool) -> Result<(), E>,
        map_io: impl FnMut(JournalOp, Option<usize>, io::Error) -> E,
    ) -> Result<PendingJournal<'dir, 'spec>, E> {
        self.begin_with_sync(next, check_prior, map_io, SafeDir::sync_entries)
    }

    fn begin_with_sync<E>(
        &self,
        next: Option<&[Option<blake3::Hash>]>,
        mut check_prior: impl FnMut(usize, bool) -> Result<(), E>,
        mut map_io: impl FnMut(JournalOp, Option<usize>, io::Error) -> E,
        mut sync: impl FnMut(&SafeDir) -> io::Result<()>,
    ) -> Result<PendingJournal<'dir, 'spec>, E> {
        let lock = self
            .lock()
            .map_err(|e| map_io(JournalOp::OpenJournal, None, e))?;
        if self
            .has_pending()
            .map_err(|error| map_io(JournalOp::OpenJournal, None, error))?
        {
            return Err(map_io(
                JournalOp::OpenJournal,
                None,
                io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "pending journal commit must be recovered before starting a new commit",
                ),
            ));
        }
        if self.spec.record_next_digests {
            let expected = next.ok_or_else(|| {
                map_io(
                    JournalOp::WriteJournal,
                    None,
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "expected next digests for roll-forward journal",
                    ),
                )
            })?;
            if expected.len() != self.spec.entries.len() {
                return Err(map_io(
                    JournalOp::WriteJournal,
                    None,
                    io::Error::new(io::ErrorKind::InvalidInput, "journal digest count mismatch"),
                ));
            }
        }
        self.remove_backups_with(&mut map_io)?;
        let mut log = Ownership::create(self.directory, &self.spec)
            .map_err(|e| map_io(JournalOp::WriteJournal, None, e))?;
        let mut slots = Vec::with_capacity(self.spec.entries.len());
        for (index, &(name, backup)) in self.spec.entries.iter().enumerate() {
            let prior = optional_not_found(self.directory.open_file(name))
                .map_err(|error| map_io(JournalOp::OpenTarget, Some(index), error))?;
            check_prior(index, prior.is_some())?;
            let digest = prior
                .map(|mut file| -> io::Result<_> {
                    let mut stage = Ownership::stage(
                        self.directory,
                        &mut log,
                        index,
                        self.spec.public_backups,
                    )?;
                    io::copy(&mut file, stage.file())?;
                    stage.file().sync_all()?;
                    stage.file().rewind()?;
                    let digest = hash_file(stage.file())?;
                    stage.publish(backup, false)?;
                    Image::new(&file, digest)
                })
                .transpose()
                .map_err(|e| map_io(JournalOp::BackupTarget, Some(index), e))?;
            slots.push(Slot::new(
                digest,
                next.and_then(|list| list.get(index).copied().flatten()),
            ));
        }
        let previous: Vec<_> = slots
            .iter()
            .map(|slot| slot.previous.map(|i| i.digest))
            .collect();
        let mut journal = Ownership::stage(self.directory, &mut log, previous.len(), false)
            .map_err(|error| map_io(JournalOp::StageJournal, None, error))?;
        write_journal(journal.file(), &self.spec, &mut slots)
            .and_then(|()| journal.file().sync_all())
            .map_err(|error| map_io(JournalOp::WriteJournal, None, error))?;
        // Backups must be durable before any publication begins.
        sync(self.directory).map_err(|error| map_io(JournalOp::SyncDirectory, None, error))?;
        journal
            .publish(self.spec.pending_name, false)
            .and_then(|()| self.spec.validate_files(self.directory))
            .map_err(|error| map_io(JournalOp::PublishJournal, None, error))?;
        sync(self.directory).map_err(|error| map_io(JournalOp::SyncDirectory, None, error))?;
        Ok(PendingJournal {
            slots,
            state: JournalState::Active,
            directory: self.directory,
            spec: self.spec,
            previous,
            journal,
            owner: Ownership::read(self.directory, &self.spec)
                .and_then(|o| o.ok_or_else(|| io::ErrorKind::InvalidData.into()))
                .map_err(|e| map_io(JournalOp::ReadJournal, None, e))?,
            _lock: lock,
        })
    }

    /// Commits a full set of staged files (with optional precomputed digests) atomically,
    /// rolling back to verified backups on any publication or digest-verification error.
    /// Use [Self::commit_staged_outcome] for post-commit cleanup diagnostics.
    pub fn commit_staged(
        &self,
        staged: Vec<Option<StagedFile<'_>>>,
        precomputed: &[Option<blake3::Hash>],
    ) -> io::Result<()> {
        self.commit_staged_outcome(staged, precomputed).map(|_| ())
    }

    /// Like [Self::commit_staged], retaining any post-commit cleanup error.
    pub fn commit_staged_outcome(
        &self,
        staged: Vec<Option<StagedFile<'_>>>,
        precomputed: &[Option<blake3::Hash>],
    ) -> io::Result<JournalOutcome> {
        self.commit_with_sync(staged, precomputed, File::sync_all)
    }

    fn commit_with_sync(
        &self,
        mut staged: Vec<Option<StagedFile<'_>>>,
        precomputed: &[Option<blake3::Hash>],
        mut sync: impl FnMut(&File) -> io::Result<()>,
    ) -> io::Result<JournalOutcome> {
        if staged.len() != self.spec.entries.len() || precomputed.len() != self.spec.entries.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "staged file count does not match journal specification",
            ));
        }
        self.spec.validate_names()?;
        for file in staged.iter().flatten() {
            file.validate_stage(self.directory)?;
        }
        let mut next = Vec::with_capacity(self.spec.entries.len());
        for (file, &known) in staged.iter_mut().zip(precomputed) {
            if let Some(file) = file {
                sync(file.file())?;
            }
            let digest = match (file, known) {
                (Some(_), Some(digest)) => Some(digest),
                (Some(file), None) => {
                    file.file().rewind()?;
                    Some(hash_file(file.file())?)
                }
                (None, _) => None,
            };
            next.push(digest);
        }
        let mut pending = self.begin(Some(&next))?;
        let result = staged
            .into_iter()
            .enumerate()
            .try_for_each(|(i, file)| match file {
                Some(mut file) => pending.publish(i, &mut file, pending.previous()[i].is_some()),
                None => pending.remove(i),
            })
            .and_then(|()| {
                self.spec.validate_files(self.directory)?;
                if matches_publication(self.directory, &self.spec, &pending.slots)? {
                    Ok(())
                } else {
                    Err(io::Error::other(
                        "published files do not match their expected digests",
                    ))
                }
            });
        if let Err(error) = result {
            pending.rollback_planned()?;
            pending.finish()?;
            return Err(error);
        }
        pending.finish_outcome_with(|_, _, error| error)
    }

    fn remove_backups_with<E>(
        &self,
        map_io: &mut impl FnMut(JournalOp, Option<usize>, io::Error) -> E,
    ) -> Result<(), E> {
        ownership::cleanup(self.directory, &self.spec, map_io)
    }
}

impl PendingJournal<'_, '_> {
    /// BLAKE3 digests of the pre-existing target files backed up by [`JournaledDirCommit::begin`].
    #[must_use]
    pub fn previous(&self) -> &[Option<blake3::Hash>] {
        &self.previous
    }

    /// Validates all backups and restores every slot to its pre-commit state.
    pub fn rollback_planned(&mut self) -> io::Result<()> {
        self.rollback_with(None, |_, _, e| e)
    }

    /// Verify the entire transaction before restoring the prefix in reverse order.
    pub fn rollback_prefix_with<E>(
        &mut self,
        count: usize,
        mut map_io: impl FnMut(JournalOp, Option<usize>, io::Error) -> E,
    ) -> Result<(), E> {
        self.rollback_with(Some(count.min(self.previous.len())), &mut map_io)
    }

    fn rollback_with<E>(
        &mut self,
        reverse_prefix: Option<usize>,
        mut map_io: impl FnMut(JournalOp, Option<usize>, io::Error) -> E,
    ) -> Result<(), E> {
        self.state = JournalState::RollbackRequired;
        rollback(
            self.directory,
            &self.spec,
            &self.slots,
            &self.owner,
            reverse_prefix,
            &mut map_io,
        )?;
        self.state = JournalState::RolledBack;
        Ok(())
    }

    /// Syncs directory entries, removes the durable journal marker, and cleans up backup copies.
    /// Cleanup alone never fails a durable finish. See [Self::finish_outcome_with].
    pub fn finish(self) -> io::Result<()> {
        self.finish_with(|_, _, error| error)
    }

    /// Like [`Self::finish`], mapping I/O failures through `map_io`.
    pub fn finish_with<E>(
        self,
        map_io: impl FnMut(JournalOp, Option<usize>, io::Error) -> E,
    ) -> Result<(), E> {
        self.finish_outcome_with(map_io).map(|_| ())
    }

    /// Reports leftover backups separately once marker removal is durable.
    pub fn finish_outcome_with<E>(
        self,
        mut map_io: impl FnMut(JournalOp, Option<usize>, io::Error) -> E,
    ) -> Result<JournalOutcome<E>, E> {
        if self.state == JournalState::RollbackRequired {
            return Err(map_io(
                JournalOp::RemoveJournal,
                None,
                io::Error::other("transaction requires rollback"),
            ));
        }
        if self.state == JournalState::Active && self.slots.iter().any(Slot::mutated) {
            verify_commit(self.directory, &self.spec, &self.slots)
                .map_err(|e| map_io(JournalOp::ReadJournal, None, e))?;
        }
        finish_commit_with(
            self.directory,
            &self.spec,
            self.journal,
            &mut map_io,
            SafeDir::sync_entries,
        )
    }
}

/// Create a journal-owned child exclusively. An open-or-create operation cannot
/// distinguish a competing creator's directory from one we may remove on rollback.
pub fn create_authored_directory(parent: &SafeDir, name: &str) -> io::Result<SafeDir> {
    super::check_name(name)?;
    #[cfg(unix)]
    let child = {
        use rustix::fs::{Mode, mkdirat};
        mkdirat(&parent.handle, name, Mode::RWXU | Mode::RWXG | Mode::RWXO)?;
        parent.open_dir(name)?
    };
    #[cfg(windows)]
    let child = {
        use std::{
            os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
            ptr,
        };
        use windows_sys::{
            Wdk::{
                Foundation::OBJECT_ATTRIBUTES,
                Storage::FileSystem::{
                    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_OPEN_REPARSE_POINT,
                    FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
                },
            },
            Win32::{
                Foundation::{OBJ_DONT_REPARSE, RtlNtStatusToDosError, UNICODE_STRING},
                Storage::FileSystem::{
                    FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
                    FILE_SHARE_WRITE, FILE_TRAVERSE, SYNCHRONIZE,
                },
                System::IO::IO_STATUS_BLOCK,
            },
        };
        let mut wide: Vec<_> = name.encode_utf16().collect();
        let len = u16::try_from(wide.len() * size_of::<u16>())
            .map_err(|_| io::ErrorKind::InvalidInput)?;
        let leaf = UNICODE_STRING {
            Length: len,
            MaximumLength: len,
            Buffer: wide.as_mut_ptr(),
        };
        let attributes = OBJECT_ATTRIBUTES {
            Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: parent.handle.as_raw_handle(),
            ObjectName: &leaf,
            Attributes: OBJ_DONT_REPARSE,
            ..OBJECT_ATTRIBUTES::default()
        };
        let mut handle = ptr::null_mut();
        let mut result = IO_STATUS_BLOCK::default();
        // SAFETY: The validated single component, parent handle and output buffers
        // remain live for this synchronous, handle-relative create.
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                &attributes,
                &mut result,
                ptr::null(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                FILE_CREATE,
                FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
                ptr::null(),
                0,
            )
        };
        if status < 0 {
            // SAFETY: The conversion takes an NTSTATUS by value.
            return Err(io::Error::from_raw_os_error(
                unsafe { RtlNtStatusToDosError(status) } as i32,
            ));
        }
        // SAFETY: FILE_CREATE succeeded and returned a unique owned directory handle.
        let handle = File::from(unsafe { OwnedHandle::from_raw_handle(handle) });
        SafeDir { handle, list: true }
    };
    parent.sync_entries()?;
    Ok(child)
}

/// Identity of the directory actually opened, independent of its path spelling.
pub fn directory_identity(dir: &SafeDir) -> io::Result<super::FileIdentity> {
    super::FileIdentity::of(&dir.handle)
}

/// Stable representation for matching a journal's directory on the same machine.
pub fn directory_token(dir: &SafeDir) -> io::Result<[u8; 24]> {
    Ok(identity_token(directory_identity(dir)?))
}

fn identity_token(identity: FileIdentity) -> [u8; 24] {
    let (volume, id) = identity.0;
    let mut token = [0; 24];
    token[..8].copy_from_slice(&volume.to_le_bytes());
    #[cfg(unix)]
    token[8..16].copy_from_slice(&id.to_le_bytes());
    #[cfg(windows)]
    token[8..].copy_from_slice(&id);
    token
}

/// Computes the BLAKE3 digest of the remaining bytes of an open file.
pub fn hash_file(file: &mut File) -> io::Result<blake3::Hash> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(file)?;
    Ok(hasher.finalize())
}

/// Maps [`io::ErrorKind::NotFound`] to `Ok(None)`.
pub fn optional_not_found<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Removes an empty journal directory relative to its parent. Windows needs a second
/// handle with DELETE access. Verify its identity before requesting disposition.
pub fn remove_empty_directory(
    parent: &SafeDir,
    name: &str,
    path: &std::path::Path,
) -> io::Result<()> {
    remove_empty_directory_unsynced(parent, name, path)?;
    parent.sync_entries()
}

/// Removes an empty directory. The caller must sync the parent after recording the unlink.
pub fn remove_empty_directory_unsynced(
    parent: &SafeDir,
    name: &str,
    path: &std::path::Path,
) -> io::Result<()> {
    super::check_name(name)?;
    #[cfg(unix)]
    {
        let _ = path;
        rustix::fs::unlinkat(&parent.handle, name, rustix::fs::AtFlags::REMOVEDIR)?;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        };
        let child = parent.open_dir(name)?;
        let handle = File::options()
            .access_mode(DELETE | FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        if !super::same_file(&child.handle, &handle)? {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        parent.remove_staging(&handle, name)?;
    }
    Ok(())
}

fn finish_commit_with<E>(
    directory: &SafeDir,
    spec: &JournalSpec<'_>,
    journal: StagedFile<'_>,
    map_io: &mut impl FnMut(JournalOp, Option<usize>, io::Error) -> E,
    mut sync: impl FnMut(&SafeDir) -> io::Result<()>,
) -> Result<JournalOutcome<E>, E> {
    // Keep the recovery record until all published names are durable.
    sync(directory).map_err(|error| {
        map_io(
            JournalOp::SyncDirectory,
            None,
            crate::vfs::CommitPhase::published(error),
        )
    })?;
    journal.remove().map_err(|error| {
        map_io(
            JournalOp::RemoveJournal,
            None,
            crate::vfs::CommitPhase::published(error),
        )
    })?;
    sync(directory).map_err(|error| {
        map_io(
            JournalOp::SyncDirectory,
            None,
            crate::vfs::CommitPhase::published(error),
        )
    })?;
    Ok(match ownership::cleanup(directory, spec, map_io) {
        Ok(()) => JournalOutcome::Complete,
        Err(error) => JournalOutcome::CleanupPending(error),
    })
}

fn remove_if_present(directory: &SafeDir, name: &str) -> io::Result<()> {
    if let Some(file) = optional_not_found(directory.open_publish_file(name))? {
        file.remove()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;

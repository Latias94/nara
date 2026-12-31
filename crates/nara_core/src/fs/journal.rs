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
mod tests {
    use std::fs;

    use super::*;

    const SPEC: JournalSpec<'static> = JournalSpec {
        magic: b"TST1",
        pending_name: "pending",
        entries: &[("a.bin", ".a.bak"), ("b.bin", ".b.bak")],
        public_backups: false,
        record_next_digests: true,
    };

    fn stage_bytes<'a>(dir: &'a SafeDir, data: &[u8]) -> StagedFile<'a> {
        let mut staged = dir.stage_file(false).unwrap();
        staged.file().write_all(data).unwrap();
        staged.file().sync_all().unwrap();
        staged
    }

    #[test]
    fn external_writers_preserve_the_whole_slot_set_on_repeated_recovery() {
        for prior in [false, true] {
            for publish in [false, true] {
                let tmp = tempfile::tempdir().unwrap();
                let dir = SafeDir::open_root(tmp.path()).unwrap();
                let journal = JournaledDirCommit::new(&dir, SPEC);
                if prior {
                    dir.write_atomic("a.bin", b"old", false).unwrap();
                }
                dir.write_atomic("b.bin", b"before", false).unwrap();
                let mut pending = journal
                    .begin(Some(&[Some(blake3::hash(b"ours")), None]))
                    .unwrap();
                pending
                    .publish(1, &mut stage_bytes(&dir, b"new"), true)
                    .unwrap();
                if publish {
                    pending
                        .publish(0, &mut stage_bytes(&dir, b"ours"), prior)
                        .unwrap();
                }
                drop(pending);
                fs::write(tmp.path().join("a.bin"), b"foreign").unwrap();
                for _ in 0..2 {
                    let error = journal.recover().unwrap_err();
                    assert!(error.get_ref().unwrap().is::<RecoveryConflict>());
                    assert!(journal.has_pending().unwrap());
                    for (name, bytes) in
                        [("a.bin", "foreign"), ("b.bin", "new"), (".b.bak", "before")]
                    {
                        assert_eq!(fs::read(tmp.path().join(name)).unwrap(), bytes.as_bytes());
                    }
                    if prior {
                        assert_eq!(fs::read(tmp.path().join(".a.bak")).unwrap(), b"old");
                    }
                }
            }
        }
    }
    #[test]
    fn racing_creator_cannot_be_claimed_by_digest() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SafeDir::open_root(tmp.path()).unwrap();
        let journal = JournaledDirCommit::new(&dir, SPEC);
        let mut pending = journal
            .begin(Some(&[Some(blake3::hash(b"same")), None]))
            .unwrap();
        let mut stage = stage_bytes(&dir, b"same");
        pending
            .record_intent(0, Some(stage.file()), &mut |_| Ok(()))
            .unwrap();
        fs::write(tmp.path().join("a.bin"), b"same").unwrap();
        assert_eq!(
            dir.publish_staging(
                &stage.file().try_clone().unwrap(),
                stage.staging_name(),
                "a.bin",
                false
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::AlreadyExists
        );
        assert!(
            pending
                .rollback_planned()
                .unwrap_err()
                .get_ref()
                .unwrap()
                .is::<RecoveryConflict>()
        );
        drop(pending);
        assert!(journal.recover().is_err());
        assert!(journal.has_pending().unwrap());
        assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"same");
    }
    #[test]
    fn torn_and_corrupt_records_never_downgrade() {
        for trim in [0, 4] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = SafeDir::open_root(tmp.path()).unwrap();
            let journal = JournaledDirCommit::new(&dir, SPEC);
            drop(journal.begin(Some(&[None, None])).unwrap());
            let path = tmp.path().join("pending");
            let mut bytes = fs::read(&path).unwrap();
            if trim == 0 {
                bytes[51] ^= 1;
            } else {
                bytes.truncate(bytes.len() - trim);
            }
            fs::write(&path, bytes).unwrap();
            assert_eq!(
                journal.recover().unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert!(journal.has_pending().unwrap());
        }
    }
    #[test]
    fn prepublication_directory_failures_leave_targets_untouched() {
        for fail in [1, 2] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = SafeDir::open_root(tmp.path()).unwrap();
            let journal = JournaledDirCommit::new(&dir, SPEC);
            dir.write_atomic("a.bin", b"before", false).unwrap();
            let mut n = 0;
            let error = journal
                .begin_with_sync(
                    Some(&[None, None]),
                    |_, _| Ok(()),
                    |_, _, e| e,
                    |dir| {
                        n += 1;
                        if n == fail {
                            Err(io::ErrorKind::StorageFull.into())
                        } else {
                            dir.sync_entries()
                        }
                    },
                )
                .err()
                .unwrap();
            assert_eq!(
                crate::vfs::CommitPhase::from_error(&error),
                crate::vfs::CommitPhase::Unpublished
            );
            assert_eq!(journal.has_pending().unwrap(), fail == 2);
            journal.recover().unwrap();
            assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"before");
        }
    }
    #[test]
    fn directory_sync_failures_preserve_publication_phase() {
        for fail in [1, 2] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = SafeDir::open_root(tmp.path()).unwrap();
            let journal = JournaledDirCommit::new(&dir, SPEC);
            let mut pending = journal
                .begin(Some(&[Some(blake3::hash(b"new")), None]))
                .unwrap();
            pending
                .publish(0, &mut stage_bytes(&dir, b"new"), false)
                .unwrap();
            let mut n = 0;

            let err = finish_commit_with(&dir, &SPEC, pending.journal, &mut |_, _, e| e, |d| {
                n += 1;
                if n == fail {
                    Err(io::ErrorKind::StorageFull.into())
                } else {
                    d.sync_entries()
                }
            })
            .unwrap_err();
            assert_eq!(
                crate::vfs::CommitPhase::from_error(&err),
                crate::vfs::CommitPhase::PublishedDurabilityUnconfirmed
            );
            assert_eq!(journal.has_pending().unwrap(), fail == 1);
            assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"new");
        }
    }
    #[test]
    fn cleanup_failure_after_durable_finish_is_not_a_failed_publication() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SafeDir::open_root(tmp.path()).unwrap();
        let journal = JournaledDirCommit::new(&dir, SPEC);
        let mut pending = journal
            .begin(Some(&[Some(blake3::hash(b"new")), None]))
            .unwrap();
        pending
            .publish(0, &mut stage_bytes(&dir, b"new"), true)
            .unwrap();
        fs::create_dir(tmp.path().join(".a.bak")).unwrap();
        let outcome = pending
            .finish_outcome_with(|op, index, _| (op, index))
            .unwrap();
        assert!(matches!(
            outcome,
            JournalOutcome::CleanupPending((JournalOp::RemoveBackup, Some(0)))
        ));
        assert!(!journal.has_pending().unwrap());
        assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"new");
        assert!(journal.recover().is_err());
    }

    #[test]
    fn recovery_reports_cleanup_pending_after_recognizing_a_durable_generation() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SafeDir::open_root(tmp.path()).unwrap();
        let journal = JournaledDirCommit::new(&dir, SPEC);
        {
            let mut pending = journal
                .begin(Some(&[Some(blake3::hash(b"published")), None]))
                .unwrap();
            pending
                .publish(0, &mut stage_bytes(&dir, b"published"), true)
                .unwrap();
        }
        let blocker = tmp.path().join(".b.bak");
        fs::create_dir(&blocker).unwrap();
        assert!(matches!(
            journal
                .recover_outcome_with(|op, index, _| (op, index))
                .unwrap(),
            JournalOutcome::CleanupPending((JournalOp::RemoveBackup, Some(1)))
        ));
        assert!(!journal.has_pending().unwrap());
        fs::remove_dir(blocker).unwrap();
        assert!(matches!(
            journal.recover_outcome_with(|_, _, error| error).unwrap(),
            JournalOutcome::Complete
        ));
        assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"published");
    }

    #[test]
    fn journal_child_creation_never_claims_an_existing_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = SafeDir::open_root(tmp.path()).unwrap();
        let made = create_authored_directory(&root, "child").unwrap();
        assert!(create_authored_directory(&root, "child").is_err());
        assert_eq!(
            directory_token(&made).unwrap(),
            directory_token(&root.open_dir("child").unwrap()).unwrap()
        );
    }

    #[test]
    fn commit_and_crash_recovery_roll_back_partial_generation() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SafeDir::open_root(tmp.path()).unwrap();
        let journal = JournaledDirCommit::new(&dir, SPEC);

        journal
            .commit_staged(
                vec![
                    Some(stage_bytes(&dir, b"v1-a")),
                    Some(stage_bytes(&dir, b"v1-b")),
                ],
                &[None, None],
            )
            .unwrap();
        assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"v1-a");
        assert_eq!(fs::read(tmp.path().join("b.bin")).unwrap(), b"v1-b");

        let next = [Some(blake3::hash(b"v2-a")), Some(blake3::hash(b"v2-b"))];
        let mut pending = journal.begin(Some(&next)).unwrap();
        let mut partial = stage_bytes(&dir, b"v2-a");
        pending.publish(0, &mut partial, true).unwrap();
        drop(pending);

        assert!(journal.has_pending().unwrap());
        journal.recover().unwrap();
        assert!(!journal.has_pending().unwrap());
        assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"v1-a");
        assert_eq!(fs::read(tmp.path().join("b.bin")).unwrap(), b"v1-b");
    }

    #[test]
    fn begin_rejects_unrecovered_pending_commit_without_destroying_backups() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SafeDir::open_root(tmp.path()).unwrap();
        let journal = JournaledDirCommit::new(&dir, SPEC);

        journal
            .commit_staged(
                vec![
                    Some(stage_bytes(&dir, b"v1-a")),
                    Some(stage_bytes(&dir, b"v1-b")),
                ],
                &[None, None],
            )
            .unwrap();

        let next_v2 = [Some(blake3::hash(b"v2-a")), Some(blake3::hash(b"v2-b"))];
        let mut pending = journal.begin(Some(&next_v2)).unwrap();
        let mut partial = stage_bytes(&dir, b"v2-a");
        pending.publish(0, &mut partial, true).unwrap();
        drop(pending);

        assert!(journal.has_pending().unwrap());
        let backup_a = fs::read(tmp.path().join(".a.bak")).unwrap();
        let backup_b = fs::read(tmp.path().join(".b.bak")).unwrap();
        assert_eq!(backup_a, b"v1-a");
        assert_eq!(backup_b, b"v1-b");

        let mut prior_checked = false;
        let err = journal
            .begin_with(
                Some(&[Some(blake3::hash(b"v3-a")), Some(blake3::hash(b"v3-b"))]),
                |_, _| {
                    prior_checked = true;
                    Ok(())
                },
                |op, slot, error| (op, slot, error.kind()),
            )
            .err()
            .expect("begin_with must fail while a pending commit exists");
        assert_eq!(
            err,
            (JournalOp::OpenJournal, None, io::ErrorKind::AlreadyExists)
        );
        assert!(!prior_checked, "check_prior must not run while pending");

        let err = journal
            .commit_staged(
                vec![
                    Some(stage_bytes(&dir, b"v3-a")),
                    Some(stage_bytes(&dir, b"v3-b")),
                ],
                &[None, None],
            )
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);

        // Both backups and the pending marker must survive intact for recovery.
        assert_eq!(fs::read(tmp.path().join(".a.bak")).unwrap(), b"v1-a");
        assert_eq!(fs::read(tmp.path().join(".b.bak")).unwrap(), b"v1-b");
        assert!(journal.has_pending().unwrap());

        journal.recover().unwrap();
        assert!(!journal.has_pending().unwrap());
        assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"v1-a");
        assert_eq!(fs::read(tmp.path().join("b.bin")).unwrap(), b"v1-b");
    }

    #[test]
    fn competing_handles_cannot_begin_or_recover_until_finish() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SafeDir::open_root(tmp.path()).unwrap();
        let other = SafeDir::open_root(tmp.path()).unwrap();
        let contender = JournaledDirCommit::new(&other, SPEC);
        let journal = JournaledDirCommit::new(&dir, SPEC);
        dir.write_atomic("a.bin", b"old", false).unwrap();
        let mut pending = journal
            .begin_with(
                Some(&[None, None]),
                |_, _| {
                    assert!(contender.recover().is_err());
                    Ok(())
                },
                |_, _, e| e,
            )
            .unwrap();
        pending
            .publish(0, &mut stage_bytes(&dir, b"partial"), true)
            .unwrap();
        assert!(contender.recover().is_err());
        assert!(contender.begin(Some(&[None, None])).is_err());
        assert_eq!(fs::read(tmp.path().join(".a.bak")).unwrap(), b"old");
        pending.rollback_planned().unwrap();
        assert!(contender.recover().is_err());
        pending.finish().unwrap();
        contender.recover().unwrap();
        assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"old");
    }

    #[test]
    fn unowned_backups_survive_cleanup_and_begin() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SafeDir::open_root(tmp.path()).unwrap();
        let journal = JournaledDirCommit::new(&dir, SPEC);
        dir.write_atomic("a.bin", b"old", false).unwrap();
        let pending = journal.begin(Some(&[None, None])).unwrap();
        dir.write_atomic(".a.bak", b"unrelated", false).unwrap();
        assert!(matches!(
            pending.finish_outcome_with(|_, _, e| e).unwrap(),
            JournalOutcome::CleanupPending(_)
        ));
        assert!(journal.recover().is_err());
        assert!(journal.begin(Some(&[None, None])).is_err());
        assert_eq!(fs::read(tmp.path().join(".a.bak")).unwrap(), b"unrelated");
    }

    #[test]
    fn rejects_invalid_names_before_creating_lock_or_removing_any_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SafeDir::open_root(tmp.path()).unwrap();
        dir.write_atomic("b", b"original", false).unwrap();
        for entries in [
            [("a", "b"), ("b", "c")],
            [("a", "b"), ("c", "B")],
            [("a", "b"), ("A", "c")],
            [("a", "b"), ("pending", "c")],
            [("a", "b"), ("c", "PENDING")],
            [("a", "b"), ("c", "../d")],
            [("a", "b"), ("c", ".nara-journal.lock")],
        ] {
            let journal = JournaledDirCommit::new(
                &dir,
                JournalSpec {
                    entries: &entries,
                    ..SPEC
                },
            );
            assert_eq!(
                journal.recover().unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
            assert_eq!(
                journal.begin(Some(&[None, None])).err().unwrap().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
        assert_eq!(fs::read(tmp.path().join("b")).unwrap(), b"original");
    }

    #[test]
    fn foreign_and_published_files_are_never_transaction_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SafeDir::open_root(tmp.path()).unwrap();
        let other = dir.ensure_dir("other").unwrap();
        dir.write_atomic("source", b"old", false).unwrap();
        let journal = JournaledDirCommit::new(&dir, SPEC);
        for input in [
            stage_bytes(&other, b"foreign"),
            dir.open_publish_file("source").unwrap(),
        ] {
            let err = journal
                .commit_staged(vec![None, Some(input)], &[None, None])
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
        assert!(!tmp.path().join("other/b.bin").exists());
        assert!(!tmp.path().join("b.bin").exists());
        assert_eq!(fs::read(tmp.path().join("source")).unwrap(), b"old");
        assert!(!journal.has_pending().unwrap());
    }

    #[test]
    fn all_stages_must_sync_before_any_publication_even_with_known_hashes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SafeDir::open_root(tmp.path()).unwrap();
        let journal = JournaledDirCommit::new(&dir, SPEC);
        for known in [None, Some(blake3::hash(b"new"))] {
            let staged = (0..2)
                .map(|_| {
                    let mut f = dir.stage_file(false).unwrap();
                    f.file().write_all(b"new").unwrap();
                    Some(f)
                })
                .collect();
            let mut calls = 0;
            let err = journal
                .commit_with_sync(staged, &[known, known], |f| {
                    calls += 1;
                    if calls == 2 {
                        return Err(io::ErrorKind::StorageFull.into());
                    }
                    f.sync_all()
                })
                .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::StorageFull);
            assert_eq!(calls, 2);
            assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn hard_link_aliases_and_foreign_recovery_specs_cannot_claim_backups() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SafeDir::open_root(tmp.path()).unwrap();
        let journal = JournaledDirCommit::new(&dir, SPEC);
        dir.write_atomic("a.bin", b"before", false).unwrap();
        fs::hard_link(tmp.path().join("a.bin"), tmp.path().join(".b.bak")).unwrap();
        assert_eq!(
            journal.recover().unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(fs::read(tmp.path().join(".b.bak")).unwrap(), b"before");
        fs::remove_file(tmp.path().join(".b.bak")).unwrap();
        drop(journal.begin(Some(&[None, None])).unwrap());
        let other = JournaledDirCommit::new(
            &dir,
            JournalSpec {
                pending_name: "other",
                ..SPEC
            },
        );
        assert!(other.recover().is_err());
        assert!(other.begin(Some(&[None, None])).is_err());
        assert_eq!(fs::read(tmp.path().join(".a.bak")).unwrap(), b"before");
        journal.recover().unwrap();
        assert!(!journal.has_pending().unwrap());
    }

    #[test]
    fn rollback_never_consumes_an_identical_replacement_backup() {
        for planned in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = SafeDir::open_root(tmp.path()).unwrap();
            let journal = JournaledDirCommit::new(
                &dir,
                JournalSpec {
                    record_next_digests: planned,
                    ..SPEC
                },
            );
            dir.write_atomic("a.bin", b"old", false).unwrap();
            drop(journal.begin(planned.then_some(&[None, None])).unwrap());
            dir.write_atomic("a.bin", b"partial", false).unwrap();
            dir.write_atomic(".a.bak", b"old", false).unwrap();
            assert_eq!(
                journal.recover().unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"partial");
            assert_eq!(fs::read(tmp.path().join(".a.bak")).unwrap(), b"old");
            assert!(journal.has_pending().unwrap());
        }
    }

    #[test]
    fn interrupted_copy_reserves_only_its_slots_and_cleans_only_owned_stages() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SafeDir::open_root(tmp.path()).unwrap();
        let journal = JournaledDirCommit::new(&dir, SPEC);
        let mut log = Ownership::create(&dir, &SPEC).unwrap();
        let mut stage = Ownership::stage(&dir, &mut log, 0, false).unwrap();
        let name = stage.staging_name().to_owned();
        stage.file().write_all(b"partial").unwrap();
        // Retain the name across close as a process exit would.
        stage.publish("intermediate", false).unwrap();
        stage.publish(&name, false).unwrap();
        drop((stage, log));
        dir.write_atomic(".stage-unrelated", b"keep", false)
            .unwrap();
        let other = JournaledDirCommit::new(
            &dir,
            JournalSpec {
                pending_name: "peer",
                entries: &[("c", "d")],
                ..SPEC
            },
        );
        other.begin(Some(&[None])).unwrap().finish().unwrap();
        let conflict = JournaledDirCommit::new(
            &dir,
            JournalSpec {
                pending_name: "peer",
                entries: &[("A.bin", "d")],
                ..SPEC
            },
        );
        assert!(conflict.recover().is_err());
        assert!(tmp.path().join(&name).exists());
        journal.recover().unwrap();
        assert!(!tmp.path().join(name).exists());
        assert_eq!(
            fs::read(tmp.path().join(".stage-unrelated")).unwrap(),
            b"keep"
        );
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[test]
    fn rejects_canonical_and_case_aliases_before_publication() {
        for alias in ["e\u{301}", "É"] {
            let entries = [(alias, "backup")];
            let spec = JournalSpec {
                pending_name: "é",
                entries: &entries,
                ..SPEC
            };
            assert_eq!(
                spec.validate_names().unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn swapped_io_cursors_cannot_move_or_delete_foreign_or_published_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SafeDir::open_root(tmp.path()).unwrap();
        let other = dir.ensure_dir("other").unwrap();
        for published in [false, true] {
            let mut a = stage_bytes(&dir, b"a");
            let mut b = stage_bytes(&other, b"b");
            if published {
                b.publish("keep", false).unwrap();
            }
            std::mem::swap(a.file(), b.file());
            assert!(a.publish("bad", true).is_err());
            assert!(b.remove().is_err());
            let journal = JournaledDirCommit::new(&dir, SPEC);
            assert!(
                journal
                    .commit_staged(vec![Some(a), None], &[None, None])
                    .is_err()
            );
            assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
            assert_eq!(
                fs::read_dir(tmp.path().join("other")).unwrap().count(),
                usize::from(published)
            );
        }
        assert_eq!(fs::read(tmp.path().join("other/keep")).unwrap(), b"b");
    }

    #[test]
    fn missing_backup_can_be_refilled_but_not_replaced_after_repair_reservation() {
        for replace in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = SafeDir::open_root(tmp.path()).unwrap();
            let journal = JournaledDirCommit::new(&dir, SPEC);
            dir.write_atomic("a.bin", b"old", false).unwrap();
            let mut pending = journal.begin(Some(&[None, None])).unwrap();
            pending
                .publish(0, &mut stage_bytes(&dir, b"partial"), true)
                .unwrap();
            drop(pending);
            let backup = tmp.path().join(".a.bak");
            fs::remove_file(&backup).unwrap();
            assert_eq!(
                journal.recover().unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(fs::metadata(&backup).unwrap().len(), 0);
            if replace {
                dir.write_atomic(".a.bak", b"old", false).unwrap();
                assert!(journal.recover().is_err());
                assert_eq!(fs::read(&backup).unwrap(), b"old");
            } else {
                fs::write(backup, b"old").unwrap();
                journal.recover().unwrap();
                assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"old");
            }
        }
    }

    #[test]
    fn missing_owner_cannot_downgrade_pending_to_digest_only_rollback() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SafeDir::open_root(tmp.path()).unwrap();
        let journal = JournaledDirCommit::new(&dir, SPEC);
        dir.write_atomic("a.bin", b"old", false).unwrap();
        drop(journal.begin(Some(&[None, None])).unwrap());
        dir.write_atomic("a.bin", b"partial", false).unwrap();
        let owner = fs::read_dir(tmp.path())
            .unwrap()
            .map(Result::unwrap)
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".nara-journal.owner-")
            })
            .unwrap();
        fs::remove_file(owner.path()).unwrap();
        assert_eq!(
            journal.recover().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"partial");
        assert_eq!(fs::read(tmp.path().join(".a.bak")).unwrap(), b"old");
    }
}

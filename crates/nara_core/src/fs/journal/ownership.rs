//! Keep the lock inode permanent. The ownership record spans both backup
//! publication and post-commit cleanup, even when no pending marker exists.
use super::*;
use std::collections::HashSet;

const LOCK: &str = ".nara-journal.lock";
const OWNER: &str = ".nara-journal.owner";

impl JournalSpec<'_> {
    fn names(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.pending_name).chain(self.entries.iter().flat_map(|&(a, b)| [a, b]))
    }

    pub(super) fn validate_names(&self) -> io::Result<()> {
        let mut names = HashSet::new();
        for name in [LOCK, OWNER].into_iter().chain(self.names()) {
            super::super::check_name(name)?;
            // Reserve case variants and potential generated DOS short names even
            // if their long-name counterparts have not yet been published.
            let (stem, ext) = name.split_once('.').unwrap_or((name, ""));
            let short_alias = cfg!(windows)
                && stem.len() <= 8
                && ext.len() <= 3
                && stem.rsplit_once('~').is_some_and(|(_, suffix)| {
                    !suffix.is_empty() && suffix.bytes().all(|c| c.is_ascii_digit())
                });
            if short_alias || !names.insert(name.to_uppercase()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "aliased journal names",
                ));
            }
        }
        Ok(())
    }

    fn validate_files(&self, directory: &SafeDir) -> io::Result<()> {
        let mut files = HashSet::new();
        for name in [LOCK, OWNER].into_iter().chain(self.names()) {
            // Non-regular entries are reported by the slot operation that owns
            // them, including post-commit cleanup diagnostics.
            if let Ok(file) = directory.open_file(name)
                && !files.insert(FileIdentity::of(&file)?)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "aliased journal files",
                ));
            }
        }
        Ok(())
    }

    fn fingerprint(&self) -> blake3::Hash {
        let mut hash = blake3::Hasher::new();
        hash.update(self.magic)
            .update(&[u8::from(self.record_next_digests)]);
        for name in self.names() {
            hash.update(name.as_bytes()).update(&[0]);
        }
        hash.finalize()
    }
}

impl JournaledDirCommit<'_, '_> {
    pub(super) fn lock(&self) -> io::Result<File> {
        self.spec.validate_names()?;
        let lock = self.directory.lock_file(LOCK)?;
        lock.try_lock().map_err(io::Error::from)?;
        self.spec.validate_files(self.directory)?;
        Ok(lock)
    }
}

pub(super) struct Ownership(Vec<u8>);

impl Ownership {
    pub(super) fn record(
        dir: &SafeDir,
        spec: &JournalSpec<'_>,
        backups: &mut [(&str, Option<StagedFile<'_>>)],
    ) -> io::Result<()> {
        let mut bytes = spec.fingerprint().as_bytes().to_vec();
        for (_, file) in backups {
            let token = match file {
                Some(file) => identity_token(FileIdentity::of(file.file())?),
                None => [0; 24],
            };
            bytes.extend(token);
        }
        bytes.extend(*blake3::hash(&bytes).as_bytes());
        let mut stage = dir.stage_file(false)?;
        stage.file().write_all(&bytes)?;
        stage.file().sync_all()?;
        stage.publish(OWNER, false)?;
        dir.sync_entries()
    }

    pub(super) fn read(dir: &SafeDir, spec: &JournalSpec<'_>) -> io::Result<Option<Self>> {
        let Some(mut file) = optional_not_found(dir.open_file(OWNER))? else {
            return Ok(None);
        };
        let len = 32 + 24 * spec.entries.len();
        let bytes = crate::vfs::read_bounded(&mut file, len + 32)?;
        if bytes.len() != len + 32
            || &bytes[..32] != spec.fingerprint().as_bytes()
            || &bytes[len..] != blake3::hash(&bytes[..len]).as_bytes()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "journal ownership mismatch",
            ));
        }
        Ok(Some(Self(bytes)))
    }

    fn owns(&self, index: usize, file: &File) -> io::Result<bool> {
        let start = 32 + 24 * index;
        Ok(self.0[start..start + 24] == identity_token(FileIdentity::of(file)?))
    }
}

pub(super) fn cleanup<E>(
    dir: &SafeDir,
    spec: &JournalSpec<'_>,
    previous: Option<&[Option<blake3::Hash>]>,
    map_io: &mut impl FnMut(JournalOp, Option<usize>, io::Error) -> E,
) -> Result<(), E> {
    let owner = Ownership::read(dir, spec).map_err(|e| map_io(JournalOp::ReadJournal, None, e))?;
    for (index, &(_, name)) in spec.entries.iter().enumerate() {
        let remove = || -> io::Result<()> {
            let Some(mut file) = optional_not_found(dir.open_publish_file(name))? else {
                return Ok(());
            };
            let owned = match &owner {
                Some(record) => record.owns(index, file.file())?,
                None => match previous.and_then(|p| p[index]) {
                    Some(digest) => hash_file(file.file())? == digest,
                    None => false,
                },
            };
            if !owned {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "unowned journal backup",
                ));
            }
            file.remove()
        };
        remove().map_err(|e| map_io(JournalOp::RemoveBackup, Some(index), e))?;
    }
    if owner.is_some() {
        dir.sync_entries()
            .and_then(|()| remove_if_present(dir, OWNER))
            .and_then(|()| dir.sync_entries())
            .map_err(|e| map_io(JournalOp::RemoveBackup, None, e))?;
    }
    Ok(())
}

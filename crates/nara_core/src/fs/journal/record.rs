use super::*;
use std::io::SeekFrom;

/// A target no longer belongs to the transaction. The marker and backups remain for inspection.
#[derive(Debug)]
pub struct RecoveryConflict {
    pub slot: usize,
    pub target: String,
}
impl std::fmt::Display for RecoveryConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "journal target {} changed outside the transaction",
            self.target
        )
    }
}
impl std::error::Error for RecoveryConflict {}
fn conflict(slot: usize, target: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        RecoveryConflict {
            slot,
            target: target.into(),
        },
    )
}
pub(super) fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid pending recovery record",
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Image {
    token: [u8; 24],
    pub digest: blake3::Hash,
}
impl Image {
    pub(super) fn new(file: &File, digest: blake3::Hash) -> io::Result<Self> {
        Ok(Self {
            token: identity_token(FileIdentity::of(file)?),
            digest,
        })
    }
    fn read(file: &mut File) -> io::Result<Self> {
        file.rewind()?;
        let digest = hash_file(file)?;
        Self::new(file, digest)
    }
}
#[derive(Clone, Copy)]
pub(super) struct Slot {
    pub previous: Option<Image>,
    expected: Option<blake3::Hash>,
    // Write-ahead intent. A matching target identity witnesses completion even
    // if the process died immediately after rename. None is a deletion intent.
    intent: Option<Option<Image>>,
    published: bool,
}
impl Slot {
    pub(super) fn new(previous: Option<Image>, expected: Option<blake3::Hash>) -> Self {
        Self {
            previous,
            expected,
            intent: None,
            published: false,
        }
    }
    fn encode(self, index: usize) -> [u8; SIZE] {
        let mut data = [0; SIZE];
        if let Some(old) = self.previous {
            data[0] = 1;
            data[1..25].copy_from_slice(&old.token);
            data[25..57].copy_from_slice(old.digest.as_bytes());
        }
        if let Some(expected) = self.expected {
            data[57] = 1;
            data[58..90].copy_from_slice(expected.as_bytes());
        }
        if let Some(intent) = self.intent {
            data[90] = 1;
            if let Some(new) = intent {
                data[90] = 2;
                data[91..115].copy_from_slice(&new.token);
                data[115..147].copy_from_slice(new.digest.as_bytes());
            }
        }
        if self.published {
            data[90] += 2;
        }
        let hash = blake3::Hasher::new()
            .update(&(index as u64).to_le_bytes())
            .update(&data[..147])
            .finalize();
        data[147..].copy_from_slice(hash.as_bytes());
        data
    }
    fn decode(data: &[u8; SIZE], index: usize) -> io::Result<Self> {
        let hash = |i: usize| blake3::Hash::from_bytes(data[i..i + 32].try_into().unwrap());
        let image = |i: usize| Image {
            token: data[i..i + 24].try_into().unwrap(),
            digest: hash(i + 24),
        };
        let slot = Self {
            previous: (data[0] == 1).then(|| image(1)),
            expected: (data[57] == 1).then(|| hash(58)),
            published: matches!(data[90], 3 | 4),
            intent: match data[90] {
                1 | 3 => Some(None),
                2 | 4 => Some(Some(image(91))),
                _ => None,
            },
        };
        if &slot.encode(index) != data {
            return Err(invalid());
        }
        Ok(slot)
    }
}
const SIZE: usize = 179;
const HEADER: usize = 48;
fn header(spec: &JournalSpec<'_>) -> [u8; HEADER] {
    let mut bytes = [0; HEADER];
    bytes[..4].copy_from_slice(spec.magic);
    bytes[4..8].copy_from_slice(&2u32.to_le_bytes());
    bytes[8..16].copy_from_slice(&((HEADER + spec.entries.len() * SIZE) as u64).to_le_bytes());
    let hash = blake3::hash(&bytes[..16]);
    bytes[16..].copy_from_slice(hash.as_bytes());
    bytes
}
pub(super) fn write_journal(
    file: &mut File,
    spec: &JournalSpec<'_>,
    slots: &[Slot],
) -> io::Result<()> {
    file.write_all(&header(spec))?;
    for (i, slot) in slots.iter().enumerate() {
        file.write_all(&slot.encode(i))?;
    }
    Ok(())
}
pub(super) fn read_journal(
    file: &mut File,
    spec: &JournalSpec<'_>,
    owner: &Ownership,
) -> io::Result<Vec<Slot>> {
    let count = spec.entries.len();
    if !owner.owns(count, file)? || file.metadata()?.len() != (HEADER + count * SIZE) as u64 {
        return Err(invalid());
    }
    let mut buf = [0; HEADER];
    file.read_exact(&mut buf)?;
    if buf != header(spec) {
        return Err(invalid());
    }
    (0..count)
        .map(|i| {
            let mut data = [0; SIZE];
            file.read_exact(&mut data)?;
            Slot::decode(&data, i)
        })
        .collect()
}

// The directory holds only a weak reference. Dropping the pending handle
// immediately ends enrollment, including for callers staging after begin().
pub(in crate::fs) struct Publication {
    file: File,
    names: std::collections::HashMap<String, usize>,
    pub(super) slots: Vec<Slot>,
}
impl Publication {
    fn persist(&mut self, i: usize, slot: Slot) -> io::Result<()> {
        self.file
            .seek(SeekFrom::Start((HEADER + i * SIZE) as u64))?;
        self.file.write_all(&slot.encode(i))?;
        self.file.sync_all()?;
        self.slots[i] = slot;
        Ok(())
    }
    pub(super) fn attach(
        dir: &SafeDir,
        spec: &JournalSpec<'_>,
        file: &File,
        slots: Vec<Slot>,
    ) -> io::Result<Arc<Mutex<Self>>> {
        let names = spec
            .entries
            .iter()
            .enumerate()
            .map(|(i, &(name, _))| (name.to_owned(), i))
            .collect();
        let log = Arc::new(Mutex::new(Self {
            file: file.try_clone()?,
            names,
            slots,
        }));
        *dir.publication.lock().map_err(|_| invalid())? = Arc::downgrade(&log);
        Ok(log)
    }
}
pub(in crate::fs) fn prepare_publish(
    dir: &SafeDir,
    name: &str,
    file: Option<&mut File>,
    replace: bool,
) -> io::Result<bool> {
    let Some(active) = dir.publication.lock().map_err(|_| invalid())?.upgrade() else {
        return Ok(replace);
    };
    let mut log = active.lock().map_err(|_| invalid())?;
    let Some(&i) = log.names.get(name) else {
        return Ok(replace);
    };
    let mut slot = log.slots[i];
    let expected = slot.intent.unwrap_or(slot.previous);
    let new = file.map(Image::read).transpose()?;
    if expected.is_some() && !replace {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    slot.intent = Some(new);
    slot.published = false;
    log.persist(i, slot)?;
    let mut target = optional_not_found(dir.open_publish_file(name))?;
    let actual = target
        .as_mut()
        .map(|target| Image::read(target.file()))
        .transpose()?;
    if actual != expected {
        return Err(conflict(i, name));
    }
    // No unconditional overwrite after a path check. The durable backup
    // covers a crash between retiring the verified handle and NOREPLACE.
    if new.is_some()
        && let Some(target) = target
    {
        target.remove_verified().map_err(|_| conflict(i, name))?;
    }
    Ok(false)
}

pub(in crate::fs) fn complete_publish(dir: &SafeDir, name: &str) -> io::Result<()> {
    let Some(active) = dir.publication.lock().map_err(|_| invalid())?.upgrade() else {
        return Ok(());
    };
    let mut log = active.lock().map_err(|_| invalid())?;
    let Some(&i) = log.names.get(name) else {
        return Ok(());
    };
    let mut slot = log.slots[i];
    slot.published = true;
    log.persist(i, slot)
        .map_err(crate::vfs::CommitPhase::published)
}

pub(super) fn matches_publication(
    dir: &SafeDir,
    spec: &JournalSpec<'_>,
    slots: &[Slot],
) -> io::Result<bool> {
    for (&(name, _), slot) in spec.entries.iter().zip(slots) {
        let actual = optional_not_found(dir.open_file(name))?
            .as_mut()
            .map(Image::read)
            .transpose()?;
        if actual.map(|v| v.digest) != slot.expected
            || actual != slot.intent.unwrap_or(slot.previous)
        {
            return Ok(false);
        }
    }
    Ok(true)
}
fn restore(
    dir: &SafeDir,
    spec: &JournalSpec<'_>,
    slot: Slot,
    owner: &Ownership,
    i: usize,
    apply: bool,
) -> io::Result<()> {
    let (name, backup) = spec.entries[i];
    let mut current = optional_not_found(dir.open_publish_file(name))?;
    let actual = current
        .as_mut()
        .map(|f| Image::read(f.file()))
        .transpose()?;
    if actual == slot.previous {
        return Ok(());
    }
    if let (Some(old), Some(now), Some(file)) = (slot.previous, actual, current.as_mut())
        && old.digest == now.digest
        && owner.owns(i, file.file())?
    {
        return Ok(());
    }
    if slot.intent.is_none() || (actual.is_some() && slot.intent != Some(actual)) {
        return Err(conflict(i, name));
    }
    let mut restore = None;
    if let Some(old) = slot.previous {
        let Some(mut file) = optional_not_found(dir.open_publish_file(backup))? else {
            owner.reserve_repair(dir, spec, i)?;
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "missing rollback file for {name}. Restore its original bytes in place at {backup} before retrying"
                ),
            ));
        };
        if !owner.owns(i, file.file())? || hash_file(file.file())? != old.digest {
            return Err(invalid());
        }
        restore = Some(file);
    }
    if apply {
        if let Some(mut file) = current {
            if Some(Image::read(file.file())?) != actual {
                return Err(conflict(i, name));
            }
            file.remove_verified().map_err(|_| conflict(i, name))?;
        }
        if let Some(mut file) = restore {
            file.publish(name, false).map_err(|e| {
                if e.kind() == io::ErrorKind::AlreadyExists {
                    conflict(i, name)
                } else {
                    e
                }
            })?;
        }
    }
    Ok(())
}
pub(super) fn rollback<E>(
    dir: &SafeDir,
    spec: &JournalSpec<'_>,
    slots: &[Slot],
    owner: &Ownership,
    reverse_prefix: Option<usize>,
    map: &mut impl FnMut(JournalOp, Option<usize>, io::Error) -> E,
) -> Result<(), E> {
    // Ordered plans restore dependent manifests last. Prefix rollback unwinds
    // the successfully published operations in reverse order.
    for (apply, count) in [
        (false, slots.len()),
        (true, reverse_prefix.unwrap_or(slots.len())),
    ] {
        for offset in 0..count {
            let i = if reverse_prefix.is_some() {
                count - 1 - offset
            } else {
                offset
            };
            restore(dir, spec, slots[i], owner, i, apply)
                .map_err(|e| map(JournalOp::RestoreTarget, Some(i), e))?;
        }
    }
    Ok(())
}

#[test]
fn apply_rechecks_target_and_recovery_recognizes_already_restored_backups() {
    for replace in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SafeDir::open_root(tmp.path()).unwrap();
        let spec = JournalSpec {
            magic: b"TEST",
            pending_name: "pending",
            entries: &[("target", "backup")],
            record_next_digests: false,
            public_backups: false,
        };
        let journal = JournaledDirCommit::new(&dir, spec);
        dir.write_atomic("target", b"before", false).unwrap();
        let pending = journal.begin(None).unwrap();
        dir.write_atomic("target", b"new", false).unwrap();
        let slot = pending.publication.lock().unwrap().slots[0];
        assert!(slot.published);
        restore(&dir, &spec, slot, &pending.owner, 0, false).unwrap();
        if replace {
            SafeDir::open_root(tmp.path())
                .unwrap()
                .write_atomic("target", b"new", false)
                .unwrap();
        }
        let applied = restore(&dir, &spec, slot, &pending.owner, 0, true);
        drop(pending);
        if replace {
            assert!(
                applied
                    .unwrap_err()
                    .get_ref()
                    .unwrap()
                    .is::<RecoveryConflict>()
            );
            assert!(journal.recover().is_err());
            assert!(journal.has_pending().unwrap());
            assert_eq!(std::fs::read(tmp.path().join("target")).unwrap(), b"new");
            assert_eq!(std::fs::read(tmp.path().join("backup")).unwrap(), b"before");
        } else {
            applied.unwrap();
            journal.recover().unwrap();
            journal.recover().unwrap();
            assert!(!journal.has_pending().unwrap());
            assert_eq!(std::fs::read(tmp.path().join("target")).unwrap(), b"before");
        }
    }
}

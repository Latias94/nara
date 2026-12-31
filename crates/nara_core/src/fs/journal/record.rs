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
// The immutable snapshot is followed by checksummed, position-bound intents.
// An intent is synced before its target can move. A torn tail cannot erase any
// earlier image, including one published by a prior operation on the same slot.
pub(super) struct Slot {
    pub previous: Option<Image>,
    expected: Option<blake3::Hash>,
    intents: Vec<Option<Image>>,
    quarantine: String,
}
impl Slot {
    pub(super) fn new(previous: Option<Image>, expected: Option<blake3::Hash>) -> Self {
        Self {
            previous,
            expected,
            intents: Vec::new(),
            quarantine: String::new(),
        }
    }
    // Enroll conservatively at durable intent, before the first possible mutation.
    pub(super) fn mutated(&self) -> bool {
        !self.intents.is_empty()
    }
    fn current(&self) -> Option<Image> {
        self.intents.last().copied().unwrap_or(self.previous)
    }
    fn owns(&self, image: Image) -> bool {
        self.previous == Some(image) || self.intents.contains(&Some(image))
    }
    fn encode(&self, index: usize) -> [u8; SIZE] {
        let mut data = [0; SIZE];
        encode_image(&mut data[..57], self.previous);
        if let Some(expected) = self.expected {
            data[57] = 1;
            data[58..90].copy_from_slice(expected.as_bytes());
        }
        let hash = checksum(index as u64, &data[..90]);
        data[90..].copy_from_slice(hash.as_bytes());
        data
    }
    fn decode(data: &[u8; SIZE], index: usize) -> io::Result<Self> {
        let slot = Self::new(
            decode_image(&data[..57])?,
            (data[57] == 1).then(|| blake3::Hash::from_bytes(data[58..90].try_into().unwrap())),
        );
        if &slot.encode(index) != data {
            return Err(invalid());
        }
        Ok(slot)
    }
}
fn checksum(position: u64, bytes: &[u8]) -> blake3::Hash {
    blake3::Hasher::new()
        .update(&position.to_le_bytes())
        .update(bytes)
        .finalize()
}
fn encode_image(data: &mut [u8], image: Option<Image>) {
    if let Some(image) = image {
        data[0] = 1;
        data[1..25].copy_from_slice(&image.token);
        data[25..57].copy_from_slice(image.digest.as_bytes());
    }
}
fn decode_image(data: &[u8]) -> io::Result<Option<Image>> {
    match data[0] {
        0 if data.iter().all(|b| *b == 0) => Ok(None),
        1 => Ok(Some(Image {
            token: data[1..25].try_into().unwrap(),
            digest: blake3::Hash::from_bytes(data[25..57].try_into().unwrap()),
        })),
        _ => Err(invalid()),
    }
}
const SIZE: usize = 122;
const INTENT: usize = 8 + 57 + 32;
const HEADER: usize = 64;
fn header(spec: &JournalSpec<'_>, nonce: &[u8]) -> [u8; HEADER] {
    let mut bytes = [0; HEADER];
    bytes[..4].copy_from_slice(spec.magic);
    bytes[4..8].copy_from_slice(&3u32.to_le_bytes());
    bytes[8..16].copy_from_slice(&((HEADER + spec.entries.len() * SIZE) as u64).to_le_bytes());
    bytes[16..32].copy_from_slice(nonce);
    let hash = blake3::hash(&bytes[..32]);
    bytes[32..].copy_from_slice(hash.as_bytes());
    bytes
}
pub(super) fn write_journal(
    file: &mut File,
    spec: &JournalSpec<'_>,
    slots: &mut [Slot],
) -> io::Result<()> {
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(io::Error::other)?;
    assign_quarantines(slots, &nonce);
    file.write_all(&header(spec, &nonce))?;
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
    if !owner.owns(count, file)? || file.metadata()?.len() < (HEADER + count * SIZE) as u64 {
        return Err(invalid());
    }
    let mut buf = [0; HEADER];
    file.read_exact(&mut buf)?;
    if buf != header(spec, &buf[16..32]) {
        return Err(invalid());
    }
    let mut slots = (0..count)
        .map(|i| {
            let mut data = [0; SIZE];
            file.read_exact(&mut data)?;
            Slot::decode(&data, i)
        })
        .collect::<io::Result<Vec<_>>>()?;
    assign_quarantines(&mut slots, &buf[16..32]);
    let len = file.metadata()?.len();
    let mut position = (HEADER + count * SIZE) as u64;
    while position + INTENT as u64 <= len {
        let mut data = [0; INTENT];
        file.read_exact(&mut data)?;
        if checksum(position, &data[..65]).as_bytes() != &data[65..] {
            if position + INTENT as u64 == len {
                // The append may have reached its final length before the last sector.
                // Only preceding synced intents are authoritative in that case.
                break;
            }
            return Err(invalid());
        }
        let i = usize::try_from(u64::from_le_bytes(data[..8].try_into().unwrap()))
            .map_err(|_| invalid())?;
        slots
            .get_mut(i)
            .ok_or_else(invalid)?
            .intents
            .push(decode_image(&data[8..65])?);
        position += INTENT as u64;
    }
    Ok(slots)
}
fn assign_quarantines(slots: &mut [Slot], nonce: &[u8]) {
    for (i, slot) in slots.iter_mut().enumerate() {
        slot.quarantine = format!(
            ".nara-journal.quarantine-{}",
            checksum(i as u64, nonce).to_hex()
        );
    }
}
impl PendingJournal<'_, '_> {
    /// Publish a staged file to the named slot of this transaction only.
    pub fn publish(
        &mut self,
        i: usize,
        file: &mut StagedFile<'_>,
        replace: bool,
    ) -> io::Result<()> {
        file.validate_stage(self.directory)?;
        self.apply(i, Some(file), replace, |_| Ok(()))
    }
    /// Withdraw the current slot image, retaining all prior identities for recovery.
    pub fn remove(&mut self, i: usize) -> io::Result<()> {
        self.apply(i, None, true, |_| Ok(()))
    }

    pub(super) fn record_intent(
        &mut self,
        i: usize,
        file: Option<&mut File>,
        checkpoint: &mut impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<()> {
        let image = file.map(Image::read).transpose()?;
        let log = self.journal.file();
        let position = log.seek(SeekFrom::End(0))?;
        let mut data = [0; INTENT];
        data[..8].copy_from_slice(&(i as u64).to_le_bytes());
        encode_image(&mut data[8..65], image);
        let hash = checksum(position, &data[..65]);
        data[65..].copy_from_slice(hash.as_bytes());
        log.write_all(&data)?;
        checkpoint(Boundary::JournalSync)?;
        log.sync_all()?;
        self.slots[i].intents.push(image);
        Ok(())
    }
    fn apply(
        &mut self,
        i: usize,
        mut file: Option<&mut StagedFile<'_>>,
        replace: bool,
        mut checkpoint: impl FnMut(Boundary) -> io::Result<()>,
    ) -> io::Result<()> {
        if self.state != JournalState::Active {
            return Err(invalid());
        }
        let &(name, _) = self
            .spec
            .entries
            .get(i)
            .ok_or(io::ErrorKind::InvalidInput)?;
        let expected = self.slots[i].current();
        if expected.is_some() && !replace {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        // Fail closed even on unwinding. Only a complete rollback can reopen finish.
        self.state = JournalState::RollbackRequired;
        self.record_intent(
            i,
            file.as_deref_mut().map(StagedFile::file),
            &mut checkpoint,
        )?;
        checkpoint(Boundary::IntentSynced)?;
        if let Some(old) = expected {
            retire(self.directory, name, i, &self.slots[i], old)?;
            checkpoint(Boundary::Retired)?;
        } else if optional_not_found(self.directory.open_file(name))?.is_some() {
            return Err(conflict(i, name));
        }
        if let Some(file) = file {
            file.publish_in(self.directory, name, false)
                .map_err(|e| collision(e, i, name))?;
            checkpoint(Boundary::Renamed).map_err(crate::vfs::CommitPhase::published)?;
        }
        self.state = JournalState::Active;
        Ok(())
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Boundary {
    JournalSync,
    IntentSynced,
    Retired,
    Renamed,
}
fn collision(error: io::Error, i: usize, name: &str) -> io::Error {
    if error.kind() == io::ErrorKind::AlreadyExists {
        conflict(i, name)
    } else {
        error
    }
}
// Separate ownership mismatches from failures to open, read, rename or remove.
struct IdentityMismatch;
fn check_image(actual: Image, expected: Image) -> Result<(), IdentityMismatch> {
    (actual == expected).then_some(()).ok_or(IdentityMismatch)
}
fn return_foreign(mut file: StagedFile<'_>, i: usize, name: &str) -> io::Error {
    // If another creator won the name, the recorded quarantine preserves both.
    let _ = file.publish(name, false);
    conflict(i, name)
}
fn retire(dir: &SafeDir, name: &str, i: usize, slot: &Slot, expected: Image) -> io::Result<()> {
    let quarantine = &slot.quarantine;
    #[cfg(unix)]
    {
        use rustix::fs::{RenameFlags, renameat_with};
        renameat_with(
            &dir.handle,
            name,
            &dir.handle,
            quarantine.as_str(),
            RenameFlags::NOREPLACE,
        )
        .map_err(io::Error::from)
        .map_err(|e| collision(e, i, name))?;
    }
    #[cfg(windows)]
    dir.open_publish_file(name)?
        .publish(quarantine, false)
        .map_err(|e| collision(e, i, name))?;
    let mut moved = dir.open_publish_file(quarantine).inspect_err(|_| {
        #[cfg(unix)]
        {
            // A competing symlink or non-regular entry cannot be opened. Return
            // its name without following it and without displacing a successor.
            use rustix::fs::{RenameFlags, renameat_with};
            let _ = renameat_with(
                &dir.handle,
                quarantine.as_str(),
                &dir.handle,
                name,
                RenameFlags::NOREPLACE,
            );
        }
    })?;
    if check_image(Image::read(moved.file())?, expected).is_err() {
        return Err(return_foreign(moved, i, name));
    }
    unlink_moved(dir, moved)
}
#[cfg(unix)]
fn unlink_moved(dir: &SafeDir, mut moved: StagedFile<'_>) -> io::Result<()> {
    let name = moved.staging_name().to_owned();
    crate::fs::native::unlink_quarantine(&dir.handle, moved.file(), &name)
}
#[cfg(windows)]
fn unlink_moved(_: &SafeDir, moved: StagedFile<'_>) -> io::Result<()> {
    moved.remove_verified()
}
pub(super) fn recover_quarantine(
    dir: &SafeDir,
    name: &str,
    i: usize,
    slot: &Slot,
) -> io::Result<()> {
    if !slot.mutated() {
        return Ok(());
    }
    if let Some(mut moved) = optional_not_found(dir.open_publish_file(&slot.quarantine))? {
        if !slot.owns(Image::read(moved.file())?) {
            return Err(return_foreign(moved, i, name));
        }
        unlink_moved(dir, moved)?;
    }
    Ok(())
}
pub(super) fn verify_commit(
    dir: &SafeDir,
    spec: &JournalSpec<'_>,
    slots: &[Slot],
) -> io::Result<()> {
    for (i, slot) in slots.iter().enumerate() {
        let name = spec.entries[i].0;
        let actual = optional_not_found(dir.open_file(name))?
            .as_mut()
            .map(Image::read)
            .transpose()?;
        if actual != slot.current() {
            return Err(conflict(i, name));
        }
        if spec.record_next_digests && actual.map(|a| a.digest) != slot.expected {
            return Err(invalid());
        }
    }
    Ok(())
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
        if actual.map(|v| v.digest) != slot.expected || actual != slot.current() {
            return Ok(false);
        }
    }
    Ok(true)
}
fn restore(
    dir: &SafeDir,
    spec: &JournalSpec<'_>,
    slot: &Slot,
    owner: &Ownership,
    i: usize,
    apply: bool,
) -> io::Result<()> {
    let (name, backup) = spec.entries[i];
    // A reader can deny replacement on Windows. An unchanged target needs
    // only read access. retire() acquires and verifies its own rename handle.
    let mut current = optional_not_found(dir.open_file(name))?;
    let actual = current.as_mut().map(Image::read).transpose()?;
    if actual == slot.previous {
        return Ok(());
    }
    if let (Some(old), Some(now), Some(file)) = (slot.previous, actual, current.as_mut())
        && old.digest == now.digest
        && owner.owns(i, file)?
    {
        return Ok(());
    }
    if !slot.mutated() || actual.is_some_and(|a| !slot.owns(a)) {
        return Err(conflict(i, name));
    }
    #[cfg(windows)]
    if !apply && let Some(image) = actual {
        // Check delete access before rolling back any other slot.
        let mut target = dir.open_publish_file(name)?;
        if identity_token(FileIdentity::of(target.file())?) != image.token {
            return Err(conflict(i, name));
        }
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
        drop(current);
        if let Some(image) = actual {
            retire(dir, name, i, slot, image)?;
        }
        if let Some(mut file) = restore {
            file.publish(name, false)
                .map_err(|e| collision(e, i, name))?;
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
    for apply in [false, true] {
        for offset in 0..slots.len() {
            let i = if reverse_prefix.is_some() {
                slots.len() - 1 - offset
            } else {
                offset
            };
            let slot = &slots[i];
            if apply && reverse_prefix.is_some_and(|n| i >= n) && !slot.mutated() {
                continue;
            }
            let result = if apply {
                Ok(())
            } else {
                recover_quarantine(dir, spec.entries[i].0, i, slot)
            };
            result
                .and_then(|()| restore(dir, spec, slot, owner, i, apply))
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
        let mut pending = journal.begin(None).unwrap();
        let mut stage = dir.stage_file(false).unwrap();
        stage.file().write_all(b"new").unwrap();
        pending.publish(0, &mut stage, true).unwrap();
        let slot = &pending.slots[0];
        assert!(slot.mutated());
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

#[cfg(test)]
mod faults {
    use super::*;
    const SPEC: JournalSpec<'static> = JournalSpec {
        magic: b"TEST",
        pending_name: "pending",
        entries: &[("manifest", "backup")],
        public_backups: false,
        record_next_digests: false,
    };
    fn stage<'a>(dir: &'a SafeDir, bytes: &[u8]) -> StagedFile<'a> {
        let mut s = dir.stage_file(false).unwrap();
        s.file().write_all(bytes).unwrap();
        s.file().sync_all().unwrap();
        s
    }
    #[test]
    fn prefix_zero_covers_faults_and_failed_operations_cannot_finish() {
        for boundary in [Boundary::JournalSync, Boundary::Retired, Boundary::Renamed] {
            for rollback in [false, true] {
                let tmp = tempfile::tempdir().unwrap();
                let dir = SafeDir::open_root(tmp.path()).unwrap();
                dir.write_atomic("manifest", b"old", false).unwrap();
                let journal = JournaledDirCommit::new(&dir, SPEC);
                let mut pending = journal.begin(None).unwrap();
                let error = pending
                    .apply(0, Some(&mut stage(&dir, b"new")), true, |at| {
                        if at == boundary {
                            Err(io::ErrorKind::StorageFull.into())
                        } else {
                            Ok(())
                        }
                    })
                    .unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::StorageFull);
                if rollback {
                    pending.rollback_prefix_with(0, |_, _, e| e).unwrap();
                    pending.finish().unwrap();
                } else {
                    assert!(pending.finish().is_err());
                    assert!(journal.has_pending().unwrap());
                    assert_eq!(std::fs::read(tmp.path().join("backup")).unwrap(), b"old");
                    journal.recover().unwrap();
                }
                assert_eq!(std::fs::read(tmp.path().join("manifest")).unwrap(), b"old");
            }
        }
    }
    #[test]
    fn repeated_publish_or_withdraw_retains_prior_image_even_with_torn_tail() {
        for withdraw in [false, true] {
            for torn in [false, true] {
                let tmp = tempfile::tempdir().unwrap();
                let dir = SafeDir::open_root(tmp.path()).unwrap();
                dir.write_atomic("manifest", b"old", false).unwrap();
                let journal = JournaledDirCommit::new(&dir, SPEC);
                let mut pending = journal.begin(None).unwrap();
                pending
                    .publish(0, &mut stage(&dir, b"first"), true)
                    .unwrap();
                pending
                    .publish(0, &mut stage(&dir, b"second"), true)
                    .unwrap();
                let mut next = stage(&dir, b"third");
                pending
                    .apply(0, (!withdraw).then_some(&mut next), true, |at| {
                        if at == Boundary::IntentSynced {
                            Err(io::ErrorKind::Interrupted.into())
                        } else {
                            Ok(())
                        }
                    })
                    .unwrap_err();
                if torn {
                    let log = pending.journal.file();
                    log.set_len(log.metadata().unwrap().len() - 17).unwrap();
                }
                drop(pending);
                journal.recover().unwrap();
                assert_eq!(std::fs::read(tmp.path().join("manifest")).unwrap(), b"old");
            }
        }
    }
    #[test]
    fn quarantine_returns_foreign_image_and_preserves_evidence() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SafeDir::open_root(tmp.path()).unwrap();
        dir.write_atomic("manifest", b"old", false).unwrap();
        let journal = JournaledDirCommit::new(&dir, SPEC);
        let mut pending = journal.begin(None).unwrap();
        let error = pending
            .apply(0, None, true, |at| {
                if at == Boundary::IntentSynced {
                    dir.write_atomic("manifest", b"foreign", false)?;
                }
                Ok(())
            })
            .unwrap_err();
        assert!(error.get_ref().unwrap().is::<RecoveryConflict>());
        assert!(pending.finish().is_err());
        assert!(journal.recover().is_err());
        assert_eq!(
            std::fs::read(tmp.path().join("manifest")).unwrap(),
            b"foreign"
        );
        assert_eq!(std::fs::read(tmp.path().join("backup")).unwrap(), b"old");
        assert!(journal.has_pending().unwrap());
    }

    #[test]
    fn recovery_finds_a_quarantine_left_between_move_and_verification() {
        for foreign in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = SafeDir::open_root(tmp.path()).unwrap();
            dir.write_atomic("manifest", b"old", false).unwrap();
            let journal = JournaledDirCommit::new(&dir, SPEC);
            let mut pending = journal.begin(None).unwrap();
            pending.publish(0, &mut stage(&dir, b"new"), true).unwrap();
            let name = pending.slots[0].quarantine.clone();
            if foreign {
                dir.write_atomic("manifest", b"foreign", false).unwrap();
            }
            dir.open_publish_file("manifest")
                .unwrap()
                .publish(&name, false)
                .unwrap();
            drop(pending);
            if foreign {
                let error = journal.recover().unwrap_err();
                assert!(error.get_ref().unwrap().is::<RecoveryConflict>());
                assert!(journal.has_pending().unwrap());
                assert_eq!(std::fs::read(tmp.path().join("backup")).unwrap(), b"old");
                assert_eq!(
                    std::fs::read(tmp.path().join("manifest")).unwrap(),
                    b"foreign"
                );
            } else {
                journal.recover().unwrap();
                assert_eq!(std::fs::read(tmp.path().join("manifest")).unwrap(), b"old");
            }
            assert!(!tmp.path().join(name).exists());
        }
    }
}

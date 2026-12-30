use super::*;
use std::collections::HashSet;

#[cfg(windows)]
const LOCK: &str = ".nara-journal.lock";
const OWNER: &str = ".nara-journal.owner";

impl JournalSpec<'_> {
    fn names(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.pending_name).chain(self.entries.iter().flat_map(|&(a, b)| [a, b]))
    }

    pub(super) fn validate_names(&self) -> io::Result<()> {
        let mut names = HashSet::new();
        for name in self.names() {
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
            let key = key(name);
            if short_alias
                || key.starts_with(".NARA-JOURNAL.")
                || !portable(name)
                || !names.insert(key)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "aliased journal names",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn validate_files(&self, directory: &SafeDir) -> io::Result<()> {
        let mut files = HashSet::new();
        let owner = self.owner_name();
        for name in self.names().chain([owner.as_str(), OWNER]) {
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

fn key(name: &str) -> String {
    name.to_lowercase().to_uppercase()
}

// Unicode 15.1.0. Exclude non-NFC scalars, nonzero combining classes,
// trailing scalars of canonical decomposition pairs and Hangul V/T Jamo.
// This is a conservative subset with one portable canonical spelling.
fn portable(name: &str) -> bool {
    !name.chars().any(|ch| {
        matches!(ch as u32,
            0x300..=0x34e | 0x350..=0x36f | 0x374 | 0x37e | 0x387 | 0x483..=0x487
            | 0x591..=0x5bd | 0x5bf | 0x5c1..=0x5c2 | 0x5c4..=0x5c5 | 0x5c7 | 0x610..=0x61a
            | 0x64b..=0x65f | 0x670 | 0x6d6..=0x6dc | 0x6df..=0x6e4 | 0x6e7..=0x6e8
            | 0x6ea..=0x6ed | 0x711 | 0x730..=0x74a | 0x7eb..=0x7f3 | 0x7fd | 0x816..=0x819
            | 0x81b..=0x823 | 0x825..=0x827 | 0x829..=0x82d | 0x859..=0x85b | 0x898..=0x89f
            | 0x8ca..=0x8e1 | 0x8e3..=0x8ff | 0x93c | 0x94d | 0x951..=0x954 | 0x958..=0x95f
            | 0x9bc | 0x9be | 0x9cd | 0x9d7 | 0x9dc..=0x9dd | 0x9df | 0x9fe | 0xa33 | 0xa36
            | 0xa3c | 0xa4d | 0xa59..=0xa5b | 0xa5e | 0xabc | 0xacd | 0xb3c | 0xb3e | 0xb4d
            | 0xb56..=0xb57 | 0xb5c..=0xb5d | 0xbbe | 0xbcd | 0xbd7 | 0xc3c | 0xc4d
            | 0xc55..=0xc56 | 0xcbc | 0xcc2 | 0xccd | 0xcd5..=0xcd6 | 0xd3b..=0xd3c | 0xd3e
            | 0xd4d | 0xd57 | 0xdca | 0xdcf | 0xddf | 0xe38..=0xe3a | 0xe48..=0xe4b
            | 0xeb8..=0xeba | 0xec8..=0xecb | 0xf18..=0xf19 | 0xf35 | 0xf37 | 0xf39 | 0xf43
            | 0xf4d | 0xf52 | 0xf57 | 0xf5c | 0xf69 | 0xf71..=0xf76 | 0xf78 | 0xf7a..=0xf7d
            | 0xf80..=0xf84 | 0xf86..=0xf87 | 0xf93 | 0xf9d | 0xfa2 | 0xfa7 | 0xfac | 0xfb5
            | 0xfb7 | 0xfb9 | 0xfc6 | 0x102e | 0x1037 | 0x1039..=0x103a | 0x108d
            | 0x1161..=0x1175 | 0x11a8..=0x11c2 | 0x135d..=0x135f | 0x1714..=0x1715 | 0x1734
            | 0x17d2 | 0x17dd | 0x18a9 | 0x1939..=0x193b | 0x1a17..=0x1a18 | 0x1a60
            | 0x1a75..=0x1a7c | 0x1a7f | 0x1ab0..=0x1abd | 0x1abf..=0x1ace | 0x1b34..=0x1b35
            | 0x1b44 | 0x1b6b..=0x1b73 | 0x1baa..=0x1bab | 0x1be6 | 0x1bf2..=0x1bf3 | 0x1c37
            | 0x1cd0..=0x1cd2 | 0x1cd4..=0x1ce0 | 0x1ce2..=0x1ce8 | 0x1ced | 0x1cf4
            | 0x1cf8..=0x1cf9 | 0x1dc0..=0x1dff | 0x1f71 | 0x1f73 | 0x1f75 | 0x1f77 | 0x1f79
            | 0x1f7b | 0x1f7d | 0x1fbb | 0x1fbe | 0x1fc9 | 0x1fcb | 0x1fd3 | 0x1fdb | 0x1fe3
            | 0x1feb | 0x1fee..=0x1fef | 0x1ff9 | 0x1ffb | 0x1ffd | 0x2000..=0x2001
            | 0x20d0..=0x20dc | 0x20e1 | 0x20e5..=0x20f0 | 0x2126 | 0x212a..=0x212b
            | 0x2329..=0x232a | 0x2adc | 0x2cef..=0x2cf1 | 0x2d7f | 0x2de0..=0x2dff
            | 0x302a..=0x302f | 0x3099..=0x309a | 0xa66f | 0xa674..=0xa67d | 0xa69e..=0xa69f
            | 0xa6f0..=0xa6f1 | 0xa806 | 0xa82c | 0xa8c4 | 0xa8e0..=0xa8f1 | 0xa92b..=0xa92d
            | 0xa953 | 0xa9b3 | 0xa9c0 | 0xaab0 | 0xaab2..=0xaab4 | 0xaab7..=0xaab8
            | 0xaabe..=0xaabf | 0xaac1 | 0xaaf6 | 0xabed | 0xf900..=0xfa0d | 0xfa10 | 0xfa12
            | 0xfa15..=0xfa1e | 0xfa20 | 0xfa22 | 0xfa25..=0xfa26 | 0xfa2a..=0xfa6d
            | 0xfa70..=0xfad9 | 0xfb1d..=0xfb1f | 0xfb2a..=0xfb36 | 0xfb38..=0xfb3c | 0xfb3e
            | 0xfb40..=0xfb41 | 0xfb43..=0xfb44 | 0xfb46..=0xfb4e | 0xfe20..=0xfe2f
            | 0x101fd | 0x102e0 | 0x10376..=0x1037a | 0x10a0d | 0x10a0f | 0x10a38..=0x10a3a
            | 0x10a3f | 0x10ae5..=0x10ae6 | 0x10d24..=0x10d27 | 0x10eab..=0x10eac
            | 0x10efd..=0x10eff | 0x10f46..=0x10f50 | 0x10f82..=0x10f85 | 0x11046 | 0x11070
            | 0x1107f | 0x110b9..=0x110ba | 0x11100..=0x11102 | 0x11127 | 0x11133..=0x11134
            | 0x11173 | 0x111c0 | 0x111ca | 0x11235..=0x11236 | 0x112e9..=0x112ea
            | 0x1133b..=0x1133c | 0x1133e | 0x1134d | 0x11357 | 0x11366..=0x1136c
            | 0x11370..=0x11374 | 0x11442 | 0x11446 | 0x1145e | 0x114b0 | 0x114ba | 0x114bd
            | 0x114c2..=0x114c3 | 0x115af | 0x115bf..=0x115c0 | 0x1163f | 0x116b6..=0x116b7
            | 0x1172b | 0x11839..=0x1183a | 0x11930 | 0x1193d..=0x1193e | 0x11943 | 0x119e0
            | 0x11a34 | 0x11a47 | 0x11a99 | 0x11c3f | 0x11d42 | 0x11d44..=0x11d45 | 0x11d97
            | 0x11f41..=0x11f42 | 0x16af0..=0x16af4 | 0x16b30..=0x16b36 | 0x16ff0..=0x16ff1
            | 0x1bc9e | 0x1d15e..=0x1d169 | 0x1d16d..=0x1d172 | 0x1d17b..=0x1d182
            | 0x1d185..=0x1d18b | 0x1d1aa..=0x1d1ad | 0x1d1bb..=0x1d1c0 | 0x1d242..=0x1d244
            | 0x1e000..=0x1e006 | 0x1e008..=0x1e018 | 0x1e01b..=0x1e021 | 0x1e023..=0x1e024
            | 0x1e026..=0x1e02a | 0x1e08f | 0x1e130..=0x1e136 | 0x1e2ae | 0x1e2ec..=0x1e2ef
            | 0x1e4ec..=0x1e4ef | 0x1e8d0..=0x1e8d6 | 0x1e944..=0x1e94a | 0x2f800..=0x2fa1d
        )
    })
}

const PREFIX: &str = ".nara-journal.owner-";
const STAGE: &str = ".nara-journal.stage-";
const LIMIT: usize = 32 * 1024 * 1024;
const RECORD: usize = 8 + 32 + 24 + 32;

fn mismatch() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "journal ownership mismatch")
}

impl JournalSpec<'_> {
    fn owner_name(&self) -> String {
        format!(
            "{PREFIX}{}",
            blake3::hash(self.pending_name.as_bytes()).to_hex()
        )
    }
    fn header(&self) -> io::Result<Vec<u8>> {
        let mut bytes = self.fingerprint().as_bytes().to_vec();
        for name in self.names() {
            bytes.extend(name.as_bytes());
            bytes.push(0);
        }
        bytes.push(0);
        bytes.extend(*blake3::hash(&bytes).as_bytes());
        if bytes.len() + (self.entries.len() + 1) * RECORD > LIMIT {
            return Err(mismatch());
        }
        Ok(bytes)
    }
}

impl JournaledDirCommit<'_, '_> {
    pub(super) fn lock(&self) -> io::Result<File> {
        self.spec.validate_names()?;
        #[cfg(unix)]
        let lock = {
            // A fresh description of the directory inode also excludes a
            // second transaction using the very same SafeDir.
            let file = super::super::native::open_dir(&self.directory.handle, ".", true)?;
            file.try_lock().map_err(io::Error::from)?;
            file
        };
        #[cfg(windows)]
        let lock = super::super::native::journal_lock(&self.directory.handle, LOCK)?;
        self.spec.validate_files(self.directory)?;
        let own = self.spec.owner_name();
        let occupied: HashSet<_> = self.spec.names().map(key).collect();
        let mut peer_files = HashSet::new();
        super::super::native::visit_dir_entries(&self.directory.handle, |entry| {
            let Some(name) = entry.name.to_str() else {
                return Ok(());
            };
            if name == own
                || !name.strip_prefix(PREFIX).is_some_and(|suffix| {
                    suffix.len() == 64 && suffix.bytes().all(|c| c.is_ascii_hexdigit())
                })
            {
                return Ok(());
            }
            let bytes = crate::vfs::read_bounded(&mut self.directory.open_file(name)?, LIMIT)?;
            let names = bytes.get(32..).ok_or_else(mismatch)?;
            let end = names
                .windows(2)
                .position(|pair| pair == [0, 0])
                .ok_or_else(mismatch)?;
            let len = 32 + end + 2;
            if bytes.get(len..len + 32) != Some(blake3::hash(&bytes[..len]).as_bytes().as_slice()) {
                return Err(mismatch());
            }
            for slot in std::str::from_utf8(&names[..end])
                .map_err(|_| mismatch())?
                .split(char::from(0))
            {
                if occupied.contains(&key(slot)) {
                    return Err(mismatch());
                }
                if let Some(file) = optional_not_found(self.directory.open_file(slot))? {
                    peer_files.insert(FileIdentity::of(&file)?);
                }
            }
            Ok(())
        })?;
        if !peer_files.is_empty() {
            for name in self.spec.names() {
                if let Some(file) = optional_not_found(self.directory.open_file(name))?
                    && peer_files.contains(&FileIdentity::of(&file)?)
                {
                    return Err(mismatch());
                }
            }
        }
        Ok(lock)
    }
}

pub(super) struct Ownership {
    name: String,
    slots: Vec<Option<([u8; 24], String)>>,
}

impl Ownership {
    pub(super) fn create<'a>(
        dir: &'a SafeDir,
        spec: &JournalSpec<'_>,
    ) -> io::Result<StagedFile<'a>> {
        let mut log = dir.stage_file_with_prefix(STAGE, false)?;
        log.file().write_all(&spec.header()?)?;
        log.file().sync_all()?;
        log.publish(&spec.owner_name(), false)?;
        dir.sync_entries()?;
        Ok(log)
    }

    // Each checksummed entry is durable before the first payload byte.
    pub(super) fn stage<'a>(
        dir: &'a SafeDir,
        log: &mut StagedFile<'_>,
        index: usize,
        public: bool,
    ) -> io::Result<StagedFile<'a>> {
        let mut stage = dir.stage_file_with_prefix(STAGE, public)?;
        let mut record = (index as u64).to_le_bytes().to_vec();
        record.extend(&stage.staging_name().as_bytes()[STAGE.len()..]);
        record.extend(identity_token(FileIdentity::of(stage.file())?));
        record.extend(*blake3::hash(&record).as_bytes());
        log.file().write_all(&record)?;
        log.file().sync_all()?;
        Ok(stage)
    }

    // A missing backup can only be repaired in place. Reserve a fresh inode
    // without replacing an existing path and persist its identity first. A
    // later recovery still requires the original digest and the reserved ID.
    pub(super) fn reserve_repair(
        &self,
        dir: &SafeDir,
        spec: &JournalSpec<'_>,
        index: usize,
    ) -> io::Result<bool> {
        if self.name == OWNER {
            return Ok(false);
        }
        let Some((token, stage_name)) = &self.slots[index] else {
            return Err(mismatch());
        };
        let backup = spec.entries[index].1;
        if let Some(mut stage) = optional_not_found(dir.open_publish_file(stage_name))? {
            // Resume a crash after updating the log but before reserving the name.
            if !self.owns(index, stage.file())? || stage.file().metadata()?.len() != 0 {
                return Err(mismatch());
            }
            stage.publish(backup, false)?;
        } else {
            let bytes = crate::vfs::read_bounded(&mut dir.open_file(&self.name)?, LIMIT)?;
            let header = spec.header()?;
            let records = bytes.strip_prefix(header.as_slice()).ok_or_else(mismatch)?;
            let mut log = dir.stage_file_with_prefix(STAGE, false)?;
            log.file().write_all(&header)?;
            let mut found = false;
            for record in records.as_chunks::<RECORD>().0 {
                if record[..8] == (index as u64).to_le_bytes() {
                    if &record[40..64] != token {
                        return Err(mismatch());
                    }
                    found = true;
                } else {
                    log.file().write_all(record)?;
                }
            }
            if !found {
                return Err(mismatch());
            }
            let mut stage = Self::stage(dir, &mut log, index, spec.public_backups)?;
            stage.file().sync_all()?;
            log.publish(&self.name, true)?;
            dir.sync_entries()?;
            stage.publish(backup, false)?;
        }
        dir.sync_entries()?;
        Ok(true)
    }

    pub(super) fn read(dir: &SafeDir, spec: &JournalSpec<'_>) -> io::Result<Option<Self>> {
        let mut slots = vec![None; spec.entries.len() + 1];
        let name = spec.owner_name();
        if let Some(mut file) = optional_not_found(dir.open_file(&name))? {
            let bytes = crate::vfs::read_bounded(&mut file, LIMIT)?;
            let header = spec.header()?;
            let tail = bytes.strip_prefix(header.as_slice()).ok_or_else(mismatch)?;
            // A torn last append precedes copying and cannot authorize a rename.
            for record in tail.as_chunks::<RECORD>().0 {
                if &record[64..] != blake3::hash(&record[..64]).as_bytes() {
                    return Err(mismatch());
                }
                let index = usize::try_from(u64::from_le_bytes(record[..8].try_into().unwrap()))
                    .map_err(|_| mismatch())?;
                let suffix = std::str::from_utf8(&record[8..40]).map_err(|_| mismatch())?;
                if !suffix.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(mismatch());
                }
                let slot = slots.get_mut(index).ok_or_else(mismatch)?;
                if slot.is_some() {
                    return Err(mismatch());
                }
                *slot = Some((
                    record[40..64].try_into().unwrap(),
                    format!("{STAGE}{suffix}"),
                ));
            }
            return Ok(Some(Self { name, slots }));
        }
        let Some(mut file) = optional_not_found(dir.open_file(OWNER))? else {
            return Ok(None);
        };
        let len = 32 + 24 * spec.entries.len();
        let bytes = crate::vfs::read_bounded(&mut file, len + 32)?;
        if bytes.len() != len + 32
            || &bytes[..32] != spec.fingerprint().as_bytes()
            || &bytes[len..] != blake3::hash(&bytes[..len]).as_bytes()
        {
            return Err(mismatch());
        }
        for (slot, token) in slots.iter_mut().zip(bytes[32..len].as_chunks::<24>().0) {
            *slot = Some((*token, String::new()));
        }
        Ok(Some(Self {
            name: OWNER.to_owned(),
            slots,
        }))
    }

    pub(super) fn owns(&self, index: usize, file: &File) -> io::Result<bool> {
        let token = identity_token(FileIdentity::of(file)?);
        Ok(self.slots[index]
            .as_ref()
            .is_some_and(|(expected, _)| *expected == token))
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
    if let Some(owner) = owner {
        for (token, name) in owner.slots.iter().flatten() {
            if name.is_empty() {
                continue;
            }
            let cleanup_stage = || -> io::Result<()> {
                if let Some(mut stage) = optional_not_found(dir.open_publish_file(name))? {
                    if identity_token(FileIdentity::of(stage.file())?) != *token {
                        return Err(mismatch());
                    }
                    stage.remove()?;
                }
                Ok(())
            };
            cleanup_stage().map_err(|e| map_io(JournalOp::RemoveBackup, None, e))?;
        }
        dir.sync_entries()
            .and_then(|()| remove_if_present(dir, &owner.name))
            .and_then(|()| dir.sync_entries())
            .map_err(|e| map_io(JournalOp::RemoveBackup, None, e))?;
    }
    Ok(())
}

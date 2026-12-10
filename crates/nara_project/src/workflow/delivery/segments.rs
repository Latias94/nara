use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read, Seek, Write},
    path::Path,
};

use nara_asset::{
    AssetProductRef, NpakEntryKind,
    cooked::{
        ASSET_BUILD_MANIFEST, AssetBuildManifest, AssetSegmentDescriptor, AssetSegmentProduct,
        NpakInput, SegmentId, write_npak,
    },
    source::{SourceDirectory, StagedSourceFile},
};
use nara_core::AssetId;

use super::{
    DeliveryError, GAME_ARCHIVE, PSO_MANIFEST, PSO_MANIFEST_COOKED, SegmentedDeliveryReport,
    assets::Pack,
    check_export_stop, check_stop,
    freshness::{ARCHIVE_RECEIPT, CookReceipt},
    write_archive,
};

struct Grouping<'a> {
    pack: &'a Pack,
    sources: BTreeMap<AssetId, Vec<AssetProductRef>>,
    index: BTreeMap<AssetProductRef, SegmentId>,
    groups: Vec<Vec<AssetProductRef>>,
}

impl<'a> Grouping<'a> {
    fn new(pack: &'a Pack, scenes: &[AssetId], declared: &[AssetId]) -> Self {
        let mut groups = Self {
            pack,
            sources: BTreeMap::new(),
            index: BTreeMap::new(),
            groups: Vec::new(),
        };
        for &key in pack.products.keys() {
            groups.sources.entry(key.source_id()).or_default().push(key);
        }
        let mut boot = declared
            .iter()
            .copied()
            .map(AssetProductRef::primary)
            .filter(|key| {
                matches!(
                    pack.products[key].kind,
                    NpakEntryKind::Font | NpakEntryKind::FretBundle | NpakEntryKind::FretAtlas
                )
            })
            .collect::<Vec<_>>();
        boot.extend(scenes.first().copied().map(AssetProductRef::primary));
        groups.group(boot, true);
        for &scene in scenes.iter().skip(1) {
            groups.group(vec![AssetProductRef::primary(scene)], false);
        }
        for key in pack.products.keys() {
            groups.group(vec![*key], false);
        }
        groups
    }

    fn group(&mut self, mut pending: Vec<AssetProductRef>, boot: bool) {
        let id = SegmentId(self.groups.len() as u32);
        let mut members = Vec::new();
        let mut sources = BTreeSet::new();
        while let Some(reference) = pending.pop() {
            if self.index.contains_key(&reference) {
                continue;
            }
            let payload = &self.pack.products[&reference];
            self.index.insert(reference, id);
            members.push(reference);
            pending.extend(payload.dependencies.iter().copied());
            if !boot && sources.insert(reference.source_id()) {
                pending.extend(self.sources[&reference.source_id()].iter().copied());
            }
        }
        if boot || !members.is_empty() {
            members.sort_unstable();
            self.groups.push(members);
        }
    }
}

pub(super) struct PublishedPacks {
    pub(super) manifest: AssetBuildManifest,
    pub(super) bytes: u64,
}

impl PublishedPacks {
    pub(super) fn report(&self, output: &Path) -> SegmentedDeliveryReport {
        SegmentedDeliveryReport {
            manifest: output.join(ASSET_BUILD_MANIFEST),
            packs: output.join("packs"),
            bytes: self.bytes + self.manifest.encode().len() as u64,
        }
    }

    fn stage_manifest<'a>(
        &self,
        output: &'a SourceDirectory,
        public: bool,
    ) -> io::Result<StagedSourceFile<'a>> {
        stage_bytes(output, &self.manifest.encode(), public)
    }
}

fn stage_bytes<'a>(
    directory: &'a SourceDirectory,
    bytes: &[u8],
    public: bool,
) -> io::Result<StagedSourceFile<'a>> {
    let mut file = directory.stage_file(public)?;
    file.file().write_all(bytes)?;
    file.file().sync_all()?;
    Ok(file)
}

fn stage_pso<'a>(
    directory: &'a SourceDirectory,
    pack: &Pack,
    public: bool,
) -> io::Result<[StagedSourceFile<'a>; 2]> {
    Ok([
        stage_bytes(directory, &pack.pso_manifest, public)?,
        stage_bytes(directory, &pack.pso_manifest_cooked, public)?,
    ])
}

pub(super) fn export_web(
    pack: &Pack,
    scenes: &[AssetId],
    declared: &[AssetId],
    output: &Path,
    stop: &mut impl FnMut() -> bool,
) -> Result<PublishedPacks, DeliveryError> {
    // The export staging directory is owned by this invocation.
    fs::create_dir(output.join("packs"))?;
    let root = SourceDirectory::open_root(output)?;
    let directory = root.open_dir("packs")?;
    let packs = publish_packs(pack, scenes, declared, &directory, true, stop)?;
    let mut manifest = packs.stage_manifest(&root, true)?;
    let pso = stage_pso(&root, pack, true)?;
    check_export_stop(stop)?;
    for (mut file, (name, _)) in pso.into_iter().zip(pack.pso_files()) {
        file.publish(name, false)?;
    }
    manifest.publish(ASSET_BUILD_MANIFEST, false)?;
    root.sync_entries()?;
    Ok(packs)
}

pub(super) fn cook(
    pack: &Pack,
    scenes: &[AssetId],
    declared: &[AssetId],
    project: &Path,
    receipt: CookReceipt,
    stop: &mut impl FnMut() -> bool,
) -> Result<(PublishedPacks, u64), DeliveryError> {
    let project = SourceDirectory::open_root(project)?;
    let state = project.ensure_dir(super::PROJECT_STATE)?;
    let directory = state.ensure_dir("packs")?;
    let lock = state.lock_file(COOK_LOCK)?;
    lock.lock()?;
    recover(&state)?;
    let mut archive = state.stage_file(false)?;
    let bytes = write_archive(pack, archive.file())?;
    archive.file().rewind()?;
    let archive_hash = hash(archive.file())?;
    let receipt = receipt.stage(&state, bytes, archive_hash)?;
    let packs = publish_packs(pack, scenes, declared, &directory, false, stop)?;
    let manifest = packs.stage_manifest(&state, false)?;
    let [pso_json, pso_cooked] = stage_pso(&state, pack, false)?;
    check_stop(stop)?;
    project.sync_entries()?;
    commit(
        &state,
        [archive, pso_json, pso_cooked, manifest, receipt],
        archive_hash,
    )?;
    Ok((packs, bytes))
}

const COOK_LOCK: &str = "cook.lock";
const PENDING_COOK: &str = "cook-pending";
const JOURNAL_MAGIC: &[u8; 4] = b"NCP3";
const NCP2_FILES: [(&str, &str); 4] = [
    (GAME_ARCHIVE, "cook-rollback.npak"),
    (PSO_MANIFEST, "cook-rollback.pso.json"),
    (PSO_MANIFEST_COOKED, "cook-rollback.npso"),
    (ASSET_BUILD_MANIFEST, "cook-rollback.assets.manifest"),
];
const ROLLBACK_FILES: [(&str, &str); 5] = [
    NCP2_FILES[0],
    NCP2_FILES[1],
    NCP2_FILES[2],
    NCP2_FILES[3],
    (ARCHIVE_RECEIPT, "cook-rollback.receipt.json"),
];
const JOURNAL_BYTES: u64 = 4 + ROLLBACK_FILES.len() as u64 * (32 + 33);
const NCP2_JOURNAL_BYTES: u64 = 4 + NCP2_FILES.len() as u64 * (32 + 33);
const NCP1_JOURNAL_BYTES: u64 = 4 + 3 * (32 + 33);
const ARCHIVE_JOURNAL_BYTES: u64 = 32 + 33;

/// Opens one coherent Cook generation under a shared reader lock. Open every required
/// file inside `read`; archive handles and immutable packs can outlive the lock.
/// An interrupted publication requires Cook recovery before readers can use the files.
pub fn with_cook_snapshot<T>(
    project: &Path,
    read: impl FnOnce(&SourceDirectory) -> io::Result<T>,
) -> io::Result<T> {
    let state = SourceDirectory::open_root(project)?.open_dir(super::PROJECT_STATE)?;
    let lock = state.open_file(COOK_LOCK)?;
    lock.lock_shared()?;
    if optional(state.open_file(PENDING_COOK))?.is_some() {
        return Err(io::Error::other("an interrupted Cook needs recovery"));
    }
    read(&state)
}

fn commit(
    state: &SourceDirectory,
    mut staged: [StagedSourceFile<'_>; ROLLBACK_FILES.len()],
    archive_hash: blake3::Hash,
) -> io::Result<()> {
    let mut next = [archive_hash; ROLLBACK_FILES.len()];
    for (file, digest) in staged.iter_mut().zip(&mut next).skip(1) {
        file.file().rewind()?;
        *digest = hash(file.file())?;
    }
    let mut previous = [None; ROLLBACK_FILES.len()];
    for (digest, (name, backup)) in previous.iter_mut().zip(ROLLBACK_FILES) {
        *digest = backup_file(state, name, backup)?;
    }
    let mut journal = state.stage_file(false)?;
    write_journal(journal.file(), next, previous)?;
    journal.file().sync_all()?;
    // Backups and the packs directory link must be durable before any replacement.
    state.sync_entries()?;
    journal.publish(PENDING_COOK, false)?;
    state.sync_entries()?;
    let result = staged
        .into_iter()
        .zip(ROLLBACK_FILES)
        .try_for_each(|(mut file, (name, _))| file.publish(name, true))
        .and_then(|()| {
            if publication_matches(state, ROLLBACK_FILES, next)? {
                Ok(())
            } else {
                Err(io::Error::other(
                    "published Cook files do not match their digests",
                ))
            }
        });
    if let Err(error) = result {
        rollback(state, ROLLBACK_FILES, previous)
            .and_then(|()| finish_commit(state, journal))
            .map_err(|rollback| {
                io::Error::other(format!(
                    "Cook publication failed ({error}); recovery failed ({rollback})"
                ))
            })?;
        return Err(error);
    }
    finish_commit(state, journal)
}

fn backup_file(
    state: &SourceDirectory,
    name: &str,
    backup: &str,
) -> io::Result<Option<blake3::Hash>> {
    let Some(mut old) = optional(state.open_file(name))? else {
        return Ok(None);
    };
    let mut file = state.stage_file(false)?;
    io::copy(&mut old, file.file())?;
    file.file().rewind()?;
    let digest = hash(file.file())?;
    file.file().sync_all()?;
    file.publish(backup, true)?;
    Ok(Some(digest))
}

fn write_journal(
    file: &mut File,
    next: [blake3::Hash; ROLLBACK_FILES.len()],
    previous: [Option<blake3::Hash>; ROLLBACK_FILES.len()],
) -> io::Result<()> {
    file.write_all(JOURNAL_MAGIC)?;
    for digest in next {
        file.write_all(digest.as_bytes())?;
    }
    for old in previous {
        file.write_all(&[u8::from(old.is_some())])?;
        file.write_all(old.unwrap_or(blake3::Hash::from_bytes([0; 32])).as_bytes())?;
    }
    Ok(())
}

fn recover(state: &SourceDirectory) -> io::Result<()> {
    let Some(mut journal) = optional(state.open_publish_file(PENDING_COOK))? else {
        return remove_backups(state);
    };
    let file = journal.file();
    let len = file.metadata()?.len();
    match len {
        JOURNAL_BYTES => {
            recover_digests(state, file, JOURNAL_MAGIC, ROLLBACK_FILES)?;
        }
        NCP2_JOURNAL_BYTES => {
            recover_digests(state, file, b"NCP2", NCP2_FILES)?;
        }
        ARCHIVE_JOURNAL_BYTES => {
            // Before NCP1, the manifest was the final publication marker and only the
            // previous archive was backed up. PSO files were not part of that transaction.
            let build = read_digest(file)?;
            let previous = read_previous(file)?;
            if manifest_has_build(state, build)? {
                state.open_file(GAME_ARCHIVE)?;
            } else {
                let (name, backup) = ROLLBACK_FILES[0];
                restore_file(state, name, backup, previous)?;
            }
        }
        NCP1_JOURNAL_BYTES => {
            read_magic(file, b"NCP1")?;
            let build = read_digest(file)?;
            let pso = [read_digest(file)?, read_digest(file)?];
            let previous = [
                read_previous(file)?,
                read_previous(file)?,
                read_previous(file)?,
            ];
            let committed = manifest_has_build(state, build)?
                && matches_digest(state, PSO_MANIFEST, pso[0])?
                && matches_digest(state, PSO_MANIFEST_COOKED, pso[1])?;
            if committed {
                state.open_file(GAME_ARCHIVE)?;
            } else {
                for ((name, backup), digest) in ROLLBACK_FILES.into_iter().zip(previous) {
                    restore_file(state, name, backup, digest)?;
                }
            }
        }
        _ => return Err(invalid_journal()),
    }
    finish_commit(state, journal)
}

fn recover_digests<const N: usize>(
    state: &SourceDirectory,
    file: &mut File,
    magic: &[u8; 4],
    files: [(&str, &str); N],
) -> io::Result<()> {
    read_magic(file, magic)?;
    let mut next = [blake3::Hash::from_bytes([0; 32]); N];
    for digest in &mut next {
        *digest = read_digest(file)?;
    }
    let mut previous = [None; N];
    for old in &mut previous {
        *old = read_previous(file)?;
    }
    if !publication_matches(state, files, next)? {
        rollback(state, files, previous)?;
    }
    Ok(())
}

fn read_magic(file: &mut File, expected: &[u8; 4]) -> io::Result<()> {
    let mut magic = [0; 4];
    file.read_exact(&mut magic)?;
    if &magic != expected {
        return Err(invalid_journal());
    }
    Ok(())
}

fn read_previous(file: &mut File) -> io::Result<Option<blake3::Hash>> {
    let mut present = [0];
    file.read_exact(&mut present)?;
    let digest = read_digest(file)?;
    match present[0] {
        0 if digest == blake3::Hash::from_bytes([0; 32]) => Ok(None),
        1 => Ok(Some(digest)),
        _ => Err(invalid_journal()),
    }
}

fn manifest_has_build(state: &SourceDirectory, build: blake3::Hash) -> io::Result<bool> {
    let Some(mut manifest) = optional(state.open_file(ASSET_BUILD_MANIFEST))? else {
        return Ok(false);
    };
    let mut header = [0; 40];
    match manifest.read_exact(&mut header) {
        Ok(()) => Ok(&header[..8] == b"NMAN\x01\0\0\0" && &header[8..] == build.as_bytes()),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error),
    }
}

fn publication_matches<const N: usize>(
    state: &SourceDirectory,
    files: [(&str, &str); N],
    next: [blake3::Hash; N],
) -> io::Result<bool> {
    for ((name, _), digest) in files.into_iter().zip(next) {
        if !matches_digest(state, name, digest)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn read_digest(file: &mut File) -> io::Result<blake3::Hash> {
    let mut digest = [0; 32];
    file.read_exact(&mut digest)?;
    Ok(blake3::Hash::from_bytes(digest))
}

fn invalid_journal() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid pending Cook record")
}

fn matches_digest(state: &SourceDirectory, name: &str, expected: blake3::Hash) -> io::Result<bool> {
    let Some(mut file) = optional(state.open_file(name))? else {
        return Ok(false);
    };
    Ok(hash(&mut file)? == expected)
}

fn rollback<const N: usize>(
    state: &SourceDirectory,
    files: [(&str, &str); N],
    previous: [Option<blake3::Hash>; N],
) -> io::Result<()> {
    for ((name, backup), digest) in files.into_iter().zip(previous) {
        restore_file(state, name, backup, digest)?;
    }
    Ok(())
}

fn restore_file(
    state: &SourceDirectory,
    name: &str,
    backup: &str,
    previous: Option<blake3::Hash>,
) -> io::Result<()> {
    let Some(previous) = previous else {
        return remove_if_present(state, name);
    };
    if let Some(mut backup) = optional(state.open_publish_file(backup))? {
        if hash(backup.file())? != previous {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Cook rollback file for {name} has an invalid digest"),
            ));
        }
        backup.publish(name, true)?;
    } else if hash(&mut state.open_file(name)?)? != previous {
        // Recovery may have stopped after moving this backup back into place.
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("missing Cook rollback file for {name}"),
        ));
    }
    Ok(())
}

fn finish_commit(state: &SourceDirectory, journal: StagedSourceFile<'_>) -> io::Result<()> {
    // Keep the recovery record until all published names are durable.
    state.sync_entries()?;
    journal.remove()?;
    state.sync_entries()?;
    remove_backups(state)
}

fn remove_backups(state: &SourceDirectory) -> io::Result<()> {
    for (_, backup) in ROLLBACK_FILES {
        remove_if_present(state, backup)?;
    }
    Ok(())
}

fn remove_if_present(state: &SourceDirectory, name: &str) -> io::Result<()> {
    if let Some(file) = optional(state.open_publish_file(name))? {
        file.remove()?;
    }
    Ok(())
}

fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn publish_packs(
    pack: &Pack,
    scenes: &[AssetId],
    declared: &[AssetId],
    directory: &SourceDirectory,
    public: bool,
    stop: &mut impl FnMut() -> bool,
) -> Result<PublishedPacks, DeliveryError> {
    let Grouping { index, groups, .. } = Grouping::new(pack, scenes, declared);
    let mut descriptors = Vec::new();
    let mut bytes = 0;
    for (position, members) in groups.iter().enumerate() {
        check_stop(stop)?;
        let this = SegmentId(position as u32);
        let mut links = BTreeSet::new();
        let entries = members
            .iter()
            .map(|key| {
                let payload = &pack.products[key];
                links.extend(
                    payload
                        .dependencies
                        .iter()
                        .map(|key| index[key])
                        .filter(|id| *id != this),
                );
                NpakInput::for_product(*key, payload.kind, &payload.bytes, payload.compression)
            })
            .collect::<Vec<_>>();
        let mut file = directory.stage_file(public)?;
        write_npak(file.file(), &entries)?;
        file.file().rewind()?;
        let descriptor = AssetSegmentDescriptor {
            byte_len: file.file().metadata()?.len(),
            digest: hash(file.file())?,
            product_count: members.len() as u32,
            dependencies: links.into_iter().collect(),
        };
        let name = format!("{}.npak", descriptor.digest.to_hex());
        file.file().sync_all()?;
        if let Err(error) = file.publish(&name, false) {
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error.into());
            }
            let mut existing = directory.open_file(&name)?;
            if existing.metadata()?.len() != descriptor.byte_len
                || hash(&mut existing)? != descriptor.digest
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "immutable pack does not match its content address",
                )
                .into());
            }
        }
        bytes += descriptor.byte_len;
        descriptors.push(descriptor);
    }
    let mut descriptors = descriptors.into_iter();
    let boot = descriptors
        .next()
        .ok_or(io::Error::other("missing boot pack"))?;
    directory.sync_entries()?;
    let index = index
        .into_iter()
        .map(|(key, segment)| {
            (
                key,
                AssetSegmentProduct {
                    segment,
                    kind: pack.products[&key].kind,
                },
            )
        })
        .collect();
    let manifest = AssetBuildManifest::new(boot, descriptors.collect(), index)?;
    Ok(PublishedPacks { manifest, bytes })
}

fn hash(file: &mut File) -> io::Result<blake3::Hash> {
    let mut digest = blake3::Hasher::new();
    digest.update_reader(file)?;
    Ok(digest.finalize())
}

#[cfg(test)]
mod tests;

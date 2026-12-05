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
    DeliveryError, GAME_ARCHIVE, SegmentedDeliveryReport, assets::Pack, check_export_stop,
    check_stop, write_archive,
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
        for &key in pack.0.keys() {
            groups.sources.entry(key.source_id()).or_default().push(key);
        }
        let mut boot = declared
            .iter()
            .copied()
            .map(AssetProductRef::primary)
            .filter(|key| {
                matches!(
                    pack.0[key].kind,
                    NpakEntryKind::Font | NpakEntryKind::FretBundle | NpakEntryKind::FretAtlas
                )
            })
            .collect::<Vec<_>>();
        boot.extend(scenes.first().copied().map(AssetProductRef::primary));
        groups.group(boot, true);
        for &scene in scenes.iter().skip(1) {
            groups.group(vec![AssetProductRef::primary(scene)], false);
        }
        for key in pack.0.keys() {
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
            let payload = &self.pack.0[&reference];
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
        let mut file = output.stage_file(public)?;
        file.file().write_all(&self.manifest.encode())?;
        file.file().sync_all()?;
        Ok(file)
    }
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
    check_export_stop(stop)?;
    manifest.publish(ASSET_BUILD_MANIFEST, false)?;
    root.sync_entries()?;
    Ok(packs)
}

pub(super) fn cook(
    pack: &Pack,
    scenes: &[AssetId],
    declared: &[AssetId],
    project: &Path,
    stop: &mut impl FnMut() -> bool,
) -> Result<(PublishedPacks, u64), DeliveryError> {
    let project = SourceDirectory::open_root(project)?;
    let state = project.ensure_dir(super::PROJECT_STATE)?;
    let directory = state.ensure_dir("packs")?;
    let lock = state.lock_file("cook.lock")?;
    lock.lock()?;
    recover(&state)?;
    let mut archive = state.stage_file(false)?;
    let bytes = write_archive(pack, archive.file())?;
    let packs = publish_packs(pack, scenes, declared, &directory, false, stop)?;
    let mut manifest = packs.stage_manifest(&state, false)?;
    check_stop(stop)?;
    project.sync_entries()?;
    commit(&state, archive, packs.manifest.build_id(), || {
        manifest.publish(ASSET_BUILD_MANIFEST, true)
    })?;
    Ok((packs, bytes))
}

const ROLLBACK_ARCHIVE: &str = "cook-rollback.npak";
const PENDING_COOK: &str = "cook-pending";

fn commit(
    state: &SourceDirectory,
    mut archive: StagedSourceFile<'_>,
    build: blake3::Hash,
    publish_manifest: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let previous = match optional(state.open_file(GAME_ARCHIVE))? {
        Some(mut old) => {
            let mut backup = state.stage_file(false)?;
            io::copy(&mut old, backup.file())?;
            backup.file().rewind()?;
            let digest = hash(backup.file())?;
            backup.file().sync_all()?;
            backup.publish(ROLLBACK_ARCHIVE, true)?;
            Some(digest)
        }
        None => None,
    };
    let mut journal = state.stage_file(false)?;
    journal.file().write_all(build.as_bytes())?;
    journal.file().write_all(&[u8::from(previous.is_some())])?;
    journal.file().write_all(
        previous
            .unwrap_or(blake3::Hash::from_bytes([0; 32]))
            .as_bytes(),
    )?;
    journal.file().sync_all()?;
    // The archive backup and packs directory link must be durable before changing either entry.
    state.sync_entries()?;
    journal.publish(PENDING_COOK, false)?;
    state.sync_entries()?;
    let result = archive
        .publish(GAME_ARCHIVE, true)
        .and_then(|()| state.sync_entries())
        .and_then(|()| publish_manifest());
    if let Err(error) = result {
        rollback(state, previous)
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

fn recover(state: &SourceDirectory) -> io::Result<()> {
    let Some(mut journal) = optional(state.open_publish_file(PENDING_COOK))? else {
        return remove_if_present(state, ROLLBACK_ARCHIVE);
    };
    let mut record = [0; 65];
    journal.file().read_exact(&mut record)?;
    let build: &[u8; 32] = record.first_chunk().unwrap();
    let previous = record.last_chunk::<32>().unwrap();
    let had_archive = record[32];
    if had_archive > 1 || journal.file().metadata()?.len() != record.len() as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid pending Cook record",
        ));
    }
    let mut header = [0; 40];
    let committed = if let Some(mut manifest) = optional(state.open_file(ASSET_BUILD_MANIFEST))? {
        match manifest.read_exact(&mut header) {
            Ok(()) => &header[..8] == b"NMAN\x01\0\0\0" && &header[8..] == build,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => false,
            Err(error) => return Err(error),
        }
    } else {
        false
    };
    if !committed {
        let previous = (had_archive == 1).then(|| blake3::Hash::from_bytes(*previous));
        rollback(state, previous)?;
    }
    finish_commit(state, journal)
}

fn rollback(state: &SourceDirectory, previous: Option<blake3::Hash>) -> io::Result<()> {
    let Some(previous) = previous else {
        return remove_if_present(state, GAME_ARCHIVE);
    };
    if let Some(mut backup) = optional(state.open_publish_file(ROLLBACK_ARCHIVE))? {
        backup.publish(GAME_ARCHIVE, true)?;
    } else if hash(&mut state.open_file(GAME_ARCHIVE)?)? != previous {
        // Recovery may have been stopped after moving the backup back into place.
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing Cook rollback archive",
        ));
    }
    Ok(())
}

fn finish_commit(state: &SourceDirectory, journal: StagedSourceFile<'_>) -> io::Result<()> {
    // Both names now refer to one build. Keep the recovery record until that is durable.
    state.sync_entries()?;
    journal.remove()?;
    state.sync_entries()?;
    remove_if_present(state, ROLLBACK_ARCHIVE)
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
                let payload = &pack.0[key];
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
                    kind: pack.0[&key].kind,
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

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Seek, Write},
    path::Path,
};

#[cfg(feature = "web-export")]
use super::check_export_stop;
#[cfg(feature = "web-export")]
use nara_asset::cooked::SegmentBudgetConfig;
use nara_asset::{
    AssetProductRef,
    cooked::{
        ASSET_BUILD_MANIFEST, AssetBuildManifest, AssetSegmentDescriptor, AssetSegmentProduct,
        NpakInput, SegmentId, write_npak_with_paths,
    },
    source::{SourceDirectory, StagedSourceFile},
};
use nara_core::{
    AssetId,
    fs::journal::{
        JournalSpec, JournaledDirCommit, hash_file as hash, optional_not_found as optional,
    },
};
use nara_scene::cooked::boot::{BOOT_INDEX_PRODUCT, boot_index_entry, encode_boot_index};
#[cfg(feature = "web-export")]
use std::fs;

use nara_core::vfs::wait_for_lock;

use super::{
    DeliveryError, GAME_ARCHIVE, PSO_MANIFEST, PSO_MANIFEST_COOKED, SegmentedDeliveryReport,
    assets::ArchiveKind,
    assets::Pack,
    check_stop,
    freshness::{ARCHIVE_RECEIPT, CookReceipt},
    write_archive,
};

struct Grouping<'a> {
    pack: &'a Pack,
    entry_scene: Option<AssetProductRef>,
    sources: BTreeMap<AssetId, Vec<AssetProductRef>>,
    index: BTreeMap<AssetProductRef, SegmentId>,
    groups: Vec<Vec<AssetProductRef>>,
}

impl<'a> Grouping<'a> {
    fn boot(pack: &'a Pack, scenes: &[AssetId], boot_assets: &[AssetId]) -> Self {
        let mut groups = Self {
            pack,
            entry_scene: entry_scene(scenes),
            sources: BTreeMap::new(),
            index: BTreeMap::new(),
            groups: Vec::new(),
        };
        let mut boot = boot_assets
            .iter()
            .copied()
            .map(AssetProductRef::primary)
            .collect::<Vec<_>>();
        boot.extend(groups.entry_scene);
        groups.group(boot, true);
        groups
    }

    fn complete(mut self, scenes: &[AssetId]) -> Self {
        for &key in self.pack.products.keys() {
            self.sources.entry(key.source_id()).or_default().push(key);
        }
        for &scene in scenes.iter().skip(1) {
            self.group(vec![AssetProductRef::primary(scene)], false);
        }
        for key in self.pack.products.keys() {
            self.group(vec![*key], false);
        }
        self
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

pub(super) fn entry_scene(scenes: &[AssetId]) -> Option<AssetProductRef> {
    scenes.first().copied().map(AssetProductRef::primary)
}

pub(super) fn boot_products(pack: &Pack, boot_assets: &[AssetId]) -> Vec<AssetProductRef> {
    Grouping::boot(pack, &[], boot_assets).groups.remove(0)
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

#[cfg(feature = "3d")]
fn stage_pso<'a>(
    directory: &'a SourceDirectory,
    pack: &Pack,
    public: bool,
) -> io::Result<[Option<StagedSourceFile<'a>>; 2]> {
    let stage = |bytes: Option<&[u8]>| {
        bytes
            .map(|bytes| stage_bytes(directory, bytes, public))
            .transpose()
    };
    Ok([
        stage(pack.pso_manifest.as_deref())?,
        stage(pack.pso_manifest_cooked.as_deref())?,
    ])
}

#[cfg(feature = "web-export")]
pub(super) fn export_web(
    pack: &Pack,
    scenes: &[AssetId],
    boot_assets: &[AssetId],
    output: &Path,
    stop: &mut impl FnMut() -> bool,
) -> Result<PublishedPacks, DeliveryError> {
    let grouping = Grouping::boot(pack, scenes, boot_assets);
    validate_web_boot(&grouping, SegmentBudgetConfig::default())?;
    // The export staging directory is owned by this invocation.
    fs::create_dir(output.join("packs"))?;
    let root = SourceDirectory::open_root(output)?;
    let directory = root.open_dir("packs")?;
    let packs = publish_packs(grouping.complete(scenes), &directory, true, None, stop)?;
    let mut manifest = packs.stage_manifest(&root, true)?;
    #[cfg(feature = "3d")]
    let pso = stage_pso(&root, pack, true)?;
    check_export_stop(stop)?;
    #[cfg(feature = "3d")]
    for (file, name) in pso.into_iter().zip([PSO_MANIFEST, PSO_MANIFEST_COOKED]) {
        if let Some(mut file) = file {
            file.publish(name, false)?;
        }
    }
    manifest.publish(ASSET_BUILD_MANIFEST, false)?;
    root.sync_entries()?;
    Ok(packs)
}

#[cfg(feature = "web-export")]
fn validate_web_boot(
    grouping: &Grouping<'_>,
    budget: SegmentBudgetConfig,
) -> Result<(), DeliveryError> {
    let pack = grouping.pack;
    let members = &grouping.groups[0];
    let index = encode_boot_index(grouping.entry_scene, members)?;
    let mut products = members
        .iter()
        .map(|key| {
            (
                SegmentBudgetConfig::web_resident_product_bytes(
                    pack.products[key].bytes.len() as u64
                ),
                key,
            )
        })
        .collect::<Vec<_>>();
    if grouping.entry_scene.is_some() || !members.is_empty() {
        products.push((
            SegmentBudgetConfig::web_resident_product_bytes(index.len() as u64),
            &BOOT_INDEX_PRODUCT,
        ));
    }
    let bytes = products.iter().map(|(cost, _)| cost).sum::<u64>();
    let limit = budget.resident_output_bytes as u64;
    if bytes <= limit {
        return Ok(());
    }
    products.sort_unstable_by(|a, b| b.cmp(a));
    let largest = products
        .iter()
        .take(5)
        .map(|(cost, key)| match pack.paths.get(&key.source_id()) {
            Some(path) => format!("{path} ({key}, {cost} bytes)"),
            None => format!("{key} ({cost} bytes)"),
        })
        .collect::<Vec<_>>()
        .join(", ");
    Err(DeliveryError::WebBootBudget {
        bytes,
        limit,
        excess: bytes - limit,
        largest,
    })
}

pub(super) fn cook(
    pack: &Pack,
    scenes: &[AssetId],
    boot_assets: &[AssetId],
    project: &Path,
    receipt: CookReceipt,
    stop: &mut impl FnMut() -> bool,
) -> Result<(PublishedPacks, u64), DeliveryError> {
    let project = SourceDirectory::open_root(project)?;
    let state = project.ensure_dir(super::PROJECT_STATE)?;
    let lock = state.lock_file(COOK_LOCK)?;
    if !wait_for_lock(|| lock.try_lock(), &mut *stop)? {
        return Err(DeliveryError::Interrupted);
    }
    check_stop(stop)?;
    recover(&state)?;
    let mut directory = state.ensure_dir("packs")?;
    let mut archive = state.stage_file(false)?;
    let bytes = write_archive(
        pack,
        entry_scene(scenes),
        &boot_products(pack, boot_assets),
        archive.file(),
        ArchiveKind::Project,
    )?;
    archive.file().rewind()?;
    let archive_hash = hash(archive.file())?;
    let receipt = receipt.stage(&state, bytes, archive_hash)?;
    // A non-file manifest target cannot be journaled or consulted during cleanup.
    optional(state.open_file(ASSET_BUILD_MANIFEST))?;
    let mut pending = PendingPacks {
        state: &state,
        directory: &directory,
        created: Vec::new(),
    };
    let packs = publish_packs(
        Grouping::boot(pack, scenes, boot_assets).complete(scenes),
        &directory,
        false,
        Some(&mut pending),
        stop,
    )?;
    let manifest = packs.stage_manifest(&state, false)?;
    #[cfg(feature = "3d")]
    let [pso_json, pso_cooked] = stage_pso(&state, pack, false)?;
    #[cfg(not(feature = "3d"))]
    let [pso_json, pso_cooked] = [None, None];
    check_stop(stop)?;
    project.sync_entries()?;
    commit(
        &state,
        [
            Some(archive),
            pso_json,
            pso_cooked,
            Some(manifest),
            Some(receipt),
        ],
        archive_hash,
    )?;
    pending.committed();
    // Publication is complete. Keep the Cook lock through collection so another writer
    // cannot publish packs between the manifest comparison and removal.
    prune_packs(&mut directory, &packs.manifest);
    Ok((packs, bytes))
}

// This guard lives inside the exclusive Cook lock through the manifest commit.
// Keeping names instead of handles avoids exhausting file descriptors on large cooks.
struct PendingPacks<'a> {
    state: &'a SourceDirectory,
    directory: &'a SourceDirectory,
    created: Vec<String>,
}

impl PendingPacks<'_> {
    fn committed(mut self) {
        self.created.clear();
    }

    fn active(&self) -> io::Result<BTreeSet<String>> {
        let Some(mut file) = optional(self.state.open_file(ASSET_BUILD_MANIFEST))? else {
            return Ok(BTreeSet::new());
        };
        let bytes = nara_core::vfs::read_bounded(
            &mut file,
            nara_asset::cooked::MAX_ASSET_BUILD_MANIFEST_BYTES,
        )?;
        Ok(AssetBuildManifest::decode(&bytes)
            .map(|manifest| pack_names(&manifest))
            .unwrap_or_default())
    }
}

impl Drop for PendingPacks<'_> {
    fn drop(&mut self) {
        if self.created.is_empty()
            || !matches!(
                JournaledDirCommit::new(self.state, COOK_JOURNAL).has_pending(),
                Ok(false)
            )
        {
            return;
        }
        // A failed finish can leave a committed manifest. A new file may also
        // have repaired a missing pack from the previous generation.
        let Ok(active) = self.active() else { return };
        for name in &self.created {
            if !active.contains(name) {
                let _ = remove_if_present(self.directory, name);
            }
        }
        let _ = self.directory.sync_entries();
    }
}

fn pack_names(manifest: &AssetBuildManifest) -> BTreeSet<String> {
    std::iter::once(manifest.boot())
        .chain(manifest.segments())
        .map(|segment| format!("{}.npak", segment.digest.to_hex()))
        .collect()
}

fn prune_packs(directory: &mut SourceDirectory, manifest: &AssetBuildManifest) {
    let active = pack_names(manifest);
    let Ok(entries) = directory.read_dir() else {
        return;
    };
    for entry in entries.into_iter().filter(|entry| !entry.is_dir) {
        let Some(name) = entry.name.to_str() else {
            continue;
        };
        if let Some(digest) = name.strip_suffix(".npak")
            && digest.len() == 64
            && digest
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            && !active.contains(name)
        {
            // Readers can still hold a file from an older generation. Retry any
            // file the platform is unable to unlink on the next successful Cook.
            let _ = remove_if_present(directory, name);
        }
    }
    let _ = directory.sync_entries();
}

const COOK_LOCK: &str = "cook.lock";
const PENDING_COOK: &str = "cook-pending";
const JOURNAL_MAGIC: &[u8; 4] = b"NCP1";
const ROLLBACK_FILES: [(&str, &str); 5] = [
    (GAME_ARCHIVE, "cook-rollback.npak"),
    (PSO_MANIFEST, "cook-rollback.pso.json"),
    (PSO_MANIFEST_COOKED, "cook-rollback.npso"),
    (ASSET_BUILD_MANIFEST, "cook-rollback.assets.manifest"),
    (ARCHIVE_RECEIPT, "cook-rollback.receipt.json"),
];
const COOK_JOURNAL: JournalSpec<'static> = JournalSpec {
    magic: JOURNAL_MAGIC,
    pending_name: PENDING_COOK,
    entries: &ROLLBACK_FILES,
    public_backups: false,
    record_next_digests: true,
};
#[cfg(test)]
const JOURNAL_BYTES: u64 = 4 + ROLLBACK_FILES.len() as u64 * (32 + 33);

/// Opens one coherent Cook generation under a shared reader lock. Open every required
/// file inside `read`. Open file handles can outlive the lock.
/// An interrupted publication requires Cook recovery before readers can use the files.
pub fn with_cook_snapshot<T>(
    project: &Path,
    read: impl FnOnce(&SourceDirectory) -> io::Result<T>,
) -> io::Result<T> {
    use std::time::{Duration, Instant};

    const DEFAULT_SNAPSHOT_LOCK_TIMEOUT: Duration = Duration::from_secs(30);
    let start = Instant::now();
    let mut timed_out = false;
    let result = read_snapshot(
        project,
        || {
            timed_out = start.elapsed() >= DEFAULT_SNAPSHOT_LOCK_TIMEOUT;
            timed_out
        },
        read,
    );
    // Preserve Interrupted errors from the reader itself.
    if timed_out {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "timed out waiting for Cook snapshot lock",
        ));
    }
    result
}

pub(super) fn read_snapshot<T>(
    project: &Path,
    mut stop: impl FnMut() -> bool,
    read: impl FnOnce(&SourceDirectory) -> io::Result<T>,
) -> io::Result<T> {
    let state = SourceDirectory::open_root(project)?.open_dir(super::PROJECT_STATE)?;
    let lock = state.open_file(COOK_LOCK)?;
    if !wait_for_lock(|| lock.try_lock_shared(), &mut stop)? || stop() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    if JournaledDirCommit::new(&state, COOK_JOURNAL).has_pending()? {
        return Err(io::Error::other("an interrupted Cook needs recovery"));
    }
    read(&state)
}

fn commit(
    state: &SourceDirectory,
    staged: [Option<StagedSourceFile<'_>>; ROLLBACK_FILES.len()],
    archive_hash: blake3::Hash,
) -> io::Result<()> {
    let precomputed = [Some(archive_hash), None, None, None, None];
    JournaledDirCommit::new(state, COOK_JOURNAL)
        .commit_staged(staged.into_iter().collect(), &precomputed)
}

fn recover(state: &SourceDirectory) -> io::Result<()> {
    JournaledDirCommit::new(state, COOK_JOURNAL).recover()
}

fn remove_if_present(state: &SourceDirectory, name: &str) -> io::Result<()> {
    if let Some(file) = optional(state.open_publish_file(name))? {
        file.remove()?;
    }
    Ok(())
}

fn publish_packs(
    grouping: Grouping<'_>,
    directory: &SourceDirectory,
    public: bool,
    mut pending: Option<&mut PendingPacks<'_>>,
    stop: &mut impl FnMut() -> bool,
) -> Result<PublishedPacks, DeliveryError> {
    let Grouping {
        pack,
        entry_scene,
        index,
        groups,
        ..
    } = grouping;
    let boot_index = (!groups[0].is_empty() || entry_scene.is_some())
        .then(|| encode_boot_index(entry_scene, &groups[0]))
        .transpose()?;
    pack.check_total(boot_index.as_deref())?;
    // Check all groups before publishing any content-addressed files.
    for (position, members) in groups.iter().enumerate() {
        check_stop(stop)?;
        pack.check_segment(
            members.iter(),
            boot_index.as_deref().filter(|_| position == 0),
        )?;
    }
    let mut descriptors = Vec::new();
    let mut bytes = 0;
    for (position, members) in groups.iter().enumerate() {
        check_stop(stop)?;
        let this = SegmentId(position as u32);
        let mut links = BTreeSet::new();
        let mut entries = members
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
        if this == SegmentId::BOOT
            && let Some(index) = &boot_index
        {
            entries.push(boot_index_entry(index));
        }

        let mut file = directory.stage_file(public)?;
        let paths = members
            .iter()
            // Web readers use the manifest directory and never retain the NPAK paths.
            .filter(|_| !public)
            .filter(|key| key.is_primary())
            .filter_map(|key| {
                let id = key.source_id();
                Some((pack.paths.get(&id)?, id))
            })
            .collect::<Vec<_>>();
        write_npak_with_paths(file.file(), &entries, &paths)?;
        file.file().rewind()?;
        let descriptor = AssetSegmentDescriptor {
            byte_len: file.file().metadata()?.len(),
            digest: hash(file.file())?,
            product_count: entries.len() as u32,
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
        } else if let Some(pending) = &mut pending {
            pending.created.push(name);
        }
        bytes += descriptor.byte_len;
        descriptors.push(descriptor);
    }
    let mut descriptors = descriptors.into_iter();
    let boot = descriptors
        .next()
        .ok_or(io::Error::other("missing boot pack"))?;
    directory.sync_entries()?;
    let mut index: BTreeMap<_, _> = index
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
    if boot_index.is_some() {
        index.insert(
            BOOT_INDEX_PRODUCT,
            AssetSegmentProduct {
                segment: SegmentId::BOOT,
                kind: nara_asset::NpakEntryKind::Raw,
            },
        );
    }
    let manifest = AssetBuildManifest::new(boot, descriptors.collect(), index)?;
    Ok(PublishedPacks { manifest, bytes })
}

#[cfg(test)]
#[path = "../../tests/unit/delivery/segments.rs"]
mod tests;

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Seek, Write},
    path::Path,
};

#[cfg(feature = "web-export")]
use super::check_export_stop;
use nara_asset::cook::hash::Hash as ContentHash;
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
    AssetId, ProjectWorkspaceLayout,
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
    // Deferred edges opt their targets out of implicit source coalescing.
    deferred: BTreeSet<AssetProductRef>,
    sources: BTreeMap<AssetId, Vec<AssetProductRef>>,
    index: BTreeMap<AssetProductRef, SegmentId>,
    groups: Vec<Vec<AssetProductRef>>,
}

impl<'a> Grouping<'a> {
    fn boot(pack: &'a Pack, scenes: &[AssetId], boot_assets: &[AssetId]) -> Self {
        let mut groups = Self {
            pack,
            entry_scene: entry_scene(scenes),
            deferred: pack
                .products
                .values()
                .flat_map(|p| p.deferred_dependencies.iter().copied())
                .collect(),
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
            if self.deferred.contains(&key) {
                continue;
            }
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

    fn links(&self, id: SegmentId) -> Vec<SegmentId> {
        self.groups[id.0 as usize]
            .iter()
            .flat_map(|key| &self.pack.products[key].dependencies)
            .map(|key| self.index[key])
            .filter(|&dependency| dependency != id)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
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
            if !boot && !self.deferred.contains(&reference) && sources.insert(reference.source_id())
            {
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
    export_web_with_budget(
        pack,
        scenes,
        boot_assets,
        output,
        SegmentBudgetConfig::wasm_standard(),
        stop,
    )
}

#[cfg(feature = "web-export")]
pub(super) fn export_web_with_budget(
    pack: &Pack,
    scenes: &[AssetId],
    boot_assets: &[AssetId],
    output: &Path,
    budget: SegmentBudgetConfig,
    stop: &mut impl FnMut() -> bool,
) -> Result<PublishedPacks, DeliveryError> {
    let grouping = Grouping::boot(pack, scenes, boot_assets).complete(scenes);
    validate_web_segments(&grouping, budget, |key| {
        pack.products[&key].bytes.len() as u64
    })?;
    // The export staging directory is owned by this invocation.
    fs::create_dir(output.join("packs"))?;
    let root = SourceDirectory::open_root(output)?;
    let directory = root.open_dir("packs")?;
    let packs = publish_packs_with_budget(grouping, &directory, true, Some(budget), None, stop)?;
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebSegmentLimit {
    Encoded,
    Decode,
    Resident,
    Closure,
}

#[cfg(feature = "web-export")]
#[derive(Debug, thiserror::Error)]
#[error(
    "Web segment {} exceeds its {budget:?} budget ({bytes} bytes required, {limit} bytes allowed). Largest contributors: {largest}. Split the scene into independently requested segments, defer shared dependencies or reduce cooked asset sizes", .segment.0
)]
pub struct WebSegmentBudgetError {
    pub segment: SegmentId,
    pub budget: WebSegmentLimit,
    pub bytes: u64,
    pub limit: u64,
    pub largest: String,
}

#[cfg(feature = "web-export")]
impl DeliveryError {
    /// Returns the structured budget failure from a staged Web pack.
    pub fn web_segment_budget(&self) -> Option<&WebSegmentBudgetError> {
        let Self::Io(error) = self else { return None };
        error.get_ref()?.downcast_ref()
    }
}

#[cfg(feature = "web-export")]
fn web_budget_error(
    pack: &Pack,
    segment: SegmentId,
    budget: WebSegmentLimit,
    bytes: u64,
    limit: u64,
    mut products: Vec<(u64, AssetProductRef)>,
) -> DeliveryError {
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
    io::Error::new(
        io::ErrorKind::FileTooLarge,
        WebSegmentBudgetError {
            segment,
            budget,
            bytes,
            limit,
            largest,
        },
    )
    .into()
}

#[cfg(feature = "web-export")]
fn validate_web_segments(
    grouping: &Grouping<'_>,
    budget: SegmentBudgetConfig,
    decoded_len: impl Fn(AssetProductRef) -> u64,
) -> Result<(), DeliveryError> {
    let mut charges = Vec::with_capacity(grouping.groups.len());
    let mut links = Vec::with_capacity(grouping.groups.len());
    let mut totals = Vec::with_capacity(grouping.groups.len());
    let limit = budget.resident_output_bytes as u64;
    for (position, members) in grouping.groups.iter().enumerate() {
        let id = SegmentId(position as u32);
        let mut products = members
            .iter()
            .map(|&key| {
                (
                    SegmentBudgetConfig::web_resident_product_bytes(decoded_len(key)),
                    key,
                )
            })
            .collect::<Vec<_>>();
        if id == SegmentId::BOOT && (!members.is_empty() || grouping.entry_scene.is_some()) {
            let index = encode_boot_index(grouping.entry_scene, members)?;
            products.push((
                SegmentBudgetConfig::web_resident_product_bytes(index.len() as u64),
                BOOT_INDEX_PRODUCT,
            ));
        }
        let bytes = products.iter().map(|(cost, _)| cost).sum::<u64>();
        if bytes > limit {
            return Err(web_budget_error(
                grouping.pack,
                id,
                WebSegmentLimit::Resident,
                bytes,
                limit,
                products,
            ));
        }
        charges.push(products);
        totals.push(bytes);
        links.push(grouping.links(id));
    }
    if totals.iter().sum::<u64>() <= limit {
        return Ok(());
    }
    for position in 1..links.len() {
        let id = SegmentId(position as u32);
        let (bytes, closure) = SegmentBudgetConfig::web_resident_peak(
            id,
            |key| links.get(key.0 as usize).map(Vec::as_slice),
            |key| totals[key.0 as usize],
        )
        .expect("grouping assigns every dependency to a segment");
        if bytes > limit {
            let products = closure
                .iter()
                .flat_map(|key| charges[key.0 as usize].iter().copied())
                .collect();
            return Err(web_budget_error(
                grouping.pack,
                id,
                WebSegmentLimit::Closure,
                bytes,
                limit,
                products,
            ));
        }
    }
    Ok(())
}

#[cfg(feature = "web-export")]
fn validate_web_input(
    pack: &Pack,
    id: SegmentId,
    reader: &mut (impl io::Read + Seek),
    encoded: u64,
    count: u32,
    budget: SegmentBudgetConfig,
) -> Result<(), DeliveryError> {
    let mut products = Vec::new();
    let mut reader = io::BufReader::new(reader);
    let peak =
        SegmentBudgetConfig::inspect_staged_pack(&mut reader, encoded, count, |entry, scratch| {
            products.push((entry.stored_len, scratch as u64, entry.reference()));
        })?;
    let decode_limit = budget.input_decode_bytes as u64;
    let encoded_limit = decode_limit.min(pack.limits.max_pack_bytes as u64);
    let (budget, bytes, limit) = if encoded > encoded_limit {
        (WebSegmentLimit::Encoded, encoded, encoded_limit)
    } else if peak > decode_limit {
        (WebSegmentLimit::Decode, peak, decode_limit)
    } else {
        return Ok(());
    };
    let products = products
        .into_iter()
        .map(|(stored, scratch, key)| {
            let charge = if budget == WebSegmentLimit::Encoded {
                stored
            } else {
                stored + scratch
            };
            (charge, key)
        })
        .collect();
    Err(web_budget_error(pack, id, budget, bytes, limit, products))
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
    let state = project.ensure_nested_dir(ProjectWorkspaceLayout::COOK_COMPONENTS)?;
    let lock = state.lock_file(COOK_LOCK)?;
    if !wait_for_lock(|| lock.try_lock(), &mut *stop)? {
        return Err(DeliveryError::Interrupted);
    }
    check_stop(stop)?;
    recover(&state)?;
    let mut directory = state.ensure_dir(ProjectWorkspaceLayout::PACKS_DIR)?;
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

const COOK_LOCK: &str = ProjectWorkspaceLayout::COOK_LOCK_FILE;
const PENDING_COOK: &str = ProjectWorkspaceLayout::COOK_PENDING_FILE;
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
    let state = SourceDirectory::open_root(project)?
        .open_nested_dir(ProjectWorkspaceLayout::COOK_COMPONENTS)?;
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
    archive_hash: ContentHash,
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
    pending: Option<&mut PendingPacks<'_>>,
    stop: &mut impl FnMut() -> bool,
) -> Result<PublishedPacks, DeliveryError> {
    publish_packs_with_budget(
        grouping,
        directory,
        public,
        #[cfg(feature = "web-export")]
        None,
        pending,
        stop,
    )
}

fn publish_packs_with_budget(
    grouping: Grouping<'_>,
    directory: &SourceDirectory,
    public: bool,
    #[cfg(feature = "web-export")] web_budget: Option<SegmentBudgetConfig>,
    mut pending: Option<&mut PendingPacks<'_>>,
    stop: &mut impl FnMut() -> bool,
) -> Result<PublishedPacks, DeliveryError> {
    let pack = grouping.pack;
    let entry_scene = grouping.entry_scene;
    let groups = &grouping.groups;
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
        let links = grouping.links(this);
        let mut entries = members
            .iter()
            .map(|key| {
                let payload = &pack.products[key];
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
        let byte_len = file.file().metadata()?.len();
        #[cfg(feature = "web-export")]
        if public {
            validate_web_input(
                pack,
                this,
                file.file(),
                byte_len,
                entries.len() as u32,
                web_budget.unwrap_or_else(SegmentBudgetConfig::wasm_standard),
            )?;
        }
        file.file().rewind()?;
        let descriptor = AssetSegmentDescriptor {
            byte_len,
            digest: hash(file.file())?,
            product_count: entries.len() as u32,
            dependencies: links,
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
    let mut index: BTreeMap<_, _> = grouping
        .index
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
#[test]
fn video_chunks_do_not_trigger_or_join_source_groups() {
    check_deferred_isolation(nara_asset::NpakEntryKind::Video, "video/chunk");
}

#[test]
fn deferred_font_products_remain_independently_deliverable() {
    check_deferred_isolation(nara_asset::NpakEntryKind::Font, "locale");
}

#[cfg(test)]
fn check_deferred_isolation(kind: nara_asset::NpakEntryKind, prefix: &str) {
    use super::assets::Payload;
    use nara_asset::{NpakEntryKind as K, cooked::NpakCompression};
    let id = "0193a100-1111-7000-8000-000000000701".parse().unwrap();
    let mut pack = Pack {
        products: Default::default(),
        paths: Default::default(),
        limits: Default::default(),
        pso_manifest: None,
        pso_manifest_cooked: None,
    };
    let p = AssetProductRef::primary(id);
    let a = AssetProductRef::named(id, &format!("{prefix}/0000")).unwrap();
    let b = AssetProductRef::named(id, &format!("{prefix}/0001")).unwrap();
    let sibling = AssetProductRef::named(id, "other").unwrap();
    for r in [a, b, p, sibling] {
        pack.products.insert(
            r,
            Payload {
                kind: if r == p { kind } else { K::Raw },
                bytes: vec![],
                compression: NpakCompression::None,
                dependencies: vec![],
                deferred_dependencies: if r == p { vec![a, b] } else { vec![] },
            },
        );
    }
    let g = Grouping::boot(&pack, &[], &[id]).complete(&[]);
    assert_eq!(g.index[&p], SegmentId::BOOT);
    assert_ne!(g.index[&a], g.index[&b]);
    for r in [a, b, p, sibling] {
        assert_eq!(g.groups[g.index[&r].0 as usize], [r])
    }

    let cold = Grouping::boot(&pack, &[], &[]).complete(&[]);
    assert_eq!(cold.index[&p], cold.index[&sibling]);
    assert!(cold.links(cold.index[&p]).is_empty());
    for deferred in [a, b] {
        assert_eq!(cold.groups[cold.index[&deferred].0 as usize], [deferred]);
    }
}

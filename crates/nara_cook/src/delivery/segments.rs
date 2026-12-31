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
        JournalSpec, JournaledDirCommit, directory_identity, hash_file as hash,
        optional_not_found as optional,
    },
};
use nara_scene::cooked::boot::{BOOT_INDEX_PRODUCT, boot_index_entry, encode_boot_index};
#[cfg(feature = "web-export")]
use std::fs;

use nara_core::vfs::wait_for_lock;

use super::{
    DeliveryError, GAME_ARCHIVE, PSO_MANIFEST, PSO_MANIFEST_COOKED, SegmentedDeliveryReport,
    archive_io::allocation,
    assets::ArchiveKind,
    assets::Pack,
    check_stop,
    freshness::{ARCHIVE_RECEIPT, CookReceipt},
    write_archive,
};

mod cleanup;
use cleanup::{PendingPacks, prune_packs};
#[cfg(feature = "web-export")]
mod web_budget;
#[cfg(feature = "web-export")]
pub use web_budget::{WebIntegrityError, WebSegmentBudgetError, WebSegmentLimit};
#[cfg(feature = "web-export")]
use web_budget::{validate_web_input, validate_web_segments};

struct PackPeak {
    metadata: u64,
    segments: u64,
}

impl PackPeak {
    fn check(
        &self,
        destination: &Path,
        fixed: u64,
        separate_packs: bool,
    ) -> Result<(), DeliveryError> {
        use super::archive_io::preflight;
        let root = fixed.saturating_add(self.metadata);
        if separate_packs {
            preflight(destination, root)?;
            preflight(
                &destination.join(ProjectWorkspaceLayout::PACKS_DIR),
                self.segments,
            )
        } else {
            preflight(destination, root.saturating_add(self.segments))
        }
    }
}

struct Grouping<'a> {
    pack: &'a Pack,
    entry_scene: Option<AssetProductRef>,
    // Deferred edges opt their targets out of implicit source coalescing.
    deferred: BTreeSet<AssetProductRef>,
    sources: BTreeMap<AssetId, Vec<AssetProductRef>>,
    index: BTreeMap<AssetProductRef, SegmentId>,
    groups: Vec<Vec<AssetProductRef>>,
}

#[cfg(test)]
thread_local! { static FULL_SEGMENT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) }; }

type SegmentInputs<'a> = (
    Vec<NpakInput<'a>>,
    Vec<(&'a nara_asset::AssetSourcePath, AssetId)>,
);

impl<'a> Grouping<'a> {
    fn inputs<'b>(
        &'b self,
        position: usize,
        boot_index: Option<&'b [u8]>,
        include_paths: bool,
    ) -> SegmentInputs<'b> {
        let pack = self.pack;
        let members = &self.groups[position];
        let mut entries = members
            .iter()
            .map(|key| {
                let payload = &pack.products[key];
                NpakInput::for_product(*key, payload.kind, &payload.bytes, payload.compression)
            })
            .collect::<Vec<_>>();
        if position == 0
            && let Some(index) = boot_index
        {
            entries.push(boot_index_entry(index));
        }

        let paths = members
            .iter()
            // Web readers use the manifest directory and never retain the NPAK paths.
            .filter(|_| include_paths)
            .filter(|key| key.is_primary())
            .filter_map(|key| {
                let id = key.source_id();
                Some((pack.paths.get(&id)?, id))
            })
            .collect::<Vec<_>>();

        (entries, paths)
    }

    fn peak_bytes(
        &self,
        existing: Option<&SourceDirectory>,
        include_paths: bool,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<PackPeak, DeliveryError> {
        let index = (self.entry_scene.is_some() || !self.groups[0].is_empty())
            .then(|| encode_boot_index(self.entry_scene, &self.groups[0]))
            .transpose()?;
        // Journal, ownership records, manifest header, directory rounding and per-pack headroom.
        let mut metadata = 65536u64.saturating_add((self.index.len() as u64).saturating_mul(64));
        let mut retained = 0u64;
        let mut peak = 0u64;
        for (position, members) in self.groups.iter().enumerate() {
            check_stop(stop)?;
            let boot = index.as_deref().filter(|_| position == 0);
            self.pack.check_segment(members.iter(), boot)?;
            metadata = metadata.saturating_add(128).saturating_add(
                (self.links(SegmentId(position as u32)).len() as u64).saturating_mul(8),
            );
            let mut bytes = self.pack.archive_bound(members.iter(), boot);
            let mut duplicate = false;
            // Larger segments must keep using the streaming writer's conservative bound.
            if let Some(dir) = existing
                && bytes <= 512 << 20
            {
                let (entries, paths) = self.inputs(position, boot, include_paths);
                let encoded = nara_asset::cooked::encode_npak_with_paths(&entries, &paths)?;
                bytes = encoded.len() as u64;
                let digest = nara_asset::cook::hash::hash_bytes(&encoded);
                if let Some(mut file) =
                    optional(dir.open_file(&format!("{}.npak", digest.to_hex())))?
                {
                    duplicate = file.metadata()?.len() == bytes && hash(&mut file)? == digest;
                }
            }
            // Even a duplicate must fit temporarily before publish discovers AlreadyExists.
            let bytes = allocation(bytes);
            peak = peak.max(retained.saturating_add(bytes));
            if !duplicate {
                retained = retained.saturating_add(bytes);
            }
        }
        Ok(PackPeak {
            metadata: allocation(metadata).saturating_add(self.pack.pso_bytes()),
            segments: peak,
        })
    }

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
        // Reserve shard boundaries before walking scenes. Strong users link to
        // these groups, even when a single scene needs multiple sibling shards.
        for (&root, companions) in &self.pack.policy.isolated_fonts {
            let id = SegmentId(self.groups.len() as u32);
            let mut members = Vec::new();
            for key in std::iter::once(&root).chain(companions) {
                if let std::collections::btree_map::Entry::Vacant(entry) = self.index.entry(*key) {
                    entry.insert(id);
                    members.push(*key);
                }
            }
            if !members.is_empty() {
                members.sort_unstable();
                self.groups.push(members);
            }
        }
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
    policy: super::DeliveryPolicy,
    pub(super) manifest: AssetBuildManifest,
    pub(super) bytes: u64,
    pub(super) cleanup_warning: Option<crate::diagnostics::Diagnostic>,
}

impl PublishedPacks {
    pub(super) fn report(&self, output: &Path) -> SegmentedDeliveryReport {
        SegmentedDeliveryReport {
            policy: self.policy.clone(),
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
pub(super) fn web_bytes(
    pack: &Pack,
    scenes: &[AssetId],
    boot_assets: &[AssetId],
    stop: &mut dyn FnMut() -> bool,
) -> Result<u64, DeliveryError> {
    let peak = Grouping::boot(pack, scenes, boot_assets)
        .complete(scenes)
        .peak_bytes(None, false, stop)?;
    Ok(peak.metadata.saturating_add(peak.segments))
}

#[cfg(feature = "web-export")]
pub(super) fn export_web(
    pack: &Pack,
    scenes: &[AssetId],
    boot_assets: &[AssetId],
    output: &Path,
    stop: &mut dyn FnMut() -> bool,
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
    stop: &mut dyn FnMut() -> bool,
) -> Result<PublishedPacks, DeliveryError> {
    let grouping = Grouping::boot(pack, scenes, boot_assets).complete(scenes);
    grouping
        .peak_bytes(None, false, stop)?
        .check(output, 0, false)?;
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

pub(super) fn cook(
    pack: &Pack,
    scenes: &[AssetId],
    boot_assets: &[AssetId],
    project: &Path,
    #[cfg(feature = "web-export")] web_budget: Option<SegmentBudgetConfig>,
    receipt: CookReceipt,
    stop: &mut dyn FnMut() -> bool,
) -> Result<(PublishedPacks, u64, ContentHash), DeliveryError> {
    let destination = ProjectWorkspaceLayout::new(project).cook_dir();
    let project = SourceDirectory::open_root(project)?;
    let state = project.ensure_nested_dir(ProjectWorkspaceLayout::COOK_COMPONENTS)?;
    let lock = state.lock_file(COOK_LOCK)?;
    if !wait_for_lock(|| lock.try_lock(), &mut *stop)? {
        return Err(DeliveryError::Interrupted);
    }
    check_stop(stop)?;
    recover(&state)?;
    let grouping = Grouping::boot(pack, scenes, boot_assets).complete(scenes);
    let boot = boot_products(pack, boot_assets);
    let mut fixed = pack
        .archive_bytes(entry_scene(scenes), &boot)?
        .saturating_add(allocation(receipt.estimated_bytes()?));
    for (name, _) in ROLLBACK_FILES {
        if let Some(file) = optional(state.open_file(name))? {
            fixed = fixed.saturating_add(allocation(file.metadata()?.len()));
        }
    }
    // An existing packs directory may be a separate filesystem mount.
    let existing = optional(state.open_dir(ProjectWorkspaceLayout::PACKS_DIR))?;
    let separate_packs = match &existing {
        Some(dir) => !directory_identity(&state)?.same_volume(directory_identity(dir)?),
        None => false,
    };
    let peak = grouping.peak_bytes(None, true, stop)?;
    match peak.check(&destination, fixed, separate_packs) {
        Err(error @ DeliveryError::InsufficientSpace { .. }) => {
            // Only pay the encoding cost of proving deduplication when space is tight.
            let Some(existing) = &existing else {
                return Err(error);
            };
            #[cfg(feature = "web-export")]
            let paths = web_budget.is_none();
            #[cfg(not(feature = "web-export"))]
            let paths = true;
            grouping.peak_bytes(Some(existing), paths, stop)?.check(
                &destination,
                fixed,
                separate_packs,
            )?;
        }
        result => result?,
    }
    let mut directory = match existing {
        Some(directory) => directory,
        None => state.ensure_dir(ProjectWorkspaceLayout::PACKS_DIR)?,
    };
    let mut archive = state.stage_file(false)?;
    let bytes = write_archive(
        pack,
        entry_scene(scenes),
        &boot,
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
    let mut packs = publish_packs_with_budget(
        grouping,
        &directory,
        false,
        #[cfg(feature = "web-export")]
        web_budget,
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
    packs.cleanup_warning = prune_packs(&mut directory, &packs.manifest).warning();
    Ok((packs, bytes, archive_hash))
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
    let (state, _lock) = lock_snapshot(project, &mut stop)?;
    read(&state)
}

fn lock_snapshot(
    project: &Path,
    stop: &mut dyn FnMut() -> bool,
) -> io::Result<(SourceDirectory, std::fs::File)> {
    let state = SourceDirectory::open_root(project)?
        .open_nested_dir(ProjectWorkspaceLayout::COOK_COMPONENTS)?;
    let lock = state.open_file(COOK_LOCK)?;
    if !wait_for_lock(|| lock.try_lock_shared(), &mut *stop)? || stop() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    if JournaledDirCommit::new(&state, COOK_JOURNAL).has_pending()? {
        return Err(io::Error::other("an interrupted Cook needs recovery"));
    }
    Ok((state, lock))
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

fn publish_packs_with_budget(
    grouping: Grouping<'_>,
    directory: &SourceDirectory,
    public: bool,
    #[cfg(feature = "web-export")] web_budget: Option<SegmentBudgetConfig>,
    mut pending: Option<&mut PendingPacks<'_>>,
    stop: &mut dyn FnMut() -> bool,
) -> Result<PublishedPacks, DeliveryError> {
    let pack = grouping.pack;
    #[cfg(feature = "web-export")]
    if let Some(budget) = web_budget {
        validate_web_segments(&grouping, budget, |key| {
            pack.products[&key].bytes.len() as u64
        })?;
    }
    #[cfg(feature = "web-export")]
    let include_paths = web_budget.is_none();
    #[cfg(not(feature = "web-export"))]
    let include_paths = true;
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
    for position in 0..groups.len() {
        check_stop(stop)?;
        let this = SegmentId(position as u32);
        let links = grouping.links(this);
        let (entries, paths) = grouping.inputs(position, boot_index.as_deref(), include_paths);
        let mut file = directory.stage_file(public)?;
        #[cfg(test)]
        if FULL_SEGMENT.get() == Some(position) {
            file.file().write_all(b"partial")?;
            return Err(io::Error::from(io::ErrorKind::StorageFull).into());
        }
        write_npak_with_paths(file.file(), &entries, &paths)?;
        let byte_len = file.file().metadata()?.len();
        #[cfg(feature = "web-export")]
        if let Some(budget) = web_budget {
            validate_web_input(
                Some(pack),
                this,
                file.file(),
                byte_len,
                entries.len() as u32,
                budget,
                |_| {},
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
        let identity = pending
            .as_ref()
            .map(|_| nara_core::fs::FileIdentity::of(file.file()))
            .transpose()?;
        if let Err(error) = file.publish(&name, false) {
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error.into());
            }
            let mut existing = directory.open_file(&name)?;
            if existing.metadata()?.len() != descriptor.byte_len
                || hash(&mut existing)? != descriptor.digest
            {
                #[cfg(feature = "web-export")]
                if web_budget.is_some() {
                    return Err(web_budget::WebIntegrityError::Digest(this).into());
                }
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "immutable pack does not match its content address",
                )
                .into());
            }
        } else if let (Some(pending), Some(identity)) = (&mut pending, identity) {
            pending.created.push((name, identity));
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
    Ok(PublishedPacks {
        policy: pack.policy.clone(),
        manifest,
        bytes,
        cleanup_warning: None,
    })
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
        policy: Default::default(),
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

#[cfg(unix)]
#[test]
fn cleanup_warns_about_linked_stale_packs_without_invalidating_the_commit() {
    use std::fs;
    let root = tempfile::tempdir().unwrap();
    let state = ProjectWorkspaceLayout::new(root.path()).cook_dir();
    let directory = state.join("packs");
    fs::create_dir_all(&directory).unwrap();
    let outside = root.path().join("outside");
    fs::write(&outside, b"private").unwrap();
    for digit in ["b", "a"] {
        let path = directory.join(format!("{}.npak", digit.repeat(64)));
        std::os::unix::fs::symlink(&outside, path).unwrap();
    }
    let pack = Pack {
        policy: Default::default(),
        products: Default::default(),
        paths: Default::default(),
        limits: Default::default(),
        pso_manifest: None,
        pso_manifest_cooked: None,
    };
    let receipt = CookReceipt::new(
        "assets",
        None,
        &crate::delivery::ExportPlan::resolve(&Default::default(), None, None).unwrap(),
        nara_reflect::ComponentSchemaCatalog::default().fingerprint(),
        Default::default(),
        Default::default(),
    )
    .unwrap();
    let (published, _, _) = cook(
        &pack,
        &[],
        &[],
        root.path(),
        #[cfg(feature = "web-export")]
        None,
        receipt,
        &mut || false,
    )
    .unwrap();
    let warning = published.cleanup_warning.unwrap();
    assert_eq!(warning.code, "nara.delivery.pack_cleanup");
    assert!(warning.message.contains(&"a".repeat(64)));
    assert_eq!(fs::read(outside).unwrap(), b"private");
    assert_eq!(
        fs::read(state.join(ASSET_BUILD_MANIFEST)).unwrap(),
        published.manifest.encode()
    );
}

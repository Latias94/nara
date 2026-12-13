#[cfg(feature = "3d")]
use nara_asset::model::MeshTopology;
use nara_asset::{
    AssetLoadError, NpakEntryKind, RuntimeAssetBackend, RuntimeAssetSource, SegmentCancellation,
    SegmentError, SegmentGet, SegmentHttpResponse, SegmentSink, SegmentTransport,
    SegmentedAssetBackend,
    cooked::{NpakArchive, NpakCompression},
};
#[cfg(feature = "3d")]
use nara_pbr_shader::{
    MaterialLayoutTier, PsoAlphaMode, PsoManifest, PsoManifestEntry, PsoPassMask,
};
use nara_scene::cooked::{CookedScene, boot};
use std::{
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use super::*;
use crate::delivery::assets::Payload;

#[test]
fn cook_cancels_while_publication_lock_is_held() {
    let project = tempfile::tempdir().unwrap();
    let root = SourceDirectory::open_root(project.path()).unwrap();
    let state = root.ensure_dir(super::super::PROJECT_STATE).unwrap();
    let lock = state.lock_file(COOK_LOCK).unwrap();
    lock.lock().unwrap();
    let (release, released) = std::sync::mpsc::channel();
    let waiter = thread::spawn(move || {
        let _ = released.recv_timeout(Duration::from_secs(2));
        drop(lock);
    });
    let mut polls = 0;
    let result = cook(&pack([]), &[], &[], project.path(), &mut || {
        polls += 1;
        polls == 2
    });
    release.send(()).ok();
    waiter.join().unwrap();
    assert!(matches!(result, Err(DeliveryError::Interrupted)));
    assert!(!project.path().join(".nara/packs").exists());
}

fn key(value: u128) -> AssetProductRef {
    let text = format!("{value:032x}");
    AssetProductRef::primary(text.parse().unwrap())
}

fn payload(kind: NpakEntryKind, dependencies: Vec<AssetProductRef>, bytes: &[u8]) -> Payload {
    Payload {
        kind,
        bytes: bytes.into(),
        compression: NpakCompression::None,
        dependencies,
        deferred_dependencies: Vec::new(),
    }
}

fn pack(products: impl IntoIterator<Item = (AssetProductRef, Payload)>) -> Pack {
    Pack {
        products: products.into_iter().collect(),
        paths: BTreeMap::new(),
        pso_manifest: None,
        pso_manifest_cooked: None,
    }
}

#[test]
fn desktop_boot_preloads_the_declared_products_and_their_dependencies() {
    use nara_scene::cooked::boot::open_scene_archive;

    let temp = tempfile::tempdir().unwrap();
    let (boot, dependency, late) = (key(1), key(2), key(3));
    let pack = pack([
        (boot, payload(NpakEntryKind::Raw, vec![dependency], b"boot")),
        (dependency, payload(NpakEntryKind::Raw, vec![], b"dep")),
        (late, payload(NpakEntryKind::Raw, vec![], b"late")),
    ]);
    cook(&pack, &[], &[boot.source_id()], temp.path(), &mut || false).unwrap();
    let path = temp.path().join(".nara").join(GAME_ARCHIVE);
    let source = open_scene_archive(&path).unwrap();
    let archive = NpakArchive::open(&path).unwrap();
    let mut file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    for (product, replacement, expected) in [
        (boot, b"BOOT".as_slice(), b"boot".as_slice()),
        (dependency, b"DEP", b"dep"),
        (late, b"LATE", b"LATE"),
    ] {
        file.seek(io::SeekFrom::Start(
            archive.entry_product(product).unwrap().offset,
        ))
        .unwrap();
        file.write_all(replacement).unwrap();
        assert_eq!(
            source
                .backend()
                .read_asset(product.source_id(), None)
                .unwrap(),
            expected
        );
    }
}

#[cfg(feature = "3d")]
fn assert_pso_files(root: &Path, pack: &Pack) {
    for (name, bytes) in pack.pso_files() {
        assert_eq!(fs::read(root.join(name)).unwrap(), bytes);
    }
}

#[test]
fn publishes_immutable_packs_before_exposing_a_deterministic_manifest() {
    let first = key(1);
    let second = key(2);
    let third = key(3);
    let shared = key(4);
    let ui = key(5);
    let atlas = key(6);
    let texture = key(7);
    let later_atlas = key(8);
    let sibling = AssetProductRef::new(
        ui.source_id(),
        nara_asset::ImportedProductId::parse_subproduct("00000000-0000-0000-0000-000000000009")
            .unwrap(),
    );
    let pack = pack([
        (first, payload(NpakEntryKind::Scene, vec![], b"first")),
        (
            second,
            payload(NpakEntryKind::Scene, vec![shared, later_atlas], b"second"),
        ),
        (third, payload(NpakEntryKind::Scene, vec![shared], b"third")),
        (shared, payload(NpakEntryKind::Raw, vec![], b"shared")),
        (ui, payload(NpakEntryKind::FretBundle, vec![atlas], b"NUID")),
        (
            atlas,
            payload(NpakEntryKind::FretAtlas, vec![texture], b"atlas"),
        ),
        (texture, payload(NpakEntryKind::Image, vec![], b"image")),
        (sibling, payload(NpakEntryKind::Raw, vec![], b"sibling")),
        (
            later_atlas,
            payload(NpakEntryKind::FretAtlas, vec![], b"later atlas"),
        ),
    ]);
    let scenes = [first.source_id(), second.source_id(), third.source_id()];
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let state = SourceDirectory::open_root(root).unwrap();
    let packs = state.ensure_dir("packs").unwrap();
    let declared = [ui.source_id()];
    let first_publish = publish_packs(
        Grouping::boot(&pack, &scenes, &declared).complete(&scenes),
        &packs,
        false,
        &mut || false,
    )
    .unwrap();
    let manifest_file = root.join(ASSET_BUILD_MANIFEST);
    assert!(!manifest_file.exists());
    assert!(!root.join("game.npak").exists());
    let manifest = &first_publish.manifest;
    assert_eq!(manifest.schema_version(), 1);
    for (id, descriptor) in std::iter::once(manifest.boot())
        .chain(manifest.segments())
        .enumerate()
    {
        let bytes = fs::read(root.join(descriptor.relative_url())).unwrap();
        assert_eq!(bytes.len() as u64, descriptor.byte_len);
        assert_eq!(blake3::hash(&bytes), descriptor.digest);
        let archive = NpakArchive::from_bytes(bytes).unwrap();
        assert_eq!(archive.entries().len(), descriptor.product_count as usize);
        assert!(
            archive
                .entries()
                .iter()
                .all(|entry| manifest.index()[&entry.reference()]
                    == AssetSegmentProduct {
                        segment: SegmentId(id as u32),
                        kind: entry.kind
                    })
        );
    }
    assert_eq!(manifest.index()[&first].segment, SegmentId::BOOT);
    assert_eq!(manifest.index()[&ui].segment, SegmentId::BOOT);
    assert_eq!(manifest.index()[&atlas].segment, SegmentId::BOOT);
    assert_eq!(manifest.index()[&texture].segment, SegmentId::BOOT);
    assert_eq!(
        manifest.index()[&second].segment,
        manifest.index()[&shared].segment
    );
    assert_eq!(
        manifest.segments()[1].dependencies,
        vec![manifest.index()[&shared].segment]
    );
    assert_ne!(manifest.index()[&sibling].segment, SegmentId::BOOT);
    assert_eq!(
        manifest.index()[&later_atlas].segment,
        manifest.index()[&second].segment
    );
    first_publish
        .stage_manifest(&state, false)
        .unwrap()
        .publish(ASSET_BUILD_MANIFEST, true)
        .unwrap();
    let published = fs::read(&manifest_file).unwrap();
    assert_eq!(&AssetBuildManifest::decode(&published).unwrap(), manifest);

    let again = publish_packs(
        Grouping::boot(&pack, &scenes, &declared).complete(&scenes),
        &packs,
        false,
        &mut || false,
    )
    .unwrap();
    assert_eq!(again.manifest.encode(), published);

    let mut changed = pack;
    changed.products.get_mut(&third).unwrap().bytes = b"third changed".to_vec();
    let mut writes = 0;
    let error = publish_packs(
        Grouping::boot(&changed, &scenes, &declared).complete(&scenes),
        &packs,
        false,
        &mut || {
            writes += 1;
            writes == 3
        },
    );
    assert!(matches!(error, Err(DeliveryError::Interrupted)));
    assert_eq!(fs::read(&manifest_file).unwrap(), published);
    let changed = publish_packs(
        Grouping::boot(&changed, &scenes, &declared).complete(&scenes),
        &packs,
        false,
        &mut || false,
    )
    .unwrap();
    assert_ne!(changed.manifest.build_id(), manifest.build_id());
    assert_eq!(fs::read(&manifest_file).unwrap(), published);
    changed
        .stage_manifest(&state, false)
        .unwrap()
        .publish(ASSET_BUILD_MANIFEST, true)
        .unwrap();
    assert!(root.join(manifest.segments()[1].relative_url()).is_file());
    assert_eq!(fs::read(&manifest_file).unwrap(), changed.manifest.encode());
}

fn two_scene_pack(first: &[u8]) -> Pack {
    let mut pack = pack([
        (key(1), payload(NpakEntryKind::Scene, Vec::new(), first)),
        (
            key(2),
            payload(NpakEntryKind::Scene, Vec::new(), b"second scene"),
        ),
    ]);
    pack.paths.extend([
        (
            key(1).source_id(),
            nara_asset::AssetSourcePath::new("first.scene.ron").unwrap(),
        ),
        (
            key(2).source_id(),
            nara_asset::AssetSourcePath::new("second.scene.ron").unwrap(),
        ),
    ]);
    #[cfg(feature = "3d")]
    {
        let pso = PsoManifest::new([PsoManifestEntry {
            tier: MaterialLayoutTier::FullPbr,
            alpha: PsoAlphaMode::Opaque,
            topology: MeshTopology::TriangleList,
            double_sided: false,
            uses_scene_color: false,
            custom_shader: None,
            shader_digest: Some(*blake3::hash(first).as_bytes()),
            passes: PsoPassMask::MESH,
        }])
        .unwrap();
        pack.pso_manifest =
            Some(super::super::assets::pso::encode_pso_manifest_json(&pso).unwrap());
        pack.pso_manifest_cooked = Some(pso.encode_cooked());
    }
    pack
}

#[test]
fn web_boot_budget_charges_the_resident_record_for_the_entire_closure() {
    let mut pack = two_scene_pack(b"entry");
    let dependency = key(3);
    pack.products
        .get_mut(&key(1))
        .unwrap()
        .dependencies
        .push(dependency);
    pack.products
        .insert(dependency, payload(NpakEntryKind::Raw, vec![], b"linked"));
    let grouping = Grouping::boot(&pack, &scene_ids(), &[]);
    let bytes = SegmentBudgetConfig::web_resident_product_bytes(5)
        + SegmentBudgetConfig::web_resident_product_bytes(6)
        + SegmentBudgetConfig::web_resident_product_bytes(4 + 3 * 32);
    let mut budget = SegmentBudgetConfig {
        resident_output_bytes: bytes as usize,
        ..Default::default()
    };
    validate_web_boot(&grouping, budget).unwrap();
    budget.resident_output_bytes -= 1;
    let error = validate_web_boot(&grouping, budget).unwrap_err();
    assert!(
        matches!(error, DeliveryError::WebBootBudget { bytes: needed, excess: 1, .. } if needed == bytes)
    );
    assert!(error.to_string().contains("first.scene.ron"));
    assert!(error.to_string().contains(&dependency.to_string()));
    assert!(!error.to_string().contains("second.scene.ron"));
}

fn scene_ids() -> [AssetId; 2] {
    [key(1).source_id(), key(2).source_id()]
}

fn cook(
    pack: &Pack,
    scenes: &[AssetId],
    declared: &[AssetId],
    root: &Path,
    stop: &mut impl FnMut() -> bool,
) -> Result<(PublishedPacks, u64), DeliveryError> {
    let receipt = CookReceipt::new("assets", Default::default())?;
    super::cook(pack, scenes, declared, root, receipt, stop)
}

#[test]
fn untrusted_cook_rejects_links_at_packs_before_writing_any_pack() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    let outside = root.path().join("outside");
    fs::create_dir_all(project.join(".nara")).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("sentinel"), b"untouched").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, project.join(".nara/packs")).unwrap();
    #[cfg(windows)]
    assert!(
        std::process::Command::new("cmd")
            .args([
                "/D",
                "/C",
                "mklink",
                "/J",
                r"project\.nara\packs",
                "outside"
            ])
            .current_dir(root.path())
            .output()
            .unwrap()
            .status
            .success()
    );

    let result = cook(
        &two_scene_pack(b"first scene"),
        &scene_ids(),
        &[],
        &project,
        &mut || false,
    );
    assert!(result.is_err());
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
    assert_eq!(fs::read(outside.join("sentinel")).unwrap(), b"untouched");
    assert!(!project.join(".nara/game.npak").exists());
    assert!(!project.join(".nara/assets.manifest").exists());
    assert!(!project.join(".nara").join(PSO_MANIFEST).exists());
    assert!(!project.join(".nara").join(PSO_MANIFEST_COOKED).exists());
}

#[test]
fn cook_serializes_concurrent_publications() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let workspace = root.join(".nara");
    let scenes = scene_ids();
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|threads| {
        let start = &start;
        let workers = [b"left".as_slice(), b"right".as_slice()].map(|bytes| {
            threads.spawn(move || {
                start.wait();
                cook(&two_scene_pack(bytes), &scenes, &[], root, &mut || false).unwrap();
            })
        });
        for worker in workers {
            worker.join().unwrap();
        }
    });
    let bytes = fs::read(workspace.join(ASSET_BUILD_MANIFEST)).unwrap();
    let manifest = AssetBuildManifest::decode(&bytes).unwrap();
    let boot = NpakArchive::open(workspace.join(manifest.boot().relative_url())).unwrap();
    let archive = NpakArchive::open(workspace.join(GAME_ARCHIVE)).unwrap();
    let scene = archive.read(key(1).source_id()).unwrap();
    assert!(scene == b"left" || scene == b"right");
    assert_eq!(boot.read(key(1).source_id()).unwrap(), scene);
    #[cfg(feature = "3d")]
    assert_pso_files(&workspace, &two_scene_pack(&scene));
    assert!(!workspace.join(PENDING_COOK).exists());
}

#[test]
fn failed_first_manifest_rename_leaves_no_desktop_archive() {
    let project = tempfile::tempdir().unwrap();
    let state = project.path().join(".nara");
    fs::create_dir_all(state.join(ASSET_BUILD_MANIFEST)).unwrap();
    let result = cook(
        &two_scene_pack(b"first scene"),
        &scene_ids(),
        &[],
        project.path(),
        &mut || false,
    );
    assert!(result.is_err());
    assert!(state.join(ASSET_BUILD_MANIFEST).is_dir());
    assert!(!state.join(GAME_ARCHIVE).exists());
    assert!(!state.join(PSO_MANIFEST).exists());
    assert!(!state.join(PSO_MANIFEST_COOKED).exists());
    assert!(!state.join(PENDING_COOK).exists());
}

#[test]
fn pending_cook_restores_the_manifest_after_interrupted_rollback() {
    use crate::delivery::open_project_archive;

    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let old = two_scene_pack(b"first scene");
    cook(&old, &scene_ids(), &[], root, &mut || false).unwrap();
    let original_archive = open_project_archive(root).unwrap();
    let state_path = root.join(".nara");
    let state = SourceDirectory::open_root(&state_path).unwrap();
    let lock = state.lock_file(COOK_LOCK).unwrap();
    lock.lock().unwrap();
    let original = read_generation(&state_path);
    let previous = ROLLBACK_FILES.map(|(name, backup)| backup_file(&state, name, backup).unwrap());
    publish_replacement(&state, previous, true);
    lock.unlock().unwrap();
    assert_eq!(
        open_project_archive(root).unwrap_err().to_string(),
        "an interrupted Cook needs recovery"
    );
    let original_archive = NpakArchive::from_file(original_archive).unwrap();
    assert_eq!(
        original_archive.read(key(1).source_id()).unwrap(),
        b"first scene"
    );
    lock.lock().unwrap();

    // A previous recovery attempt put the old archive back before it was interrupted.
    let (name, backup) = ROLLBACK_FILES[0];
    match plan_restore(&state, name, backup, previous[0]).unwrap() {
        RestoreAction::PublishBackup { name, mut backup } => backup.publish(name, true).unwrap(),
        other => panic!(
            "expected backup publish for {name}, got {}",
            matches!(other, RestoreAction::KeepCurrent)
        ),
    }
    assert_ne!(
        fs::read(state_path.join(ASSET_BUILD_MANIFEST)).unwrap(),
        original[3].as_deref().unwrap()
    );
    lock.unlock().unwrap();
    assert_eq!(
        open_project_archive(root).unwrap_err().to_string(),
        "an interrupted Cook needs recovery"
    );
    lock.lock().unwrap();
    recover(&state).unwrap();
    lock.unlock().unwrap();
    let archive = NpakArchive::from_file(open_project_archive(root).unwrap()).unwrap();
    assert_eq!(archive.read(key(1).source_id()).unwrap(), b"first scene");
    assert_eq!(read_generation(&state_path), original);
    for (_, backup) in ROLLBACK_FILES {
        assert!(!state_path.join(backup).exists());
    }
    assert!(!state_path.join(PENDING_COOK).exists());
}

fn read_generation(path: &Path) -> [Option<Vec<u8>>; ROLLBACK_FILES.len()] {
    ROLLBACK_FILES.map(|(name, _)| optional(fs::read(path.join(name))).unwrap())
}

fn publish_replacement(
    state: &SourceDirectory,
    previous: [Option<blake3::Hash>; ROLLBACK_FILES.len()],
    publish_receipt: bool,
) {
    let replacement = two_scene_pack(b"new build");
    let packs = publish_packs(
        Grouping::boot(&replacement, &scene_ids(), &[]).complete(&scene_ids()),
        &state.open_dir("packs").unwrap(),
        false,
        &mut || false,
    )
    .unwrap();
    let manifest = packs.stage_manifest(state, false).unwrap();
    let mut archive = state.stage_file(false).unwrap();
    let archive_len = write_archive(&replacement, None, &[], archive.file()).unwrap();
    archive.file().rewind().unwrap();
    let archive_hash = hash(archive.file()).unwrap();
    let receipt = CookReceipt::new("assets", Default::default())
        .unwrap()
        .stage(state, archive_len, archive_hash)
        .unwrap();
    #[cfg(feature = "3d")]
    let [pso_json, pso_cooked] = stage_pso(state, &replacement, false).unwrap();
    #[cfg(not(feature = "3d"))]
    let [pso_json, pso_cooked] = [None, None];
    let mut staged = [
        Some(archive),
        pso_json,
        pso_cooked,
        Some(manifest),
        Some(receipt),
    ];
    let next = staged.each_mut().map(|file| {
        file.as_mut().map_or(ABSENT_DIGEST, |file| {
            file.file().rewind().unwrap();
            hash(file.file()).unwrap()
        })
    });
    publish_pending_journal(state, next, previous);
    if !publish_receipt {
        staged[4] = None;
    }
    for (file, (name, _)) in staged.into_iter().zip(ROLLBACK_FILES) {
        if let Some(mut file) = file {
            file.publish(name, true).unwrap();
        }
    }
}

fn publish_pending_journal(
    state: &SourceDirectory,
    next: [blake3::Hash; ROLLBACK_FILES.len()],
    previous: [Option<blake3::Hash>; ROLLBACK_FILES.len()],
) {
    let mut journal = state.stage_file(false).unwrap();
    write_journal(journal.file(), next, previous).unwrap();
    journal.publish(PENDING_COOK, false).unwrap();
}

#[test]
fn pending_cook_keeps_the_fully_published_generation() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let state = SourceDirectory::open_root(path).unwrap();
    let next = ROLLBACK_FILES.map(|(name, backup)| {
        fs::write(path.join(backup), b"previous generation").unwrap();
        fs::write(path.join(name), name.as_bytes()).unwrap();
        blake3::hash(name.as_bytes())
    });
    let previous = [Some(blake3::hash(b"previous generation")); ROLLBACK_FILES.len()];
    publish_pending_journal(&state, next, previous);

    let record = fs::read(path.join(PENDING_COOK)).unwrap();
    assert_eq!(&record[..4], b"NCP1");
    assert_eq!(record.len(), 329);
    recover(&state).unwrap();
    for (name, backup) in ROLLBACK_FILES {
        assert_eq!(fs::read(path.join(name)).unwrap(), name.as_bytes());
        assert!(!path.join(backup).exists());
    }
    assert!(!path.join(PENDING_COOK).exists());
}

#[test]
fn pending_cook_rejects_a_missing_backup_for_an_unrestored_file() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let state = SourceDirectory::open_root(path).unwrap();
    let receipt = path.join(ARCHIVE_RECEIPT);
    fs::write(&receipt, b"unexpected receipt").unwrap();
    let next = [blake3::hash(b"new generation"); ROLLBACK_FILES.len()];
    let previous = ROLLBACK_FILES
        .map(|(name, _)| (name == ARCHIVE_RECEIPT).then(|| blake3::hash(b"previous receipt")));
    publish_pending_journal(&state, next, previous);

    let error = recover(&state).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        error.to_string(),
        format!("missing Cook rollback file for {ARCHIVE_RECEIPT}")
    );
    assert_eq!(fs::read(receipt).unwrap(), b"unexpected receipt");
    assert!(path.join(PENDING_COOK).exists());
}

#[test]
fn pending_cook_rejects_wrong_magic_and_truncated_journals() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(PENDING_COOK);
    let state = SourceDirectory::open_root(directory.path()).unwrap();
    let mut wrong_magic = [0; JOURNAL_BYTES as usize];
    wrong_magic[..4].copy_from_slice(b"BAD!");
    let mut truncated = [0; JOURNAL_BYTES as usize - 1];
    truncated[..4].copy_from_slice(b"NCP1");

    for record in [wrong_magic.as_slice(), truncated.as_slice()] {
        fs::write(&path, record).unwrap();
        assert_eq!(
            recover(&state).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(fs::read(&path).unwrap(), record);
    }
}

#[test]
fn cook_snapshot_shares_readers_and_excludes_writers() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    cook(
        &two_scene_pack(b"snapshot"),
        &scene_ids(),
        &[],
        root,
        &mut || false,
    )
    .unwrap();
    with_cook_snapshot(root, |state| {
        let writer = state.lock_file(COOK_LOCK)?;
        assert!(matches!(
            writer.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        with_cook_snapshot(root, |state| {
            let archive = NpakArchive::from_file(state.open_file(GAME_ARCHIVE)?).unwrap();
            assert_eq!(archive.read(key(1).source_id()).unwrap(), b"snapshot");
            Ok(())
        })
    })
    .unwrap();
    let state = SourceDirectory::open_root(&root.join(".nara")).unwrap();
    let writer = state.lock_file(COOK_LOCK).unwrap();
    writer.try_lock().unwrap();
    stage_bytes(&state, b"pending", false)
        .unwrap()
        .publish(PENDING_COOK, false)
        .unwrap();
    drop(writer);
    assert!(with_cook_snapshot::<()>(root, |_| panic!("incomplete publication admitted")).is_err());
}

#[cfg(unix)]
#[test]
fn web_files_follow_static_file_permissions_and_cook_stays_private() {
    use std::os::unix::fs::PermissionsExt;
    let project = tempfile::tempdir().unwrap();
    let output = super::super::web::staging_directory(project.path()).unwrap();
    let path = output.path();
    fs::write(path.join("index.html"), b"html").unwrap();
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let static_mode = mode(&path.join("index.html"));
    let pack = two_scene_pack(b"first scene");
    let packs = export_web(&pack, &scene_ids(), &[], path, &mut || false).unwrap();
    let report = packs.report(path);
    assert_eq!(mode(&report.manifest), static_mode);
    #[cfg(feature = "3d")]
    for (name, _) in pack.pso_files() {
        assert_eq!(mode(&path.join(name)), static_mode);
    }
    assert_eq!(
        mode(&path.join(packs.manifest.boot().relative_url())),
        static_mode
    );
    assert!(!path.join(GAME_ARCHIVE).exists());
    assert_eq!(
        report.bytes,
        fs::metadata(&report.manifest).unwrap().len() + packs.bytes
    );
    let (cooked, _) = cook(&pack, &scene_ids(), &[], project.path(), &mut || false).unwrap();
    let state = project.path().join(".nara");
    assert_eq!(mode(&state.join(ASSET_BUILD_MANIFEST)) & 0o077, 0);
    #[cfg(feature = "3d")]
    for (name, _) in pack.pso_files() {
        assert_eq!(mode(&state.join(name)) & 0o077, 0);
    }
    assert_eq!(
        mode(&state.join(cooked.manifest.boot().relative_url())) & 0o077,
        0
    );
}

struct StaticGet {
    root: std::path::PathBuf,
    requests: Arc<Mutex<Vec<SegmentId>>>,
}

impl SegmentTransport for StaticGet {
    fn get(
        &self,
        get: SegmentGet,
        sink: SegmentSink,
    ) -> Result<Box<dyn Send + Sync>, SegmentError> {
        self.requests.lock().unwrap().push(get.segment);
        let bytes = fs::read(self.root.join(get.relative_url)).unwrap();
        sink.response(SegmentHttpResponse::Full)?;
        for chunk in bytes.chunks(get.max_chunk_bytes.min(13)) {
            sink.push(chunk)?;
        }
        sink.complete(Ok(()));
        Ok(Box::new(()))
    }
}

fn ready<T>(future: impl std::future::Future<Output = T>) -> T {
    use std::task::{Context, Poll, Waker};
    match std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("fixture transports all chunks synchronously"),
    }
}

#[test]
fn web_boot_fixture_matches_cook_and_second_scene_is_only_fetched_on_request() {
    let output = tempfile::tempdir().unwrap();
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../src/delivery/web/two-scenes.json")).unwrap();
    let hex = |bytes: &[u8]| {
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    let pack = two_scene_pack(b"first scene");
    let packs = export_web(&pack, &scene_ids(), &[], output.path(), &mut || false).unwrap();
    let report = packs.report(output.path());
    assert_eq!(report.manifest, output.path().join("assets.manifest"));
    let manifest_bytes = fs::read(&report.manifest).unwrap();
    assert_eq!(hex(&manifest_bytes), fixture["manifest"].as_str().unwrap());
    #[cfg(feature = "3d")]
    assert_pso_files(output.path(), &pack);
    assert_eq!(report.packs, output.path().join("packs"));
    assert_eq!(report.bytes, manifest_bytes.len() as u64 + packs.bytes);
    assert!(!output.path().join(GAME_ARCHIVE).exists());
    let manifest = AssetBuildManifest::decode(&manifest_bytes).unwrap();
    for (id, descriptor) in std::iter::once(manifest.boot())
        .chain(manifest.segments())
        .enumerate()
    {
        let bytes = fs::read(output.path().join(descriptor.relative_url())).unwrap();
        assert_eq!(hex(&bytes), fixture["packs"][id].as_str().unwrap());
        let archive = NpakArchive::from_bytes(bytes).unwrap();
        assert!(
            pack.paths
                .values()
                .all(|path| archive.resolve_path(path).is_none())
        );
    }
    let requests = Arc::new(Mutex::new(Vec::new()));
    let backend = SegmentedAssetBackend::new(
        manifest,
        StaticGet {
            root: output.path().to_owned(),
            requests: requests.clone(),
        },
        SegmentBudgetConfig::default(),
    );
    let cancel = SegmentCancellation::default();
    ready(backend.request_segment(SegmentId::BOOT, &cancel)).unwrap();
    assert_eq!(
        boot::entry_scene(&RuntimeAssetSource::new(backend.clone())).unwrap(),
        key(1)
    );
    assert_eq!(
        backend
            .read_resident(key(1), Some(NpakEntryKind::Scene))
            .unwrap()
            .bytes,
        b"first scene"
    );
    assert!(matches!(
        backend.read_resident(key(2), None),
        Err(AssetLoadError::NotResident { .. })
    ));
    assert_eq!(*requests.lock().unwrap(), [SegmentId::BOOT]);
    ready(backend.request_product(key(2), &cancel)).unwrap();
    assert_eq!(
        backend
            .read_resident(key(2), Some(NpakEntryKind::Scene))
            .unwrap()
            .bytes,
        b"second scene"
    );
    assert_eq!(*requests.lock().unwrap(), [SegmentId::BOOT, SegmentId(1)]);
}

#[test]
fn renamed_and_reordered_delivery_scenes_boot_on_desktop_and_web() {
    use crate::{
        delivery::{CookPolicy, ExportTarget, cook_project, default_importers, prepare},
        process::ProjectTrust,
        project::read_manifest_config,
    };

    let directory = tempfile::tempdir().unwrap();
    let project = directory.path();
    let assets = project.join("assets");
    fs::create_dir(&assets).unwrap();
    for (name, key) in [("first", key(1)), ("second", key(2))] {
        let id = key.source_id();
        fs::write(
            assets.join(format!("{name}.scene.ron")),
            format!(r#"Scene(version: 1, id: "{id}", entities: [])"#),
        )
        .unwrap();
        fs::write(
            assets.join(format!("{name}.scene.ron.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "nara.scene", settings: ())"#),
        )
        .unwrap();
    }
    for (first, second, selected) in [
        ("first.scene.ron", "second.scene.ron", key(1)),
        ("renamed.scene.ron", "second.scene.ron", key(1)),
        ("second.scene.ron", "renamed.scene.ron", key(2)),
    ] {
        if first == "renamed.scene.ron" {
            for suffix in [".scene.ron", ".scene.ron.meta"] {
                fs::rename(
                    assets.join(format!("first{suffix}")),
                    assets.join(format!("renamed{suffix}")),
                )
                .unwrap();
            }
        }
        fs::write(project.join("nara.toml"), format!(
            "[project]\nname = 'Fixture'\nversion = '0.1.0'\n[delivery]\nscenes = ['{first}', '{second}']\n"
        )).unwrap();

        let trust = ProjectTrust::Untrusted;
        let report = cook_project(project, trust, || false, |_| {}).unwrap();
        let host = boot::open_scene_archive(report.archive).unwrap();
        let manifest = read_manifest_config(project).unwrap();
        let mut cooker = prepare(
            project,
            &manifest,
            ExportTarget::Web,
            CookPolicy::from(trust),
            default_importers().unwrap(),
            &mut || false,
            &mut |_| {},
        )
        .unwrap();
        let roots = cooker
            .resolve_roots(manifest.delivery.as_ref().unwrap())
            .unwrap();
        let pack = cooker
            .build_pack(&roots.scenes, &roots.assets, &mut || false)
            .unwrap();
        let output = tempfile::tempdir().unwrap();
        let published = export_web(
            &pack,
            &roots.scenes,
            &roots.boot_assets,
            output.path(),
            &mut || false,
        )
        .unwrap();
        let backend = SegmentedAssetBackend::new(
            published.manifest,
            StaticGet {
                root: output.path().into(),
                requests: Arc::default(),
            },
            SegmentBudgetConfig::default(),
        );
        ready(backend.request_segment(SegmentId::BOOT, &SegmentCancellation::default())).unwrap();
        let web = RuntimeAssetSource::new(backend);
        let read_entry = |source: &RuntimeAssetSource| {
            let entry = boot::entry_scene(source).unwrap();
            assert_eq!(entry, selected);
            let bytes = source
                .backend()
                .read_resident(entry, Some(NpakEntryKind::Scene))
                .unwrap()
                .bytes;
            CookedScene::parse(&bytes).unwrap();
            bytes
        };
        assert_eq!(read_entry(&host), read_entry(&web));
    }
}

#[test]
fn deferred_stream_audio_stays_out_of_boot_segment_and_prefetch_edges() {
    use crate::delivery::cook_project;
    use crate::process::ProjectTrust;
    use nara_audio::{AudioStream, AudioStreamFormat, AudioStreamPlayer};
    use nara_core::{DocumentId, EntityUuid};
    use nara_reflect::ComponentSchemaCatalog;
    use nara_scene::authoring::{SceneDocument, SceneEntity};

    const ENTRY: &str = "0513a100-1111-7000-8000-000000000091";
    const MUSIC: &str = "0513a100-1111-7000-8000-000000000092";
    const NODE: &str = "0513a100-1111-7000-8000-000000000093";

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let assets = project.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(
        project.join("nara.toml"),
        format!(
            "[project]\nname = 'Web Boot'\nversion = '0.1.0'\n[delivery]\nscenes = ['{ENTRY}']\n"
        ),
    )
    .unwrap();
    let entry_id: AssetId = ENTRY.parse().unwrap();
    let music_id: AssetId = MUSIC.parse().unwrap();
    let schemas = crate::schema::scene_schemas(&ComponentSchemaCatalog::default()).unwrap();
    let mut doc = SceneDocument::new(DocumentId::try_from_uuid(entry_id.as_uuid()).unwrap());
    let mut entity = SceneEntity::new(NODE.parse::<EntityUuid>().unwrap(), "Bgm");
    entity.set(&AudioStreamPlayer::new(music_id)).unwrap();
    doc.entities.push(entity);
    fs::write(
        assets.join("entry.scene.ron"),
        doc.to_ron_with(&schemas).unwrap(),
    )
    .unwrap();
    fs::write(
        assets.join("entry.scene.ron.meta"),
        format!(r#"AssetMeta(id: "{ENTRY}", importer: "nara.scene", settings: ())"#),
    )
    .unwrap();
    fs::write(
        assets.join("music.opus"),
        include_bytes!("../../../../../reference-game-3d/assets/music-charged.opus"),
    )
    .unwrap();
    fs::write(
        assets.join("music.opus.meta"),
        format!(r#"AssetMeta(id: "{MUSIC}", importer: "nara.audio", settings: ())"#),
    )
    .unwrap();

    let report = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let segmented = report.segmented.expect("segmented delivery report");
    let manifest = AssetBuildManifest::decode(&fs::read(&segmented.manifest).unwrap()).unwrap();
    assert_eq!(manifest.boot().product_count, 2);
    assert!(manifest.boot().dependencies.is_empty());
    let boot_archive = NpakArchive::open(
        segmented
            .manifest
            .parent()
            .unwrap()
            .join(manifest.boot().relative_url()),
    )
    .unwrap();
    assert!(boot_archive.entry(entry_id).is_some());
    assert!(
        boot_archive.entry(music_id).is_none(),
        "deferred AudioStreamPlayer clip must not enter BOOT segment"
    );
    let music_entry = manifest
        .index()
        .get(&AssetProductRef::primary(music_id))
        .expect("deferred clip packaged in its own on-demand segment");
    assert_ne!(music_entry.segment, SegmentId::BOOT);
    let single_pack = NpakArchive::open(report.archive).unwrap();
    let cooked = single_pack.read(music_id).unwrap();
    assert_eq!(
        AudioStream::from_cooked(cooked).unwrap().format(),
        AudioStreamFormat::Opus
    );
}

#[test]
fn rollback_preflight_validates_all_five_entries_before_mutating_targets() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let old = two_scene_pack(b"first scene");
    cook(&old, &scene_ids(), &[], root, &mut || false).unwrap();
    let state_path = root.join(".nara");
    let state = SourceDirectory::open_root(&state_path).unwrap();
    let lock = state.lock_file(COOK_LOCK).unwrap();
    lock.lock().unwrap();
    let original = read_generation(&state_path);
    let previous = ROLLBACK_FILES.map(|(name, backup)| backup_file(&state, name, backup).unwrap());

    // Leave a partial receipt and delete its backup so recovery requires an unavailable file.
    publish_replacement(&state, previous, false);
    fs::write(state_path.join(ARCHIVE_RECEIPT), b"partial receipt").unwrap();
    let published_before_recovery = read_generation(&state_path);
    fs::remove_file(state_path.join(ROLLBACK_FILES[4].1)).unwrap();

    // Missing last backup must fail preflight with InvalidData naming the file and leave
    // targets 0..4 untouched instead of partially restoring them.
    let error = recover(&state).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains(ROLLBACK_FILES[4].0));
    assert_eq!(read_generation(&state_path), published_before_recovery);

    // Restoring the last backup and putting entry 0 back in place with a corrupted backup
    // must still succeed because preflight accepts the already-valid target digest first.
    fs::write(
        state_path.join(ROLLBACK_FILES[4].1),
        original[4].as_deref().unwrap(),
    )
    .unwrap();
    fs::write(
        state_path.join(ROLLBACK_FILES[0].0),
        original[0].as_deref().unwrap(),
    )
    .unwrap();
    fs::write(state_path.join(ROLLBACK_FILES[0].1), b"corrupt backup").unwrap();
    recover(&state).unwrap();
    assert_eq!(read_generation(&state_path), original);
    for (_, backup) in ROLLBACK_FILES {
        assert!(!state_path.join(backup).exists());
    }
}

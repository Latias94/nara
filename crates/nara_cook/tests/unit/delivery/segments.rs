#[path = "segments/runtime_boot.rs"]
mod runtime_boot;

#[cfg(feature = "3d")]
use nara_asset::model::MeshTopology;
use nara_asset::{
    NpakEntryKind,
    cooked::{NpakArchive, NpakCompression},
};
#[cfg(feature = "3d")]
use nara_pbr_shader::{
    MaterialLayoutTier, PsoAlphaMode, PsoManifest, PsoManifestEntry, PsoPassMask,
};
use std::{fs, thread, time::Duration};

use super::*;
use crate::delivery::assets::Payload;

#[test]
fn cook_cancels_while_publication_lock_is_held() {
    let project = tempfile::tempdir().unwrap();
    let root = SourceDirectory::open_root(project.path()).unwrap();
    let state = root
        .ensure_nested_dir(ProjectWorkspaceLayout::COOK_COMPONENTS)
        .unwrap();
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
    assert!(
        !ProjectWorkspaceLayout::new(project.path())
            .cook_packs_dir()
            .exists()
    );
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
        policy: Default::default(),
        limits: Default::default(),
        products: products.into_iter().collect(),
        paths: BTreeMap::new(),
        pso_manifest: None,
        pso_manifest_cooked: None,
    }
}

#[test]
fn segmented_cook_applies_limits_to_each_group_and_standalone_export() {
    let temp = tempfile::tempdir().unwrap();
    let mut project = pack([
        (key(1), payload(NpakEntryKind::Raw, vec![], b"abc")),
        (key(2), payload(NpakEntryKind::Raw, vec![], b"def")),
    ]);
    project.limits = crate::delivery::CookPackLimits {
        max_total_bytes: 6,
        max_pack_bytes: 3,
        max_entries: 1,
    };
    let (published, _) = cook(&project, &[], &[], temp.path(), &mut || false).unwrap();
    assert_eq!(published.manifest.segments().len(), 2);
    let mut standalone = std::io::Cursor::new(Vec::new());
    assert!(
        project
            .write(&mut standalone, None, &[], ArchiveKind::Standalone)
            .is_err()
    );
    project.limits.max_pack_bytes = 2;
    let error = cook(&project, &[], &[], temp.path(), &mut || false)
        .err()
        .unwrap();
    assert!(error.to_string().contains("payload byte budget"));
    project.limits.max_pack_bytes = 6;
    project
        .products
        .get_mut(&key(1))
        .unwrap()
        .dependencies
        .push(key(2));
    let error = cook(&project, &[], &[], temp.path(), &mut || false)
        .err()
        .unwrap();
    assert!(error.to_string().contains("entry budget"));
}

#[test]
fn boot_index_is_charged_exactly_once_to_the_project_total() {
    let temp = tempfile::tempdir().unwrap();
    let mut project = pack([
        (key(1), payload(NpakEntryKind::Raw, vec![], b"abc")),
        (key(2), payload(NpakEntryKind::Raw, vec![], b"def")),
    ]);
    let boot = [key(1)];
    let declared = [key(1).source_id()];
    let exact = 6 + encode_boot_index(None, &boot).unwrap().len();
    for limit in [exact, exact - 1] {
        project.limits.max_total_bytes = limit;
        for kind in [ArchiveKind::Standalone, ArchiveKind::Project] {
            let mut output = std::io::Cursor::new(Vec::new());
            let result = project.write(&mut output, None, &boot, kind);
            assert_eq!(result.is_ok(), limit == exact);
            assert_eq!(output.into_inner().is_empty(), limit < exact);
        }
        let dir = SourceDirectory::open_root(temp.path()).unwrap();
        let result = publish_packs_with_budget(
            Grouping::boot(&project, &[], &declared).complete(&[]),
            &dir,
            false,
            #[cfg(feature = "web-export")]
            None,
            None,
            &mut || false,
        );
        assert_eq!(result.is_ok(), limit == exact);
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
    let path = ProjectWorkspaceLayout::new(temp.path()).cook_archive();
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
    let first_publish = publish_packs_with_budget(
        Grouping::boot(&pack, &scenes, &declared).complete(&scenes),
        &packs,
        false,
        #[cfg(feature = "web-export")]
        None,
        None,
        &mut || false,
    )
    .unwrap();
    let manifest_file = root.join(ASSET_BUILD_MANIFEST);
    assert!(!manifest_file.exists());
    assert!(!root.join("game.npak").exists());
    let manifest = &first_publish.manifest;
    assert_eq!(manifest.schema_version(), 1);
    let mut seen = BTreeMap::new();
    crate::delivery::inspect_manifest_metadata(
        root,
        manifest,
        None,
        |segment, descriptor, entry| {
            assert_eq!(manifest.descriptor(segment), Some(descriptor));
            seen.insert(
                entry.reference(),
                AssetSegmentProduct {
                    segment,
                    kind: entry.kind,
                },
            );
        },
    )
    .unwrap();
    assert_eq!(&seen, manifest.index());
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

    let again = publish_packs_with_budget(
        Grouping::boot(&pack, &scenes, &declared).complete(&scenes),
        &packs,
        false,
        #[cfg(feature = "web-export")]
        None,
        None,
        &mut || false,
    )
    .unwrap();
    assert_eq!(again.manifest.encode(), published);

    let mut changed = pack;
    changed.products.get_mut(&third).unwrap().bytes = b"third changed".to_vec();
    let mut writes = 0;
    let error = publish_packs_with_budget(
        Grouping::boot(&changed, &scenes, &declared).complete(&scenes),
        &packs,
        false,
        #[cfg(feature = "web-export")]
        None,
        None,
        &mut || {
            writes += 1;
            writes == 3
        },
    );
    assert!(matches!(error, Err(DeliveryError::Interrupted)));
    assert_eq!(fs::read(&manifest_file).unwrap(), published);
    let changed = publish_packs_with_budget(
        Grouping::boot(&changed, &scenes, &declared).complete(&scenes),
        &packs,
        false,
        #[cfg(feature = "web-export")]
        None,
        None,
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

#[cfg(feature = "web-export")]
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
    let size = |key| pack.products[&key].bytes.len() as u64;
    validate_web_segments(&grouping, budget, size).unwrap();
    budget.resident_output_bytes -= 1;
    let error = validate_web_segments(&grouping, budget, size).unwrap_err();
    let failure = error.web_segment_budget().unwrap();
    assert_eq!(failure.segment, SegmentId::BOOT);
    assert_eq!(failure.bytes, bytes);
    assert_eq!(failure.limit, bytes - 1);
    assert!(error.to_string().contains("first.scene.ron"));
    assert!(error.to_string().contains(&dependency.to_string()));
    assert!(!error.to_string().contains("second.scene.ron"));
}

#[cfg(feature = "web-export")]
#[test]
fn web_export_rejects_oversized_later_segments_including_directory_bytes() {
    const MIB: u64 = 1024 * 1024;
    let mut pack = two_scene_pack(b"boot");
    pack.products
        .insert(key(3), payload(NpakEntryKind::Raw, vec![], b"texture"));
    pack.products
        .get_mut(&key(2))
        .unwrap()
        .dependencies
        .push(key(3));
    let grouping = Grouping::boot(&pack, &scene_ids(), &[]).complete(&scene_ids());
    for size in [300 * MIB, 256 * MIB] {
        // Simulate lengths without allocating hundreds of MiB in a unit test.
        let error = validate_web_segments(&grouping, SegmentBudgetConfig::default(), |product| {
            if product == key(1) {
                20 * MIB
            } else {
                size / 2
            }
        })
        .unwrap_err();
        let failure = error.web_segment_budget().unwrap();
        assert_eq!(failure.segment, SegmentId(1));
        assert_eq!(failure.budget, WebSegmentLimit::Resident);
        assert_eq!(
            failure.bytes,
            2 * SegmentBudgetConfig::web_resident_product_bytes(size / 2)
        );
        assert_eq!(failure.limit, 256 * MIB);
        assert!(failure.largest.contains("second.scene.ron"));
        assert!(failure.largest.contains(&key(3).to_string()));
        assert!(error.to_string().contains("Split"));
    }
}

#[cfg(feature = "web-export")]
#[test]
fn web_peak_counts_boot_and_transitive_dependencies_once_and_excludes_unrelated_packs() {
    let mut pack = two_scene_pack(b"boot");
    for (id, links) in [(3, vec![key(2)]), (4, vec![key(3)]), (5, vec![])] {
        pack.products
            .insert(key(id), payload(NpakEntryKind::Raw, links, b"later"));
    }
    let grouping = Grouping::boot(&pack, &scene_ids(), &[]).complete(&scene_ids());
    let mut budget = SegmentBudgetConfig::default();
    let size = |_| 70 * 1024 * 1024;
    let error = validate_web_segments(&grouping, budget, size).unwrap_err();
    let failure = error.web_segment_budget().unwrap();
    assert_eq!(failure.segment, SegmentId(3));
    assert_eq!(failure.budget, WebSegmentLimit::Closure);
    assert!(failure.largest.contains("second.scene.ron"));
    budget.resident_output_bytes = failure.bytes as usize;
    validate_web_segments(&grouping, budget, size).unwrap();
    pack.products
        .get_mut(&key(4))
        .unwrap()
        .dependencies
        .push(key(2));
    let grouping = Grouping::boot(&pack, &scene_ids(), &[]).complete(&scene_ids());
    validate_web_segments(&grouping, budget, size).unwrap();
}

#[cfg(feature = "web-export")]
#[test]
fn web_input_uses_actual_stored_lengths_and_zstd_workspace() {
    let pack = two_scene_pack(b"boot");
    let bytes = nara_asset::cooked::encode_npak(&[NpakInput::for_product(
        key(2),
        NpakEntryKind::Raw,
        &[42; 4096],
        NpakCompression::Zstd,
    )])
    .unwrap();
    let encoded = bytes.len() as u64;
    let validate = |input_decode_bytes| {
        validate_web_input(
            Some(&pack),
            SegmentId(1),
            &mut io::Cursor::new(&bytes),
            encoded,
            1,
            SegmentBudgetConfig {
                input_decode_bytes,
                ..Default::default()
            },
            |_| {},
        )
    };
    let error = validate(bytes.len() - 1).unwrap_err();
    assert_eq!(
        error.web_segment_budget().unwrap().budget,
        WebSegmentLimit::Encoded
    );
    let base = SegmentBudgetConfig::staged_input_bytes(encoded, 1);
    let error = validate(base as usize).unwrap_err();
    let failure = error.web_segment_budget().unwrap();
    assert_eq!(failure.budget, WebSegmentLimit::Decode);
    assert!(failure.bytes > base + 4096);
    assert!(failure.largest.contains("second.scene.ron"));
    validate(failure.bytes as usize).unwrap();
}

#[test]
fn cook_collects_only_packs_obsoleted_by_a_successful_publication() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let state = ProjectWorkspaceLayout::new(root).cook_dir();
    let scenes = scene_ids();
    let (original, _) = cook(
        &two_scene_pack(b"original"),
        &scenes,
        &[],
        root,
        &mut || false,
    )
    .unwrap();
    let manifest_path = state.join(ASSET_BUILD_MANIFEST);
    let original_manifest = fs::read(&manifest_path).unwrap();
    let stale = state.join(original.manifest.boot().relative_url());
    let live = state.join(original.manifest.segments()[0].relative_url());
    let unrelated = state.join("packs/keep.txt");
    fs::write(&unrelated, b"keep").unwrap();
    let preexisting = state.join("packs").join(format!("{}.npak", "a".repeat(64)));
    fs::write(&preexisting, b"keep").unwrap();
    let updated = two_scene_pack(b"updated");
    let failed = cook(&updated, &scenes, &[], root, &mut || {
        // Interrupt after the new boot pack reaches disk, before the manifest is committed.
        fs::read_dir(state.join("packs")).is_ok_and(|entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "npak"))
                .count()
                > 3
        })
    });
    assert!(matches!(failed, Err(DeliveryError::Interrupted)));
    assert_eq!(fs::read(&manifest_path).unwrap(), original_manifest);
    assert!(stale.is_file() && live.is_file());
    assert_eq!(fs::read(&preexisting).unwrap(), b"keep");
    assert_eq!(fs::read_dir(state.join("packs")).unwrap().count(), 4);

    let (new, _) = cook(&updated, &scenes, &[], root, &mut || false).unwrap();
    assert!(!stale.exists());
    assert!(live.is_file() && unrelated.is_file());
    assert!(state.join(new.manifest.boot().relative_url()).is_file());
    assert_eq!(fs::read(manifest_path).unwrap(), new.manifest.encode());
}

#[test]
fn cancellation_keeps_a_repaired_pack_referenced_by_the_active_manifest() {
    let project = tempfile::tempdir().unwrap();
    let scenes = scene_ids();
    let pack = two_scene_pack(b"original");
    let (published, _) = cook(&pack, &scenes, &[], project.path(), &mut || false).unwrap();
    let state = ProjectWorkspaceLayout::new(project.path()).cook_dir();
    let repaired = state.join(published.manifest.boot().relative_url());
    fs::remove_file(&repaired).unwrap();
    let result = cook(&pack, &scenes, &[], project.path(), &mut || {
        repaired.is_file()
    });
    assert!(matches!(result, Err(DeliveryError::Interrupted)));
    assert_eq!(
        blake3::hash(&fs::read(repaired).unwrap()),
        published.manifest.boot().digest
    );
}

#[test]
fn failed_segment_publish_removes_new_files_but_keeps_existing_files() {
    let project = tempfile::tempdir().unwrap();
    let scenes = scene_ids();
    let original = two_scene_pack(b"original");
    let (published, _) = cook(&original, &scenes, &[], project.path(), &mut || false).unwrap();
    let state = ProjectWorkspaceLayout::new(project.path()).cook_dir();
    let existing = state.join(published.manifest.segments()[0].relative_url());
    fs::write(&existing, b"damaged").unwrap();
    let result = cook(
        &two_scene_pack(b"changed"),
        &scenes,
        &[],
        project.path(),
        &mut || false,
    );
    assert!(
        result
            .err()
            .unwrap()
            .to_string()
            .contains("content address")
    );
    assert_eq!(fs::read(existing).unwrap(), b"damaged");
    assert!(
        state
            .join(published.manifest.boot().relative_url())
            .is_file()
    );
    assert_eq!(fs::read_dir(state.join("packs")).unwrap().count(), 2);
}

#[test]
fn pack_pruning_keeps_manual_names_and_active_packs() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let mut source = SourceDirectory::open_root(path).unwrap();
    let pack = two_scene_pack(b"current");
    let scenes = scene_ids();
    let active = publish_packs_with_budget(
        Grouping::boot(&pack, &scenes, &[]).complete(&scenes),
        &source,
        false,
        #[cfg(feature = "web-export")]
        None,
        None,
        &mut || false,
    )
    .unwrap()
    .manifest;
    let preserved = [
        "manual.npak".into(),
        format!("{}.npak", "A".repeat(64)),
        format!("{}A.npak", "a".repeat(63)),
        format!("{}.NPAK", "b".repeat(64)),
    ];
    for name in &preserved {
        fs::write(path.join(name), "keep").unwrap();
    }
    let obsolete = path.join(format!("{}.npak", "c".repeat(64)));
    fs::write(&obsolete, "obsolete").unwrap();
    let subdirectory = path.join(format!("{}.npak", "d".repeat(64)));
    fs::create_dir(&subdirectory).unwrap();
    prune_packs(&mut source, &active);
    for name in preserved {
        assert_eq!(fs::read(path.join(name)).unwrap(), b"keep");
    }
    for pack in std::iter::once(active.boot()).chain(active.segments()) {
        assert!(
            path.join(format!("{}.npak", pack.digest.to_hex()))
                .is_file()
        );
    }
    assert!(subdirectory.is_dir());
    assert!(!obsolete.exists());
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
    let fingerprint = nara_reflect::ComponentSchemaCatalog::default().fingerprint();
    let receipt = CookReceipt::new(
        "assets",
        None,
        &crate::delivery::ExportPlan::resolve(&Default::default(), None, None).unwrap(),
        fingerprint,
        Default::default(),
        Default::default(),
    )?;
    super::cook(
        pack,
        scenes,
        declared,
        root,
        #[cfg(feature = "web-export")]
        None,
        receipt,
        stop,
    )
    .map(|(packs, bytes, _)| (packs, bytes))
}

#[test]
fn untrusted_cook_rejects_links_at_packs_before_writing_any_pack() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("project");
    let layout = ProjectWorkspaceLayout::new(&project);
    let outside = root.path().join("outside");
    fs::create_dir_all(layout.cook_dir()).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("sentinel"), b"untouched").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, layout.cook_packs_dir()).unwrap();
    #[cfg(windows)]
    assert!(
        std::process::Command::new("cmd")
            .args([
                "/D",
                "/C",
                "mklink",
                "/J",
                r"project\.nara\derived\cook\packs",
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
    assert!(!layout.cook_archive().exists());
    assert!(!layout.cook_asset_manifest().exists());
    assert!(!layout.cook_pso_manifest_json().exists());
    assert!(!layout.cook_pso_manifest_cooked().exists());
}

#[test]
fn cook_serializes_concurrent_publications() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let workspace = ProjectWorkspaceLayout::new(root).cook_dir();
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
fn invalid_manifest_target_fails_before_staging() {
    let project = tempfile::tempdir().unwrap();
    let state = ProjectWorkspaceLayout::new(project.path()).cook_dir();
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
    // Rollback size inspection now detects the invalid target before staging.
    assert!(!state.join("packs").exists());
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
    let state_path = ProjectWorkspaceLayout::new(root).cook_dir();
    let state = SourceDirectory::open_root(&state_path).unwrap();
    let lock = state.lock_file(COOK_LOCK).unwrap();
    lock.lock().unwrap();
    let original = read_generation(&state_path);
    publish_replacement(&state, true);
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
    let mut restored = state.open_publish_file(backup).unwrap();
    restored.publish(name, true).unwrap();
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

fn publish_replacement(state: &SourceDirectory, publish_receipt: bool) {
    let replacement = two_scene_pack(b"new build");
    let directory = state.open_dir("packs").unwrap();
    let mut unpublished = PendingPacks {
        state,
        directory: &directory,
        created: Vec::new(),
    };
    let packs = publish_packs_with_budget(
        Grouping::boot(&replacement, &scene_ids(), &[]).complete(&scene_ids()),
        &directory,
        false,
        #[cfg(feature = "web-export")]
        None,
        Some(&mut unpublished),
        &mut || false,
    )
    .unwrap();
    let manifest = packs.stage_manifest(state, false).unwrap();
    let mut archive = state.stage_file(false).unwrap();
    let archive_len = write_archive(
        &replacement,
        None,
        &[],
        archive.file(),
        ArchiveKind::Project,
    )
    .unwrap();
    archive.file().rewind().unwrap();
    let archive_hash = hash(archive.file()).unwrap();
    let fingerprint = nara_reflect::ComponentSchemaCatalog::default().fingerprint();
    let receipt = CookReceipt::new(
        "assets",
        None,
        &crate::delivery::ExportPlan::resolve(&Default::default(), None, None).unwrap(),
        fingerprint,
        Default::default(),
        Default::default(),
    )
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
        file.as_mut().map(|file| {
            file.file().rewind().unwrap();
            hash(file.file()).unwrap()
        })
    });
    let mut pending = JournaledDirCommit::new(state, COOK_JOURNAL)
        .begin(Some(&next))
        .unwrap();
    // The pending journal protects packs even before the new manifest is visible.
    drop(unpublished);
    directory
        .open_file(&format!("{}.npak", packs.manifest.boot().digest.to_hex()))
        .unwrap();
    if !publish_receipt {
        staged[4] = Some(stage_bytes(state, b"partial receipt", false).unwrap());
    }
    for (i, file) in staged.into_iter().enumerate() {
        match file {
            Some(mut file) => pending.publish(i, &mut file, true).unwrap(),
            None => pending.remove(i).unwrap(),
        }
    }
}

#[test]
fn pending_cook_keeps_the_fully_published_generation() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let state = SourceDirectory::open_root(path).unwrap();
    let next = ROLLBACK_FILES.map(|(name, _)| {
        fs::write(path.join(name), b"previous generation").unwrap();
        Some(blake3::hash(name.as_bytes()))
    });
    let mut pending = JournaledDirCommit::new(&state, COOK_JOURNAL)
        .begin(Some(&next))
        .unwrap();
    for (i, (name, _)) in ROLLBACK_FILES.iter().enumerate() {
        pending
            .publish(
                i,
                &mut stage_bytes(&state, name.as_bytes(), false).unwrap(),
                true,
            )
            .unwrap();
    }
    drop(pending);
    let record = fs::read(path.join(PENDING_COOK)).unwrap();
    assert_eq!(&record[..4], b"NCP1");
    assert_eq!(&record[4..8], &3u32.to_le_bytes());
    assert_eq!(record.len(), 64 + (122 + 97) * ROLLBACK_FILES.len());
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
    fs::write(&receipt, b"previous receipt").unwrap();
    let mut pending = JournaledDirCommit::new(&state, COOK_JOURNAL)
        .begin(Some(&[Some(blake3::hash(b"new generation")); 5]))
        .unwrap();
    pending
        .publish(
            4,
            &mut stage_bytes(&state, b"unexpected receipt", false).unwrap(),
            true,
        )
        .unwrap();
    drop(pending);
    fs::remove_file(path.join(ROLLBACK_FILES[4].1)).unwrap();
    let error = recover(&state).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        error.to_string(),
        format!(
            "missing rollback file for {ARCHIVE_RECEIPT}. Restore its original bytes in place at {} before retrying",
            ROLLBACK_FILES[4].1
        )
    );
    assert_eq!(fs::read(receipt).unwrap(), b"unexpected receipt");
    assert!(path.join(PENDING_COOK).exists());
}

#[test]
fn pending_cook_rejects_wrong_magic_and_truncated_journals() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(PENDING_COOK);
    let state = SourceDirectory::open_root(directory.path()).unwrap();
    drop(
        JournaledDirCommit::new(&state, COOK_JOURNAL)
            .begin(Some(&[None; 5]))
            .unwrap(),
    );
    let valid = fs::read(&path).unwrap();
    for offset in [Some(0), Some(4), Some(8), Some(valid.len() - 1), None] {
        let mut corrupted = valid.clone();
        if let Some(i) = offset {
            corrupted[i] ^= 1;
        } else {
            corrupted.pop();
        }
        let record = &corrupted[..];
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
    let state = SourceDirectory::open_root(&ProjectWorkspaceLayout::new(root).cook_dir()).unwrap();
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
#[cfg(feature = "web-export")]
#[test]
fn web_files_follow_static_file_permissions_and_cook_stays_private() {
    use std::os::unix::fs::PermissionsExt;
    let project = tempfile::tempdir().unwrap();
    let output = crate::process::private_tempdir_in(project.path(), ".nara-export-").unwrap();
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
    let state = ProjectWorkspaceLayout::new(project.path()).cook_dir();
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

#[test]
fn rollback_preflight_validates_all_five_entries_before_mutating_targets() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let old = two_scene_pack(b"first scene");
    cook(&old, &scene_ids(), &[], root, &mut || false).unwrap();
    let state_path = ProjectWorkspaceLayout::new(root).cook_dir();
    let state = SourceDirectory::open_root(&state_path).unwrap();
    let lock = state.lock_file(COOK_LOCK).unwrap();
    lock.lock().unwrap();
    let original = read_generation(&state_path);

    // Leave a partial receipt and delete its backup so recovery requires an unavailable file.
    publish_replacement(&state, false);
    assert_eq!(
        fs::read(state_path.join(ARCHIVE_RECEIPT)).unwrap(),
        b"partial receipt"
    );
    let published_before_recovery = read_generation(&state_path);
    fs::remove_file(state_path.join(ROLLBACK_FILES[4].1)).unwrap();

    // Missing last backup must fail preflight with InvalidData naming the file and leave
    // targets 0..4 untouched instead of partially restoring them.
    let error = recover(&state).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(error.to_string().contains(ROLLBACK_FILES[4].0));
    assert_eq!(read_generation(&state_path), published_before_recovery);

    // Repair the reserved backup in place. Simulate an interrupted restore by
    // moving the owned archive backup, then leave a corrupt, foreign backup.
    fs::write(
        state_path.join(ROLLBACK_FILES[4].1),
        original[4].as_deref().unwrap(),
    )
    .unwrap();
    let (name, backup) = ROLLBACK_FILES[0];
    state
        .open_publish_file(backup)
        .unwrap()
        .publish(name, true)
        .unwrap();
    fs::write(state_path.join(backup), b"corrupt backup").unwrap();
    recover(&state).unwrap();
    assert_eq!(
        fs::read(state_path.join(backup)).unwrap(),
        b"corrupt backup"
    );
    fs::remove_file(state_path.join(backup)).unwrap();
    recover(&state).unwrap();
    assert_eq!(read_generation(&state_path), original);
    for (_, backup) in ROLLBACK_FILES {
        assert!(!state_path.join(backup).exists());
    }
}

#[cfg(feature = "web-export")]
#[test]
fn preset_caps_both_web_payload_and_encoded_pack_without_raising_tighter_limits() {
    let delivery: nara_manifest::ProjectDelivery =
        toml::from_str("[presets.site]\ntarget='web'\nmax_segment_mib=1").unwrap();
    let plan = crate::delivery::ExportPlan::resolve(&delivery, Some("site"), None).unwrap();
    let mut pack = two_scene_pack(b"boot");
    pack.limits = plan.limits(pack.limits);
    let cap = 1 << 20;
    assert_eq!(pack.limits.max_pack_bytes, cap);
    let bytes = nara_asset::cooked::encode_npak(&[NpakInput::for_product(
        key(2),
        NpakEntryKind::Raw,
        &vec![0; cap],
        NpakCompression::None,
    )])
    .unwrap();
    let error = validate_web_input(
        Some(&pack),
        SegmentId(1),
        &mut io::Cursor::new(&bytes),
        bytes.len() as u64,
        1,
        SegmentBudgetConfig::default(),
        |_| {},
    )
    .unwrap_err();
    assert_eq!(
        error.web_segment_budget().unwrap().budget,
        WebSegmentLimit::Encoded
    );
    // Both paths accept the exact encoded boundary and reject one extra byte,
    // even though the uncompressed product fits in either case.
    let overhead = bytes.len() - cap;
    for extra in [0, 1] {
        let mut candidate = self::pack([(
            key(2),
            payload(NpakEntryKind::Raw, vec![], &vec![0; cap - overhead + extra]),
        )]);
        candidate.limits = plan.limits(candidate.limits);
        let build = tempfile::tempdir().unwrap();
        let export = tempfile::tempdir().unwrap();
        let receipt = CookReceipt::new(
            "assets",
            Some(&delivery),
            &plan,
            nara_reflect::ComponentSchemaCatalog::default().fingerprint(),
            Default::default(),
            Default::default(),
        )
        .unwrap();
        let local = super::cook(
            &candidate,
            &[],
            &[],
            build.path(),
            Some(SegmentBudgetConfig::wasm_standard()),
            receipt,
            &mut || false,
        )
        .map(|(packs, _, _)| packs);
        let public = export_web(&candidate, &[], &[], export.path(), &mut || false);
        for result in [local, public] {
            if extra == 0 {
                assert_eq!(result.unwrap().manifest.segments()[0].byte_len, cap as u64);
            } else {
                let err = result.err().unwrap();
                let failure = err.web_segment_budget().unwrap();
                assert_eq!(failure.budget, WebSegmentLimit::Encoded);
                assert_eq!(failure.bytes, cap as u64 + 1);
            }
        }
    }
    pack.products.get_mut(&key(2)).unwrap().bytes = vec![0; cap + 1];
    assert!(pack.check_segment([key(2)].iter(), None).is_err());
    pack.limits.max_pack_bytes = 42;
    assert_eq!(plan.limits(pack.limits).max_pack_bytes, 42);
}

#[test]
fn cook_streaming_compression_policy_applies_on_cold_and_warm_nic1_cache() {
    use crate::{delivery::cook_project, process::ProjectTrust};

    const SCENE_ID: &str = "0193f500-1111-7000-8000-000000000001";
    const LARGE_TEX_ID: &str = "0193f500-1111-7000-8000-000000000002";
    const SMALL_TEX_ID: &str = "0193f500-1111-7000-8000-000000000003";
    const OGG_ID: &str = "0193f500-1111-7000-8000-000000000004";
    const WAV_ID: &str = "0193f500-1111-7000-8000-000000000005";

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    fs::write(
        project.join("nara.toml"),
        format!(
            "[project]\nname = \"StreamPolicy\"\nversion = \"0.1.0\"\n[delivery]\nscenes = [\"{SCENE_ID}\"]\nboot_assets = [\"{LARGE_TEX_ID}\", \"{SMALL_TEX_ID}\", \"{OGG_ID}\", \"{WAV_ID}\"]\n"
        ),
    )
    .unwrap();
    let assets = project.join("assets");
    fs::create_dir(&assets).unwrap();

    // Minimal valid empty scene.
    fs::write(
        assets.join("entry.scene.ron"),
        format!(r#"Scene(version: 1, id: "{SCENE_ID}", assets: {{}}, entities: [])"#),
    )
    .unwrap();
    fs::write(
        assets.join("entry.scene.ron.meta"),
        format!(r#"AssetMeta(id: "{SCENE_ID}", importer: "nara.scene", settings: ())"#),
    )
    .unwrap();

    // 256x256 incompressible noise PNG with mipmaps -> multi-mip NIMG > 64 KiB -> outer None!
    let large_rgba: Vec<u8> = (0usize..(256 * 256 * 4))
        .map(|i| ((i.wrapping_mul(251) ^ (i >> 5) ^ (i.wrapping_mul(17))) & 0xFF) as u8)
        .collect();
    let large_png = nara_asset::image::encode_rgba8_png(256, 256, &large_rgba).unwrap();
    fs::write(assets.join("large.png"), large_png).unwrap();
    fs::write(
        assets.join("large.png.meta"),
        format!(
            r#"AssetMeta(id: "{LARGE_TEX_ID}", importer: "nara.image", settings: (mipmaps: true, container_compression: None))"#
        ),
    )
    .unwrap();

    // 32x32 solid single-mip PNG with raw NIMG -> small single-mip -> outer LZ4!
    let small_png = nara_asset::image::encode_rgba8_png(32, 32, &vec![0x5A; 32 * 32 * 4]).unwrap();
    fs::write(assets.join("small.png"), small_png).unwrap();
    fs::write(
        assets.join("small.png.meta"),
        format!(
            r#"AssetMeta(id: "{SMALL_TEX_ID}", importer: "nara.image", settings: (mipmaps: false, container_compression: None))"#
        ),
    )
    .unwrap();

    // Ogg Vorbis audio -> streamable NAUD -> outer None!
    fs::write(
        assets.join("track.ogg"),
        include_bytes!("../../fixtures/long-stream.ogg"),
    )
    .unwrap();
    fs::write(
        assets.join("track.ogg.meta"),
        format!(r#"AssetMeta(id: "{OGG_ID}", importer: "nara.audio", settings: ())"#),
    )
    .unwrap();

    // Compressible PCM WAV audio -> static NAUD -> outer LZ4!
    let pcm_samples = vec![0x12u8; 4096];
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&(36 + pcm_samples.len() as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt \x10\0\0\0");
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&8_000u32.to_le_bytes());
    wav.extend_from_slice(&(8_000u32 * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(pcm_samples.len() as u32).to_le_bytes());
    wav.extend_from_slice(&pcm_samples);
    fs::write(assets.join("cue.wav"), wav).unwrap();
    fs::write(
        assets.join("cue.wav.meta"),
        format!(r#"AssetMeta(id: "{WAV_ID}", importer: "nara.audio", settings: ())"#),
    )
    .unwrap();

    let assert_compressions = |archive_path: &Path| {
        let archive = NpakArchive::open(archive_path).unwrap();
        let large_entry = archive.entry(LARGE_TEX_ID.parse().unwrap()).unwrap();
        assert!(large_entry.uncompressed_len > 64 * 1024);
        assert_eq!(
            large_entry.compression,
            NpakCompression::None,
            "multi-mip NIMG > 64 KiB must stay outer-uncompressed for positional range reads"
        );
        let small_entry = archive.entry(SMALL_TEX_ID.parse().unwrap()).unwrap();
        assert_eq!(
            small_entry.compression,
            NpakCompression::Lz4,
            "single-mip small raw NIMG should still compress normally"
        );
        let ogg_entry = archive.entry(OGG_ID.parse().unwrap()).unwrap();
        assert_eq!(
            ogg_entry.compression,
            NpakCompression::None,
            "Ogg Vorbis NAUD must stay outer-uncompressed for reopenable slice streaming"
        );
        let wav_entry = archive.entry(WAV_ID.parse().unwrap()).unwrap();
        assert_eq!(
            wav_entry.compression,
            NpakCompression::Lz4,
            "PCM WAV NAUD should still compress normally"
        );
    };

    // Cold cook (NIC1 cache miss).
    let cold = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    assert!(cold.cache_misses > 0);
    assert_compressions(&cold.archive);

    // Warm cook (NIC1 cache hit): remove cooked archive so Cook re-packs from NIC1 cache!
    fs::remove_dir_all(ProjectWorkspaceLayout::new(project).cook_dir()).unwrap();
    let warm = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    assert!(
        warm.cache_hits > 0,
        "expected NIC1 cache hits on second cook"
    );
    assert_compressions(&warm.archive);
}

#[test]
fn shared_directory_bypass_keeps_foreign_file_marker_and_backup() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = SourceDirectory::open_root(tmp.path()).unwrap();
    let (name, backup) = ROLLBACK_FILES[0];
    dir.write_atomic(name, b"old", false).unwrap();
    let journal = JournaledDirCommit::new(&dir, COOK_JOURNAL);
    let pending = journal.begin(Some(&[None; 5])).unwrap();
    dir.write_atomic(name, b"foreign", false).unwrap();
    drop(pending);
    let marker = fs::read(tmp.path().join(PENDING_COOK)).unwrap();
    for _ in 0..2 {
        let error = recover(&dir).unwrap_err();
        assert!(
            error
                .get_ref()
                .unwrap()
                .is::<nara_core::fs::journal::RecoveryConflict>()
        );
        for (entry, bytes) in [
            (name, &b"foreign"[..]),
            (backup, b"old"),
            (PENDING_COOK, &marker),
        ] {
            assert_eq!(fs::read(tmp.path().join(entry)).unwrap(), bytes);
        }
    }
}

#[test]
fn capacity_rejection_precedes_staging_but_follows_journal_recovery() {
    use crate::delivery::archive_io::SPACE_LIMIT;
    let root = tempfile::tempdir().unwrap();
    let layout = ProjectWorkspaceLayout::new(root.path());
    let old = two_scene_pack(&[42; 4096]);
    let attempt = || cook(&old, &scene_ids(), &[], root.path(), &mut || false);
    SPACE_LIMIT.set(Some(0));
    let Err(DeliveryError::InsufficientSpace { required_bytes, .. }) = attempt() else {
        panic!("missing estimate")
    };
    assert!(!layout.cook_packs_dir().exists());
    assert!(!layout.cook_archive().exists());
    SPACE_LIMIT.set(None);
    attempt().unwrap();
    let state = SourceDirectory::open_root(&layout.cook_dir()).unwrap();
    let original = read_generation(&layout.cook_dir());
    let dir = state.open_dir("packs").unwrap();
    let scenes = scene_ids();
    let groups = Grouping::boot(&old, &scenes, &[]).complete(&scenes);
    let duplicate = groups.peak_bytes(Some(&dir), true, &mut || false).unwrap();
    assert!(
        duplicate.segments
            < groups
                .peak_bytes(None, true, &mut || false)
                .unwrap()
                .segments
    );
    assert!(duplicate.segments > 4096 * groups.groups.len() as u64);
    SPACE_LIMIT.set(Some(required_bytes));
    assert!(matches!(
        attempt(),
        Err(DeliveryError::InsufficientSpace { .. })
    ));
    assert_eq!(read_generation(&layout.cook_dir()), original);
    publish_replacement(&state, false);
    assert!(layout.cook_pending().exists());
    SPACE_LIMIT.set(Some(0));
    assert!(matches!(
        attempt(),
        Err(DeliveryError::InsufficientSpace { .. })
    ));
    assert!(!layout.cook_pending().exists());
    assert_eq!(read_generation(&layout.cook_dir()), original);
    SPACE_LIMIT.set(None);
}

#[test]
fn partial_segment_storage_full_prunes_only_new_packs() {
    let root = tempfile::tempdir().unwrap();
    let layout = ProjectWorkspaceLayout::new(root.path());
    cook(
        &two_scene_pack(b"old"),
        &scene_ids(),
        &[],
        root.path(),
        &mut || false,
    )
    .unwrap();
    let original = read_generation(&layout.cook_dir());
    let names = || {
        fs::read_dir(layout.cook_packs_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect::<BTreeSet<_>>()
    };
    let before = names();
    FULL_SEGMENT.set(Some(1));
    let result = cook(
        &two_scene_pack(b"changed"),
        &scene_ids(),
        &[],
        root.path(),
        &mut || false,
    );
    FULL_SEGMENT.set(None);
    assert!(matches!(result,Err(DeliveryError::Io(e)) if e.kind()==io::ErrorKind::StorageFull));
    assert_eq!(read_generation(&layout.cook_dir()), original);
    assert_eq!(names(), before);
}

#[cfg(feature = "web-export")]
#[test]
fn web_space_check_precedes_pack_creation() {
    use crate::delivery::archive_io::SPACE_LIMIT;
    let root = tempfile::tempdir().unwrap();
    SPACE_LIMIT.set(Some(0));
    assert!(matches!(
        export_web(
            &two_scene_pack(b"scene"),
            &scene_ids(),
            &[],
            root.path(),
            &mut || false
        ),
        Err(DeliveryError::InsufficientSpace { .. })
    ));
    SPACE_LIMIT.set(None);
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
}

#[test]
fn failed_rollback_copy_does_not_publish_any_target() {
    let root = tempfile::tempdir().unwrap();
    let layout = ProjectWorkspaceLayout::new(root.path());
    cook(
        &two_scene_pack(b"stable"),
        &scene_ids(),
        &[],
        root.path(),
        &mut || false,
    )
    .unwrap();
    let original = read_generation(&layout.cook_dir());
    let state = SourceDirectory::open_root(&layout.cook_dir()).unwrap();
    let journal = JournaledDirCommit::new(&state, COOK_JOURNAL);
    // Fail before the second existing target's copy, after creating a real archive backup.
    let result = journal.begin_with(
        Some(&[None; 5]),
        |index, exists| {
            if index > 0 && exists {
                Err(io::Error::from(io::ErrorKind::StorageFull))
            } else {
                Ok(())
            }
        },
        |_, _, error| error,
    );
    assert!(matches!(result,Err(error) if error.kind()==io::ErrorKind::StorageFull));
    assert_eq!(original, read_generation(&layout.cook_dir()));
    recover(&state).unwrap();
    assert_eq!(original, read_generation(&layout.cook_dir()));
    assert!(!journal.has_pending().unwrap());
}

#[test]
fn archive_bound_covers_both_compression_outcomes_and_generated_index() {
    let mut random = 42u32;
    let noise: Vec<_> = (0..4096)
        .map(|_| {
            random = random.wrapping_mul(1664525).wrapping_add(1013904223);
            (random >> 24) as u8
        })
        .collect();
    let mut estimates = Vec::new();
    for bytes in [vec![42; 4096], noise] {
        let mut input = two_scene_pack(&bytes);
        input.products.get_mut(&key(1)).unwrap().compression = NpakCompression::Lz4;
        let scene = Some(key(1));
        let boot = [key(1)];
        let estimate = input.standalone_bytes(scene, &boot).unwrap();
        let mut archive = io::Cursor::new(Vec::new());
        input
            .write(&mut archive, scene, &boot, ArchiveKind::Standalone)
            .unwrap();
        assert!(estimate >= archive.into_inner().len() as u64 + input.pso_bytes());
        estimates.push(estimate);
    }
    assert_eq!(estimates[0], estimates[1]);
}

#[test]
fn pack_peak_groups_by_volume_and_saturates_instead_of_wrapping() {
    use crate::delivery::archive_io::SPACE_LIMIT;
    let root = Path::new("cook");
    let peak = PackPeak {
        metadata: 10,
        segments: 50,
    };
    SPACE_LIMIT.set(Some(50));
    peak.check(root, 40, true).unwrap();
    assert!(
        matches!(peak.check(root, 40, false), Err(DeliveryError::InsufficientSpace {
        path, required_bytes: 100, ..
    }) if path == root)
    );
    SPACE_LIMIT.set(Some(49));
    assert!(
        matches!(peak.check(root, 39, true), Err(DeliveryError::InsufficientSpace {
        path, required_bytes: 50, ..
    }) if path == root.join(ProjectWorkspaceLayout::PACKS_DIR))
    );
    assert!(matches!(
        peak.check(root, u64::MAX, false),
        Err(DeliveryError::InsufficientSpace {
            required_bytes: u64::MAX,
            ..
        })
    ));
    SPACE_LIMIT.set(None);
}

#[cfg(windows)]
#[test]
fn denied_manifest_replacement_rolls_back_published_files_and_new_segments() {
    use std::os::windows::fs::OpenOptionsExt;
    let root = tempfile::tempdir().unwrap();
    let layout = ProjectWorkspaceLayout::new(root.path());
    cook(
        &two_scene_pack(b"old"),
        &scene_ids(),
        &[],
        root.path(),
        &mut || false,
    )
    .unwrap();
    let generation = read_generation(&layout.cook_dir());
    let files = || {
        fs::read_dir(layout.cook_packs_dir())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<BTreeSet<_>>()
    };
    let before = files();
    // Permit preflight and backup reads but deny replacement of the manifest.
    let guard = fs::OpenOptions::new()
        .read(true)
        .share_mode(1 | 2)
        .open(layout.cook_asset_manifest())
        .unwrap();
    let mut saw_new_pack = false;
    let result = cook(
        &two_scene_pack(b"new"),
        &scene_ids(),
        &[],
        root.path(),
        &mut || {
            saw_new_pack |= files()
                .difference(&before)
                .any(|name| Path::new(name).extension().is_some_and(|ext| ext == "npak"));
            false
        },
    );
    drop(guard);
    assert!(matches!(result, Err(DeliveryError::Io(_))));
    assert!(saw_new_pack);
    assert_eq!(read_generation(&layout.cook_dir()), generation);
    assert!(!layout.cook_pending().exists());
    assert_eq!(files(), before);
}

#[test]
fn capture_reservation_excludes_both_pso_companions() {
    let mut pack = two_scene_pack(b"scene");
    let capture = pack.archive_bytes(Some(key(1)), &[]).unwrap();
    pack.pso_manifest = Some(vec![1; 128 << 10]);
    pack.pso_manifest_cooked = Some(vec![2; 1]);
    assert_eq!(pack.archive_bytes(Some(key(1)), &[]).unwrap(), capture);
    assert_eq!(
        pack.standalone_bytes(Some(key(1)), &[]).unwrap(),
        capture + (192 << 10)
    );
}

#[cfg(feature = "web-export")]
#[test]
fn host_and_web_preflight_count_static_files_alongside_packs_before_staging() {
    use crate::delivery::{
        archive_io::{SPACE_LIMIT, preflight_export},
        static_files, web,
    };
    let root = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir_in(root.path()).unwrap();
    let assets = root.path().join("static");
    fs::create_dir(&assets).unwrap();
    for name in ["one.txt", "two.txt", "three.txt"] {
        fs::write(assets.join(name), b"x").unwrap();
    }
    let profile = nara_manifest::ProjectDelivery {
        web_static_dir: Some("static".into()),
        extra_files: vec!["static".into()],
        ..Default::default()
    };
    let input = two_scene_pack(b"scene");
    let page = web::page_bytes(root.path(), staging.path(), &profile, "Title", &mut || {
        false
    })
    .unwrap();
    let extras = static_files::extra_bytes(
        root.path(),
        staging.path(),
        &profile.extra_files,
        "game".as_ref(),
        &mut || false,
    )
    .unwrap();
    assert_eq!((page, extras), (6 * 65536, 4 * 65536));
    let web = web_bytes(&input, &scene_ids(), &[], &mut || false).unwrap();
    let host = input.standalone_bytes(Some(key(1)), &[]).unwrap();
    for (packs, files) in [(host, extras), (web, page)] {
        SPACE_LIMIT.set(Some(packs.max(files)));
        let result = preflight_export(staging.path(), packs, files, None);
        SPACE_LIMIT.set(None);
        assert!(
            matches!(result,Err(DeliveryError::InsufficientSpace{path,required_bytes,..}) if path==staging.path() && required_bytes==packs+files)
        );
    }
    SPACE_LIMIT.set(Some(host + extras));
    let result = preflight_export(staging.path(), host, extras, Some(32));
    SPACE_LIMIT.set(None);
    assert!(
        matches!(result,Err(DeliveryError::InsufficientSpace{required_bytes,..}) if required_bytes==host+extras+65536)
    );
    assert_eq!(fs::read_dir(staging.path()).unwrap().count(), 0);
}

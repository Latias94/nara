use nara_asset::{
    cooked::{NpakArchive, NpakCompression},
    model::MeshTopology,
};
use nara_render_core::material::{
    MaterialLayoutTier, PsoAlphaMode, PsoManifest, PsoManifestEntry, PsoPassMask,
};

use super::*;
use crate::workflow::delivery::assets::Payload;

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
        pso_manifest: super::super::assets::pso::encode_pso_manifest_json(&PsoManifest::default())
            .unwrap(),
        pso_manifest_cooked: PsoManifest::default().encode_cooked(),
    }
}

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
    let sibling = AssetProductRef::from_asset_id(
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
    let first_publish =
        publish_packs(&pack, &scenes, &declared, &packs, false, &mut || false).unwrap();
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

    let again = publish_packs(&pack, &scenes, &declared, &packs, false, &mut || false).unwrap();
    assert_eq!(again.manifest.encode(), published);

    let mut changed = pack;
    changed.products.get_mut(&third).unwrap().bytes = b"third changed".to_vec();
    let mut writes = 0;
    let error = publish_packs(&changed, &scenes, &declared, &packs, false, &mut || {
        writes += 1;
        writes == 3
    });
    assert!(matches!(error, Err(DeliveryError::Interrupted)));
    assert_eq!(fs::read(&manifest_file).unwrap(), published);
    let changed =
        publish_packs(&changed, &scenes, &declared, &packs, false, &mut || false).unwrap();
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
    pack.pso_manifest = super::super::assets::pso::encode_pso_manifest_json(&pso).unwrap();
    pack.pso_manifest_cooked = pso.encode_cooked();
    pack
}

fn scene_ids() -> [AssetId; 2] {
    [key(1).source_id(), key(2).source_id()]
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
fn cook_rolls_back_archive_and_pso_on_manifest_failure_and_serializes_publications() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let workspace = root.join(".nara");
    let scenes = scene_ids();
    let old = two_scene_pack(b"first scene");
    cook(&old, &scenes, &[], root, &mut || false).unwrap();
    let old_archive = fs::read(workspace.join(GAME_ARCHIVE)).unwrap();
    let old_manifest = fs::read(workspace.join(ASSET_BUILD_MANIFEST)).unwrap();
    assert_pso_files(&workspace, &old);
    let state = SourceDirectory::open_root(&workspace).unwrap();
    let lock = state.lock_file("cook.lock").unwrap();
    lock.lock().unwrap();
    let failed = two_scene_pack(b"failed publish");
    let mut archive = state.stage_file(false).unwrap();
    write_archive(&failed, archive.file()).unwrap();
    let [pso_json, pso_cooked] = stage_pso(&state, &failed, false).unwrap();
    let error = commit(
        &state,
        [archive, pso_json, pso_cooked],
        blake3::hash(b"new manifest"),
        failed.pso_files().map(|(_, bytes)| blake3::hash(bytes)),
        || {
            assert_ne!(fs::read(workspace.join(GAME_ARCHIVE)).unwrap(), old_archive);
            assert_pso_files(&workspace, &failed);
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected manifest replacement failure",
            ))
        },
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(fs::read(workspace.join(GAME_ARCHIVE)).unwrap(), old_archive);
    assert_pso_files(&workspace, &old);
    assert_eq!(
        fs::read(workspace.join(ASSET_BUILD_MANIFEST)).unwrap(),
        old_manifest
    );
    assert!(!workspace.join(PENDING_COOK).exists());
    drop(lock);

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
fn pending_cook_recovers_after_interruption_during_rollback() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let old = two_scene_pack(b"first scene");
    cook(&old, &scene_ids(), &[], root, &mut || false).unwrap();
    let state_path = root.join(".nara");
    let archive = fs::read(state_path.join(GAME_ARCHIVE)).unwrap();
    let manifest = fs::read(state_path.join(ASSET_BUILD_MANIFEST)).unwrap();
    let state = SourceDirectory::open_root(&state_path).unwrap();
    let replacement = two_scene_pack(b"new build");
    let mut previous = [Some(blake3::hash(&archive)), None, None];
    for ((name, backup), old) in ROLLBACK_FILES[1..].iter().zip(&mut previous[1..]) {
        *old = backup_file(&state, name, backup).unwrap();
    }
    {
        let mut journal = state.stage_file(false).unwrap();
        write_journal(
            journal.file(),
            blake3::hash(b"new build"),
            replacement
                .pso_files()
                .map(|(_, bytes)| blake3::hash(bytes)),
            previous,
        )
        .unwrap();
        journal.publish(PENDING_COOK, false).unwrap();
    }
    for (name, bytes) in replacement.pso_files() {
        stage_bytes(&state, bytes, false)
            .unwrap()
            .publish(name, true)
            .unwrap();
    }
    // Recovery already moved the archive back into place and must still restore the PSO files.
    recover(&state).unwrap();
    assert_eq!(fs::read(state_path.join(GAME_ARCHIVE)).unwrap(), archive);
    assert_pso_files(&state_path, &old);
    assert_eq!(
        fs::read(state_path.join(ASSET_BUILD_MANIFEST)).unwrap(),
        manifest
    );
    assert!(!state_path.join(PENDING_COOK).exists());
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
    for (name, _) in pack.pso_files() {
        assert_eq!(mode(&state.join(name)) & 0o077, 0);
    }
    assert_eq!(
        mode(&state.join(cooked.manifest.boot().relative_url())) & 0o077,
        0
    );
}

#[test]
fn web_boot_fixture_matches_cook_and_second_scene_is_only_fetched_on_request() {
    use nara_asset::{
        AssetLoadError, RuntimeAssetBackend, SegmentBudgetConfig, SegmentCancellation,
        SegmentError, SegmentGet, SegmentHttpResponse, SegmentSink, SegmentTransport,
        SegmentedAssetBackend,
    };
    use std::sync::{Arc, Mutex};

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

    let output = tempfile::tempdir().unwrap();
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../web/two-scenes.json")).unwrap();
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
fn deferred_stream_audio_stays_out_of_boot_segment_and_prefetch_edges() {
    use crate::play::ProjectTrust;
    use crate::workflow::delivery::cook_project;
    use nara_audio::AudioStreamPlayer;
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
    let schemas =
        crate::workflow::schema::scene_schemas(&ComponentSchemaCatalog::default()).unwrap();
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
        assets.join("music.ogg"),
        include_bytes!("../../../../../../reference-game-3d/assets/music-idle.ogg"),
    )
    .unwrap();
    fs::write(
        assets.join("music.ogg.meta"),
        format!(r#"AssetMeta(id: "{MUSIC}", importer: "nara.audio", settings: ())"#),
    )
    .unwrap();

    let report = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let segmented = report.segmented.expect("segmented delivery report");
    let manifest = AssetBuildManifest::decode(&fs::read(&segmented.manifest).unwrap()).unwrap();
    assert_eq!(manifest.boot().product_count, 1);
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
}

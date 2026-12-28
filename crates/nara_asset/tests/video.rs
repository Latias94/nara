#![cfg(feature = "runtime")]
use nara_asset::{video::*, *};
use std::{
    io::Read,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
fn layout() -> CookedVideoLayout {
    CookedVideoLayout {
        duration_us: 80000,
        logical_webm_len: 6,
        tracks: vec![VideoTrack {
            number: 1,
            codec: 1,
            depth: 8,
            coded: [641, 359],
            display: [640, 358],
            rect: [1, 1, 640, 358],
            private: vec![1, 2, 3],
            language: "en".into(),
            ..Default::default()
        }],
        cues: vec![
            VideoCue {
                pts_us: 0,
                cluster_offset: 0,
                relative_offset: 0,
                track_number: 1,
            },
            VideoCue {
                pts_us: 40000,
                cluster_offset: 4,
                relative_offset: 0,
                track_number: 1,
            },
        ],
        ..Default::default()
    }
}
struct Backend {
    primary: Option<ProductSnapshot>,
    resident: Arc<AtomicBool>,
}
impl RuntimeAssetBackend for Backend {
    fn mode(&self) -> RuntimeAssetMode {
        RuntimeAssetMode::Cooked
    }
    fn read_asset(&self, _: AssetId, _: Option<NpakEntryKind>) -> Result<Vec<u8>, AssetLoadError> {
        panic!("whole read")
    }
    fn resolve_product_snapshot(
        &self,
        r: AssetProductRef,
        k: Option<NpakEntryKind>,
    ) -> Result<ProductSnapshotResolution, AssetLoadError> {
        if r.is_primary() {
            return Ok(self.primary.clone().map_or(
                ProductSnapshotResolution::WholeReadRequired,
                ProductSnapshotResolution::Resolved,
            ));
        }
        if !self.resident.load(Ordering::Acquire) {
            return Err(AssetLoadError::NotResident { reference: r });
        }
        Ok(ProductSnapshotResolution::Resolved(
            ProductSnapshot::from_shared_bytes(r, self.mode(), k, 7, Arc::from(*b"abcdef")),
        ))
    }
}
#[test]
fn no_whole_fallback_and_resume() {
    let id = "0193a100-1111-7000-8000-000000000701".parse().unwrap();
    let r = AssetProductRef::primary(id);
    let resident = Arc::new(AtomicBool::new(false));
    let source = |primary| {
        RuntimeAssetSource::new(Backend {
            primary,
            resident: resident.clone(),
        })
    };
    assert!(matches!(
        prepare_asset_product(&source(None), r, &VideoAssetLoader),
        Err(AssetLoadError::StreamingRequired { .. })
    ));
    let mut l = layout();
    let chunk = AssetProductRef::named(id, "video/chunk/0000").unwrap();
    l.segments.push(VideoSegment {
        logical_offset: 0,
        length: 6,
        reference: chunk,
    });
    let p = ProductSnapshot::from_shared_bytes(
        r,
        RuntimeAssetMode::Cooked,
        Some(NpakEntryKind::Video),
        7,
        l.encode(&[]).unwrap().into(),
    );
    let observed = AssetProductRef::named(id, "import/observed").unwrap();
    let p = p.with_import_edges(vec![AssetDependencyEdge::new(
        observed,
        None,
        AssetDependencyKind::Weak,
    )]);
    let prepared = prepare_asset_product(&source(Some(p)), r, &VideoAssetLoader).unwrap();
    assert_eq!(prepared.value().source_revision(), 7);
    assert_eq!(prepared.dependencies().len(), 2);
    assert!(prepared.dependencies().contains(&chunk));
    assert!(prepared.dependencies().contains(&observed));
    let mut reader = prepared.value().reader();
    let mut out = [0; 6];
    assert_eq!(
        reader.read_exact(&mut out).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(reader.need_segment(), Some(chunk));
    resident.store(true, Ordering::Release);
    reader.read_exact(&mut out).unwrap();
    assert_eq!(&out, b"abcdef")
}

#[cfg(all(feature = "authoring", any(unix, windows)))]
#[test]
fn server_rejects_project_video_before_whole_read() {
    use std::{fs, sync::atomic::AtomicUsize};
    let dir = tempfile::tempdir().unwrap();
    let assets = dir.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let id: AssetId = "0193a100-1111-7000-8000-000000000701".parse().unwrap();
    fs::write(assets.join("clip.webm"), b"video").unwrap();
    fs::write(
        assets.join("clip.webm.meta"),
        format!(r#"(id: "{id}", importer: "nara.video", settings: ())"#),
    )
    .unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    struct ReadProbe(Arc<AtomicUsize>);
    impl AssetImporter for ReadProbe {
        fn id(&self) -> &str {
            VIDEO_IMPORTER
        }
        fn version(&self) -> &str {
            "1"
        }
        fn source_limit(&self) -> usize {
            // ProjectMount requests this limit at the read_bounded call site, before import.
            self.0.fetch_add(1, Ordering::Relaxed);
            1024
        }
        fn import(&self, _: &[u8], _: &ImportContext<'_>) -> Result<ImportedBundle, ImportError> {
            panic!("unexpected webm import")
        }
    }
    let mut registry = ImporterRegistry::new();
    registry.register(ReadProbe(reads.clone())).unwrap();
    let source =
        RuntimeAssetSource::from_project_dir_with_importers(dir.path(), "assets", registry, "test")
            .unwrap();
    let mut app = nara_app::App::new();
    app.add_plugin(AssetPlugin).unwrap();
    assert_eq!(
        source
            .backend()
            .product_kind(AssetProductRef::primary(id))
            .unwrap(),
        Some(NpakEntryKind::Video)
    );
    app.set_asset_source(source).unwrap();
    app.register_asset_loader(VideoAssetLoader).unwrap();
    let mut server = app.world_mut().unwrap().resource_mut::<AssetServer>();
    let reference = AssetProductRef::primary(id);
    for result in [
        server.load_id::<VideoAsset>(id),
        server.load_product::<VideoAsset>(reference),
    ] {
        assert!(
            matches!(result,Err(AssetError::RuntimeProductLookup{message,..}) if message==AssetLoadError::StreamingRequired{reference}.to_string())
        );
    }
    assert_eq!(reads.load(Ordering::Relaxed), 0);
    // Even a missing file must produce the same rejection, before open/read.
    fs::remove_file(assets.join("clip.webm")).unwrap();
    assert!(
        matches!(server.load_id::<VideoAsset>(id),Err(AssetError::RuntimeProductLookup{message,..}) if message.contains("positional streaming"))
    );
}

use crate::AssetProductRef;

use super::*;

#[test]
fn nested_dependency_reads_get_backoff_but_decode_errors_do_not() {
    #[derive(Debug, thiserror::Error)]
    #[error("{0}")]
    struct LoaderError(#[source] AssetLoadError);

    let id = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let reference = AssetProductRef::primary(id);
    let wrap = |source: AssetLoadError| AssetLoadError::Decode {
        reference,
        source: Box::new(AssetLoadError::Decode {
            reference,
            source: Box::new(source),
        }),
    };
    assert!(retryable(&wrap(AssetLoadError::Read {
        id,
        source: io::ErrorKind::NotFound.into()
    })));
    assert!(retryable(&wrap(AssetLoadError::ReadProduct {
        reference,
        source: io::ErrorKind::UnexpectedEof.into()
    })));
    assert!(retryable(&AssetLoadError::Decode {
        reference,
        source: Box::new(io::Error::from(io::ErrorKind::NotFound)),
    }));
    assert!(retryable(&AssetLoadError::Decode {
        reference,
        source: Box::new(LoaderError(AssetLoadError::Read {
            id,
            source: io::ErrorKind::WouldBlock.into()
        })),
    }));
    assert!(!retryable(&wrap(AssetLoadError::DependencyDecodeCycle {
        reference
    })));
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
#[test]
fn catalogue_scans_and_watch_remount_errors_allow_runtime_loads_to_progress() {
    use std::{
        fs,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use crate::{
        AssetAppExt, AssetLoadContext, AssetLoader, AssetPlugin, Assets, ImporterRegistry,
        NpakEntryKind,
    };

    struct Bytes {
        reads: Arc<AtomicUsize>,
        test_thread: std::thread::Thread,
    }

    impl AssetLoader for Bytes {
        type Asset = Vec<u8>;
        type Error = std::convert::Infallible;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            None
        }

        fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Vec<u8>, Self::Error> {
            if bytes == b"in flight" {
                self.reads.fetch_add(1, Ordering::Relaxed);
            }
            let decoded = bytes.to_vec();
            self.test_thread.unpark();
            Ok(decoded)
        }
    }

    let [project, in_flight, queued] = [
        "0193a100-1111-7000-8000-000000000001",
        "0193a100-1111-7000-8000-000000000002",
        "0193a100-1111-7000-8000-000000000003",
    ]
    .map(|id| id.parse::<AssetId>().unwrap());
    let directory = tempfile::tempdir().unwrap();
    let assets = directory.path().join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(assets.join("raw.bin"), b"project").unwrap();
    fs::write(
        assets.join("raw.bin.meta"),
        format!(r#"(id: "{project}", importer: "nara.raw", settings: ())"#),
    )
    .unwrap();
    let source = RuntimeAssetSource::from_project_dir_with_importers(
        directory.path(),
        "assets",
        ImporterRegistry::new(),
        "test",
    )
    .unwrap()
    .with_product_overrides(
        [
            (in_flight, b"in flight".to_vec()),
            (queued, b"queued".to_vec()),
        ]
        .map(|(id, bytes)| (AssetProductRef::primary(id), NpakEntryKind::Raw, bytes)),
        None,
    );
    let reads = Arc::new(AtomicUsize::new(0));
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.set_asset_source(source.clone()).unwrap();
    app.register_asset_loader(Bytes {
        reads: Arc::clone(&reads),
        test_thread: std::thread::current(),
    })
    .unwrap();
    app.add_plugin(ProjectImportWatchPlugin).unwrap();
    let request = |app: &mut App, id| {
        app.world_mut()
            .unwrap()
            .resource_mut::<AssetServer>()
            .load_id::<Vec<u8>>(id)
            .unwrap()
    };
    let in_flight = request(&mut app, in_flight);
    app.update_with_delta(Duration::ZERO).unwrap();
    app.world_mut()
        .unwrap()
        .resource_scope(|_, mut watcher: nara_ecs::Mut<ProjectImportWatch>| {
            source.advance_project_inputs(None);
            watcher.catalogue = Some(CatalogueRefresh {
                generation: 0,
                paths: None,
                retry: Retry {
                    due: Instant::now() + Duration::from_secs(30),
                    attempt: 0,
                },
                task: None,
            });
        });
    assert!(!crate::sync::is_sync_idle(app.world()));
    let queued = request(&mut app, queued);
    let project = request(&mut app, project);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        let assets = app.world().resource::<Assets<Vec<u8>>>();
        assert!(assets.get(project).is_none());
        if let (Some(old), Some(new)) = (assets.get(in_flight), assets.get(queued)) {
            assert_eq!(old, b"in flight");
            assert_eq!(new, b"queued");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "override loads waited on the catalogue scan"
        );
        // The loader wakes this thread. Publication still needs an app update after it returns.
        std::thread::park_timeout(Duration::from_millis(1));
    }
    assert_eq!(reads.load(Ordering::Relaxed), 1);

    app.world_mut()
        .unwrap()
        .resource_scope(|_, mut watcher: nara_ecs::Mut<ProjectImportWatch>| {
            source.advance_project_inputs(None);
            watcher.catalogue = None;
            watcher.reported_remount_error = true;
        });
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        if let Some(bytes) = app.world().resource::<Assets<Vec<u8>>>().get(project) {
            assert_eq!(bytes, b"project");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the watch remount error blocked an available load"
        );
        std::thread::park_timeout(Duration::from_millis(1));
    }
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
#[test]
fn an_in_flight_reload_publishes_during_continuous_unrelated_notifications() {
    for settings in [false, true] {
        publish_during_noise(settings);
    }
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
fn publish_during_noise(settings: bool) {
    use super::super::AssetChange;
    use crate::{AssetAppExt, AssetPlugin, Assets, load_asset_sync};
    use delayed::Blocking;
    use std::{
        fs,
        sync::{Mutex, mpsc},
        thread,
        time::Duration,
    };

    let directory = tempfile::tempdir().unwrap();
    let assets = directory.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let owner = "0193a100-1111-7000-8000-000000000001"
        .parse::<AssetId>()
        .unwrap();
    let unrelated = "0193a100-1111-7000-8000-000000000002"
        .parse::<AssetId>()
        .unwrap();
    for (name, id) in [("owner.bin", owner), ("noise.bin", unrelated)] {
        fs::write(assets.join(name), b"old").unwrap();
        fs::write(
            assets.join(format!("{name}.meta")),
            format!(r#"(id: "{id}", importer: "nara.raw", settings: ())"#),
        )
        .unwrap();
    }
    let source = if settings {
        struct PureSettings;
        impl crate::AssetImporter for PureSettings {
            fn id(&self) -> &str {
                "test.settings"
            }
            fn version(&self) -> &str {
                "1"
            }
            fn cache_settings_fingerprint(
                &self,
                _: &crate::ImportContext<'_>,
            ) -> Result<Option<u64>, crate::ImportError> {
                Ok(Some(42))
            }
            fn import(
                &self,
                bytes: &[u8],
                ctx: &crate::ImportContext<'_>,
            ) -> Result<crate::ImportedBundle, crate::ImportError> {
                Ok(crate::ImportedBundle::primary_only(
                    ctx.source_id(),
                    crate::NpakEntryKind::Raw,
                    bytes.to_vec(),
                    vec![],
                ))
            }
        }
        fs::write(
            assets.join("owner.bin.meta"),
            format!(r#"(id: "{owner}", importer: "test.settings", settings: ())"#),
        )
        .unwrap();
        let mut registry = crate::ImporterRegistry::new();
        registry.register(PureSettings).unwrap();
        RuntimeAssetSource::from_project_dir_with_importers(
            directory.path(),
            "assets",
            registry,
            "host",
        )
        .unwrap()
    } else {
        RuntimeAssetSource::from_project_dir(directory.path(), "assets").unwrap()
    };
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.set_asset_source(source).unwrap();
    let (started, pending) = mpsc::channel();
    let (resume, release) = mpsc::channel();
    app.register_asset_loader(Blocking {
        started,
        release: Mutex::new(release),
        test_thread: thread::current(),
    })
    .unwrap();
    app.add_plugin(ProjectImportWatchPlugin).unwrap();
    let handle = load_asset_sync::<Vec<u8>>(app.world_mut().unwrap(), owner).unwrap();
    fs::write(assets.join("owner.bin"), b"new").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        match pending.recv_timeout(Duration::from_millis(1)) {
            Ok(()) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                assert!(Instant::now() < deadline, "reload worker did not start");
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => panic!("reload worker disconnected"),
        }
    }

    assert!(app.world().resource::<ReloadSyncCoordinator>().is_idle());
    assert!(!crate::sync::is_sync_idle(app.world()));
    let noise = |app: &App, age: Duration| {
        let watcher = app
            .world()
            .resource::<ProjectImportWatch>()
            .watcher
            .as_ref()
            .unwrap();
        watcher.record_change(
            Instant::now() - age,
            AssetChange {
                kind: ChangeKind::Content,
                paths: BTreeSet::from([watcher.root().join("noise.bin")]),
            },
        );
    };
    // Accept an unrelated batch while the owner worker is blocked.
    noise(&app, Duration::from_millis(120));
    app.update_with_delta(Duration::ZERO).unwrap();
    resume.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // Keep another unrelated batch in its debounce interval during publication.
        noise(&app, Duration::ZERO);
        app.update_with_delta(Duration::ZERO).unwrap();
        if app
            .world()
            .resource::<Assets<Vec<u8>>>()
            .get(handle)
            .unwrap()
            == b"new"
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "unrelated events starved a completed reload"
        );
        assert!(
            pending.try_recv().is_err(),
            "unrelated events restarted the owner worker"
        );
        thread::park_timeout(Duration::from_millis(1));
    }
    assert!(pending.try_recv().is_err());
    noise(&app, Duration::ZERO);
    assert!(!crate::sync::is_sync_idle(app.world()));
}

#[test]
fn outgoing_edits_survive_until_the_last_original_consumer_retires() {
    let queued = QueuedReload {
        generation: 0,
        retry: Retry {
            due: Instant::now(),
            attempt: 0,
        },
        outgoing: Some(1),
        consumers: BTreeSet::from([1, 2]),
    };
    let consumer = |id| ProjectReloadConsumer {
        id,
        sources: BTreeSet::new(),
        defer: false,
    };
    assert!(!consumer_retired(&queued, &[consumer(2), consumer(3)]));
    assert!(consumer_retired(&queued, &[consumer(3)]));
}

#[test]
fn managed_retry_waits_for_the_catalogue_scan_before_reading_the_outcome() {
    use crate::{
        AssetAppExt, AssetLoadContext, AssetLoader, AssetPlugin, AssetRequestStatus, AssetRequests,
        ImporterRegistry, NpakEntryKind, load_asset_sync,
    };
    use std::{fs, time::Duration};

    struct RetryLoader;
    impl AssetLoader for RetryLoader {
        type Asset = Vec<u8>;
        type Error = io::Error;
        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            None
        }
        fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Vec<u8>, Self::Error> {
            if bytes.is_empty() {
                return Err(io::Error::other("empty input"));
            }
            Ok(bytes.to_vec())
        }
    }

    let id = "0193a100-1111-7000-8000-000000000001"
        .parse::<AssetId>()
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let assets = directory.path().join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(assets.join("raw.bin"), b"").unwrap();
    fs::write(
        assets.join("raw.bin.meta"),
        format!(r#"(id: "{id}", importer: "nara.raw", settings: ())"#),
    )
    .unwrap();
    let source = RuntimeAssetSource::from_project_dir_with_importers(
        directory.path(),
        "assets",
        ImporterRegistry::new(),
        "test",
    )
    .unwrap();
    let mut app = App::new();
    app.add_plugin(AssetPlugin)
        .unwrap()
        .set_asset_source(source)
        .unwrap()
        .register_asset_loader(RetryLoader)
        .unwrap();
    let world = app.world_mut().unwrap();
    assert!(load_asset_sync::<Vec<u8>>(world, id).is_err());
    fs::write(assets.join("raw.bin"), b"repaired").unwrap();
    world.insert_resource(ProjectImportWatch {
        catalogue: Some(CatalogueRefresh {
            generation: 0,
            paths: None,
            retry: Retry {
                due: Instant::now() + Duration::from_secs(30),
                attempt: 0,
            },
            #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
            task: None,
        }),
        ..Default::default()
    });
    let ticket = world.resource_mut::<AssetRequests>().request::<Vec<u8>>(id);
    for _ in 0..3 {
        app.update().unwrap();
        assert!(matches!(ticket.status(), AssetRequestStatus::Pending(_)));
    }
    app.world_mut()
        .unwrap()
        .resource_mut::<ProjectImportWatch>()
        .catalogue = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    while matches!(ticket.status(), AssetRequestStatus::Pending(_)) {
        app.update().unwrap();
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert!(matches!(ticket.status(), AssetRequestStatus::Ready(_)));
}

#[test]
fn watcher_generation_supersedes_a_request_waiting_for_output() {
    use crate::{AssetAppExt, AssetPlugin, sync::*};
    use std::time::Duration;
    let directory = tempfile::tempdir().unwrap();
    std::fs::create_dir(directory.path().join("assets")).unwrap();
    let source = RuntimeAssetSource::from_project_dir(directory.path(), "assets").unwrap();
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.set_asset_source(source).unwrap();
    app.add_plugin(ProjectImportWatchPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let request = begin_sync(
        world,
        ReloadSyncStage::Presented,
        vec![],
        Duration::from_secs(5),
        None,
    );
    let frame = ReloadPresentationState {
        output_applicable: true,
        renderer_generation: Some(2),
        output_frame_index: Some(7),
        ..Default::default()
    };
    while poll_sync(world, request, frame)
        != (ReloadSyncPoll::Pending {
            needs_present: true,
        })
    {
        assert!(!is_sync_idle(world));
        poll_import_changes(world).unwrap();
        std::thread::yield_now();
    }
    let watcher = world
        .resource::<ProjectImportWatch>()
        .watcher
        .as_ref()
        .unwrap();
    watcher.record_change(
        Instant::now() - Duration::from_secs(1),
        ChangeKind::Content.into(),
    );
    poll_import_changes(world).unwrap();
    let ReloadSyncPoll::Complete(receipt) = poll_sync(
        world,
        request,
        ReloadPresentationState {
            output_frame_index: Some(8),
            ..frame
        },
    ) else {
        panic!("request not retired")
    };
    assert_eq!(receipt.status, ReloadSyncStatus::Rejected);
    assert_eq!(receipt.reason, Some(ReloadSyncReason::Superseded));
    assert_eq!(receipt.reached_stage, Some(ReloadSyncStage::Applied));
}

#[test]
fn observed_timeout_does_not_claim_application_before_task_update() {
    use crate::{
        AssetAppExt, AssetLoadContext, AssetLoader, AssetPlugin, NpakEntryKind, load_asset_sync,
        sync::*,
    };
    use std::time::Duration;
    struct Raw;
    impl AssetLoader for Raw {
        type Asset = Vec<u8>;
        type Error = io::Error;
        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            Some(NpakEntryKind::Raw)
        }
        fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Vec<u8>, Self::Error> {
            Ok(bytes.to_vec())
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let assets = directory.path().join("assets");
    std::fs::create_dir(&assets).unwrap();
    let id: AssetId = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    std::fs::write(assets.join("sample.bin"), b"data").unwrap();
    std::fs::write(
        assets.join("sample.bin.meta"),
        format!(r#"(id: "{id}", importer: "nara.raw", settings: ())"#),
    )
    .unwrap();
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_project_dir(directory.path(), "assets").unwrap())
        .unwrap();
    app.register_asset_loader(Raw).unwrap();
    app.add_plugin(ProjectImportWatchPlugin).unwrap();
    let world = app.world_mut().unwrap();
    load_asset_sync::<Vec<u8>>(world, id).unwrap();
    let request = begin_sync(
        world,
        ReloadSyncStage::Applied,
        vec![],
        Duration::ZERO,
        None,
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        poll_import_changes(world).unwrap();
        if world
            .resource::<ProjectImportWatch>()
            .pending
            .contains_key(&id)
        {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    let ReloadSyncPoll::Complete(receipt) = poll_sync(world, request, Default::default()) else {
        panic!("deadline ignored")
    };
    assert_eq!(receipt.status, ReloadSyncStatus::TimedOut);
    assert_eq!(receipt.reason, Some(ReloadSyncReason::Timeout));
    assert_eq!(receipt.reached_stage, Some(ReloadSyncStage::Observed));
    assert!(!is_sync_idle(world));
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
mod delayed {
    use super::*;
    use crate::{AssetLoadContext, AssetLoader, NpakEntryKind};
    use std::{
        sync::{Mutex, mpsc},
        thread,
        time::Duration,
    };
    pub(super) struct Blocking {
        pub(super) started: mpsc::Sender<()>,
        pub(super) release: Mutex<mpsc::Receiver<()>>,
        pub(super) test_thread: thread::Thread,
    }
    impl AssetLoader for Blocking {
        type Asset = Vec<u8>;
        type Error = io::Error;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            Some(NpakEntryKind::Raw)
        }

        fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Vec<u8>, Self::Error> {
            if bytes == b"new" {
                self.started.send(()).unwrap();
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(io::Error::other)?;
                self.test_thread.unpark();
            }
            Ok(bytes.to_vec())
        }
    }
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
#[test]
fn explicit_new_path_waits_for_renamed_products_decode() {
    use crate::{AssetAppExt, AssetPlugin, Assets, load_asset_sync, sync::*};
    use std::{
        fs,
        sync::{Mutex, mpsc},
        thread,
        time::Duration,
    };
    let root = tempfile::tempdir().unwrap();
    let assets = root.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let id: AssetId = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    fs::write(assets.join("old.bin"), b"old").unwrap();
    fs::write(
        assets.join("old.bin.meta"),
        format!(r#"(id: "{id}", importer: "nara.raw", settings: ())"#),
    )
    .unwrap();
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_project_dir(root.path(), "assets").unwrap())
        .unwrap();
    let (started, waiting) = mpsc::channel();
    let (resume, release) = mpsc::channel();
    app.register_asset_loader(delayed::Blocking {
        started,
        release: Mutex::new(release),
        test_thread: thread::current(),
    })
    .unwrap();
    app.init_resource::<PublishedProjectImports>().unwrap();
    let handle = load_asset_sync::<Vec<u8>>(app.world_mut().unwrap(), id).unwrap();
    for suffix in ["bin", "bin.meta"] {
        fs::rename(
            assets.join(format!("old.{suffix}")),
            assets.join(format!("new.{suffix}")),
        )
        .unwrap();
    }
    fs::write(assets.join("new.bin"), b"new").unwrap();
    app.add_plugin(ProjectImportWatchPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let request = begin_sync(
        world,
        ReloadSyncStage::Applied,
        vec!["new.bin".into()],
        Duration::from_secs(10),
        None,
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        poll_import_changes(world).unwrap();
        refresh_imports(world);
        assert!(matches!(
            poll_sync(world, request, Default::default()),
            ReloadSyncPoll::Pending { .. }
        ));
        if waiting.try_recv().is_ok() {
            break;
        }
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    assert_eq!(
        world.resource::<Assets<Vec<u8>>>().get(handle).unwrap(),
        b"old"
    );
    resume.send(()).unwrap();
    loop {
        refresh_imports(world);
        if let ReloadSyncPoll::Complete(receipt) = poll_sync(world, request, Default::default()) {
            assert_eq!(receipt.status, ReloadSyncStatus::Ok);
            assert_eq!(receipt.products.len(), 1);
            assert_eq!(receipt.products[0].source_id, id);
            break;
        }
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    assert_eq!(
        world.resource::<Assets<Vec<u8>>>().get(handle).unwrap(),
        b"new"
    );
}

#[test]
fn catalogue_io_evidence_survives_empty_unknown_and_renamed_targets() {
    use crate::sync::{CatalogueFailure, ReloadSyncPoll, ReloadSyncStage, ReloadSyncStatus};
    use std::{fs, time::Duration};
    for rename in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let assets = root.path().join("assets");
        fs::create_dir(&assets).unwrap();
        fs::write(assets.join("old.bin"), b"bytes").unwrap();
        fs::write(
            assets.join("old.bin.meta"),
            r#"(id: "0193a100-1111-7000-8000-000000000001", importer: "nara.raw", settings: ())"#,
        )
        .unwrap();
        let source = RuntimeAssetSource::from_project_dir(root.path(), "assets").unwrap();
        if rename {
            for suffix in ["bin", "bin.meta"] {
                fs::rename(
                    assets.join(format!("old.{suffix}")),
                    assets.join(format!("new.{suffix}")),
                )
                .unwrap();
            }
        }
        let mut app = App::new();
        app.add_plugin(crate::AssetPlugin).unwrap();
        app.init_resource::<PublishedProjectImports>().unwrap();
        let world = app.world_mut().unwrap();
        let mut sync = ReloadSyncCoordinator::default();
        let request = sync.begin_request(
            ReloadSyncStage::Applied,
            vec!["new.bin".into()],
            Duration::from_secs(1),
            None,
        );
        sync.watch_inputs(Some(
            [ProjectInput::Path(
                AssetSourcePath::new("assets/new.bin").unwrap(),
            )]
            .into(),
        ));
        let generation = sync.input_generation();
        world.insert_resource(sync);
        ProjectImportWatch::collect_sync_targets(world, &source, generation);
        let mut sync = world.resource_mut::<ReloadSyncCoordinator>();
        sync.fail_catalogue(&crate::AssetScanError::Io {
            operation: "read sidecar",
            path: assets.join("new.bin.meta"),
            source: io::Error::new(io::ErrorKind::WouldBlock, "busy"),
        });
        let ReloadSyncPoll::Complete(receipt) = sync.poll(request, Default::default()) else {
            panic!("scan failure still pending")
        };
        assert_eq!(receipt.status, ReloadSyncStatus::Rejected);
        assert_eq!(receipt.reason, Some(ReloadSyncReason::Deferred));
        assert!(receipt.products.is_empty());
        assert!(
            matches!(receipt.catalogue_failure, Some(CatalogueFailure::RetryableIo { kind: io::ErrorKind::WouldBlock, detail, .. }) if detail.contains("new.bin.meta") && detail.contains("busy"))
        );
    }
}

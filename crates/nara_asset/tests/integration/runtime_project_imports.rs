use std::{io, sync::Arc};

use nara_asset as asset_api;
use nara_asset::{
    AssetLoadContext, AssetLoader, AssetProductRef, AssetServer, Assets, ImportedBundle,
    ImportedProduct, ImporterRegistry, NpakEntryKind, RuntimeAssetSource,
};

#[path = "../support/runtime_project_imports.rs"]
mod fixtures;

#[cfg(feature = "cook")]
use fixtures::compound_registry;
use fixtures::{ENTRY, IMPORTER, app, project};

#[cfg(feature = "cook")]
#[test]
fn cached_mount_honors_the_configured_budget_on_shutdown() {
    use std::time::{Duration, Instant};

    let (directory, _, _) = project(compound_registry(), b"first|auxiliary");
    let root = directory.path();
    let count_bundles = || {
        std::fs::read_dir(nara_core::ProjectWorkspaceLayout::new(root).import_cache_dir())
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("bundle-")
            })
            .count()
    };
    for (budget, expected) in [(u64::MAX, 1), (0, 0)] {
        let source = RuntimeAssetSource::from_project_dir_with_cache_budget(
            root,
            "assets",
            compound_registry(),
            Default::default(),
            budget,
        )
        .unwrap();
        assert_eq!(
            source
                .backend()
                .read_asset(ENTRY.parse().unwrap(), None)
                .unwrap(),
            b"first"
        );
        // Idle cache GC runs asynchronously after the idle burst interval so Drop never
        // blocks the caller thread on synchronous disk pruning.
        let deadline = Instant::now() + Duration::from_secs(10);
        while count_bundles() != expected {
            assert!(
                Instant::now() < deadline,
                "idle cache GC never reached expected bundle count {expected} for budget {budget}"
            );
            std::thread::park_timeout(Duration::from_millis(5));
        }
        drop(source);
        assert_eq!(count_bundles(), expected);
    }
}

#[cfg(feature = "cook")]
#[test]
fn preview_imports_survive_an_unavailable_cache_and_reject_non_regular_entries() {
    use std::fs;

    let (directory, _, source) = project(compound_registry(), b"first|auxiliary");
    let root = directory.path();
    let id = ENTRY.parse().unwrap();
    let read = |source: &RuntimeAssetSource| source.backend().read_asset(id, None).unwrap();
    assert_eq!(read(&source), b"first");
    assert!(!root.join(".nara").exists());

    let mount = || {
        RuntimeAssetSource::from_project_dir_with_importers_and_cache(
            root,
            "assets",
            compound_registry(),
        )
        .unwrap()
    };
    let state = root.join(".nara");
    fs::write(&state, b"unavailable").unwrap();
    assert_eq!(read(&mount()), b"first");
    assert_eq!(fs::read(&state).unwrap(), b"unavailable");
    fs::remove_file(&state).unwrap();

    assert_eq!(read(&mount()), b"first");
    let entry = fs::read_dir(nara_core::ProjectWorkspaceLayout::new(root).import_cache_dir())
        .unwrap()
        .find_map(|entry| {
            let path = entry.unwrap().path();
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("bundle-"))
                .then_some(path)
        })
        .unwrap();
    fs::remove_file(&entry).unwrap();
    fs::create_dir(&entry).unwrap();
    assert_eq!(read(&mount()), b"first");
    assert!(entry.is_dir());
}

#[test]
fn queuing_a_typed_decoded_link_defers_project_import_until_publication() {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::{Duration, Instant},
    };

    struct RawBytes;

    impl AssetLoader for RawBytes {
        type Asset = Vec<u8>;
        type Error = io::Error;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            Some(NpakEntryKind::Raw)
        }

        fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Vec<u8>, io::Error> {
            Ok(bytes.to_vec())
        }
    }

    let reads = Arc::new(AtomicUsize::new(0));
    let mut registry = ImporterRegistry::new();
    let observed = Arc::clone(&reads);
    registry
        .register_adapter(IMPORTER, "1", move |bytes, context| {
            observed.fetch_add(1, Ordering::Relaxed);
            let auxiliary = context.named_subproduct("linked")?;
            ImportedBundle::new(
                ImportedProduct::new(
                    AssetProductRef::primary(context.source_id()),
                    NpakEntryKind::Raw,
                    Vec::new(),
                    vec![],
                ),
                vec![ImportedProduct::new(
                    auxiliary,
                    NpakEntryKind::Raw,
                    bytes.to_vec(),
                    vec![],
                )],
            )
        })
        .unwrap();
    let (_directory, _, source) = project(registry, b"linked product");
    let mut app = app(&source, RawBytes);
    let reference = AssetProductRef::named(ENTRY.parse().unwrap(), "linked").unwrap();
    let handle = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .load_linked_product::<Vec<u8>>(reference)
        .unwrap();
    assert_eq!(reads.load(Ordering::Relaxed), 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        if let Some(value) = app.world().resource::<Assets<Vec<u8>>>().get(handle) {
            assert_eq!(value, b"linked product");
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert_eq!(reads.load(Ordering::Relaxed), 1);
}

#[test]
fn native_atomic_saves_publish_one_revision_per_distinct_raw_payload() {
    use std::{
        fs,
        io::Write as _,
        thread,
        time::{Duration, Instant},
    };

    use nara_asset::{AssetEventKind, AssetEvents, AssetStates, AssetVersion, load_asset_sync};

    struct Bytes;

    impl AssetLoader for Bytes {
        type Asset = Vec<u8>;
        type Error = std::convert::Infallible;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            Some(NpakEntryKind::Raw)
        }

        fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Vec<u8>, Self::Error> {
            Ok(bytes.to_vec())
        }
    }

    let (directory, entry, _) = project(ImporterRegistry::new(), b"before");
    fs::write(
        entry.with_extension("fixture.meta"),
        format!(r#"(id: "{ENTRY}", importer: "nara.raw", settings: ())"#),
    )
    .unwrap();
    let source = RuntimeAssetSource::from_project_dir(directory.path(), "assets").unwrap();
    let mut app = app(&source, Bytes);
    let handle =
        load_asset_sync::<Vec<u8>>(app.world_mut().unwrap(), ENTRY.parse().unwrap()).unwrap();
    let sentinel = load_asset_sync::<Vec<u8>>(
        app.world_mut().unwrap(),
        fixtures::COMPANION.parse().unwrap(),
    )
    .unwrap();
    let sentinel_path = entry.with_file_name("companion.bin");
    fs::write(entry.with_file_name("editor-save.bak"), b"before").unwrap();

    for revision in 2..=4 {
        for _ in 0..3 {
            let mut staging = tempfile::Builder::new()
                .prefix("editor-save-")
                .tempfile_in(entry.parent().unwrap())
                .unwrap();
            staging.write_all(b"after").unwrap();
            staging.persist(&entry).unwrap();
        }
        // A distinct write after each rename burst ensures a fresh watcher batch is processed.
        fs::write(&sentinel_path, [revision as u8]).unwrap();
        let mut delay = Duration::from_millis(1);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            app.update_with_delta(Duration::ZERO).unwrap();
            let world = app.world();
            let states = world.resource::<AssetStates>();
            if states.state(sentinel.id()).unwrap().usable_version()
                == Some(AssetVersion::from_raw(revision))
            {
                assert_eq!(
                    states.state(handle.id()).unwrap().usable_version(),
                    Some(AssetVersion::from_raw(2))
                );
                assert_eq!(
                    world.resource::<Assets<Vec<u8>>>().get(handle).unwrap(),
                    b"after"
                );
                break;
            }
            assert!(Instant::now() < deadline, "atomic save was not observed");
            thread::park_timeout(delay.min(deadline.saturating_duration_since(Instant::now())));
            delay = Duration::from_millis(2);
        }
    }
    let events = app.world().resource::<AssetEvents>();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.id() == handle.id() && event.kind() == AssetEventKind::Modified)
            .count(),
        1
    );
    assert!(
        !events
            .iter()
            .any(|event| event.id() == handle.id() && event.kind() == AssetEventKind::ReloadFailed)
    );
}

#[path = "../support/project_reload_regressions.rs"]
mod project_reload_regressions;

#[path = "../support/reload_sync.rs"]
mod reload_sync;

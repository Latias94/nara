use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetError, AssetEventKind, AssetEvents, AssetLoadContext, AssetLoadError,
    AssetLoader, AssetPlugin, AssetServer, AssetStates, Assets, Handle, LoadState, NpakEntryKind,
    RuntimeAssetMode, RuntimeAssetSource, load_asset_sync, source::asset_id_path,
};
use nara_core::vfs::MemoryAssetSource;

const MAIN: &str = "0193a100-1111-7000-8000-000000000001";
const DEPENDENCY: &str = "0193a100-1111-7000-8000-000000000002";

#[derive(Debug, PartialEq, Eq)]
struct Text(Vec<u8>);

struct TextLoader(Arc<AtomicUsize>);

struct PanicOnDrop;

impl Drop for PanicOnDrop {
    fn drop(&mut self) {
        panic!("test panic payload panicked while dropping");
    }
}

impl AssetLoader for TextLoader {
    type Asset = Text;
    type Error = AssetLoadError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Raw)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Text, AssetLoadError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        match bytes {
            b"panic" => panic!("test loader panicked"),
            b"panic on drop" => std::panic::panic_any(PanicOnDrop),
            _ => (),
        }
        if bytes == b"broken" {
            return Err(AssetLoadError::Read {
                id: context.id(),
                source: io::Error::other("invalid document"),
            });
        }
        let dependency =
            context.read_dependency(DEPENDENCY.parse().unwrap(), Some(NpakEntryKind::Raw))?;
        Ok(Text([bytes, dependency.as_slice()].concat()))
    }
}

struct ImageKindLoader;

impl AssetLoader for ImageKindLoader {
    type Asset = Vec<u8>;
    type Error = std::convert::Infallible;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Image)
    }

    fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Self::Asset, Self::Error> {
        Ok(bytes.to_vec())
    }
}

fn app(source: RuntimeAssetSource) -> (App, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.set_asset_source(source).unwrap();
    app.register_asset_loader(TextLoader(hits.clone())).unwrap();
    (app, hits)
}

fn memory(main: &[u8]) -> RuntimeAssetSource {
    RuntimeAssetSource::from_memory(RuntimeAssetMode::Source, files(main))
}

fn files(main: &[u8]) -> MemoryAssetSource {
    let mut memory = MemoryAssetSource::new();
    memory
        .insert(&asset_id_path(MAIN.parse().unwrap()), main)
        .unwrap();
    memory
        .insert(&asset_id_path(DEPENDENCY.parse().unwrap()), b" world")
        .unwrap();
    memory
}

#[cfg(all(feature = "authoring", any(unix, windows)))]
#[test]
fn development_import_shares_a_cacheable_bundle_and_refreshes_exact_products() {
    use nara_asset::{
        AssetImporter, AssetMeta, AssetProductRef, ImportContext, ImportError, ImportedBundle,
        ImportedProduct, ImporterRegistry, load_asset_product_sync, reload_asset_product_sync,
    };

    struct Shape(Arc<AtomicUsize>);

    impl AssetImporter for Shape {
        fn id(&self) -> &str {
            "fixture.shape"
        }
        fn version(&self) -> &str {
            "1"
        }
        fn import(
            &self,
            bytes: &[u8],
            context: &ImportContext<'_>,
        ) -> Result<ImportedBundle, ImportError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            if bytes == b"invalid" {
                return Err(ImportError::adapter("invalid shape"));
            }
            let aux = context.named_subproduct("payload")?;
            let mut upper = bytes.to_vec();
            upper.make_ascii_uppercase();
            ImportedBundle::new(
                ImportedProduct::new(
                    AssetProductRef::primary(context.source_id()),
                    NpakEntryKind::Raw,
                    bytes.to_vec(),
                    vec![aux],
                ),
                vec![ImportedProduct::new(aux, NpakEntryKind::Raw, upper, vec![])],
            )
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("assets");
    std::fs::create_dir(&root).unwrap();
    let file = root.join("fixture.shape");
    let meta = format!(r#"AssetMeta(id: "{MAIN}", importer: "fixture.shape", settings: ())"#);
    std::fs::write(&file, b"alpha").unwrap();
    std::fs::write(root.join("fixture.shape.meta"), &meta).unwrap();
    std::fs::write(root.join("suffix.txt"), b" world").unwrap();
    std::fs::write(
        root.join("suffix.txt.meta"),
        format!(r#"AssetMeta(id: "{DEPENDENCY}", importer: "nara.raw", settings: ())"#),
    )
    .unwrap();
    let primary = AssetProductRef::primary(MAIN.parse().unwrap());
    let meta = AssetMeta::from_ron(meta).unwrap();
    let aux = ImportContext::new(&meta, "test")
        .named_subproduct("payload")
        .unwrap();
    let imports = Arc::new(AtomicUsize::new(0));
    let mut registry = ImporterRegistry::new();
    registry.register(Shape(Arc::clone(&imports))).unwrap();
    let source = RuntimeAssetSource::from_project_dir_with_importers(
        directory.path(),
        "assets",
        registry,
        "test",
    )
    .unwrap();
    // Even a named product cannot trigger an import before admission.
    let (mut denied, _) = app(source.clone());
    let mut server = denied.world_mut().unwrap().resource_mut::<AssetServer>();
    server.set_io_limits(nara_asset::IoLimits {
        max_in_flight_reads: 0,
        ..Default::default()
    });
    assert!(server.load_product_dependency(aux).is_err());
    let rejected = server.load_product::<Text>(aux).unwrap();
    denied.update().unwrap();
    assert!(matches!(
        denied
            .world()
            .resource::<AssetStates>()
            .load_error(rejected.id())
            .as_deref(),
        Some(AssetLoadError::IoAdmission { .. })
    ));
    assert_eq!(imports.load(Ordering::Relaxed), 0);
    let backend = source.backend();
    assert_eq!(
        backend.kind(primary.source_id()).unwrap(),
        Some(NpakEntryKind::Raw)
    );
    assert_eq!(backend.product_kind(aux).unwrap(), Some(NpakEntryKind::Raw));
    assert_eq!(
        backend
            .read_asset(primary.source_id(), Some(NpakEntryKind::Raw))
            .unwrap(),
        b"alpha"
    );

    let (mut app, _) = app(source.clone());
    app.register_asset_loader(ImageKindLoader).unwrap();
    let world = app.world_mut().unwrap();
    assert!(matches!(
        load_asset_product_sync::<Vec<u8>>(world, primary),
        Err(AssetLoadError::Request(AssetError::WrongRuntimeKind { .. }))
    ));
    assert!(
        matches!(load_asset_product_sync::<Vec<u8>>(world, aux), Err(AssetLoadError::Request(AssetError::WrongRuntimeProductKind { reference, .. })) if reference == aux)
    );
    let first = load_asset_product_sync::<Text>(world, primary).unwrap();
    let second = load_asset_product_sync::<Text>(world, aux).unwrap();
    assert_ne!(first, second);
    assert_eq!(imports.load(Ordering::Relaxed), 1);
    assert_eq!(
        world.resource::<Assets<Text>>().get(first).unwrap().0,
        b"alpha world"
    );
    assert_eq!(
        world.resource::<Assets<Text>>().get(second).unwrap().0,
        b"ALPHA world"
    );
    assert!(
        world
            .resource::<AssetStates>()
            .state(first.id())
            .unwrap()
            .dependencies()
            .contains(&aux)
    );

    std::fs::write(&file, b"invalid").unwrap();
    assert!(
        matches!(backend.kind(primary.source_id()), Err(AssetLoadError::ImportProduct { reference, .. }) if reference == primary)
    );
    assert!(
        matches!(backend.product_kind(aux), Err(AssetLoadError::ImportProduct { reference, .. }) if reference == aux)
    );
    assert!(
        matches!(backend.read_asset(primary.source_id(), None), Err(AssetLoadError::ImportProduct { reference, .. }) if reference == primary)
    );
    assert!(
        matches!(reload_asset_product_sync::<Text>(world, aux), Err(AssetLoadError::Request(AssetError::RuntimeProductLookup { reference, message })) if reference == aux && message.contains("invalid shape"))
    );
    assert_eq!(
        world.resource::<Assets<Text>>().get(second).unwrap().0,
        b"ALPHA world"
    );
    std::fs::write(&file, b"beta").unwrap();
    assert_eq!(
        reload_asset_product_sync::<Text>(world, aux).unwrap(),
        second
    );
    assert_eq!(
        world.resource::<Assets<Text>>().get(first).unwrap().0,
        b"alpha world"
    );
    assert_eq!(
        world.resource::<Assets<Text>>().get(second).unwrap().0,
        b"BETA world"
    );
    assert_eq!(imports.load(Ordering::Relaxed), 6);
}

#[cfg(all(feature = "authoring", any(unix, windows)))]
#[test]
fn development_bundle_refreshes_when_only_the_companion_changes() {
    use nara_asset::{ImportError, ImportedBundle, ImporterRegistry};
    use std::fs;

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("assets");
    fs::create_dir(&root).unwrap();
    for (id, path, importer, bytes) in [
        (MAIN, "entry.fixture", "fixture.bundle", b"root"),
        (DEPENDENCY, "companion.bin", "nara.raw", b"prev"),
    ] {
        fs::write(root.join(path), bytes).unwrap();
        fs::write(
            root.join(format!("{path}.meta")),
            format!("(id:\"{id}\",importer:\"{importer}\",settings:())"),
        )
        .unwrap();
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let read = Arc::clone(&calls);
    let mut registry = ImporterRegistry::new();
    registry
        .register_adapter("fixture.bundle", "1", move |_, ctx| {
            read.fetch_add(1, Ordering::Relaxed);
            let bytes = ctx
                .dependency_io()
                .unwrap()
                .read_path("companion.bin", 4)
                .map_err(ImportError::adapter)?;
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                bytes,
                vec![],
            ))
        })
        .unwrap();
    let source = RuntimeAssetSource::from_project_dir_with_importers(
        directory.path(),
        "assets",
        registry,
        "test",
    )
    .unwrap();
    let id = MAIN.parse().unwrap();
    assert_eq!(source.backend().read_asset(id, None).unwrap(), b"prev");
    assert_eq!(source.backend().kind(id).unwrap(), Some(NpakEntryKind::Raw));
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    fs::write(root.join("companion.bin"), b"next").unwrap();
    assert_eq!(source.backend().read_asset(id, None).unwrap(), b"next");
    assert_eq!(calls.load(Ordering::Relaxed), 2);

    let sidecar = root.join("entry.fixture.meta");
    let updated = format!(
        "{}\n// updated entry metadata\n",
        fs::read_to_string(&sidecar).unwrap()
    );
    fs::write(sidecar, updated).unwrap();
    assert_eq!(source.backend().read_asset(id, None).unwrap(), b"next");
    assert_eq!(calls.load(Ordering::Relaxed), 3);
}

fn request(app: &mut App) -> Handle<Text> {
    app.world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .load_id(MAIN.parse().unwrap())
        .unwrap()
}

fn update_until_settled(app: &mut App, handle: Handle<Text>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        if app
            .world()
            .resource::<AssetStates>()
            .state(handle.id())
            .is_some_and(|state| !matches!(state.load_state(), LoadState::Loading))
        {
            break;
        }
        assert!(Instant::now() < deadline, "asset never settled");
        std::thread::yield_now();
    }
}

#[test]
fn requests_share_a_handle_decode_and_dependency_edges() {
    let (mut app, hits) = app(memory(b"hello"));
    let handle = request(&mut app);
    assert_eq!(handle, request(&mut app));
    assert!(app.world().resource::<Assets<Text>>().get(handle).is_none());
    update_until_settled(&mut app, handle);
    assert_eq!(handle, request(&mut app));
    app.update_with_delta(Duration::ZERO).unwrap();

    assert_eq!(
        app.world().resource::<Assets<Text>>().get(handle),
        Some(&Text(b"hello world".to_vec()))
    );
    assert_eq!(hits.load(Ordering::Relaxed), 1);
    let state = app
        .world()
        .resource::<AssetStates>()
        .state(handle.id())
        .unwrap();
    assert_eq!(state.load_state(), &LoadState::Loaded);
    assert_eq!(
        state.dependencies(),
        &[nara_asset::AssetProductRef::primary(
            DEPENDENCY.parse().unwrap()
        )]
    );
    assert_eq!(
        app.world()
            .resource::<AssetEvents>()
            .iter()
            .next()
            .unwrap()
            .kind(),
        AssetEventKind::Added
    );
}

#[test]
fn sync_completes_a_queued_request_and_keeps_failures_available() {
    let (mut app, hits) = app(memory(b"broken"));
    let handle = request(&mut app);
    let result = load_asset_sync::<Text>(app.world_mut().unwrap(), MAIN.parse().unwrap());
    assert!(result.unwrap_err().to_string().contains("invalid document"));
    assert_eq!(handle, request(&mut app));
    app.update_with_delta(Duration::ZERO).unwrap();
    let state = app
        .world()
        .resource::<AssetStates>()
        .state(handle.id())
        .unwrap();
    assert!(
        matches!(state.load_state(), LoadState::Failed { message } if message.contains("invalid document"))
    );
    assert_eq!(hits.load(Ordering::Relaxed), 1);
    assert_eq!(
        app.world()
            .resource::<AssetEvents>()
            .iter()
            .next()
            .unwrap()
            .kind(),
        AssetEventKind::LoadFailed
    );
}

#[test]
fn a_new_source_can_recover_a_previously_failed_handle() {
    let (mut app, hits) = app(memory(b"broken"));
    let handle = request(&mut app);
    update_until_settled(&mut app, handle);
    assert!(app.world().resource::<Assets<Text>>().get(handle).is_none());

    app.set_asset_source(memory(b"fixed")).unwrap();
    assert_eq!(request(&mut app), handle);
    update_until_settled(&mut app, handle);
    assert_eq!(hits.load(Ordering::Relaxed), 2);
    assert_eq!(
        app.world().resource::<Assets<Text>>().get(handle),
        Some(&Text(b"fixed world".to_vec()))
    );
}

#[test]
fn a_new_source_recovers_failed_reload_after_plain_asset_removal() {
    let id = MAIN.parse().unwrap();
    let (mut app, _) = app(memory(b"hello"));
    let handle = load_asset_sync::<Text>(app.world_mut().unwrap(), id).unwrap();
    app.set_asset_source(memory(b"broken")).unwrap();
    assert!(
        nara_asset::reload_asset_product_sync::<Text>(
            app.world_mut().unwrap(),
            nara_asset::AssetProductRef::primary(id)
        )
        .is_err()
    );
    let get_state = |app: &App| {
        app.world()
            .resource::<AssetStates>()
            .state(handle.id())
            .unwrap()
            .clone()
    };
    assert!(matches!(
        get_state(&app).load_state(),
        LoadState::Failed { .. }
    ));
    let version = get_state(&app).usable_version().unwrap();
    assert!(
        app.world_mut()
            .unwrap()
            .resource_mut::<Assets<Text>>()
            .remove(handle)
            .is_some()
    );
    assert_eq!(
        app.world()
            .resource::<AssetStates>()
            .missing_asset_load_version(handle.id()),
        Some(version)
    );

    app.set_asset_source(memory(b"recovered")).unwrap();
    let state = get_state(&app);
    assert_eq!(state.load_state(), &LoadState::Removed);
    assert_eq!(state.usable_version(), None);
    assert!(state.dependencies().is_empty());
    let reloaded = load_asset_sync::<Text>(app.world_mut().unwrap(), id).unwrap();
    assert_eq!(reloaded, handle);
    assert_eq!(
        app.world()
            .resource::<Assets<Text>>()
            .get(handle)
            .unwrap()
            .0,
        b"recovered world"
    );
    assert!(get_state(&app).version() > version);
}

#[test]
fn a_panicking_loader_fails_its_handle_and_other_requests_still_publish() {
    for (bytes, expected) in [
        (b"panic".as_slice(), "test loader panicked"),
        (b"panic on drop", "non-string panic payload"),
    ] {
        let (mut app, hits) = app(memory(bytes));
        let bad = request(&mut app);
        #[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
        app.update_with_delta(Duration::ZERO).unwrap();
        let good = app
            .world_mut()
            .unwrap()
            .resource_mut::<AssetServer>()
            .load_id::<Text>(DEPENDENCY.parse().unwrap())
            .unwrap();

        update_until_settled(&mut app, bad);
        update_until_settled(&mut app, good);
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(matches!(
            app.world().resource::<AssetStates>().state(bad.id()).unwrap().load_state(),
            LoadState::Failed { message } if message.contains(expected)
        ));
        assert_eq!(
            app.world().resource::<Assets<Text>>().get(good),
            Some(&Text(b" world world".to_vec())),
        );
        let events = app.world().resource::<AssetEvents>();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.id() == bad.id())
                .map(|event| event.kind())
                .collect::<Vec<_>>(),
            [AssetEventKind::LoadFailed],
        );
        assert_eq!(hits.load(Ordering::Relaxed), 2);
    }
}

#[test]
fn a_removal_cancels_queued_work_and_a_later_request_can_load_again() {
    let (mut app, hits) = app(memory(b"hello"));
    let handle = request(&mut app);
    remove_text(&mut app, handle);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .resource::<AssetStates>()
            .state(handle.id())
            .unwrap()
            .load_state(),
        &LoadState::Removed,
    );
    assert_eq!(hits.load(Ordering::Relaxed), 0);

    assert_eq!(request(&mut app), handle);
    remove_text(&mut app, handle);
    assert_eq!(request(&mut app), handle);
    update_until_settled(&mut app, handle);
    assert_eq!(
        app.world().resource::<Assets<Text>>().get(handle),
        Some(&Text(b"hello world".to_vec())),
    );
    assert_eq!(hits.load(Ordering::Relaxed), 1);
}

fn remove_text(app: &mut App, handle: Handle<Text>) {
    use nara_ecs::Mut;

    app.world_mut()
        .unwrap()
        .resource_scope(|world, mut assets: Mut<Assets<Text>>| {
            world.resource_scope(|world, mut states: Mut<AssetStates>| {
                assets
                    .remove_with_state(
                        handle,
                        &mut states,
                        &mut world.resource_mut::<AssetEvents>(),
                    )
                    .unwrap();
            });
        });
}

#[test]
fn a_wrong_kind_request_does_not_claim_the_uuid() {
    let id = MAIN.parse().unwrap();
    let source = RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Source,
        files(b"hello"),
        [(id, NpakEntryKind::Raw)],
    );
    let (mut app, _) = app(source);
    app.register_asset_loader(ImageKindLoader).unwrap();
    let world = app.world_mut().unwrap();
    assert!(matches!(
        load_asset_sync::<Vec<u8>>(world, id),
        Err(AssetLoadError::Request(AssetError::WrongRuntimeKind {
            expected: NpakEntryKind::Image,
            actual: NpakEntryKind::Raw,
            ..
        }))
    ));
    let handle = load_asset_sync::<Text>(world, id).unwrap();
    assert!(nara_asset::is_runtime_asset_resident(world, handle.id()));
    world.resource_mut::<Assets<Text>>().remove(handle);
    assert!(!nara_asset::is_runtime_asset_resident(world, handle.id()));
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
#[test]
fn native_loads_decode_off_thread_and_sync_joins_the_running_job() {
    struct WorkerThread;

    impl AssetLoader for WorkerThread {
        type Asset = std::thread::ThreadId;
        type Error = std::convert::Infallible;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            None
        }

        fn load(&self, _: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Self::Asset, Self::Error> {
            Ok(std::thread::current().id())
        }
    }

    let (mut app, _) = app(memory(b"hello"));
    app.register_asset_loader(WorkerThread).unwrap();
    let id = MAIN.parse().unwrap();
    let first = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .load_id::<std::thread::ThreadId>(id)
        .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .resource::<AssetStates>()
            .state(first.id())
            .unwrap()
            .load_state(),
        &LoadState::Loading,
    );
    let ready = load_asset_sync::<std::thread::ThreadId>(app.world_mut().unwrap(), id).unwrap();
    assert_eq!(first, ready);
    let worker = app
        .world()
        .resource::<Assets<std::thread::ThreadId>>()
        .get(ready)
        .unwrap();
    assert_ne!(*worker, std::thread::current().id());
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
#[test]
fn replacing_the_source_restarts_unpublished_loads_without_changing_handles() {
    let (mut app, _) = app(memory(b"previous"));
    let handle = request(&mut app);
    app.update_with_delta(Duration::ZERO).unwrap();
    app.set_asset_source(memory(b"new")).unwrap();
    update_until_settled(&mut app, handle);
    assert_eq!(request(&mut app), handle);
    assert_eq!(
        app.world().resource::<Assets<Text>>().get(handle),
        Some(&Text(b"new world".to_vec())),
    );
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
#[test]
fn a_removal_cancels_work_requeued_by_a_remount() {
    let (mut app, _) = app(memory(b"previous"));
    let handle = request(&mut app);
    app.update_with_delta(Duration::ZERO).unwrap();
    app.set_asset_source(memory(b"new")).unwrap();
    remove_text(&mut app, handle);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .resource::<AssetStates>()
            .state(handle.id())
            .unwrap()
            .load_state(),
        &LoadState::Removed,
    );
    assert!(app.world().resource::<Assets<Text>>().get(handle).is_none());
}

#[cfg(not(all(feature = "tasks", not(target_arch = "wasm32"))))]
#[test]
fn no_task_pool_publishes_in_the_next_task_update() {
    let (mut app, _) = app(memory(b"hello"));
    let handle = request(&mut app);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().resource::<Assets<Text>>().get(handle).is_some());
}

#[cfg(all(feature = "authoring", feature = "cooked-portable", any(unix, windows)))]
#[test]
fn project_paths_and_archive_entries_produce_the_same_asset() {
    use std::fs;

    use nara_asset::{
        cooked::{NpakArchive, NpakCompression, NpakInput, encode_npak_with_paths},
        prelude::{AssetPath, AssetSourcePath},
    };

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("assets");
    fs::create_dir(&root).unwrap();
    fs::write(directory.path().join(".naraignore"), "*.psd\n").unwrap();
    fs::write(root.join("draft.psd"), b"source art").unwrap();
    let pairs = [
        (MAIN, "hello.txt", b"hello".as_slice()),
        (DEPENDENCY, "world.txt", b" world".as_slice()),
    ];
    for (id, name, bytes) in pairs {
        fs::write(root.join(name), bytes).unwrap();
        fs::write(
            root.join(format!("{name}.meta")),
            format!("(id:\"{id}\",importer:\"nara.raw\",settings:())"),
        )
        .unwrap();
    }
    let entries = pairs.map(|(id, _, bytes)| {
        NpakInput::new(
            id.parse().unwrap(),
            NpakEntryKind::Raw,
            bytes,
            NpakCompression::None,
        )
    });
    let paths =
        pairs.map(|(id, name, _)| (AssetSourcePath::new(name).unwrap(), id.parse().unwrap()));
    let paths = paths.each_ref().map(|(path, id)| (path, *id));
    let archive =
        NpakArchive::from_bytes(encode_npak_with_paths(&entries, &paths).unwrap()).unwrap();
    let id = MAIN.parse().unwrap();
    for source in [
        RuntimeAssetSource::from_project_dir(directory.path(), "assets").unwrap(),
        RuntimeAssetSource::from_npak_archive(Arc::new(archive)),
    ] {
        assert_eq!(
            source
                .backend()
                .resolve_path(&AssetPath::new("hello.txt").unwrap()),
            Some(id)
        );
        for unknown in ["Hello.txt", "assets/hello.txt", "draft.psd"] {
            assert_eq!(
                source
                    .backend()
                    .resolve_path(&AssetPath::new(unknown).unwrap()),
                None
            );
        }
        let (mut app, _) = app(source);
        let world = app.world_mut().unwrap();
        let by_path = world
            .resource_mut::<AssetServer>()
            .load_path::<Text>("hello.txt")
            .unwrap();
        let by_id = load_asset_sync::<Text>(world, id).unwrap();
        assert_eq!(by_path, by_id);
        assert_eq!(
            nara_asset::load_dependency_sync(world, id).unwrap(),
            by_id.id()
        );
        assert_eq!(
            app.world().resource::<Assets<Text>>().get(by_id),
            Some(&Text(b"hello world".to_vec()))
        );
    }
}

#[cfg(all(feature = "authoring", any(unix, windows)))]
#[test]
fn project_source_rejects_unmapped_importers_when_a_kind_is_expected() {
    use std::fs;

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("assets");
    fs::create_dir(&root).unwrap();
    let unmapped = [
        (DEPENDENCY, "example.txt", "custom.example"),
        (
            "0193a100-1111-7000-8000-000000000041",
            "hook.2d.wesl",
            "nara.shader-2d",
        ),
        (
            "0193a100-1111-7000-8000-000000000042",
            "filter.post.wgsl",
            "nara.post-process-shader",
        ),
        (
            "0193a100-1111-7000-8000-000000000043",
            "shared.wesl",
            "nara.shader-lib",
        ),
        (
            "0193a100-1111-7000-8000-000000000044",
            "hud.fret",
            "nara.fret",
        ),
        (
            "0193a100-1111-7000-8000-000000000045",
            "map.nav2d.ron",
            "nara.nav-mesh-2d",
        ),
        (
            "0193a100-1111-7000-8000-000000000047",
            "map.nav3d.ron",
            "nara.nav-mesh-3d",
        ),
        (
            "0193a100-1111-7000-8000-000000000046",
            "model.glb",
            "nara.baozi",
        ),
    ];
    for (id, name, importer) in unmapped {
        fs::write(root.join(name), b"example").unwrap();
        fs::write(
            root.join(format!("{name}.meta")),
            format!("(id:\"{id}\",importer:\"{importer}\",settings:())"),
        )
        .unwrap();
    }
    let source = RuntimeAssetSource::from_project_dir(directory.path(), "assets").unwrap();
    let (mut app, hits) = app(source.clone());
    for (id, _, _) in unmapped {
        let id = id.parse::<nara_core::AssetId>().unwrap();
        assert_eq!(source.backend().kind(id).unwrap(), None);
        assert_eq!(source.backend().read_asset(id, None).unwrap(), b"example");
        assert!(
            source
                .backend()
                .read_asset(id, Some(NpakEntryKind::Raw))
                .is_err()
        );
        assert!(matches!(
            app.world_mut().unwrap().resource_mut::<AssetServer>().load_id::<Text>(id),
            Err(AssetError::UnknownRuntimeKind(rejected)) if rejected == id,
        ));
    }
    assert_eq!(hits.load(Ordering::Relaxed), 0);
}

#[test]
fn idle_asset_updates_do_not_bump_asset_server_change_tick() {
    use nara_ecs::DetectChanges;

    let (mut app, hits) = app(memory(b"hello"));
    app.update_with_delta(Duration::ZERO).unwrap();
    let tick_after_setup = app
        .world()
        .get_resource_ref::<AssetServer>()
        .expect("AssetServer installed")
        .last_changed();

    for _ in 0..4 {
        app.update_with_delta(Duration::ZERO).unwrap();
        let current_tick = app
            .world()
            .get_resource_ref::<AssetServer>()
            .expect("AssetServer installed")
            .last_changed();
        assert_eq!(
            current_tick, tick_after_setup,
            "idle TaskUpdate frames with empty request queue must not mark AssetServer changed"
        );
    }
    assert_eq!(hits.load(Ordering::Relaxed), 0);
}

#[test]
fn prioritized_requests_coalesce_and_oversize_fails_without_reading() {
    use nara_asset::{AssetProductRef, IoLimits, IoPriority};
    let (mut app, hits) = app(memory(b"hello"));
    let mut server = app.world_mut().unwrap().resource_mut::<AssetServer>();
    server.set_io_limits(IoLimits {
        max_in_flight_reads: 1,
        max_in_flight_bytes: 4,
    });
    let product = AssetProductRef::primary(MAIN.parse().unwrap());
    let handle = server
        .load_product_with_priority::<Text>(product, IoPriority::Low)
        .unwrap();
    assert_eq!(
        handle,
        server
            .load_product_with_priority::<Text>(product, IoPriority::Critical)
            .unwrap()
    );
    assert_eq!(server.io_scheduler_stats().queued_requests, 1);
    update_until_settled(&mut app, handle);
    let error = app
        .world()
        .resource::<AssetStates>()
        .load_error(handle.id())
        .unwrap();
    assert!(matches!(
        *error,
        AssetLoadError::IoAdmission {
            estimated_bytes: 5,
            ..
        }
    ));
    let stats = app.world().resource::<AssetServer>().io_scheduler_stats();
    assert_eq!(stats.rejected_requests, 1);
    assert_eq!(
        (
            stats.in_flight_reads,
            stats.queued_requests,
            hits.load(Ordering::Relaxed)
        ),
        (0, 0, 0)
    );
}

#[test]
fn queued_managed_cancellation_preserves_other_consumers_and_standalone_demand() {
    use nara_asset::{AssetProductRef, AssetRequests, IoPriority};
    for mode in 0..3 {
        let (mut app, hits) = app(memory(b"hello"));
        let key = AssetProductRef::primary(MAIN.parse().unwrap());
        let mut requests = app.world_mut().unwrap().resource_mut::<AssetRequests>();
        let first = requests.request_product_with_priority::<Text>(key, IoPriority::Low);
        let _other = (mode == 1).then(|| requests.request_product::<Text>(key));
        app.update().unwrap();
        let handle = app
            .world()
            .resource::<AssetServer>()
            .get_product_handle::<Text>(key)
            .unwrap();
        if mode == 2 {
            assert_eq!(request(&mut app), handle);
        }
        drop(first);
        if mode == 0 {
            app.update().unwrap();
            let stats = app.world().resource::<AssetServer>().io_scheduler_stats();
            assert_eq!((stats.cancelled_requests, stats.queued_requests), (1, 0));
            assert_eq!(hits.load(Ordering::Relaxed), 0);
        } else {
            update_until_settled(&mut app, handle);
            assert_eq!(hits.load(Ordering::Relaxed), 1);
        }
    }
}

#[test]
fn cpu_pressure_protects_pins_touch_frame_and_newer_values_then_restores_baseline() {
    use nara_asset::{AssetProductRef, AssetResidencyPolicy, MemoryLedgerResource};
    use nara_core::{MemoryCeilingProfile, MemoryDomain, MemoryLedger};
    for replace in [false, true] {
        let (mut app, hits) = app(memory(b"hello"));
        let ledger = MemoryLedger::new(MemoryCeilingProfile::MinimalTest);
        app.insert_resource(MemoryLedgerResource::new(ledger.clone()))
            .unwrap();
        let baseline = AssetResidencyPolicy {
            bytes: Some((1024, 512)),
            count: None,
            grace_frames: 12,
        };
        app.world_mut()
            .unwrap()
            .resource_mut::<AssetServer>()
            .set_residency_policy(baseline);
        let id = MAIN.parse().unwrap();
        let pressure = ledger
            .try_reserve(MemoryDomain::CpuAudioPcm, 60 << 20)
            .unwrap();
        let handle = load_asset_sync::<Text>(app.world_mut().unwrap(), id).unwrap();
        app.update().unwrap();
        assert!(app.world().resource::<Assets<Text>>().contains(handle));
        let pin = app
            .world()
            .resource::<AssetServer>()
            .acquire_lease(AssetProductRef::primary(id));
        app.update().unwrap();
        assert!(app.world().resource::<Assets<Text>>().contains(handle));
        drop(pin);
        if replace {
            app.world_mut()
                .unwrap()
                .resource_mut::<Assets<Text>>()
                .insert(handle, Text(vec![42]));
        }
        app.update().unwrap();
        assert_eq!(
            app.world().resource::<Assets<Text>>().contains(handle),
            replace
        );
        drop(pressure);
        app.update().unwrap();
        assert_eq!(
            app.world().resource::<AssetServer>().residency_policy(),
            baseline
        );
        assert_eq!(hits.load(Ordering::Relaxed), 1);
        if !replace {
            assert_eq!(
                load_asset_sync::<Text>(app.world_mut().unwrap(), id).unwrap(),
                handle
            );
            assert_eq!(hits.load(Ordering::Relaxed), 2);
        }
    }
}

#[test]
fn real_dispatch_uses_fifo_within_priority_even_when_handles_are_reversed() {
    use nara_asset::{AssetProductRef, IoLimits, IoPriority::*};
    let mut memory = MemoryAssetSource::new();
    memory
        .insert(&asset_id_path(DEPENDENCY.parse().unwrap()), b" world")
        .unwrap();
    let ids: Vec<_> = (3..=7)
        .map(|n| format!("0193a100-1111-7000-8000-{n:012}").parse().unwrap())
        .collect();
    for &id in &ids {
        memory.insert(&asset_id_path(id), b"hello").unwrap();
    }
    let (mut app, hits) = app(RuntimeAssetSource::from_memory(
        RuntimeAssetMode::Source,
        memory,
    ));
    let mut server = app.world_mut().unwrap().resource_mut::<AssetServer>();
    server.set_io_limits(IoLimits {
        max_in_flight_reads: 1,
        max_in_flight_bytes: 100,
    });
    for &id in ids.iter().rev() {
        server
            .reserve_product::<Text>(AssetProductRef::primary(id))
            .unwrap();
    }
    let handles: Vec<_> = ids
        .into_iter()
        .zip([Low, Normal, High, Critical, Critical])
        .map(|(id, priority)| {
            server
                .load_product_with_priority::<Text>(AssetProductRef::primary(id), priority)
                .unwrap()
        })
        .collect();
    // Join each selected decode before advancing the epoch, independent of worker speed.
    for (step, index) in [3, 4, 2, 1, 0].into_iter().enumerate() {
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(
            app.world()
                .resource::<AssetServer>()
                .io_scheduler_stats()
                .queued_requests,
            4 - step
        );
        let id = app
            .world()
            .resource::<AssetServer>()
            .stable_id(handles[index].id())
            .unwrap();
        assert_eq!(
            load_asset_sync::<Text>(app.world_mut().unwrap(), id).unwrap(),
            handles[index]
        );
    }
    let order: Vec<_> = app
        .world()
        .resource::<AssetEvents>()
        .iter()
        .map(|event| event.id())
        .collect();
    assert_eq!(
        order,
        [
            handles[3].id(),
            handles[4].id(),
            handles[2].id(),
            handles[1].id(),
            handles[0].id()
        ]
    );
    assert_eq!(hits.load(Ordering::Relaxed), 5);
}

#[test]
fn synchronous_admission_failure_reaches_the_waiting_managed_ticket() {
    use nara_asset::{AssetRequestStatus, AssetRequests, IoLimits};
    let (mut app, hits) = app(memory(b"hello"));
    let id = MAIN.parse().unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<AssetServer>().set_io_limits(IoLimits {
        max_in_flight_reads: 1,
        max_in_flight_bytes: 4,
    });
    let ticket = world.resource_mut::<AssetRequests>().request::<Text>(id);
    app.update().unwrap();
    assert!(matches!(
        load_asset_sync::<Text>(app.world_mut().unwrap(), id),
        Err(AssetLoadError::IoAdmission {
            estimated_bytes: 5,
            ..
        })
    ));
    app.update().unwrap();
    assert!(matches!(ticket.status(), AssetRequestStatus::Failed(err)
        if matches!(*err.source, AssetLoadError::IoAdmission { estimated_bytes: 5, .. })));
    assert_eq!(hits.load(Ordering::Relaxed), 0);
    assert_eq!(
        app.world()
            .resource::<AssetServer>()
            .io_scheduler_stats()
            .rejected_requests,
        1
    );
}

#[test]
fn elevated_pressure_uses_lru_and_preserves_same_frame_cache_hits() {
    use nara_asset::{AssetProductRef, AssetResidencyPolicy, MemoryLedgerResource};
    use nara_core::{MemoryCeilingProfile, MemoryDomain, MemoryLedger};
    let first = MAIN.parse().unwrap();
    let second = "0193a100-1111-7000-8000-000000000003".parse().unwrap();
    let mut source = files(b"hello");
    source.insert(&asset_id_path(second), b"other").unwrap();
    let (mut app, hits) = app(RuntimeAssetSource::from_memory(
        RuntimeAssetMode::Source,
        source,
    ));
    let baseline = AssetResidencyPolicy {
        bytes: None,
        count: Some((4, 4)),
        grace_frames: 0,
    };
    app.world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .set_residency_policy(baseline);
    let a = load_asset_sync::<Text>(app.world_mut().unwrap(), first).unwrap();
    app.update().unwrap();
    let b = load_asset_sync::<Text>(app.world_mut().unwrap(), second).unwrap();
    app.update().unwrap();
    assert!(app.world().resource::<Assets<Text>>().contains(a));
    let ledger = MemoryLedger::new(MemoryCeilingProfile::MinimalTest);
    let _pressure = ledger
        .try_reserve(MemoryDomain::CpuAudioPcm, 50 << 20)
        .unwrap();
    app.insert_resource(MemoryLedgerResource::new(ledger))
        .unwrap();
    app.world_mut()
        .unwrap()
        .resource_scope(|world, mut server: nara_ecs::Mut<AssetServer>| {
            assert_eq!(
                server
                    .get_or_load_product(
                        AssetProductRef::primary(first),
                        world.get_resource::<Assets<Text>>(),
                        world.get_resource::<AssetStates>()
                    )
                    .unwrap(),
                a
            );
        });
    for _ in 0..4 {
        app.update().unwrap();
        let assets = app.world().resource::<Assets<Text>>();
        assert!(assets.contains(a));
        assert!(!assets.contains(b));
    }
    assert_eq!(hits.load(Ordering::Relaxed), 2);
}

#[test]
fn embedded_dependency_extends_the_root_byte_charge_without_another_slot() {
    for limit in [5, 11] {
        let (mut app, _) = app(memory(b"hello"));
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<AssetServer>()
            .set_io_limits(nara_asset::IoLimits {
                max_in_flight_reads: 1,
                max_in_flight_bytes: limit,
            });
        let result = load_asset_sync::<Text>(world, MAIN.parse().unwrap());
        if limit == 5 {
            assert!(matches!(
                result,
                Err(AssetLoadError::IoAdmission {
                    estimated_bytes: 11,
                    ..
                })
            ));
        } else {
            assert_eq!(
                world
                    .resource::<Assets<Text>>()
                    .get(result.unwrap())
                    .unwrap()
                    .0,
                b"hello world"
            );
        }
        let stats = world.resource::<AssetServer>().io_scheduler_stats();
        assert_eq!((stats.in_flight_reads, stats.in_flight_bytes), (0, 0));
    }
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
#[test]
fn dropped_managed_worker_cannot_publish_or_restart_on_remount() {
    use nara_asset::{AssetProductRef, AssetRequests};
    let (mut app, hits) = app(memory(b"hello"));
    let key = AssetProductRef::primary(MAIN.parse().unwrap());
    let ticket = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetRequests>()
        .request_product::<Text>(key);
    app.update().unwrap();
    app.update().unwrap();
    let handle = app
        .world()
        .resource::<AssetServer>()
        .get_product_handle::<Text>(key)
        .unwrap();
    assert_eq!(
        app.world()
            .resource::<AssetStates>()
            .state(handle.id())
            .unwrap()
            .load_state(),
        &LoadState::Loading
    );
    drop(ticket);
    app.set_asset_source(memory(b"changed")).unwrap();
    app.update().unwrap();
    let server = app.world().resource::<AssetServer>();
    assert_eq!(server.io_scheduler_stats().queued_requests, 0);
    assert!(
        app.world()
            .resource::<AssetStates>()
            .state(handle.id())
            .is_none()
    );
    assert!(!app.world().resource::<Assets<Text>>().contains(handle));
    assert!(hits.load(Ordering::Relaxed) <= 1);
}

#[test]
fn typed_residency_includes_embedded_payload_bytes() {
    let (mut app, _) = app(memory(b"hello"));
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<AssetServer>()
        .set_residency_policy(nara_asset::AssetResidencyPolicy {
            bytes: Some((10, 5)),
            count: None,
            grace_frames: 0,
        });
    let handle = load_asset_sync::<Text>(world, MAIN.parse().unwrap()).unwrap();
    app.update().unwrap();
    app.update().unwrap();
    assert!(!app.world().resource::<Assets<Text>>().contains(handle));
}

#[test]
fn claimed_typed_residency_defers_eviction_to_domain_governor() {
    use nara_asset::MemoryLedgerResource;
    use nara_core::{MemoryCeilingProfile, MemoryDomain, MemoryLedger};
    let first = MAIN.parse().unwrap();
    let second = "0193a100-1111-7000-8000-000000000004".parse().unwrap();
    let mut source = files(b"hello");
    source.insert(&asset_id_path(second), b"world").unwrap();
    let (mut app, _) = app(RuntimeAssetSource::from_memory(
        RuntimeAssetMode::Source,
        source,
    ));
    let before = load_asset_sync::<Text>(app.world_mut().unwrap(), first).unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .claim_typed_residency::<Text>();
    let after = load_asset_sync::<Text>(app.world_mut().unwrap(), second).unwrap();
    let ledger = MemoryLedger::new(MemoryCeilingProfile::MinimalTest);
    let _critical = ledger.record_unbounded(MemoryDomain::CpuAudioPcm, 64 << 20);
    app.insert_resource(MemoryLedgerResource::new(ledger))
        .unwrap();
    for _ in 0..4 {
        app.update().unwrap();
    }
    let assets = app.world().resource::<Assets<Text>>();
    assert!(assets.contains(before));
    assert!(assets.contains(after));
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
#[test]
fn transient_io_busy_requeues_and_succeeds_without_rejection_once_sibling_releases() {
    use std::sync::{Condvar, Mutex};

    let id_a: nara_core::AssetId = "0193a100-1111-7000-8000-000000000101".parse().unwrap();
    let id_b: nara_core::AssetId = "0193a100-1111-7000-8000-000000000102".parse().unwrap();
    let id_dep: nara_core::AssetId = "0193a100-1111-7000-8000-000000000103".parse().unwrap();

    let mut source = MemoryAssetSource::new();
    source.insert(&asset_id_path(id_a), b"aaaaaa").unwrap();
    source.insert(&asset_id_path(id_b), b"bb").unwrap();
    source.insert(&asset_id_path(id_dep), b"ccccc").unwrap();

    let a_entered = Arc::new((Mutex::new(false), Condvar::new()));
    let a_release = Arc::new((Mutex::new(false), Condvar::new()));
    let b_busy_hits = Arc::new(AtomicUsize::new(0));

    struct BarrierLoader {
        id_a: nara_core::AssetId,
        id_b: nara_core::AssetId,
        id_dep: nara_core::AssetId,
        a_entered: Arc<(Mutex<bool>, Condvar)>,
        a_release: Arc<(Mutex<bool>, Condvar)>,
        b_busy_hits: Arc<AtomicUsize>,
    }

    impl AssetLoader for BarrierLoader {
        type Asset = Text;
        type Error = AssetLoadError;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            None
        }

        fn load(
            &self,
            bytes: &[u8],
            context: &mut AssetLoadContext<'_>,
        ) -> Result<Text, AssetLoadError> {
            if context.id() == self.id_a {
                {
                    let mut entered = self.a_entered.0.lock().unwrap();
                    *entered = true;
                    self.a_entered.1.notify_all();
                }
                let mut released = self.a_release.0.lock().unwrap();
                let deadline = Instant::now() + Duration::from_secs(15);
                while !*released {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    assert!(!remaining.is_zero(), "timed out waiting to release task A");
                    let (guard, _) = self.a_release.1.wait_timeout(released, remaining).unwrap();
                    released = guard;
                }
                return Ok(Text(bytes.to_vec()));
            }
            assert_eq!(context.id(), self.id_b);
            match context.read_dependency(self.id_dep, None) {
                Ok(dep) => Ok(Text([bytes, dep.as_slice()].concat())),
                Err(error) => {
                    if matches!(error, AssetLoadError::IoBusy { .. }) {
                        self.b_busy_hits.fetch_add(1, Ordering::AcqRel);
                    }
                    Err(error)
                }
            }
        }
    }

    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory(
        RuntimeAssetMode::Source,
        source,
    ))
    .unwrap();
    app.register_asset_loader(BarrierLoader {
        id_a,
        id_b,
        id_dep,
        a_entered: Arc::clone(&a_entered),
        a_release: Arc::clone(&a_release),
        b_busy_hits: Arc::clone(&b_busy_hits),
    })
    .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .set_io_limits(nara_asset::IoLimits {
            max_in_flight_reads: 2,
            max_in_flight_bytes: 10,
        });

    let handle_a = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .load_id::<Text>(id_a)
        .unwrap();
    let handle_b = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .load_id::<Text>(id_b)
        .unwrap();

    // First update admits A (6 bytes) and B (2 bytes) concurrently (8 <= 10).
    app.update().unwrap();

    // Wait for A to reach its barrier and B to encounter transient IoBusy (total 7 <= 10, free 2 < 5).
    {
        let mut entered = a_entered.0.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while !*entered {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "task A never entered loader");
            let (guard, _) = a_entered.1.wait_timeout(entered, remaining).unwrap();
            entered = guard;
        }
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    while b_busy_hits.load(Ordering::Acquire) == 0
        || app
            .world()
            .resource::<AssetServer>()
            .io_scheduler_stats()
            .in_flight_reads
            > 1
    {
        assert!(
            Instant::now() < deadline,
            "task B never hit transient IoBusy"
        );
        std::thread::yield_now();
    }

    // Pumping updates while A still holds 6 bytes must re-queue B without failing or rejecting.
    app.update().unwrap();
    assert_eq!(
        app.world()
            .resource::<AssetServer>()
            .io_scheduler_stats()
            .rejected_requests,
        0
    );
    assert_eq!(
        app.world()
            .resource::<AssetStates>()
            .state(handle_b.id())
            .unwrap()
            .load_state(),
        &LoadState::Loading
    );
    assert!(
        app.world()
            .resource::<AssetStates>()
            .load_error(handle_b.id())
            .is_none()
    );

    // Release task A; both A and B must now complete cleanly without rejection.
    {
        let mut released = a_release.0.lock().unwrap();
        *released = true;
        a_release.1.notify_all();
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        app.update().unwrap();
        let states = app.world().resource::<AssetStates>();
        let a_ready = matches!(
            states.state(handle_a.id()).map(|s| s.load_state()),
            Some(LoadState::Loaded)
        );
        let b_ready = matches!(
            states.state(handle_b.id()).map(|s| s.load_state()),
            Some(LoadState::Loaded)
        );
        if a_ready && b_ready {
            break;
        }
        assert!(Instant::now() < deadline, "tasks A and B did not finish");
        std::thread::yield_now();
    }

    let assets = app.world().resource::<Assets<Text>>();
    assert_eq!(assets.get(handle_a).unwrap().0, b"aaaaaa");
    assert_eq!(assets.get(handle_b).unwrap().0, b"bbccccc");
    let stats = app.world().resource::<AssetServer>().io_scheduler_stats();
    assert_eq!(stats.rejected_requests, 0);
    assert_eq!((stats.in_flight_reads, stats.in_flight_bytes), (0, 0));
    assert!(b_busy_hits.load(Ordering::Acquire) >= 1);
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
#[test]
fn stale_io_busy_and_not_resident_do_not_misclassify_subsequent_permanent_errors() {
    use std::sync::{Condvar, Mutex};

    #[derive(Debug)]
    struct ErasedError(String);
    impl std::fmt::Display for ErasedError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.0)
        }
    }
    impl std::error::Error for ErasedError {}

    #[derive(Debug)]
    enum LoaderFailure {
        Erased(ErasedError),
        Explicit(AssetLoadError),
    }
    impl std::fmt::Display for LoaderFailure {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Erased(error) => error.fmt(f),
                Self::Explicit(error) => error.fmt(f),
            }
        }
    }
    impl std::error::Error for LoaderFailure {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            match self {
                Self::Erased(_) => None,
                Self::Explicit(error) => Some(error),
            }
        }
    }

    struct ColdAndMemoryBackend {
        inner: RuntimeAssetSource,
        cold: nara_core::AssetId,
    }
    impl nara_asset::RuntimeAssetBackend for ColdAndMemoryBackend {
        fn mode(&self) -> RuntimeAssetMode {
            RuntimeAssetMode::Source
        }
        fn estimated_read_bytes(&self, reference: nara_asset::AssetProductRef) -> Option<u64> {
            if reference.source_id() == self.cold {
                return Some(2);
            }
            self.inner.backend().estimated_read_bytes(reference)
        }
        fn read_asset(
            &self,
            id: nara_core::AssetId,
            expected: Option<NpakEntryKind>,
        ) -> Result<Vec<u8>, AssetLoadError> {
            if id == self.cold {
                return Err(AssetLoadError::NotResident {
                    reference: nara_asset::AssetProductRef::primary(id),
                });
            }
            self.inner.backend().read_asset(id, expected)
        }
        fn read_resident(
            &self,
            reference: nara_asset::AssetProductRef,
            expected: Option<NpakEntryKind>,
        ) -> Result<nara_asset::RuntimeAssetPayload, AssetLoadError> {
            let bytes = self.read_asset(reference.source_id(), expected)?;
            Ok(nara_asset::RuntimeAssetPayload {
                mode: RuntimeAssetMode::Source,
                bytes,
                dependencies: Vec::new(),
                dependency_edges: Vec::new(),
            })
        }
        fn validate_product_kind(
            &self,
            _: nara_asset::AssetProductRef,
            _: NpakEntryKind,
        ) -> Result<(), AssetError> {
            Ok(())
        }
    }

    struct ChildRecoversLoader {
        cold: nara_core::AssetId,
    }
    impl AssetLoader for ChildRecoversLoader {
        type Asset = Vec<u8>;
        type Error = ErasedError;
        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            None
        }
        fn load(
            &self,
            bytes: &[u8],
            context: &mut AssetLoadContext<'_>,
        ) -> Result<Vec<u8>, ErasedError> {
            let _ = context.read_dependency(self.cold, None);
            Ok(bytes.to_vec())
        }
    }

    struct StaleTransientLoader {
        id_holder: nara_core::AssetId,
        id_busy_then_erased_admission: nara_core::AssetId,
        id_busy_then_ok_then_decode: nara_core::AssetId,
        id_not_resident_then_explicit_admission: nara_core::AssetId,
        id_not_resident_then_validate_then_decode: nara_core::AssetId,
        id_child_ok_then_decode: nara_core::AssetId,
        id_genuine_erased_busy: nara_core::AssetId,
        id_dep_busy: nara_core::AssetId,
        id_dep_oversized: nara_core::AssetId,
        id_dep_tiny: nara_core::AssetId,
        id_cold: nara_core::AssetId,
        holder_entered: Arc<(Mutex<bool>, Condvar)>,
        holder_release: Arc<(Mutex<bool>, Condvar)>,
    }

    impl AssetLoader for StaleTransientLoader {
        type Asset = Text;
        type Error = LoaderFailure;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            None
        }

        fn load(
            &self,
            bytes: &[u8],
            context: &mut AssetLoadContext<'_>,
        ) -> Result<Text, LoaderFailure> {
            let id = context.id();
            if id == self.id_holder {
                {
                    let mut entered = self.holder_entered.0.lock().unwrap();
                    *entered = true;
                    self.holder_entered.1.notify_all();
                }
                let mut released = self.holder_release.0.lock().unwrap();
                let deadline = Instant::now() + Duration::from_secs(15);
                while !*released {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    assert!(!remaining.is_zero(), "timed out waiting to release holder");
                    let (guard, _) = self
                        .holder_release
                        .1
                        .wait_timeout(released, remaining)
                        .unwrap();
                    released = guard;
                }
                return Ok(Text(bytes.to_vec()));
            }
            if id == self.id_busy_then_erased_admission {
                // First hit transient IoBusy (2 + 5 = 7 <= 10, free = 2 < 5).
                assert!(matches!(
                    context.read_dependency(self.id_dep_busy, None),
                    Err(AssetLoadError::IoBusy { .. })
                ));
                // Then hit permanent IoAdmission (2 + 12 = 14 > 10) and erase it to a string.
                let err = context
                    .read_dependency(self.id_dep_oversized, None)
                    .unwrap_err();
                assert!(matches!(err, AssetLoadError::IoAdmission { .. }));
                return Err(LoaderFailure::Erased(ErasedError(err.to_string())));
            }
            if id == self.id_busy_then_ok_then_decode {
                assert!(matches!(
                    context.read_dependency(self.id_dep_busy, None),
                    Err(AssetLoadError::IoBusy { .. })
                ));
                // Subsequent successful read must clear stale IoBusy.
                let _ = context
                    .read_dependency(self.id_dep_tiny, None)
                    .expect("tiny dep should fit");
                return Err(LoaderFailure::Erased(ErasedError("corrupt payload".into())));
            }
            if id == self.id_not_resident_then_explicit_admission {
                assert!(matches!(
                    context.read_dependency(self.id_cold, None),
                    Err(AssetLoadError::NotResident { .. })
                ));
                // Directly returning explicit IoAdmission without another context call must win.
                return Err(LoaderFailure::Explicit(AssetLoadError::IoAdmission {
                    reference: nara_asset::AssetProductRef::primary(self.id_dep_oversized),
                    estimated_bytes: 99,
                    limits: nara_asset::IoLimits {
                        max_in_flight_reads: 2,
                        max_in_flight_bytes: 10,
                    },
                }));
            }
            if id == self.id_not_resident_then_validate_then_decode {
                assert!(matches!(
                    context.read_dependency(self.id_cold, None),
                    Err(AssetLoadError::NotResident { .. })
                ));
                context
                    .validate_dependency_kind(self.id_dep_tiny, NpakEntryKind::Raw)
                    .unwrap();
                return Err(LoaderFailure::Erased(ErasedError(
                    "permanent decode error after validate".into(),
                )));
            }
            if id == self.id_child_ok_then_decode {
                let child = ChildRecoversLoader { cold: self.id_cold };
                let _ = context
                    .decode_product_dependency(
                        nara_asset::AssetProductRef::primary(self.id_dep_tiny),
                        &child,
                    )
                    .unwrap();
                return Err(LoaderFailure::Erased(ErasedError(
                    "parent failed after child recovered from NotResident".into(),
                )));
            }
            if id == self.id_genuine_erased_busy {
                return match context.read_dependency(self.id_dep_busy, None) {
                    Ok(dep) => Ok(Text([bytes, dep.as_slice()].concat())),
                    Err(err) => Err(LoaderFailure::Erased(ErasedError(err.to_string()))),
                };
            }
            Ok(Text(bytes.to_vec()))
        }
    }

    let id_holder: nara_core::AssetId = "0193a100-1111-7000-8000-000000000201".parse().unwrap();
    let id_busy_then_erased_admission: nara_core::AssetId =
        "0193a100-1111-7000-8000-000000000202".parse().unwrap();
    let id_busy_then_ok_then_decode: nara_core::AssetId =
        "0193a100-1111-7000-8000-000000000203".parse().unwrap();
    let id_not_resident_then_explicit_admission: nara_core::AssetId =
        "0193a100-1111-7000-8000-000000000204".parse().unwrap();
    let id_not_resident_then_validate_then_decode: nara_core::AssetId =
        "0193a100-1111-7000-8000-000000000205".parse().unwrap();
    let id_child_ok_then_decode: nara_core::AssetId =
        "0193a100-1111-7000-8000-000000000206".parse().unwrap();
    let id_genuine_erased_busy: nara_core::AssetId =
        "0193a100-1111-7000-8000-000000000207".parse().unwrap();
    let id_dep_busy: nara_core::AssetId = "0193a100-1111-7000-8000-000000000208".parse().unwrap();
    let id_dep_oversized: nara_core::AssetId =
        "0193a100-1111-7000-8000-000000000209".parse().unwrap();
    let id_dep_tiny: nara_core::AssetId = "0193a100-1111-7000-8000-00000000020a".parse().unwrap();
    let id_cold: nara_core::AssetId = "0193a100-1111-7000-8000-00000000020b".parse().unwrap();

    let mut mem = MemoryAssetSource::new();
    mem.insert(&asset_id_path(id_holder), b"hhhhhh").unwrap(); // 6 bytes
    mem.insert(&asset_id_path(id_busy_then_erased_admission), b"aa")
        .unwrap(); // 2 bytes
    mem.insert(&asset_id_path(id_busy_then_ok_then_decode), b"bb")
        .unwrap(); // 2 bytes
    mem.insert(
        &asset_id_path(id_not_resident_then_explicit_admission),
        b"cc",
    )
    .unwrap();
    mem.insert(
        &asset_id_path(id_not_resident_then_validate_then_decode),
        b"dd",
    )
    .unwrap();
    mem.insert(&asset_id_path(id_child_ok_then_decode), b"ee")
        .unwrap();
    mem.insert(&asset_id_path(id_genuine_erased_busy), b"ff")
        .unwrap();
    mem.insert(&asset_id_path(id_dep_busy), b"55555").unwrap(); // 5 bytes
    mem.insert(&asset_id_path(id_dep_oversized), b"123456789012")
        .unwrap(); // 12 bytes
    mem.insert(&asset_id_path(id_dep_tiny), b"t").unwrap(); // 1 byte

    let holder_entered = Arc::new((Mutex::new(false), Condvar::new()));
    let holder_release = Arc::new((Mutex::new(false), Condvar::new()));

    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.set_asset_source(RuntimeAssetSource::new(ColdAndMemoryBackend {
        inner: RuntimeAssetSource::from_memory(RuntimeAssetMode::Source, mem),
        cold: id_cold,
    }))
    .unwrap();
    app.register_asset_loader(StaleTransientLoader {
        id_holder,
        id_busy_then_erased_admission,
        id_busy_then_ok_then_decode,
        id_not_resident_then_explicit_admission,
        id_not_resident_then_validate_then_decode,
        id_child_ok_then_decode,
        id_genuine_erased_busy,
        id_dep_busy,
        id_dep_oversized,
        id_dep_tiny,
        id_cold,
        holder_entered: Arc::clone(&holder_entered),
        holder_release: Arc::clone(&holder_release),
    })
    .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .set_io_limits(nara_asset::IoLimits {
            max_in_flight_reads: 2,
            max_in_flight_bytes: 10,
        });

    // Park holder holding 6 of 10 bytes.
    let holder_handle = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .load_id::<Text>(id_holder)
        .unwrap();
    app.update().unwrap();
    {
        let mut entered = holder_entered.0.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while !*entered {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "holder never entered loader");
            let (guard, _) = holder_entered.1.wait_timeout(entered, remaining).unwrap();
            entered = guard;
        }
    }

    // 1. Stale IoBusy followed by string-erased IoAdmission -> permanent Decode (not IoBusy).
    let h1 = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .load_id::<Text>(id_busy_then_erased_admission)
        .unwrap();
    update_until_settled(&mut app, h1);
    assert!(matches!(
        app.world()
            .resource::<AssetStates>()
            .state(h1.id())
            .unwrap()
            .load_state(),
        LoadState::Failed { .. }
    ));
    assert!(matches!(
        app.world()
            .resource::<AssetStates>()
            .load_error(h1.id())
            .as_deref(),
        Some(AssetLoadError::Decode { .. })
    ));

    // 2. Stale IoBusy followed by successful dep read + genuine Decode -> permanent Decode.
    let h2 = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .load_id::<Text>(id_busy_then_ok_then_decode)
        .unwrap();
    update_until_settled(&mut app, h2);
    assert!(matches!(
        app.world()
            .resource::<AssetStates>()
            .load_error(h2.id())
            .as_deref(),
        Some(AssetLoadError::Decode { .. })
    ));

    // 3. Stale NotResident followed by explicit IoAdmission -> IoAdmission wins over NotResident.
    let h3 = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .load_id::<Text>(id_not_resident_then_explicit_admission)
        .unwrap();
    update_until_settled(&mut app, h3);
    assert!(matches!(
        app.world()
            .resource::<AssetStates>()
            .state(h3.id())
            .unwrap()
            .load_state(),
        LoadState::Failed { .. }
    ));
    assert!(matches!(
        app.world()
            .resource::<AssetStates>()
            .load_error(h3.id())
            .as_deref(),
        Some(AssetLoadError::IoAdmission {
            estimated_bytes: 99,
            ..
        })
    ));

    // 4. Stale NotResident cleared by validate_dependency_kind -> permanent Decode.
    let h4 = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .load_id::<Text>(id_not_resident_then_validate_then_decode)
        .unwrap();
    update_until_settled(&mut app, h4);
    assert!(matches!(
        app.world()
            .resource::<AssetStates>()
            .load_error(h4.id())
            .as_deref(),
        Some(AssetLoadError::Decode { .. })
    ));

    // 5. Stale NotResident inside nested decode_product_dependency cleared on Ok exit -> Decode.
    let h5 = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .load_id::<Text>(id_child_ok_then_decode)
        .unwrap();
    update_until_settled(&mut app, h5);
    assert!(matches!(
        app.world()
            .resource::<AssetStates>()
            .load_error(h5.id())
            .as_deref(),
        Some(AssetLoadError::Decode { .. })
    ));

    // 6. Positive control: string-erased genuine IoBusy is still retried and succeeds after release.
    let h6 = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .load_id::<Text>(id_genuine_erased_busy)
        .unwrap();
    app.update().unwrap();
    {
        let mut released = holder_release.0.lock().unwrap();
        *released = true;
        holder_release.1.notify_all();
    }
    update_until_settled(&mut app, holder_handle);
    update_until_settled(&mut app, h6);
    assert_eq!(
        app.world().resource::<Assets<Text>>().get(h6).unwrap().0,
        b"ff55555"
    );
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
#[test]
fn symmetric_io_busy_requeue_avoids_livelock_with_min_admit_bytes() {
    use std::sync::{Condvar, Mutex};

    let id_a: nara_core::AssetId = "0193a100-1111-7000-8000-000000000301".parse().unwrap();
    let id_b: nara_core::AssetId = "0193a100-1111-7000-8000-000000000302".parse().unwrap();
    let dep_a: nara_core::AssetId = "0193a100-1111-7000-8000-000000000303".parse().unwrap();
    let dep_b: nara_core::AssetId = "0193a100-1111-7000-8000-000000000304".parse().unwrap();

    let mut source = MemoryAssetSource::new();
    source.insert(&asset_id_path(id_a), b"aaaaa").unwrap();
    source.insert(&asset_id_path(id_b), b"bbbbb").unwrap();
    source.insert(&asset_id_path(dep_a), b"11111").unwrap();
    source.insert(&asset_id_path(dep_b), b"22222").unwrap();

    // Synchronize both assets before AND after their first dependency read so both still hold
    // 5/10 bytes when each calls read_dependency and both deterministically hit IoBusy (total=10).
    let before_dep = Arc::new((Mutex::new(0usize), Condvar::new()));
    let after_dep = Arc::new((Mutex::new(0usize), Condvar::new()));
    let a_attempts = Arc::new(AtomicUsize::new(0));
    let b_attempts = Arc::new(AtomicUsize::new(0));

    fn wait_pair(gate: &(Mutex<usize>, Condvar), label: &str) {
        let mut arrived = gate.0.lock().unwrap();
        *arrived += 1;
        if *arrived == 2 {
            gate.1.notify_all();
        } else {
            let deadline = Instant::now() + Duration::from_secs(15);
            while *arrived < 2 {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "timed out waiting for {label}");
                let (guard, _) = gate.1.wait_timeout(arrived, remaining).unwrap();
                arrived = guard;
            }
        }
    }

    struct SymmetricLoader {
        id_a: nara_core::AssetId,
        id_b: nara_core::AssetId,
        dep_a: nara_core::AssetId,
        dep_b: nara_core::AssetId,
        before_dep: Arc<(Mutex<usize>, Condvar)>,
        after_dep: Arc<(Mutex<usize>, Condvar)>,
        a_attempts: Arc<AtomicUsize>,
        b_attempts: Arc<AtomicUsize>,
    }

    impl AssetLoader for SymmetricLoader {
        type Asset = Text;
        type Error = AssetLoadError;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            None
        }

        fn load(
            &self,
            bytes: &[u8],
            context: &mut AssetLoadContext<'_>,
        ) -> Result<Text, AssetLoadError> {
            let (dep, attempt) = if context.id() == self.id_a {
                (self.dep_a, self.a_attempts.fetch_add(1, Ordering::AcqRel))
            } else {
                assert_eq!(context.id(), self.id_b);
                (self.dep_b, self.b_attempts.fetch_add(1, Ordering::AcqRel))
            };
            if attempt == 0 {
                wait_pair(&self.before_dep, "symmetric pre-dep rendezvous");
            }
            let dep_result = context.read_dependency(dep, None);
            if attempt == 0 {
                assert!(
                    matches!(dep_result, Err(AssetLoadError::IoBusy { .. })),
                    "both symmetric assets must hit IoBusy on attempt 0"
                );
                wait_pair(&self.after_dep, "symmetric post-dep rendezvous");
            }
            let dep_bytes = dep_result?;
            Ok(Text([bytes, dep_bytes.as_slice()].concat()))
        }
    }

    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory(
        RuntimeAssetMode::Source,
        source,
    ))
    .unwrap();
    app.register_asset_loader(SymmetricLoader {
        id_a,
        id_b,
        dep_a,
        dep_b,
        before_dep,
        after_dep,
        a_attempts: Arc::clone(&a_attempts),
        b_attempts: Arc::clone(&b_attempts),
    })
    .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .set_io_limits(nara_asset::IoLimits {
            max_in_flight_reads: 2,
            max_in_flight_bytes: 10,
        });

    let handle_a = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .load_id::<Text>(id_a)
        .unwrap();
    let handle_b = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .load_id::<Text>(id_b)
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        app.update().unwrap();
        let states = app.world().resource::<AssetStates>();
        let a_ready = matches!(
            states.state(handle_a.id()).map(|s| s.load_state()),
            Some(LoadState::Loaded)
        );
        let b_ready = matches!(
            states.state(handle_b.id()).map(|s| s.load_state()),
            Some(LoadState::Loaded)
        );
        if a_ready && b_ready {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "symmetric assets livelocked (a_attempts={}, b_attempts={})",
            a_attempts.load(Ordering::Acquire),
            b_attempts.load(Ordering::Acquire),
        );
        std::thread::yield_now();
    }

    let assets = app.world().resource::<Assets<Text>>();
    assert_eq!(assets.get(handle_a).unwrap().0, b"aaaaa11111");
    assert_eq!(assets.get(handle_b).unwrap().0, b"bbbbb22222");
    assert_eq!(a_attempts.load(Ordering::Acquire), 2);
    assert_eq!(b_attempts.load(Ordering::Acquire), 2);
    let stats = app.world().resource::<AssetServer>().io_scheduler_stats();
    assert_eq!(stats.rejected_requests, 0);
    assert_eq!((stats.in_flight_reads, stats.in_flight_bytes), (0, 0));
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
#[test]
fn io_busy_records_min_admit_bytes_preventing_root_thrash_and_starvation() {
    use std::sync::{Condvar, Mutex};

    let id_a: nara_core::AssetId = "0193a100-1111-7000-8000-000000000401".parse().unwrap();
    let id_b: nara_core::AssetId = "0193a100-1111-7000-8000-000000000402".parse().unwrap();
    let id_dep: nara_core::AssetId = "0193a100-1111-7000-8000-000000000403".parse().unwrap();
    let id_low: nara_core::AssetId = "0193a100-1111-7000-8000-000000000404".parse().unwrap();

    let mut mem = MemoryAssetSource::new();
    mem.insert(&asset_id_path(id_a), b"aaaaaa").unwrap(); // 6 bytes
    mem.insert(&asset_id_path(id_b), b"bb").unwrap(); // 2 bytes
    mem.insert(&asset_id_path(id_dep), b"ccccc").unwrap(); // 5 bytes
    mem.insert(&asset_id_path(id_low), b"ll").unwrap(); // 2 bytes

    let b_root_reads = Arc::new(AtomicUsize::new(0));
    let low_reads = Arc::new(AtomicUsize::new(0));

    struct CountingBackend {
        inner: RuntimeAssetSource,
        id_b: nara_core::AssetId,
        id_low: nara_core::AssetId,
        b_root_reads: Arc<AtomicUsize>,
        low_reads: Arc<AtomicUsize>,
    }

    impl nara_asset::RuntimeAssetBackend for CountingBackend {
        fn mode(&self) -> RuntimeAssetMode {
            RuntimeAssetMode::Source
        }
        fn estimated_read_bytes(&self, reference: nara_asset::AssetProductRef) -> Option<u64> {
            self.inner.backend().estimated_read_bytes(reference)
        }
        fn read_asset(
            &self,
            id: nara_core::AssetId,
            expected: Option<NpakEntryKind>,
        ) -> Result<Vec<u8>, AssetLoadError> {
            if id == self.id_b {
                self.b_root_reads.fetch_add(1, Ordering::AcqRel);
            } else if id == self.id_low {
                self.low_reads.fetch_add(1, Ordering::AcqRel);
            }
            self.inner.backend().read_asset(id, expected)
        }
        fn read_resident(
            &self,
            reference: nara_asset::AssetProductRef,
            expected: Option<NpakEntryKind>,
        ) -> Result<nara_asset::RuntimeAssetPayload, AssetLoadError> {
            let bytes = self.read_asset(reference.source_id(), expected)?;
            Ok(nara_asset::RuntimeAssetPayload {
                mode: RuntimeAssetMode::Source,
                bytes,
                dependencies: Vec::new(),
                dependency_edges: Vec::new(),
            })
        }
    }

    let a_entered = Arc::new((Mutex::new(false), Condvar::new()));
    let a_release = Arc::new((Mutex::new(false), Condvar::new()));
    let b_busy_hits = Arc::new(AtomicUsize::new(0));

    struct BarrierLoader {
        id_a: nara_core::AssetId,
        id_b: nara_core::AssetId,
        id_dep: nara_core::AssetId,
        a_entered: Arc<(Mutex<bool>, Condvar)>,
        a_release: Arc<(Mutex<bool>, Condvar)>,
        b_busy_hits: Arc<AtomicUsize>,
    }

    impl AssetLoader for BarrierLoader {
        type Asset = Text;
        type Error = AssetLoadError;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            None
        }

        fn load(
            &self,
            bytes: &[u8],
            context: &mut AssetLoadContext<'_>,
        ) -> Result<Text, AssetLoadError> {
            if context.id() == self.id_a {
                {
                    let mut entered = self.a_entered.0.lock().unwrap();
                    *entered = true;
                    self.a_entered.1.notify_all();
                }
                let mut released = self.a_release.0.lock().unwrap();
                let deadline = Instant::now() + Duration::from_secs(15);
                while !*released {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    assert!(!remaining.is_zero(), "timed out waiting to release task A");
                    let (guard, _) = self.a_release.1.wait_timeout(released, remaining).unwrap();
                    released = guard;
                }
                return Ok(Text(bytes.to_vec()));
            }
            if context.id() == self.id_b {
                return match context.read_dependency(self.id_dep, None) {
                    Ok(dep) => Ok(Text([bytes, dep.as_slice()].concat())),
                    Err(error) => {
                        if matches!(error, AssetLoadError::IoBusy { .. }) {
                            self.b_busy_hits.fetch_add(1, Ordering::AcqRel);
                        }
                        Err(error)
                    }
                };
            }
            Ok(Text(bytes.to_vec()))
        }
    }

    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.set_asset_source(RuntimeAssetSource::new(CountingBackend {
        inner: RuntimeAssetSource::from_memory(RuntimeAssetMode::Source, mem),
        id_b,
        id_low,
        b_root_reads: Arc::clone(&b_root_reads),
        low_reads: Arc::clone(&low_reads),
    }))
    .unwrap();
    app.register_asset_loader(BarrierLoader {
        id_a,
        id_b,
        id_dep,
        a_entered: Arc::clone(&a_entered),
        a_release: Arc::clone(&a_release),
        b_busy_hits: Arc::clone(&b_busy_hits),
    })
    .unwrap();
    app.world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .set_io_limits(nara_asset::IoLimits {
            max_in_flight_reads: 2,
            max_in_flight_bytes: 10,
        });

    let handle_a = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .load_id::<Text>(id_a)
        .unwrap();
    let handle_b = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .load_id::<Text>(id_b)
        .unwrap();

    // Update 1: admits A (6) and B (2). B discovers total=7, hits IoBusy once, drops its 2-byte permit.
    app.update().unwrap();
    {
        let mut entered = a_entered.0.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while !*entered {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "task A never entered loader");
            let (guard, _) = a_entered.1.wait_timeout(entered, remaining).unwrap();
            entered = guard;
        }
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    while b_busy_hits.load(Ordering::Acquire) == 0
        || app
            .world()
            .resource::<AssetServer>()
            .io_scheduler_stats()
            .in_flight_reads
            > 1
    {
        assert!(Instant::now() < deadline, "task B never hit IoBusy");
        std::thread::yield_now();
    }
    assert_eq!(b_root_reads.load(Ordering::Acquire), 1);

    // Pump 4 updates while A still holds 6 bytes: B must requeue with min_admit_bytes=7,
    // NEVER re-read its root, and engage aged capacity reservation after AGING_INTERVAL ticks.
    for _ in 0..4 {
        app.update().unwrap();
        assert_eq!(
            b_root_reads.load(Ordering::Acquire),
            1,
            "B must not re-read its root while sibling holds 6 of 10 bytes"
        );
    }

    // Enqueue a small Low-priority asset that would fit in the remaining 4 bytes;
    // B's aged reservation must prevent the lower-priority stream from starving B.
    let handle_low = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .load_product_with_priority::<Text>(
            nara_asset::AssetProductRef::primary(id_low),
            nara_asset::IoPriority::Low,
        )
        .unwrap();
    for _ in 0..3 {
        app.update().unwrap();
        assert_eq!(b_root_reads.load(Ordering::Acquire), 1);
        assert_eq!(
            low_reads.load(Ordering::Acquire),
            0,
            "aged reservation for B must block lower-priority requests"
        );
    }

    // Release A: B completes on its single retry, then low-priority completes too.
    {
        let mut released = a_release.0.lock().unwrap();
        *released = true;
        a_release.1.notify_all();
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        app.update().unwrap();
        let states = app.world().resource::<AssetStates>();
        let all_ready = [handle_a, handle_b, handle_low].into_iter().all(|h| {
            matches!(
                states.state(h.id()).map(|s| s.load_state()),
                Some(LoadState::Loaded)
            )
        });
        if all_ready {
            break;
        }
        assert!(Instant::now() < deadline, "tasks did not finish");
        std::thread::yield_now();
    }

    let assets = app.world().resource::<Assets<Text>>();
    assert_eq!(assets.get(handle_a).unwrap().0, b"aaaaaa");
    assert_eq!(assets.get(handle_b).unwrap().0, b"bbccccc");
    assert_eq!(assets.get(handle_low).unwrap().0, b"ll");
    assert_eq!(b_root_reads.load(Ordering::Acquire), 2);
    assert_eq!(b_busy_hits.load(Ordering::Acquire), 1);
    let stats = app.world().resource::<AssetServer>().io_scheduler_stats();
    assert_eq!(stats.rejected_requests, 0);
    assert_eq!((stats.in_flight_reads, stats.in_flight_bytes), (0, 0));
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
#[test]
fn load_product_dependency_sync_drops_pre_admitted_permit_before_joining_worker() {
    use std::sync::{Condvar, Mutex};

    let id_root: nara_core::AssetId = "0193a100-1111-7000-8000-000000000501".parse().unwrap();
    let id_dep: nara_core::AssetId = "0193a100-1111-7000-8000-000000000502".parse().unwrap();

    let mut mem = MemoryAssetSource::new();
    mem.insert(&asset_id_path(id_root), b"rrrr").unwrap(); // 4 bytes
    mem.insert(&asset_id_path(id_dep), b"dddd").unwrap(); // 4 bytes

    struct ImportedLikeBackend(RuntimeAssetSource);
    impl nara_asset::RuntimeAssetBackend for ImportedLikeBackend {
        fn mode(&self) -> RuntimeAssetMode {
            RuntimeAssetMode::Source
        }
        fn import_kind(&self, _: nara_asset::AssetProductRef) -> Option<Option<NpakEntryKind>> {
            Some(Some(NpakEntryKind::Raw))
        }
        fn product_kind(
            &self,
            _: nara_asset::AssetProductRef,
        ) -> Result<Option<NpakEntryKind>, AssetLoadError> {
            Ok(Some(NpakEntryKind::Raw))
        }
        fn validate_product_kind(
            &self,
            _: nara_asset::AssetProductRef,
            _: NpakEntryKind,
        ) -> Result<(), AssetError> {
            Ok(())
        }
        fn estimated_read_bytes(&self, reference: nara_asset::AssetProductRef) -> Option<u64> {
            self.0.backend().estimated_read_bytes(reference)
        }
        fn read_asset(
            &self,
            id: nara_core::AssetId,
            expected: Option<NpakEntryKind>,
        ) -> Result<Vec<u8>, AssetLoadError> {
            self.0.backend().read_asset(id, expected)
        }
        fn read_resident(
            &self,
            reference: nara_asset::AssetProductRef,
            expected: Option<NpakEntryKind>,
        ) -> Result<nara_asset::RuntimeAssetPayload, AssetLoadError> {
            let bytes = self.read_asset(reference.source_id(), expected)?;
            Ok(nara_asset::RuntimeAssetPayload {
                mode: RuntimeAssetMode::Source,
                bytes,
                dependencies: Vec::new(),
                dependency_edges: Vec::new(),
            })
        }
    }

    let entered = Arc::new((Mutex::new(false), Condvar::new()));
    let release = Arc::new((Mutex::new(false), Condvar::new()));

    struct JoinLoader {
        id_dep: nara_core::AssetId,
        entered: Arc<(Mutex<bool>, Condvar)>,
        release: Arc<(Mutex<bool>, Condvar)>,
    }
    impl AssetLoader for JoinLoader {
        type Asset = Text;
        type Error = AssetLoadError;
        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            Some(NpakEntryKind::Raw)
        }
        fn load(
            &self,
            bytes: &[u8],
            context: &mut AssetLoadContext<'_>,
        ) -> Result<Text, AssetLoadError> {
            {
                let mut flag = self.entered.0.lock().unwrap();
                *flag = true;
                self.entered.1.notify_all();
            }
            let mut released = self.release.0.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(15);
            while !*released {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "timed out waiting to release worker");
                let (guard, _) = self.release.1.wait_timeout(released, remaining).unwrap();
                released = guard;
            }
            let dep = context.read_dependency(self.id_dep, Some(NpakEntryKind::Raw))?;
            Ok(Text([bytes, dep.as_slice()].concat()))
        }
    }

    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.set_asset_source(RuntimeAssetSource::new(ImportedLikeBackend(
        RuntimeAssetSource::from_memory(RuntimeAssetMode::Source, mem),
    )))
    .unwrap();
    app.register_asset_loader(JoinLoader {
        id_dep,
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    })
    .unwrap();
    // Exact byte budget for root (4) + dep (4) = 8; holding a duplicate 4-byte permit
    // while joining the worker would cause self-inflicted IoBusy (free = 0 < 4).
    app.world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .set_io_limits(nara_asset::IoLimits {
            max_in_flight_reads: 2,
            max_in_flight_bytes: 8,
        });

    let handle = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .load_id::<Text>(id_root)
        .unwrap();
    app.update().unwrap();
    {
        let mut flag = entered.0.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while !*flag {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "worker never entered loader");
            let (guard, _) = entered.1.wait_timeout(flag, remaining).unwrap();
            flag = guard;
        }
    }

    // Release the worker shortly after load_product_dependency_sync begins blocking on it.
    let releaser = Arc::clone(&release);
    let release_thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        let mut flag = releaser.0.lock().unwrap();
        *flag = true;
        releaser.1.notify_all();
    });

    let synced = nara_asset::load_product_dependency_sync(
        app.world_mut().unwrap(),
        nara_asset::AssetProductRef::primary(id_root),
    )
    .expect("joining worker must release duplicate pre-admitted permit first");
    release_thread.join().unwrap();

    assert_eq!(synced, handle.id());
    assert_eq!(
        app.world()
            .resource::<Assets<Text>>()
            .get(handle)
            .unwrap()
            .0,
        b"rrrrdddd"
    );
    let stats = app.world().resource::<AssetServer>().io_scheduler_stats();
    assert_eq!((stats.in_flight_reads, stats.in_flight_bytes), (0, 0));
}

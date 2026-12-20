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
            "nara.shader-wesl",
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

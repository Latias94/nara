use std::{fs, path::PathBuf};

use super::*;
use crate::{
    AssetEventKind, AssetImporter, AssetPlugin, ImportContext, ImportError, ImportedBundle,
    ImportedProduct, ImporterRegistry,
};

const ENTRY: &str = "0193a100-1111-7000-8000-000000000001";
const COMPANION: &str = "0193a100-1111-7000-8000-000000000002";
const IMPORTER: &str = "test.runtime";

struct BytesLoader;

impl AssetLoader for BytesLoader {
    type Asset = Vec<u8>;
    type Error = io::Error;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        None
    }

    fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Vec<u8>, io::Error> {
        if bytes == b"broken" {
            return Err(io::Error::other("invalid product bytes"));
        }
        Ok(bytes.to_vec())
    }
}

fn project(
    registry: ImporterRegistry,
    bytes: &[u8],
) -> (tempfile::TempDir, PathBuf, RuntimeAssetSource) {
    let directory = tempfile::tempdir().unwrap();
    let assets = directory.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let entry = assets.join("entry.fixture");
    fs::write(&entry, bytes).unwrap();
    fs::write(
        assets.join("entry.fixture.meta"),
        format!(r#"(id: "{ENTRY}", importer: "{IMPORTER}", settings: ())"#),
    )
    .unwrap();
    fs::write(assets.join("companion.bin"), b"external").unwrap();
    fs::write(
        assets.join("companion.bin.meta"),
        format!(r#"(id: "{COMPANION}", importer: "nara.raw", settings: ())"#),
    )
    .unwrap();
    let source = RuntimeAssetSource::from_project_dir_with_importers(
        directory.path(),
        "assets",
        registry,
        "test",
    )
    .unwrap();
    (directory, entry, source)
}

fn compound_registry() -> ImporterRegistry {
    let mut registry = ImporterRegistry::new();
    registry
        .register_adapter(IMPORTER, "1", |bytes, ctx| {
            let mut fields = bytes.splitn(2, |&byte| byte == b'|');
            let primary = fields.next().unwrap_or_default();
            let auxiliary = ctx.named_subproduct("auxiliary")?;
            let subproducts: Vec<_> = fields
                .map(|bytes| {
                    ImportedProduct::new(auxiliary, NpakEntryKind::Raw, bytes.to_vec(), vec![])
                })
                .collect();
            ImportedBundle::new(
                ImportedProduct::new(
                    AssetProductRef::primary(ctx.source_id()),
                    NpakEntryKind::Raw,
                    primary.to_vec(),
                    subproducts
                        .iter()
                        .map(|product| product.reference)
                        .collect(),
                ),
                subproducts,
            )
        })
        .unwrap();
    registry
}

fn app(source: &RuntimeAssetSource, loader: impl AssetLoader) -> App {
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.set_asset_source(source.clone()).unwrap();
    app.register_asset_loader(loader).unwrap();
    app
}

fn load_pair(world: &mut World, source: &RuntimeAssetSource) -> [Handle<Vec<u8>>; 2] {
    let id = ENTRY.parse().unwrap();
    let primary = load_asset_sync(world, id).unwrap();
    let reference = source
        .project_import(AssetProductRef::primary(id))
        .unwrap()
        .unwrap()
        .bundle
        .subproducts()[0]
        .reference;
    [primary, load_asset_product_sync(world, reference).unwrap()]
}

#[test]
fn path_independent_uncached_import_reads_by_id_and_refreshes_unchanged_source() {
    use std::sync::atomic::{AtomicU8, Ordering};

    struct Uncached(AtomicU8);

    impl AssetImporter for Uncached {
        fn id(&self) -> &str {
            IMPORTER
        }

        fn version(&self) -> &str {
            "1"
        }

        fn caches_outputs(&self) -> bool {
            false
        }

        fn uses_source_path(&self) -> bool {
            false
        }

        fn import(&self, _: &[u8], ctx: &ImportContext<'_>) -> Result<ImportedBundle, ImportError> {
            assert!(ctx.source_path().is_none());
            let mut output = ctx.read_source(COMPANION.parse().unwrap())?;
            output.push(b'1' + self.0.fetch_add(1, Ordering::Relaxed));
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                output,
                vec![],
            ))
        }
    }

    let mut registry = ImporterRegistry::new();
    registry.register(Uncached(AtomicU8::new(0))).unwrap();
    let (_directory, _entry, source) = project(registry, b"unchanged");
    let id = ENTRY.parse().unwrap();
    assert_eq!(source.backend().read_asset(id, None).unwrap(), b"external1");
    assert_eq!(source.backend().read_asset(id, None).unwrap(), b"external2");

    let mut app = app(&source, BytesLoader);
    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<Vec<u8>>(world, id).unwrap();
    assert_eq!(
        world.resource::<Assets<Vec<u8>>>().get(handle).unwrap(),
        b"external3"
    );

    for (expected, version) in [(b"external4", 2), (b"external5", 3)] {
        refresh_project_import(world, &source, id).unwrap();
        assert_eq!(
            world.resource::<Assets<Vec<u8>>>().get(handle).unwrap(),
            expected
        );
        assert_eq!(
            world.resource::<AssetStates>().version(handle.id()),
            Some(AssetVersion::from_raw(version))
        );
    }
}

#[test]
fn compound_reload_preserves_both_values_on_decode_failure_and_recovers() {
    let (_directory, entry, source) = project(compound_registry(), b"main-v1|aux-v1");
    let mut app = app(&source, BytesLoader);
    let world = app.world_mut().unwrap();
    let [primary, auxiliary] = load_pair(world, &source);
    let handles = [primary, auxiliary];
    let before = handles.map(|handle| {
        world
            .resource::<AssetStates>()
            .state(handle.id())
            .unwrap()
            .clone()
    });
    world.resource_mut::<AssetEvents>().drain();

    let id = ENTRY.parse().unwrap();
    fs::write(&entry, b"main-v2|broken").unwrap();
    let error = refresh_project_import(world, &source, id).unwrap_err();
    assert!(matches!(&error, AssetLoadError::Decode { .. }));
    let message = error.to_string();
    let assets = world.resource::<Assets<Vec<u8>>>();
    assert_eq!(assets.get(primary).unwrap(), b"main-v1");
    assert_eq!(assets.get(auxiliary).unwrap(), b"aux-v1");
    for (handle, before) in handles.into_iter().zip(before) {
        let states = world.resource::<AssetStates>();
        let after = states.state(handle.id()).unwrap();
        assert_eq!(
            after.load_state(),
            &LoadState::Failed {
                message: message.clone()
            }
        );
        assert_eq!(after.usable_version(), before.usable_version());
        assert_eq!(after.dependencies(), before.dependencies());
        assert_eq!(
            states.published_slot_revision(handle.id()),
            Some(&assets.slot_revision(handle))
        );
    }
    let events = world.resource_mut::<AssetEvents>().drain();
    assert_eq!(events.len(), 2);
    assert!(
        events
            .iter()
            .all(|event| event.kind() == AssetEventKind::ReloadFailed)
    );

    fs::write(&entry, b"main-v3|aux-v3").unwrap();
    refresh_project_import(world, &source, id).unwrap();
    let assets = world.resource::<Assets<Vec<u8>>>();
    assert_eq!(assets.get(primary).unwrap(), b"main-v3");
    assert_eq!(assets.get(auxiliary).unwrap(), b"aux-v3");
    for handle in handles {
        let state = world.resource::<AssetStates>().state(handle.id()).unwrap();
        assert_eq!(state.load_state(), &LoadState::Loaded);
        assert_eq!(state.version(), AssetVersion::from_raw(2));
    }
}

#[test]
fn an_imported_dependency_cannot_publish_only_one_product_of_a_failed_bundle() {
    struct LinkedBytes;

    impl AssetLoader for LinkedBytes {
        type Asset = Vec<u8>;
        type Error = AssetLoadError;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            None
        }

        fn load(
            &self,
            bytes: &[u8],
            ctx: &mut AssetLoadContext<'_>,
        ) -> Result<Vec<u8>, AssetLoadError> {
            if bytes == b"broken" {
                return Err(io::Error::other("invalid product bytes").into());
            }
            let mut bytes = bytes.to_vec();
            if ctx.reference().is_primary() && ctx.id() == ENTRY.parse().unwrap() {
                bytes.extend(
                    ctx.read_dependency(COMPANION.parse().unwrap(), Some(NpakEntryKind::Raw))?,
                );
            }
            Ok(bytes)
        }
    }

    let mut registry = compound_registry();
    registry
        .register_adapter("nara.raw", "1", |bytes, ctx| {
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                bytes.to_vec(),
                Vec::new(),
            ))
        })
        .unwrap();
    let (_directory, entry, source) = project(registry, b"main-v1|aux-v1");
    let mut app = app(&source, LinkedBytes);
    let world = app.world_mut().unwrap();
    let [primary, auxiliary] = load_pair(world, &source);
    let id = ENTRY.parse().unwrap();
    fs::write(&entry, b"main-v2|broken").unwrap();
    assert!(refresh_project_import(world, &source, id).is_err());
    refresh_project_import(world, &source, COMPANION.parse().unwrap()).unwrap();
    let assets = world.resource::<Assets<Vec<u8>>>();
    assert_eq!(assets.get(primary).unwrap(), b"main-v1external");
    assert_eq!(assets.get(auxiliary).unwrap(), b"aux-v1");
}

#[test]
fn removing_a_subproduct_keeps_its_last_value_and_refreshes_present_products() {
    let (_directory, entry, source) = project(compound_registry(), b"main-v1|aux-v1");
    let mut app = app(&source, BytesLoader);
    let world = app.world_mut().unwrap();
    let [primary, auxiliary] = load_pair(world, &source);

    let id = ENTRY.parse().unwrap();
    fs::write(&entry, b"main-v2").unwrap();
    refresh_project_import(world, &source, id).unwrap();
    let assets = world.resource::<Assets<Vec<u8>>>();
    assert_eq!(assets.get(primary).unwrap(), b"main-v2");
    assert_eq!(assets.get(auxiliary).unwrap(), b"aux-v1");
    let states = world.resource::<AssetStates>();
    assert!(
        states
            .state(primary.id())
            .unwrap()
            .dependencies()
            .is_empty()
    );
    let removed = states.state(auxiliary.id()).unwrap();
    assert!(
        matches!(removed.load_state(), LoadState::Failed { message } if message.contains("does not contain asset product"))
    );
    assert_eq!(removed.usable_version(), Some(AssetVersion::from_raw(1)));

    fs::write(&entry, b"main-v3|aux-v3").unwrap();
    refresh_project_import(world, &source, id).unwrap();
    assert_eq!(
        world.resource::<Assets<Vec<u8>>>().get(auxiliary).unwrap(),
        b"aux-v3"
    );
    assert_eq!(
        world
            .resource::<AssetStates>()
            .state(auxiliary.id())
            .unwrap()
            .load_state(),
        &LoadState::Loaded
    );
}

#[test]
fn compound_reload_does_not_publish_when_a_later_version_is_exhausted() {
    let (_directory, entry, source) = project(compound_registry(), b"main-v1|aux-v1");
    let mut app = app(&source, BytesLoader);
    let world = app.world_mut().unwrap();
    let [primary, auxiliary] = load_pair(world, &source);
    let aux_slot = world.resource::<Assets<Vec<u8>>>().slot_revision(auxiliary);
    world.resource_mut::<AssetStates>().set_loaded(
        auxiliary.id(),
        AssetVersion::from_raw(u64::MAX),
        aux_slot,
    );
    world.resource_mut::<AssetEvents>().drain();

    fs::write(&entry, b"main-v2|aux-v2").unwrap();
    let error = refresh_project_import(world, &source, ENTRY.parse().unwrap()).unwrap_err();
    assert!(
        matches!(&error, AssetLoadError::Publish(AssetStateError::VersionExhausted { id, .. }) if *id == auxiliary.id())
    );
    let message = error.to_string();
    let assets = world.resource::<Assets<Vec<u8>>>();
    assert_eq!(assets.get(primary).unwrap(), b"main-v1");
    assert_eq!(assets.get(auxiliary).unwrap(), b"aux-v1");
    let states = world.resource::<AssetStates>();
    for (handle, version) in [(primary, 1), (auxiliary, u64::MAX)] {
        let state = states.state(handle.id()).unwrap();
        assert_eq!(
            state.usable_version(),
            Some(AssetVersion::from_raw(version))
        );
        assert_eq!(
            state.load_state(),
            &LoadState::Failed {
                message: message.clone()
            }
        );
        assert_eq!(
            states.published_slot_revision(handle.id()),
            Some(&assets.slot_revision(handle))
        );
    }
    let events = world.resource_mut::<AssetEvents>().drain();
    assert_eq!(events.len(), 2);
    assert!(
        events
            .iter()
            .all(|event| event.kind() == AssetEventKind::ReloadFailed)
    );
}

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
#[test]
fn watcher_epoch_discards_stale_workers_for_async_publication_and_sync_join() {
    use std::{
        sync::{Mutex, mpsc},
        time::{Duration, Instant},
    };

    struct BlockingLoader {
        started: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl AssetLoader for BlockingLoader {
        type Asset = Vec<u8>;
        type Error = io::Error;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            None
        }

        fn load(&self, bytes: &[u8], ctx: &mut AssetLoadContext<'_>) -> Result<Vec<u8>, io::Error> {
            if bytes == b"v1" {
                assert_eq!(ctx.mode(), RuntimeAssetMode::Cooked);
                self.started.send(()).unwrap();
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(io::Error::other)?;
            }
            Ok(bytes.to_vec())
        }
    }

    for sync in [false, true] {
        let (_directory, entry, source) = project(compound_registry(), b"v1");
        let (started, worker_started) = mpsc::channel();
        let (release_worker, release) = mpsc::channel();
        let mut app = app(
            &source,
            BlockingLoader {
                started,
                release: Mutex::new(release),
            },
        );
        let id = ENTRY.parse().unwrap();
        let handle = app
            .world_mut()
            .unwrap()
            .resource_mut::<AssetServer>()
            .load_id::<Vec<u8>>(id)
            .unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        worker_started.recv_timeout(Duration::from_secs(5)).unwrap();

        fs::write(&entry, b"v2").unwrap();
        invalidate_pending_project_imports(app.world_mut().unwrap());
        release_worker.send(()).unwrap();

        if sync {
            assert_eq!(
                load_asset_sync::<Vec<u8>>(app.world_mut().unwrap(), id).unwrap(),
                handle
            );
        } else {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                app.update_with_delta(Duration::ZERO).unwrap();
                let state = app
                    .world()
                    .resource::<AssetStates>()
                    .state(handle.id())
                    .unwrap();
                if state.load_state() != &LoadState::Loading {
                    assert_eq!(state.load_state(), &LoadState::Loaded);
                    break;
                }
                assert!(Instant::now() < deadline, "refreshed worker did not finish");
                std::thread::yield_now();
            }
        }

        let world = app.world();
        assert_eq!(
            world.resource::<Assets<Vec<u8>>>().get(handle).unwrap(),
            b"v2"
        );
        let events = world.resource::<AssetEvents>();
        assert_eq!(events.iter().len(), 1);
        let event = events.iter().next().unwrap();
        assert_eq!(
            (event.id(), event.kind(), event.version()),
            (
                handle.id(),
                AssetEventKind::Added,
                AssetVersion::from_raw(1)
            )
        );
    }
}

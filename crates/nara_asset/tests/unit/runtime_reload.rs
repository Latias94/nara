use std::fs;

use super::*;
use crate as asset_api;
use crate::{
    AssetEvent, AssetEventKind, AssetImporter, AssetPlugin, AssetVersion, ImportContext,
    ImportError, ImportedBundle, ImporterRegistry, LoadState,
};

#[path = "../support/runtime_project_imports.rs"]
mod fixtures;

use fixtures::{COMPANION, ENTRY, IMPORTER, app, asset_app, compound_registry, project};

fn refresh_project_import(
    world: &mut World,
    source: &RuntimeAssetSource,
    id: AssetId,
) -> Result<(), AssetLoadError> {
    if let Some(reload) = ProjectReload::observe(world, source, id) {
        reload.prepare(source).publish(world).unwrap_or(Ok(()))?;
    }
    Ok(())
}

fn manual_reload_app(source: &RuntimeAssetSource, loader: impl AssetLoader) -> App {
    let mut app = asset_app(source, loader);
    app.init_resource::<PublishedProjectImports>().unwrap();
    app
}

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

struct EquivalentBytesLoader;

impl AssetLoader for EquivalentBytesLoader {
    type Asset = Vec<u8>;
    type Error = io::Error;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        None
    }

    fn load(&self, bytes: &[u8], context: &mut AssetLoadContext<'_>) -> Result<Vec<u8>, io::Error> {
        BytesLoader.load(bytes, context)
    }

    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous == candidate
    }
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
fn moving_a_source_and_sidecar_reimports_relative_companions() {
    let mut registry = ImporterRegistry::new();
    registry
        .register_adapter(IMPORTER, "1", |_, context| {
            let companion = context.resolve_relative_path("companion.bin")?;
            let bytes = context.read_dependency_source(companion, 16)?;
            Ok(ImportedBundle::primary_only(
                context.source_id(),
                NpakEntryKind::Raw,
                bytes,
                vec![],
            ))
        })
        .unwrap();
    let (_project, entry, source) = project(registry, b"entry");
    let id = ENTRY.parse().unwrap();
    assert_eq!(source.backend().read_asset(id, None).unwrap(), b"external");

    let moved = entry.parent().unwrap().join("moved");
    fs::create_dir(&moved).unwrap();
    fs::write(moved.join("companion.bin"), b"new directory").unwrap();
    fs::write(
        moved.join("companion.bin.meta"),
        r#"(id: "0193a100-1111-7000-8000-000000000003", importer: "nara.raw", settings: ())"#,
    )
    .unwrap();
    fs::rename(&entry, moved.join("entry.fixture")).unwrap();
    fs::rename(
        entry.with_file_name("entry.fixture.meta"),
        moved.join("entry.fixture.meta"),
    )
    .unwrap();
    source.publish_project_catalogue(source.read_project_catalogue(None).unwrap().unwrap());

    // The original companion still exists, so the old dependency manifest still matches.
    assert_eq!(
        source.backend().read_asset(id, None).unwrap(),
        b"new directory"
    );
}

#[test]
fn product_overlay_keeps_import_watching_for_siblings_and_pins_its_override() {
    let (_project, entry, source) = project(compound_registry(), b"saved|first");
    let id = ENTRY.parse().unwrap();
    let replacement = AssetProductRef::primary(id);
    let watch_root = source
        .project_import_watch_root()
        .map(|(project, root)| (project.to_owned(), root.to_owned()));
    let source = source.with_product_overrides(
        [(replacement, NpakEntryKind::Raw, b"snapshot".to_vec())],
        None,
    );
    assert_eq!(
        source.project_import_watch_root(),
        watch_root
            .as_ref()
            .map(|(project, root)| (project.as_path(), root.as_str()))
    );
    let mut app = manual_reload_app(&source, BytesLoader);
    let world = app.world_mut().unwrap();
    let [snapshot, sibling] = load_pair(world, &source);
    let assets = world.resource::<Assets<Vec<u8>>>();
    assert_eq!(assets.get(snapshot).unwrap(), b"snapshot");
    assert_eq!(assets.get(sibling).unwrap(), b"first");
    fs::write(entry, b"edited|second").unwrap();
    refresh_project_import(world, &source, id).unwrap();
    let assets = world.resource::<Assets<Vec<u8>>>();
    assert_eq!(assets.get(snapshot).unwrap(), b"snapshot");
    assert_eq!(assets.get(sibling).unwrap(), b"second");
}

#[test]
fn publishing_bytes_prepared_for_another_mount_drops_their_watch_inputs() {
    let (old_project, _, old) = project(compound_registry(), b"old");
    let (_new_project, _, new) = project(compound_registry(), b"new");
    fs::write(old_project.path().join("assets/companion.bin"), b"old-raw").unwrap();
    let mut app = app(&new, BytesLoader);
    let world = app.world_mut().unwrap();
    for (id, expected) in [(ENTRY, b"old".as_slice()), (COMPANION, b"old-raw")] {
        let id = id.parse().unwrap();
        let pending = prepare_asset(&old, id, &BytesLoader).unwrap();
        let handle = load_asset_sync::<Vec<u8>>(world, id).unwrap();
        let tracked = |world: &World| {
            world
                .resource::<PublishedProjectImports>()
                .entries
                .contains_key(&handle.id())
        };
        assert!(tracked(world));

        pending.publish(world, handle).unwrap();
        assert_eq!(
            world.resource::<Assets<Vec<u8>>>().get(handle).unwrap(),
            expected
        );
        assert!(!tracked(world));
    }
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
            output.push(b'1' + self.0.fetch_add(1, Ordering::Relaxed).min(4));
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
    let (directory, _entry, source) = project(registry, b"unchanged");
    let id = ENTRY.parse().unwrap();
    assert_eq!(source.backend().read_asset(id, None).unwrap(), b"external1");
    assert_eq!(source.backend().read_asset(id, None).unwrap(), b"external2");

    let mut app = manual_reload_app(&source, EquivalentBytesLoader);
    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<Vec<u8>>(world, id).unwrap();
    assert_eq!(
        world.resource::<Assets<Vec<u8>>>().get(handle).unwrap(),
        b"external3"
    );

    for (expected, version) in [(b"external4", 2), (b"external5", 3), (b"external5", 4)] {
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
    let companion = directory.path().join("assets/companion.bin");
    let sidecar = companion.with_extension("bin.meta");
    let original = fs::read(&sidecar).unwrap();
    fs::write(
        &sidecar,
        format!(r#"(id: "{ENTRY}", importer: "nara.raw", settings: ())"#),
    )
    .unwrap();
    assert!(source.backend().read_asset(id, None).is_err());
    fs::write(sidecar, original).unwrap();
    fs::File::options()
        .write(true)
        .open(companion)
        .unwrap()
        .set_len(256 * 1024 * 1024 + 1)
        .unwrap();
    assert!(source.backend().read_asset(id, None).is_err());
}

#[test]
fn compound_reload_preserves_both_values_on_decode_failure_and_recovers() {
    use crate::{AssetResolutionState, AssetResolver, AssetSlot};

    let (_directory, entry, source) = project(compound_registry(), b"main-v1|aux-v1");
    let mut app = manual_reload_app(&source, BytesLoader);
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
    let slot = AssetSlot::product(AssetProductRef::primary(id));
    let resolved = AssetResolver::<Vec<u8>>::resolve(world, Some(&slot));
    assert_eq!(resolved.state, AssetResolutionState::Stale);
    assert_eq!(resolved.handle, Some(primary));
    assert_eq!(resolved.value.unwrap(), b"main-v1");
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
    let resolved = AssetResolver::<Vec<u8>>::resolve(world, Some(&slot));
    assert_eq!(resolved.state, AssetResolutionState::Ready);
    assert_eq!(resolved.handle, Some(primary));
    assert_eq!(resolved.value.unwrap(), b"main-v3");
    for handle in handles {
        let state = world.resource::<AssetStates>().state(handle.id()).unwrap();
        assert_eq!(state.load_state(), &LoadState::Loaded);
        assert_eq!(state.version(), AssetVersion::from_raw(2));
    }
}

#[test]
fn resolver_retries_a_failed_load_and_refreshes_the_same_handle() {
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };

    use crate::{AssetResolutionState, AssetResolver, AssetSlot};
    type Resolver = AssetResolver<Vec<u8>>;

    struct ReportingLoader(mpsc::Sender<()>);

    impl AssetLoader for ReportingLoader {
        type Asset = Vec<u8>;
        type Error = io::Error;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            BytesLoader.cooked_kind()
        }

        fn load(
            &self,
            bytes: &[u8],
            context: &mut AssetLoadContext<'_>,
        ) -> Result<Vec<u8>, io::Error> {
            let decoded = BytesLoader.load(bytes, context)?;
            self.0.send(()).unwrap();
            Ok(decoded)
        }
    }

    let (_directory, entry, source) = project(compound_registry(), b"broken");
    let (decoded, completion) = mpsc::channel();
    let mut app = manual_reload_app(&source, ReportingLoader(decoded));
    let id = ENTRY.parse().unwrap();
    let product = AssetProductRef::primary(id);
    let slot = AssetSlot::product(product);
    let world = app.world_mut().unwrap();
    assert_eq!(
        Resolver::resolve(world, Some(&slot)).state,
        AssetResolutionState::Pending
    );
    let error = load_asset_product_sync::<Vec<u8>>(world, product).unwrap_err();
    assert!(matches!(error, AssetLoadError::Decode { .. }));
    let failed = Resolver::resolve(world, Some(&slot));
    let handle = failed.handle.unwrap();
    assert_eq!(failed.state, AssetResolutionState::Failed);
    assert!(failed.value.is_none());

    let recover = |app: &mut App, bytes: &[u8]| {
        fs::write(&entry, bytes).unwrap();
        let world = app.world_mut().unwrap();
        assert_eq!(Resolver::retry(world, &slot).unwrap(), Some(handle));
        assert_eq!(
            Resolver::retry(world, &AssetSlot::handle(handle)).unwrap(),
            Some(handle)
        );
        assert_eq!(Resolver::request(world, &slot).unwrap(), Some(handle));
        let deadline = Instant::now() + Duration::from_secs(5);
        app.update_with_delta(Duration::ZERO).unwrap();
        completion
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("asset retry did not decode");
        // The loader has finished decoding. Let the app collect the returned task result.
        loop {
            app.update_with_delta(Duration::ZERO).unwrap();
            let resolved = Resolver::resolve(app.world(), Some(&slot));
            if resolved.state == AssetResolutionState::Ready {
                assert_eq!(resolved.handle, Some(handle));
                assert_eq!(resolved.value.unwrap(), bytes);
                break;
            }
            assert!(Instant::now() < deadline, "asset retry did not publish");
            std::thread::yield_now();
        }
    };
    recover(&mut app, b"first");
    fs::write(&entry, b"broken").unwrap();
    let world = app.world_mut().unwrap();
    assert!(refresh_project_import(world, &source, id).is_err());
    let stale = Resolver::resolve(world, Some(&slot));
    assert_eq!(stale.state, AssetResolutionState::Stale);
    assert_eq!(stale.value.unwrap(), b"first");
    recover(&mut app, b"second");
}

#[test]
fn equivalent_project_reload_commits_observations_with_the_batch_and_checks_dependencies() {
    let (_directory, entry, source) = project(compound_registry(), b"main|aux-v1");
    let mut app = manual_reload_app(&source, EquivalentBytesLoader);
    let world = app.world_mut().unwrap();
    let [primary, auxiliary] = load_pair(world, &source);
    let id = ENTRY.parse().unwrap();
    let primary_inputs = |world: &World| {
        Arc::clone(
            &world.resource::<PublishedProjectImports>().entries[&primary.id()]
                .1
                .published
                .imports[&id],
        )
    };
    let initial_inputs = primary_inputs(world);
    world.resource_mut::<AssetEvents>().drain();

    fs::write(&entry, b"main|broken").unwrap();
    assert!(refresh_project_import(world, &source, id).is_err());
    assert!(Arc::ptr_eq(&primary_inputs(world), &initial_inputs));
    world.resource_mut::<AssetEvents>().drain();

    // Recovery publishes even though the primary value is equal to the last usable one.
    fs::write(&entry, b"main|aux-v2").unwrap();
    refresh_project_import(world, &source, id).unwrap();
    let recovered = world
        .resource::<AssetStates>()
        .state(primary.id())
        .unwrap()
        .clone();
    assert_eq!(recovered.load_state(), &LoadState::Loaded);
    assert_eq!(recovered.version(), AssetVersion::from_raw(2));
    let recovered_inputs = primary_inputs(world);
    world.resource_mut::<AssetEvents>().drain();

    fs::write(&entry, b"main|aux-v3").unwrap();
    refresh_project_import(world, &source, id).unwrap();
    assert_eq!(
        world.resource::<AssetStates>().state(primary.id()),
        Some(&recovered)
    );
    let updated_inputs = primary_inputs(world);
    assert_ne!(updated_inputs.content, recovered_inputs.content);
    assert!(Arc::ptr_eq(
        &updated_inputs,
        &world.resource::<PublishedProjectImports>().entries[&auxiliary.id()]
            .1
            .published
            .imports[&id]
    ));
    assert_eq!(
        world.resource_mut::<AssetEvents>().drain(),
        [AssetEvent::new(
            auxiliary.id(),
            AssetVersion::from_raw(3),
            AssetEventKind::Modified,
        )]
    );

    fs::write(&entry, b"main").unwrap();
    refresh_project_import(world, &source, id).unwrap();
    let state = world.resource::<AssetStates>().state(primary.id()).unwrap();
    assert_eq!(state.version(), AssetVersion::from_raw(3));
    assert!(state.dependencies().is_empty());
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
    let mut app = manual_reload_app(&source, LinkedBytes);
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
fn a_refresh_batch_shares_the_first_lazily_read_import_between_products() {
    use std::sync::atomic::{AtomicU8, Ordering};

    struct Companion(AtomicU8);

    impl AssetImporter for Companion {
        fn id(&self) -> &str {
            "nara.raw"
        }
        fn version(&self) -> &str {
            "1"
        }
        fn caches_outputs(&self) -> bool {
            false
        }

        fn import(&self, _: &[u8], ctx: &ImportContext<'_>) -> Result<ImportedBundle, ImportError> {
            let revision = self.0.fetch_add(1, Ordering::Relaxed);
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                vec![revision],
                vec![],
            ))
        }
    }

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
            let mut product = bytes.to_vec();
            product.extend(ctx.read_dependency(COMPANION.parse().unwrap(), None)?);
            Ok(product)
        }
    }

    let mut registry = compound_registry();
    registry.register(Companion(AtomicU8::new(0))).unwrap();
    let (_directory, entry, source) = project(registry, b"first|second");
    let mut app = manual_reload_app(&source, LinkedBytes);
    let world = app.world_mut().unwrap();
    let [primary, auxiliary] = load_pair(world, &source);
    fs::write(entry, b"changed-first|changed-second").unwrap();
    refresh_project_import(world, &source, ENTRY.parse().unwrap()).unwrap();
    let assets = world.resource::<Assets<Vec<u8>>>();
    for (handle, prefix) in [
        (primary, &b"changed-first"[..]),
        (auxiliary, &b"changed-second"[..]),
    ] {
        assert_eq!(
            assets.get(handle).unwrap().strip_prefix(prefix),
            Some(&[2][..])
        );
    }
}

#[test]
fn edits_to_a_raw_dependency_of_a_decoded_dependency_refresh_the_root() {
    const INNER: &str = "0193a100-1111-7000-8000-000000000003";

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
            let mut bytes = bytes.to_vec();
            if ctx.id() == ENTRY.parse().unwrap() {
                bytes.extend(ctx.decode_product_dependency(
                    AssetProductRef::primary(COMPANION.parse().unwrap()),
                    self,
                )?);
            } else if ctx.id() == COMPANION.parse().unwrap() {
                bytes.extend(ctx.read_dependency(INNER.parse().unwrap(), None)?);
            }
            Ok(bytes)
        }
    }

    let (directory, _, _) = project(compound_registry(), b"root-");
    let path = directory.path().join("assets/inner.bin");
    fs::write(&path, b"-first").unwrap();
    fs::write(
        path.with_extension("bin.meta"),
        format!(r#"(id: "{INNER}", importer: "nara.raw", settings: ())"#),
    )
    .unwrap();
    let source = RuntimeAssetSource::from_project_dir_with_importers(
        directory.path(),
        "assets",
        compound_registry(),
        "test",
    )
    .unwrap();
    let mut app = manual_reload_app(&source, LinkedBytes);
    let world = app.world_mut().unwrap();
    let id = ENTRY.parse().unwrap();
    let handle = load_asset_sync::<Vec<u8>>(world, id).unwrap();
    assert_eq!(
        world.resource::<Assets<Vec<u8>>>().get(handle).unwrap(),
        b"root-external-first"
    );
    refresh_project_import(world, &source, id).unwrap();
    assert_eq!(
        world.resource::<AssetStates>().version(handle.id()),
        Some(AssetVersion::from_raw(1))
    );

    fs::remove_file(&path).unwrap();
    assert!(refresh_project_import(world, &source, id).is_err());
    assert_eq!(
        world.resource::<Assets<Vec<u8>>>().get(handle).unwrap(),
        b"root-external-first"
    );
    fs::write(path, b"-second").unwrap();
    refresh_project_import(world, &source, id).unwrap();
    assert_eq!(
        world.resource::<Assets<Vec<u8>>>().get(handle).unwrap(),
        b"root-external-second"
    );
    assert_eq!(
        world.resource::<AssetStates>().version(handle.id()),
        Some(AssetVersion::from_raw(2))
    );

    fs::write(directory.path().join("assets/inner.bin"), b"-third").unwrap();
    refresh_project_import(world, &source, id).unwrap();
    assert_eq!(
        world.resource::<Assets<Vec<u8>>>().get(handle).unwrap(),
        b"root-external-third"
    );
}

#[test]
fn project_import_observations_follow_watch_mount_and_slot_lifetimes() {
    let (_directory, _, source) = project(compound_registry(), b"first|second");
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.set_asset_source(source).unwrap();
    app.register_asset_loader(BytesLoader).unwrap();
    let id = ENTRY.parse().unwrap();
    let reference = AssetProductRef::primary(id);
    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<Vec<u8>>(world, id).unwrap();
    assert!(!world.contains_resource::<PublishedProjectImports>());

    app.add_plugin(crate::watch::ProjectImportWatchPlugin)
        .unwrap();
    let world = app.world_mut().unwrap();
    reload_asset_product_sync::<Vec<u8>>(world, reference).unwrap();
    assert_eq!(world.resource::<PublishedProjectImports>().entries.len(), 1);
    let now = std::time::Instant::now();
    prune_project_imports(world, now);
    world.resource_mut::<Assets<Vec<u8>>>().remove(handle);
    prune_project_imports(world, now + std::time::Duration::from_secs(2));
    assert!(
        world
            .resource::<PublishedProjectImports>()
            .entries
            .is_empty()
    );

    load_asset_sync::<Vec<u8>>(world, id).unwrap();
    assert_eq!(world.resource::<PublishedProjectImports>().entries.len(), 1);
    set_runtime_asset_source(
        world,
        RuntimeAssetSource::from_memory(
            RuntimeAssetMode::Cooked,
            nara_core::vfs::MemoryAssetSource::default(),
        ),
    )
    .unwrap();
    assert!(
        world
            .resource::<PublishedProjectImports>()
            .entries
            .is_empty()
    );
    assert!(world.resource::<Assets<Vec<u8>>>().contains_id(handle.id()));
}

#[test]
fn project_import_observations_are_scoped_to_the_watched_root() {
    let (first_dir, _, first) = project(compound_registry(), b"first");
    let (_second_dir, _, second) = project(compound_registry(), b"second");
    let mut app = app(&first, BytesLoader);
    let world = app.world_mut().unwrap();
    let id = ENTRY.parse().unwrap();
    let reference = AssetProductRef::primary(id);
    let handle = load_asset_sync::<Vec<u8>>(world, id).unwrap();
    assert!(resident_project_import_sources(world, None).contains(&id));

    let reopened = RuntimeAssetSource::from_project_dir_with_importers(
        first_dir.path(),
        "assets",
        compound_registry(),
        "test",
    )
    .unwrap();
    set_runtime_asset_source(world, reopened).unwrap();
    assert!(resident_project_import_sources(world, None).contains(&id));

    set_runtime_asset_source(world, second).unwrap();
    assert!(resident_project_import_sources(world, None).is_empty());
    assert_eq!(
        world.resource::<Assets<Vec<u8>>>().get(handle).unwrap(),
        b"first"
    );

    assert_eq!(
        reload_asset_product_sync::<Vec<u8>>(world, reference).unwrap(),
        handle
    );
    assert!(resident_project_import_sources(world, None).contains(&id));
    assert_eq!(
        world.resource::<Assets<Vec<u8>>>().get(handle).unwrap(),
        b"second"
    );
}

#[test]
fn nested_decoding_reports_cycles_and_depth_without_rejecting_a_valid_chain() {
    use nara_core::vfs::MemoryAssetSource;

    struct FollowReference;

    impl AssetLoader for FollowReference {
        type Asset = ();
        type Error = AssetLoadError;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            None
        }

        fn load(&self, bytes: &[u8], ctx: &mut AssetLoadContext<'_>) -> Result<(), AssetLoadError> {
            if !bytes.is_empty() {
                let name = std::str::from_utf8(bytes).unwrap();
                ctx.decode_product_dependency(
                    AssetProductRef::primary(name.parse().unwrap()),
                    self,
                )?;
            }
            Ok(())
        }
    }

    let keys: Vec<AssetProductRef> = (0..=MAX_DEPENDENCY_DECODE_DEPTH)
        .map(|i| {
            AssetProductRef::primary(format!("0193a100-1111-7000-8000-{i:012x}").parse().unwrap())
        })
        .collect();
    let source = |next: &[AssetProductRef]| {
        let mut memory = MemoryAssetSource::default();
        for (index, &reference) in keys.iter().enumerate() {
            let bytes = next
                .get(index)
                .map_or_else(Vec::new, |next| next.source_id().to_string().into_bytes());
            memory
                .insert(&crate::source::asset_product_path(reference), bytes)
                .unwrap();
        }
        RuntimeAssetSource::from_memory(RuntimeAssetMode::Cooked, memory)
    };
    let check = |source: RuntimeAssetSource| {
        let mut error = prepare_asset_product(&source, keys[0], &FollowReference)
            .err()
            .unwrap();
        while let AssetLoadError::Decode { source, .. } = error {
            error = *source.downcast::<AssetLoadError>().unwrap();
        }
        error
    };
    assert!(
        matches!(check(source(&[keys[1], keys[0]])), AssetLoadError::DependencyDecodeCycle { reference } if reference == keys[0])
    );
    assert!(
        matches!(check(source(&keys[1..])), AssetLoadError::DependencyDecodeDepth { reference, limit: MAX_DEPENDENCY_DECODE_DEPTH } if reference == keys[MAX_DEPENDENCY_DECODE_DEPTH])
    );
    assert!(
        prepare_asset_product(
            &source(&keys[1..MAX_DEPENDENCY_DECODE_DEPTH]),
            keys[0],
            &FollowReference
        )
        .is_ok()
    );
}

#[test]
fn removing_a_subproduct_keeps_its_last_value_and_refreshes_present_products() {
    let (_directory, entry, source) = project(compound_registry(), b"main-v1|aux-v1");
    let mut app = manual_reload_app(&source, BytesLoader);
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
fn compound_reload_discards_the_batch_when_one_ticket_is_superseded() {
    #[derive(nara_ecs::Resource)]
    struct Replace(Handle<Vec<u8>>);

    let (_directory, entry, source) = project(compound_registry(), b"main-v1|aux-v1");
    let mut app = manual_reload_app(&source, BytesLoader);
    let world = app.world_mut().unwrap();
    let [primary, auxiliary] = load_pair(world, &source);
    world.insert_resource(Replace(auxiliary));
    world.insert_resource(crate::ProjectReloadValidation::new(
        |_| Vec::new(),
        |world, _batch| {
            let handle = world.resource::<Replace>().0;
            PreparedAsset::from_value(b"aux-newer".to_vec()).publish(world, handle)?;
            Ok(None)
        },
    ));
    world.resource_mut::<AssetEvents>().drain();

    fs::write(&entry, b"main-v2|aux-v2").unwrap();
    refresh_project_import(world, &source, ENTRY.parse().unwrap()).unwrap();
    let assets = world.resource::<Assets<Vec<u8>>>();
    assert_eq!(assets.get(primary).unwrap(), b"main-v1");
    assert_eq!(assets.get(auxiliary).unwrap(), b"aux-newer");
    let events = world.resource_mut::<AssetEvents>().drain();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].id(), auxiliary.id());
    assert_eq!(events[0].kind(), AssetEventKind::Modified);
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
            let dependency;
            let bytes = if bytes == b"snapshot" {
                dependency = ctx
                    .read_dependency(ENTRY.parse().unwrap(), None)
                    .map_err(io::Error::other)?;
                dependency.as_slice()
            } else {
                bytes
            };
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

    for (sync, use_override) in [(false, false), (false, true), (true, true)] {
        let (_directory, entry, source) = project(compound_registry(), b"v1");
        let (id, source) = if use_override {
            let id = "0193a100-1111-7000-8000-000000000003".parse().unwrap();
            let source = source.with_product_overrides(
                [(
                    AssetProductRef::primary(id),
                    NpakEntryKind::Raw,
                    b"snapshot".to_vec(),
                )],
                None,
            );
            (id, source)
        } else {
            (ENTRY.parse().unwrap(), source)
        };
        let (started, worker_started) = mpsc::channel();
        let (release_worker, release) = mpsc::channel();
        let mut app = app(
            &source,
            BlockingLoader {
                started,
                release: Mutex::new(release),
            },
        );
        let handle = app
            .world_mut()
            .unwrap()
            .resource_mut::<AssetServer>()
            .load_id::<Vec<u8>>(id)
            .unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        worker_started.recv_timeout(Duration::from_secs(5)).unwrap();

        fs::write(&entry, b"v2").unwrap();
        source.advance_project_inputs(None);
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

#[cfg(all(feature = "tasks", not(target_arch = "wasm32")))]
#[test]
fn watcher_prepares_on_io_workers_and_discards_superseded_outcomes() {
    use std::{
        sync::{Mutex, mpsc},
        thread,
        time::{Duration, Instant},
    };

    struct BlockingReload {
        owner: thread::Thread,
        started: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
        fail: bool,
    }

    impl AssetLoader for BlockingReload {
        type Asset = Vec<u8>;
        type Error = io::Error;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            None
        }

        fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Vec<u8>, io::Error> {
            if bytes == b"stale" {
                assert_ne!(thread::current().id(), self.owner.id());
                self.started.send(()).unwrap();
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(io::Error::other)?;
                if self.fail {
                    return Err(io::Error::other("outdated candidate failed"));
                }
            }
            if bytes == b"latest" {
                self.owner.unpark();
            }
            Ok(bytes.to_vec())
        }
    }

    for remount in [false, true] {
        let owner = thread::current().id();
        let mut registry = ImporterRegistry::new();
        registry
            .register_adapter(IMPORTER, "1", move |bytes, ctx| {
                if bytes == b"stale" {
                    assert_ne!(thread::current().id(), owner);
                }
                ImportedBundle::new(
                    crate::ImportedProduct::new(
                        AssetProductRef::primary(ctx.source_id()),
                        NpakEntryKind::Raw,
                        bytes.to_vec(),
                        Vec::new(),
                    ),
                    Vec::new(),
                )
            })
            .unwrap();
        let (directory, entry, source) = project(registry, b"last good");
        let (started, worker_started) = mpsc::channel();
        let (release_worker, release) = mpsc::channel();
        let mut app = app(
            &source,
            BlockingReload {
                owner: thread::current(),
                started,
                release: Mutex::new(release),
                fail: remount,
            },
        );
        let world = app.world_mut().unwrap();
        let handle = load_asset_sync::<Vec<u8>>(world, ENTRY.parse().unwrap()).unwrap();
        world.resource_mut::<AssetEvents>().drain();

        fs::write(&entry, b"stale").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            app.update_with_delta(Duration::ZERO).unwrap();
            assert_eq!(app.world().resource::<AssetEvents>().iter().len(), 0);
            match worker_started.recv_timeout(Duration::from_millis(1)) {
                Ok(()) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    assert!(Instant::now() < deadline, "the reload worker did not start");
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => panic!("reload worker disconnected"),
            }
        }
        assert_eq!(
            app.world()
                .resource::<Assets<Vec<u8>>>()
                .get(handle)
                .unwrap(),
            b"last good"
        );

        if remount {
            let source = RuntimeAssetSource::from_project_dir_with_importers(
                directory.path(),
                "assets",
                compound_registry(),
                "test",
            )
            .unwrap();
            app.set_asset_source(source).unwrap();
        }
        fs::write(&entry, b"latest").unwrap();
        if !remount {
            // A sidecar notification makes the next batch wait for its catalogue worker.
            fs::write(
                entry.with_extension("fixture.meta"),
                format!(r#"(id: "{ENTRY}", importer: "{IMPORTER}", settings: ())"#),
            )
            .unwrap();
            let mut delay = Duration::from_millis(1);
            let deadline = Instant::now() + Duration::from_secs(5);
            while !crate::watch::project_inputs_pending(
                app.world(),
                &source,
                |input| matches!(input, crate::source::ProjectInput::Source(id) if *id == ENTRY.parse().unwrap()),
            ) {
                app.update_with_delta(Duration::ZERO).unwrap();
                assert!(
                    Instant::now() < deadline,
                    "the next watcher batch was not accepted"
                );
                thread::park_timeout(delay.min(deadline.saturating_duration_since(Instant::now())));
                delay = Duration::from_millis(2);
            }
        }
        release_worker.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            app.update_with_delta(Duration::ZERO).unwrap();
            if app
                .world()
                .resource::<Assets<Vec<u8>>>()
                .get(handle)
                .unwrap()
                == b"latest"
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the latest revision did not publish"
            );
            thread::park_timeout(Duration::from_millis(2));
        }
        let events = app
            .world_mut()
            .unwrap()
            .resource_mut::<AssetEvents>()
            .drain();
        assert_eq!(
            events,
            [AssetEvent::new(
                handle.id(),
                AssetVersion::from_raw(2),
                AssetEventKind::Modified
            )]
        );
    }
}

#[test]
fn queued_initial_retry_rechecks_publication_after_a_failed_compound_reload() {
    let (_directory, entry, source) = project(compound_registry(), b"main-v1|aux-v1");
    let mut app = manual_reload_app(&source, BytesLoader);
    let world = app.world_mut().unwrap();
    let [primary, auxiliary] = load_pair(world, &source);
    let id = ENTRY.parse().unwrap();
    fs::write(&entry, b"main-v2|broken").unwrap();
    assert!(refresh_project_import(world, &source, id).is_err());
    // Simulate the initial retry reaching the publisher after the batch has settled.
    world
        .resource_mut::<AssetServer>()
        .enqueue_product::<Vec<u8>>(
            AssetProductRef::primary(id),
            true,
            RequestMode::RetryInitial,
        )
        .unwrap();
    app.update().unwrap();
    let world = app.world();
    assert!(world.resource::<AssetServer>().runtime.requests.is_empty());
    let assets = world.resource::<Assets<Vec<u8>>>();
    assert_eq!(assets.get(primary).unwrap(), b"main-v1");
    assert_eq!(assets.get(auxiliary).unwrap(), b"aux-v1");
    for handle in [primary, auxiliary] {
        let state = world.resource::<AssetStates>().state(handle.id()).unwrap();
        assert!(matches!(state.load_state(), LoadState::Failed { .. }));
        assert_eq!(state.usable_version(), Some(AssetVersion::from_raw(1)));
    }
}

#[test]
fn optional_catalogue_inputs_follow_add_remove_and_reregistration() {
    struct Optional;
    impl AssetImporter for Optional {
        fn id(&self) -> &str {
            IMPORTER
        }
        fn version(&self) -> &str {
            "1"
        }
        fn cache_settings_fingerprint(
            &self,
            ctx: &ImportContext<'_>,
        ) -> Result<Option<u64>, ImportError> {
            let registered = ctx
                .dependency_io()
                .unwrap()
                .catalog_paths()
                .any(|path| path.as_str().ends_with("_normal.png"));
            Ok(Some(u64::from(registered)))
        }
        fn import(&self, _: &[u8], ctx: &ImportContext<'_>) -> Result<ImportedBundle, ImportError> {
            let io = ctx.dependency_io().unwrap();
            let bytes = if io
                .is_registered("page_normal.png")
                .map_err(ImportError::adapter)?
            {
                io.read_path("page_normal.png", 128)
                    .map_err(ImportError::adapter)?
            } else {
                b"missing".to_vec()
            };
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                bytes,
                vec![],
            ))
        }
    }
    let mut registry = ImporterRegistry::new();
    registry.register(Optional).unwrap();
    let (_directory, entry, source) = project(registry, b"unchanged");
    let id = ENTRY.parse().unwrap();
    let mut app = manual_reload_app(&source, BytesLoader);
    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<Vec<u8>>(world, id).unwrap();
    let normal = entry.with_file_name("page_normal.png");
    let sidecar = normal.with_extension("png.meta");
    assert_eq!(
        world.resource::<Assets<Vec<u8>>>().get(handle).unwrap(),
        b"missing"
    );
    for (suffix, expected) in [(3, "first"), (0, "missing"), (4, "second"), (5, "third")] {
        if suffix == 0 {
            fs::remove_file(&normal).unwrap();
            fs::remove_file(&sidecar).unwrap();
        } else {
            fs::write(&normal, expected).unwrap();
            fs::write(&sidecar,format!(r#"(id: "0193a100-1111-7000-8000-00000000000{suffix}", importer: "nara.raw", settings: ())"#)).unwrap();
        }
        let paths = [crate::AssetSourcePath::new("assets/page_normal.png").unwrap()].into();
        let update = source
            .read_project_catalogue(Some(&paths))
            .unwrap()
            .unwrap();
        assert!(resident_project_import_sources(world, update.changed.as_ref()).contains(&id));
        source.publish_project_catalogue(update);
        refresh_project_import(world, &source, id).unwrap();
        assert_eq!(
            world.resource::<Assets<Vec<u8>>>().get(handle).unwrap(),
            expected.as_bytes()
        );
        assert_eq!(
            source.backend().read_asset(id, None).unwrap(),
            expected.as_bytes()
        );
    }
}

#[test]
fn rejected_candidate_recovers_when_only_its_missing_companion_appears() {
    let mut registry = ImporterRegistry::new();
    registry
        .register_adapter(IMPORTER, "1", |bytes, ctx| {
            let io = ctx.dependency_io().unwrap();
            let value = if bytes == b"old" {
                io.read_path("companion.bin", 128)
                    .map_err(ImportError::adapter)?
            } else if io
                .is_registered("normal.bin")
                .map_err(ImportError::adapter)?
            {
                io.read_path("normal.bin", 128)
                    .map_err(ImportError::adapter)?
            } else {
                b"reject".to_vec()
            };
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                value,
                vec![],
            ))
        })
        .unwrap();
    let (_directory, entry, source) = project(registry, b"old");
    let id = ENTRY.parse().unwrap();
    let mut app = manual_reload_app(&source, BytesLoader);
    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<Vec<u8>>(world, id).unwrap();
    #[derive(nara_ecs::Resource)]
    struct Consumer(Handle<Vec<u8>>);
    world.insert_resource(Consumer(handle));
    world.insert_resource(crate::ProjectReloadValidation::new(
        |_| vec![],
        |world, batch| {
            if batch.inspect(world, |world| {
                world
                    .resource::<Assets<Vec<u8>>>()
                    .get(world.resource::<Consumer>().0)
                    .unwrap()
                    == b"reject"
            }) {
                return Err(io::Error::other("consumer rejected candidate").into());
            }
            Ok(None)
        },
    ));
    fs::write(&entry, b"needs normal").unwrap();
    let error = refresh_project_import(world, &source, id).unwrap_err();
    assert!(error.to_string().contains("consumer rejected"));
    assert_eq!(
        world.resource::<Assets<Vec<u8>>>().get(handle).unwrap(),
        b"external"
    );
    let old = [crate::source::ProjectInput::Source(
        COMPANION.parse().unwrap(),
    )]
    .into();
    assert!(resident_project_import_sources(world, Some(&old)).contains(&id));
    fs::write(entry.with_file_name("normal.bin"), b"accepted").unwrap();
    fs::write(
        entry.with_file_name("normal.bin.meta"),
        r#"(id: "0193a100-1111-7000-8000-000000000003", importer: "nara.raw", settings: ())"#,
    )
    .unwrap();
    let paths = [crate::AssetSourcePath::new("assets/normal.bin").unwrap()].into();
    let update = source
        .read_project_catalogue(Some(&paths))
        .unwrap()
        .unwrap();
    let affected = resident_project_import_sources(world, update.changed.as_ref());
    assert_eq!(affected, [id].into());
    source.publish_project_catalogue(update);
    for affected_id in affected {
        refresh_project_import(world, &source, affected_id).unwrap();
    }
    assert_eq!(
        world.resource::<Assets<Vec<u8>>>().get(handle).unwrap(),
        b"accepted"
    );
    assert!(!resident_project_import_sources(world, Some(&old)).contains(&id));
}

#[test]
fn hot_reloaded_asset_remains_tracked_by_typed_residency_and_evicts_under_pressure() {
    let (_directory, entry, source) = project(compound_registry(), b"v1|sub");
    let id_a: AssetId = ENTRY.parse().unwrap();
    let id_c: AssetId = COMPANION.parse().unwrap();
    let mut app = manual_reload_app(&source, BytesLoader);
    // Project sources without an explicit byte quote charge 8 MiB per product.
    let unit = 8usize << 20;
    app.world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .set_residency_policy(crate::AssetResidencyPolicy {
            bytes: Some((unit + (unit / 2), unit)),
            count: None,
            grace_frames: 0,
        });

    let handle_a = load_asset_sync::<Vec<u8>>(app.world_mut().unwrap(), id_a).unwrap();
    app.update().unwrap();
    assert_eq!(
        app.world()
            .resource::<crate::residency::TypedResidency>()
            .stats()
            .resident_bytes,
        unit
    );

    // Hot-reload A and verify the next sweep keeps it tracked under its new slot revision.
    fs::write(&entry, b"v2-reloaded|sub").unwrap();
    refresh_project_import(app.world_mut().unwrap(), &source, id_a).unwrap();
    app.update().unwrap();
    assert_eq!(
        app.world()
            .resource::<Assets<Vec<u8>>>()
            .get(handle_a)
            .unwrap(),
        b"v2-reloaded"
    );
    let after_reload = app
        .world()
        .resource::<crate::residency::TypedResidency>()
        .stats();
    assert_eq!(after_reload.resident_count, 1);
    assert_eq!(after_reload.resident_bytes, unit);
    assert_eq!(after_reload.evicted_count, 0);

    // Advance one frame so A is strictly older than C, then load C to breach the 12 MiB ceiling.
    app.update().unwrap();
    let handle_c = load_asset_sync::<Vec<u8>>(app.world_mut().unwrap(), id_c).unwrap();
    app.update().unwrap();

    let assets = app.world().resource::<Assets<Vec<u8>>>();
    assert!(!assets.contains(handle_a));
    assert!(assets.contains(handle_c));
    let stats = app
        .world()
        .resource::<crate::residency::TypedResidency>()
        .stats();
    assert_eq!(stats.evicted_count, 1);
    assert_eq!(stats.evicted_bytes, unit as u64);
    assert_eq!(stats.resident_count, 1);
    assert_eq!(stats.resident_bytes, unit);
}

#[test]
fn hot_reloaded_externally_governed_asset_is_not_recorded_or_evicted_by_typed_residency() {
    let (_directory, entry, source) = project(compound_registry(), b"v1|sub");
    let id_a: AssetId = ENTRY.parse().unwrap();
    let mut app = manual_reload_app(&source, BytesLoader);
    {
        let mut server = app.world_mut().unwrap().resource_mut::<AssetServer>();
        server.claim_typed_residency::<Vec<u8>>();
        server.set_residency_policy(crate::AssetResidencyPolicy {
            bytes: Some((1, 0)),
            count: Some((0, 0)),
            grace_frames: 0,
        });
    }
    let handle_a = load_asset_sync::<Vec<u8>>(app.world_mut().unwrap(), id_a).unwrap();
    app.update().unwrap();
    fs::write(&entry, b"v2|sub").unwrap();
    refresh_project_import(app.world_mut().unwrap(), &source, id_a).unwrap();
    app.update().unwrap();
    app.update().unwrap();
    assert_eq!(
        app.world()
            .resource::<Assets<Vec<u8>>>()
            .get(handle_a)
            .unwrap(),
        b"v2"
    );
    assert_eq!(
        app.world()
            .resource::<crate::residency::TypedResidency>()
            .stats()
            .resident_count,
        0
    );
}

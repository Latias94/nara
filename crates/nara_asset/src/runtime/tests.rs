use std::{fs, path::PathBuf};

use super::*;
use crate::{
    AssetEvent, AssetEventKind, AssetImporter, AssetPlugin, ImportContext, ImportError,
    ImportedBundle, ImportedProduct, ImporterRegistry,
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
    app.add_plugin(crate::watch::ProjectImportWatchPlugin)
        .unwrap();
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
    let mut app = app(&source, BytesLoader);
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

#[cfg(feature = "cook")]
#[test]
fn preview_imports_survive_an_unavailable_cache_and_reject_non_regular_entries() {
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
    let entry = fs::read_dir(state.join("cache"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::remove_file(&entry).unwrap();
    fs::create_dir(&entry).unwrap();
    assert_eq!(read(&mount()), b"first");
    assert!(entry.is_dir());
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
    let (_directory, _entry, source) = project(registry, b"unchanged");
    let id = ENTRY.parse().unwrap();
    assert_eq!(source.backend().read_asset(id, None).unwrap(), b"external1");
    assert_eq!(source.backend().read_asset(id, None).unwrap(), b"external2");

    let mut app = app(&source, EquivalentBytesLoader);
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
fn equivalent_project_reload_commits_observations_with_the_batch_and_checks_dependencies() {
    let (_directory, entry, source) = project(compound_registry(), b"main|aux-v1");
    let mut app = app(&source, EquivalentBytesLoader);
    let world = app.world_mut().unwrap();
    let [primary, auxiliary] = load_pair(world, &source);
    let id = ENTRY.parse().unwrap();
    let primary_inputs = |world: &World| {
        Arc::clone(
            &world.resource::<PublishedProjectImports>().entries[&primary.id()]
                .1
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
    let mut app = app(&source, LinkedBytes);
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
    let mut app = app(&source, LinkedBytes);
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
    assert!(resident_project_import_sources(world).contains(&id));

    let reopened = RuntimeAssetSource::from_project_dir_with_importers(
        first_dir.path(),
        "assets",
        compound_registry(),
        "test",
    )
    .unwrap();
    set_runtime_asset_source(world, reopened).unwrap();
    assert!(resident_project_import_sources(world).contains(&id));

    set_runtime_asset_source(world, second).unwrap();
    assert!(resident_project_import_sources(world).is_empty());
    assert_eq!(
        world.resource::<Assets<Vec<u8>>>().get(handle).unwrap(),
        b"first"
    );

    assert_eq!(
        reload_asset_product_sync::<Vec<u8>>(world, reference).unwrap(),
        handle
    );
    assert!(resident_project_import_sources(world).contains(&id));
    assert_eq!(
        world.resource::<Assets<Vec<u8>>>().get(handle).unwrap(),
        b"second"
    );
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

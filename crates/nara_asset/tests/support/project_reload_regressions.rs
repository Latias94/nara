use std::{
    fs, thread,
    time::{Duration, Instant},
};

use nara_app::App;
use nara_asset::{
    Asset, AssetDependencyEdge, AssetDependencyKind, AssetError, AssetLoadContext, AssetLoader,
    AssetProductRef, AssetStates, Assets, Handle, LoadState, load_asset_sync, prepare_asset,
};
use nara_core::AssetId;

use super::{fixtures::COMPANION, *};

const OWNER: &str = "0193a100-1111-7000-8000-000000000003";

fn write_source(path: &std::path::Path, id: &str, importer: &str, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    fs::write(
        meta(path),
        format!(r#"(id: "{id}", importer: "{importer}", settings: ())"#),
    )
    .unwrap();
}

fn meta(path: &std::path::Path) -> std::path::PathBuf {
    path.with_file_name(format!(
        "{}.meta",
        path.file_name().unwrap().to_str().unwrap()
    ))
}

fn until(app: &mut App, condition: impl Fn(&App) -> bool) {
    let mut delay = Duration::from_millis(1);
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        if condition(app) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{:?}",
            app.world().resource::<AssetStates>()
        );
        thread::park_timeout(delay.min(deadline.saturating_duration_since(Instant::now())));
        delay = Duration::from_millis(2);
    }
}

fn value<T: Asset>(app: &App, handle: Handle<T>) -> Option<&T> {
    app.world().resource::<Assets<T>>().get(handle)
}

struct Raw;

impl AssetLoader for Raw {
    type Asset = Vec<u8>;
    type Error = io::Error;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Raw)
    }

    fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Vec<u8>, io::Error> {
        Ok(bytes.to_vec())
    }
}

struct Linked(AssetDependencyEdge);

impl AssetLoader for Linked {
    type Asset = Vec<u8>;
    type Error = AssetError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Scene)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Vec<u8>, AssetError> {
        context.record_dependency(self.0);
        Ok(bytes.to_vec())
    }
}

#[test]
fn weak_links_do_not_gate_scene_initial_load_or_reload() {
    let (directory, entry, _) = project(ImporterRegistry::new(), b"unused");
    let scene = entry.with_file_name("main.scene.ron");
    write_source(&scene, OWNER, nara_asset::SCENE_IMPORTER, b"first");
    let source = RuntimeAssetSource::from_project_dir(directory.path(), "assets").unwrap();
    let edge = AssetDependencyEdge::new(
        AssetProductRef::primary("0193a100-1111-7000-8000-000000000004".parse().unwrap()),
        Some(NpakEntryKind::Scene),
        AssetDependencyKind::Weak,
    );
    let mut app = app(&source, Linked(edge));
    let id = OWNER.parse().unwrap();
    let handle = load_asset_sync::<Vec<u8>>(app.world_mut().unwrap(), id).unwrap();
    assert_eq!(value(&app, handle).unwrap(), b"first");
    fs::write(scene, b"second").unwrap();
    until(&mut app, |app| {
        value(app, handle).is_some_and(|value| value == b"second")
    });
    assert_eq!(
        app.world()
            .resource::<AssetServer>()
            .dependency_graph()
            .dependencies_of(AssetProductRef::primary(id)),
        &[edge]
    );
}

#[test]
fn recovering_a_conflict_indexes_the_surviving_pair() {
    let (directory, entry, _) = project(ImporterRegistry::new(), b"original");
    write_source(&entry, ENTRY, "nara.raw", b"original");
    let source = RuntimeAssetSource::from_project_dir(directory.path(), "assets").unwrap();
    let mut app = app(&source, Raw);
    let path = nara_asset::AssetPath::new("entry.fixture").unwrap();
    let id = ENTRY.parse().unwrap();
    let lookup = || source.backend().resolve_path(&path);
    assert_eq!(lookup(), Some(id));

    let duplicate = entry.with_file_name("duplicate.fixture");
    write_source(&duplicate, ENTRY, "nara.raw", b"duplicate");
    until(&mut app, |_| lookup().is_none());
    fs::remove_file(meta(&duplicate)).unwrap();
    fs::remove_file(duplicate).unwrap();
    until(&mut app, |_| lookup() == Some(id));
    let handle = load_asset_sync::<Vec<u8>>(app.world_mut().unwrap(), id).unwrap();
    assert_eq!(value(&app, handle).unwrap(), b"original");
}

#[test]
fn probed_import_products_watch_the_importers_actual_companions() {
    let mut registry = ImporterRegistry::new();
    registry
        .register_adapter(IMPORTER, "1", |bytes, context| {
            let external = context.read_dependency_source(COMPANION.parse().unwrap(), 4096)?;
            let primary = ImportedProduct::new(
                AssetProductRef::primary(context.source_id()),
                NpakEntryKind::Raw,
                bytes.to_vec(),
                vec![],
            );
            let products = (external != b"drop").then(|| {
                ImportedProduct::new(
                    context.named_subproduct("linked").unwrap(),
                    NpakEntryKind::Raw,
                    external,
                    vec![],
                )
            });
            ImportedBundle::new(primary, products.into_iter().collect())
        })
        .unwrap();
    let (directory, entry, _) = project(ImporterRegistry::new(), b"root");
    let scene = entry.with_file_name("main.scene.ron");
    write_source(&scene, OWNER, nara_asset::SCENE_IMPORTER, b"scene");
    let source = RuntimeAssetSource::from_project_dir_with_importers(
        directory.path(),
        "assets",
        registry,
        "test",
    )
    .unwrap();
    let edge = AssetDependencyEdge::new(
        AssetProductRef::named(ENTRY.parse().unwrap(), "linked").unwrap(),
        Some(NpakEntryKind::Raw),
        AssetDependencyKind::Hard,
    );
    let mut app = app(&source, Linked(edge));
    let handle =
        load_asset_sync::<Vec<u8>>(app.world_mut().unwrap(), OWNER.parse().unwrap()).unwrap();
    let state = |app: &App| {
        app.world()
            .resource::<AssetStates>()
            .state(handle.id())
            .unwrap()
            .load_state()
            .clone()
    };
    let companion = entry.with_file_name("companion.bin");
    fs::write(&companion, b"drop").unwrap();
    until(&mut app, |app| {
        matches!(state(app), LoadState::Failed { .. })
    });
    assert_eq!(value(&app, handle).unwrap(), b"scene");
    fs::write(companion, b"restored").unwrap();
    until(&mut app, |app| state(app) == LoadState::Loaded);
}

#[test]
fn archive_fallback_keeps_watching_for_the_original_project_product() {
    use nara_asset::{RuntimeAssetMode, source::asset_id_path};
    use nara_core::vfs::MemoryAssetSource;

    let (directory, entry, _) = project(ImporterRegistry::new(), b"project");
    write_source(&entry, ENTRY, "nara.raw", b"project");
    let id: AssetId = ENTRY.parse().unwrap();
    let mut archive = MemoryAssetSource::new();
    archive.insert(&asset_id_path(id), b"archive").unwrap();
    let archive = RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        archive,
        [(id, NpakEntryKind::Raw)],
    );
    let source = RuntimeAssetSource::from_project_dir(directory.path(), "assets")
        .unwrap()
        .with_product_overrides([], Some(archive));
    let mut app = app(&source, Raw);
    let handle = load_asset_sync::<Vec<u8>>(app.world_mut().unwrap(), id).unwrap();
    let contains =
        |app: &App, expected: &[u8]| value(app, handle).is_some_and(|value| value == expected);
    assert!(contains(&app, b"project"));
    fs::remove_file(&entry).unwrap();
    fs::remove_file(meta(&entry)).unwrap();
    until(&mut app, |app| contains(app, b"archive"));
    write_source(&entry, ENTRY, "nara.raw", b"returned");
    until(&mut app, |app| contains(app, b"returned"));
}

#[test]
fn raw_reads_reject_a_replaced_pair_before_catalogue_refresh() {
    let (directory, entry, _) = project(ImporterRegistry::new(), b"old");
    write_source(&entry, ENTRY, "nara.raw", b"old");
    let source = RuntimeAssetSource::from_project_dir(directory.path(), "assets").unwrap();
    let id: AssetId = ENTRY.parse().unwrap();
    let mut app = app(&source, Raw);
    let handle = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .reserve_product::<Vec<u8>>(AssetProductRef::primary(id))
        .unwrap();
    let prepared = prepare_asset(&source, id, &Raw).unwrap();
    write_source(&entry, OWNER, "nara.raw", b"new identity");
    assert!(prepare_asset(&source, id, &Raw).is_err());
    let path = nara_asset::AssetPath::new("entry.fixture").unwrap();
    until(&mut app, |_| {
        source.backend().resolve_path(&path) == Some(OWNER.parse().unwrap())
    });
    assert!(prepared.publish(app.world_mut().unwrap(), handle).is_err());
    assert!(value(&app, handle).is_none());
}

#[test]
fn managed_requests_reuse_both_siblings_after_a_failed_atomic_reload() {
    use nara_asset::{AssetRequestStatus, AssetRequests, load_asset_product_sync};

    struct RejectBroken;
    impl AssetLoader for RejectBroken {
        type Asset = Vec<u8>;
        type Error = io::Error;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            Some(NpakEntryKind::Raw)
        }

        fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Vec<u8>, Self::Error> {
            if bytes == b"broken" {
                return Err(io::Error::other("invalid sibling"));
            }
            Ok(bytes.to_vec())
        }
    }

    let (_directory, entry, source) = project(fixtures::compound_registry(), b"main-v1|aux-v1");
    let mut app = app(&source, RejectBroken);
    let id = ENTRY.parse().unwrap();
    let products = [
        AssetProductRef::primary(id),
        AssetProductRef::named(id, "auxiliary").unwrap(),
    ];
    let handles = products.map(|product| {
        load_asset_product_sync::<Vec<u8>>(app.world_mut().unwrap(), product).unwrap()
    });
    fs::write(entry, b"main-v2|broken").unwrap();
    until(&mut app, |app| {
        let states = app.world().resource::<AssetStates>();
        handles.iter().all(|handle| {
            matches!(
                states.state(handle.id()).unwrap().load_state(),
                LoadState::Failed { .. }
            )
        })
    });

    let tickets = products.map(|product| {
        app.world_mut()
            .unwrap()
            .resource_mut::<AssetRequests>()
            .request_product::<Vec<u8>>(product)
    });
    until(&mut app, |_| {
        tickets
            .iter()
            .all(|ticket| !matches!(ticket.status(), AssetRequestStatus::Pending(_)))
    });
    for (handle, ticket) in handles.into_iter().zip(tickets) {
        assert!(matches!(ticket.status(), AssetRequestStatus::Ready(ready) if ready == handle));
    }
    assert_eq!(value(&app, handles[0]).unwrap(), b"main-v1");
    assert_eq!(value(&app, handles[1]).unwrap(), b"aux-v1");
}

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

    struct Bytes(Arc<AtomicUsize>);

    impl AssetLoader for Bytes {
        type Asset = Vec<u8>;
        type Error = std::convert::Infallible;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            None
        }

        fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Vec<u8>, Self::Error> {
            if bytes == b"in flight" {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
            Ok(bytes.to_vec())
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
    app.set_asset_source(source).unwrap();
    app.register_asset_loader(Bytes(Arc::clone(&reads)))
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
    app.world_mut().unwrap().resource_scope(
        |world, mut watcher: nara_ecs::Mut<ProjectImportWatch>| {
            watcher.invalidate(world);
            watcher.catalogue = Some(CatalogueRefresh {
                paths: None,
                retry: Retry {
                    due: Instant::now() + Duration::from_secs(30),
                    attempt: 0,
                },
                task: None,
            });
        },
    );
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
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(reads.load(Ordering::Relaxed), 1);

    app.world_mut().unwrap().resource_scope(
        |world, mut watcher: nara_ecs::Mut<ProjectImportWatch>| {
            watcher.invalidate(world);
            watcher.catalogue = None;
            watcher.reported_remount_error = true;
        },
    );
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
        std::thread::sleep(Duration::from_millis(1));
    }
}

#![cfg(all(
    feature = "runtime",
    feature = "authoring",
    feature = "hot-reload",
    any(unix, windows)
))]

use std::{io, sync::Arc};

#[cfg(feature = "cook")]
use std::fs;

use nara_asset as asset_api;
#[cfg(feature = "cook")]
use nara_asset::RuntimeAssetSource;
use nara_asset::{
    AssetLoadContext, AssetLoader, AssetProductRef, AssetServer, Assets, ImportedBundle,
    ImportedProduct, ImporterRegistry, NpakEntryKind,
};

#[path = "support/runtime_project_imports.rs"]
mod fixtures;

#[cfg(feature = "cook")]
use fixtures::compound_registry;
use fixtures::{ENTRY, IMPORTER, app, project};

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

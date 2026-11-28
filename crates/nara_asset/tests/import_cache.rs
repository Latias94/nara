#![cfg(all(feature = "cook", any(unix, windows)))]

use std::{
    convert::Infallible,
    fs, io,
    sync::{Arc, Barrier},
    thread,
};

use nara_asset::{
    AssetImporter, AssetMeta, AssetProductRef, ImportContext, ImportError, ImportedBundle,
    ImportedProduct, ImportedProductId, ImporterRegistry, NpakEntryKind,
    cook::{ImportCache, ImportCacheError, ImportCacheKey},
    source::{MemoryAssetSource, asset_id_path},
};
use nara_core::AssetId;

const SOURCE_ID: &str = "0193a100-1111-7000-8000-000000000001";
const DEPENDENCY_ID: &str = "0193a100-1111-7000-8000-000000000002";

fn sidecar(importer: &str) -> AssetMeta {
    AssetMeta::from_ron(format!(
        "AssetMeta(id:\"{SOURCE_ID}\",importer:\"{importer}\",settings:())"
    ))
    .unwrap()
}

fn import_bundle(bytes: &[u8], ctx: &ImportContext<'_>) -> Result<ImportedBundle, ImportError> {
    let primary = AssetProductRef::primary(ctx.source_id());
    let preview = ctx.named_subproduct("preview")?;
    let details = ctx.named_subproduct("details")?;
    let dependency = AssetProductRef::from_asset_id(
        DEPENDENCY_ID.parse().unwrap(),
        ImportedProductId::parse_subproduct("e258e5ce-d40b-4ee1-b647-2c284f0b032e")?,
    );
    ImportedBundle::new(
        ImportedProduct::new(
            primary,
            NpakEntryKind::Model,
            bytes.to_vec(),
            vec![preview, dependency],
        ),
        vec![
            ImportedProduct::new(
                details,
                NpakEntryKind::Raw,
                bytes.to_vec(),
                vec![dependency],
            ),
            ImportedProduct::new(preview, NpakEntryKind::Mesh, bytes.to_vec(), vec![details]),
        ],
    )
}

#[test]
fn cache_frames_each_input_and_does_not_reinvoke_a_hit() {
    let root = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(root.path()).unwrap();
    let key = ImportCacheKey::new(b"abc", b"def", "image.v1", "pc");
    for other in [
        ImportCacheKey::new(b"ab", b"cdef", "image.v1", "pc"),
        ImportCacheKey::new(b"xyz", b"def", "image.v1", "pc"),
        ImportCacheKey::new(b"abc", b"xyz", "image.v1", "pc"),
        ImportCacheKey::new(b"abc", b"def", "image.v2", "pc"),
        ImportCacheKey::new(b"abc", b"def", "image.v1", "mobile"),
    ] {
        assert_ne!(key, other);
    }
    assert_eq!(cache.read(key).unwrap(), None);
    assert!(matches!(
        cache.get_or_insert_with(key, || Err("bad image")),
        Err(ImportCacheError::Produce("bad image"))
    ));
    assert_eq!(cache.read(key).unwrap(), None);
    assert_eq!(
        cache
            .get_or_insert_with(key, || Ok::<_, Infallible>(b"output".to_vec()))
            .unwrap(),
        b"output"
    );
    let reopened = ImportCache::new(root.path()).unwrap();
    let result = reopened
        .get_or_insert_with::<Infallible>(key, || panic!("a hit must not call the producer"))
        .unwrap();
    assert_eq!(result, b"output");
}

#[test]
fn competing_producers_only_return_the_complete_published_winner() {
    let root = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(root.path()).unwrap();
    let key = ImportCacheKey::new(b"image", b"sidecar", "image.v1", "pc");
    let barrier = Arc::new(Barrier::new(2));
    let outputs: Vec<_> = [123u8, 249]
        .map(|byte| {
            let cache = cache.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                cache
                    .get_or_insert_with(key, || {
                        barrier.wait();
                        Ok::<_, Infallible>(vec![byte; 65_536])
                    })
                    .unwrap()
            })
        })
        .into_iter()
        .map(|task| task.join().unwrap())
        .collect();
    let winner = cache.read(key).unwrap().unwrap();
    assert_eq!(outputs, [winner.clone(), winner]);
    assert_eq!(
        fs::read_dir(root.path().join(".nara/cache"))
            .unwrap()
            .count(),
        1
    );
}

#[test]
fn cache_rejects_non_directory_scope_and_checks_cached_payload_integrity() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join(".nara");
    fs::write(&state, b"not a directory").unwrap();
    assert_eq!(
        ImportCache::new(root.path()).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    fs::remove_file(&state).unwrap();
    let cache = ImportCache::new(root.path()).unwrap();
    let key = ImportCacheKey::new(b"src", b"meta", "v1", "target");
    cache
        .get_or_insert_with(key, || Ok::<_, Infallible>(b"artifact".to_vec()))
        .unwrap();
    let file = fs::read_dir(state.join("cache"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let mut bytes = fs::read(file.path()).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(file.path(), &bytes).unwrap();
    assert_eq!(
        cache.read(key).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn bundles_round_trip_exact_products_and_keep_primary_cache_entries_readable() {
    let root = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(root.path()).unwrap();
    let meta = sidecar("test.bundle");
    let ctx = ImportContext::new(&meta, "pc");
    let mut registry = ImporterRegistry::new();
    registry
        .register_limited_adapter("test.bundle", "v1", 8, import_bundle)
        .unwrap();
    let importer = registry.resolve(&meta).unwrap();
    assert_eq!(importer.source_limit(), 8);
    assert!(matches!(
        registry.import(b"ninebytes", &ctx),
        Err(ImportError::SourceTooLarge {
            actual: 9,
            limit: 8
        })
    ));
    let source = b"payload";
    let key = ImportCacheKey::new(
        source,
        meta.as_ron().as_bytes(),
        importer.version(),
        ctx.target(),
    );
    cache
        .get_or_insert_with(key, || Ok::<_, Infallible>(b"legacy".to_vec()))
        .unwrap();
    assert_eq!(cache.read_bundle(key).unwrap(), None);

    let bundle = cache
        .get_or_insert_bundle_with(key, || registry.import(source, &ctx))
        .unwrap();
    let preview = ctx.named_subproduct("preview").unwrap();
    assert_eq!(
        preview.product().as_subproduct().unwrap().get_version_num(),
        5
    );
    assert_eq!(
        preview,
        ImportContext::new(&meta, "mobile")
            .named_subproduct("preview")
            .unwrap()
    );
    assert_eq!(bundle.get(preview).unwrap().kind, NpakEntryKind::Mesh);
    assert_eq!(bundle.primary().dependencies[0], preview);
    assert!(!bundle.primary().dependencies[1].is_primary());

    let reopened = ImportCache::new(root.path()).unwrap();
    assert_eq!(reopened.read(key).unwrap().unwrap(), b"legacy");
    assert_eq!(
        reopened
            .get_or_insert_bundle_with::<Infallible>(key, || panic!("bundle hit ran the importer"))
            .unwrap(),
        bundle
    );

    let mut entries = fs::read_dir(root.path().join(".nara/cache")).unwrap();
    let entry = entries
        .find_map(|entry| {
            let entry = entry.unwrap();
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("bundle-")
                .then(|| entry.path())
        })
        .unwrap();
    let mut bytes = fs::read(&entry).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(entry, bytes).unwrap();
    assert_eq!(
        reopened.read_bundle(key).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}

#[test]
fn competing_bundle_producers_publish_one_complete_result() {
    let root = tempfile::tempdir().unwrap();
    let meta = sidecar("test.bundle");
    let cache = ImportCache::new(root.path()).unwrap();
    let key = ImportCacheKey::new(b"source", meta.as_ron().as_bytes(), "v1", "pc");
    assert!(matches!(
        cache.get_or_insert_bundle_with(key, || Err("bad source")),
        Err(ImportCacheError::Produce("bad source"))
    ));
    assert_eq!(cache.read_bundle(key).unwrap(), None);

    let barrier = Arc::new(Barrier::new(2));
    let tasks = [b"first", b"other"].map(|bytes| {
        let cache = cache.clone();
        let meta = meta.clone();
        let barrier = Arc::clone(&barrier);
        thread::spawn(move || {
            cache
                .get_or_insert_bundle_with(key, || {
                    barrier.wait();
                    import_bundle(bytes, &ImportContext::new(&meta, "pc"))
                })
                .unwrap()
        })
    });
    let winner = tasks.map(|task| task.join().unwrap());
    let stored = cache.read_bundle(key).unwrap().unwrap();
    assert_eq!(winner, [stored.clone(), stored]);
    assert_eq!(winner[0].products().count(), 3);
    assert_eq!(
        fs::read_dir(root.path().join(".nara/cache"))
            .unwrap()
            .count(),
        1
    );
}

#[test]
fn registry_allows_external_reads_for_uncached_importers() {
    struct ExternalReader(AssetId);

    impl AssetImporter for ExternalReader {
        fn id(&self) -> &str {
            "test.external-reader"
        }

        fn version(&self) -> &str {
            "v1"
        }

        fn caches_outputs(&self) -> bool {
            false
        }

        fn import(&self, _: &[u8], ctx: &ImportContext<'_>) -> Result<ImportedBundle, ImportError> {
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                ctx.read_source(self.0)?,
                vec![AssetProductRef::primary(self.0)],
            ))
        }
    }

    let dependency = DEPENDENCY_ID.parse().unwrap();
    let mut sources = MemoryAssetSource::new();
    sources
        .insert(&asset_id_path(dependency), b"dependency".to_vec())
        .unwrap();
    let mut registry = ImporterRegistry::new();
    registry
        .register_adapter("test.cacheable", "v1", move |bytes, ctx| {
            ExternalReader(dependency).import(bytes, ctx)
        })
        .unwrap();
    registry.register(ExternalReader(dependency)).unwrap();

    let meta = sidecar("test.cacheable");
    let ctx = ImportContext::new(&meta, "pc").with_source(&sources);
    assert!(
        matches!(registry.import(b"", &ctx), Err(ImportError::CachedDependencyRead(id)) if id == dependency)
    );

    let meta = sidecar("test.external-reader");
    assert!(!registry.get(meta.importer()).unwrap().caches_outputs());
    let ctx = ImportContext::new(&meta, "pc").with_source(&sources);
    let bundle = registry.import(b"", &ctx).unwrap();
    assert_eq!(bundle.primary().bytes, b"dependency");
    assert_eq!(
        bundle.primary().dependencies,
        [AssetProductRef::primary(dependency)]
    );
}

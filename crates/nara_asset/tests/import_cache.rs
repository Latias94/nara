#![cfg(all(feature = "cook", any(unix, windows)))]

use std::{
    convert::Infallible,
    fs, io,
    panic::RefUnwindSafe,
    path::Path,
    sync::{Arc, Barrier, Mutex, mpsc},
    thread,
    time::Duration,
};

use nara_asset::{
    AssetImporter, AssetMeta, AssetPathScope, AssetProductRef, AssetScanMode, AssetSourcePath,
    ImportContext, ImportDependencyIo, ImportError, ImportedBundle, ImportedProduct,
    ImportedProductId, ImporterRegistry, NpakEntryKind, ProjectAssetDatabase,
    cook::{ImportCache, ImportCacheError, ImportCacheKey},
    source::{MemoryAssetSource, ProjectAssetSource, asset_id_path},
};
use nara_core::{AssetId, vfs::DirAssetSource};

const SOURCE_ID: &str = "0193a100-1111-7000-8000-000000000001";
const DEPENDENCY_ID: &str = "0193a100-1111-7000-8000-000000000002";
const OTHER_ID: &str = "0193a100-1111-7000-8000-000000000003";
const COMPOUND: &str = "test.compound";

fn add_source(root: &Path, path: &str, id: &str, importer: &str, bytes: &[u8]) {
    let sidecar = root.join(format!("{path}.meta"));
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, bytes).unwrap();
    fs::write(
        sidecar,
        format!("AssetMeta(id:\"{id}\",importer:\"{importer}\",settings:())"),
    )
    .unwrap();
}

fn asset_root() -> AssetSourcePath {
    AssetSourcePath::new("assets").unwrap()
}

fn scan(root: &Path) -> ProjectAssetDatabase {
    ProjectAssetDatabase::scan(root, &[asset_root()], AssetScanMode::ReadOnly).unwrap()
}

fn context<'a>(meta: &'a AssetMeta, source: &ProjectAssetSource<'a>) -> ImportContext<'a> {
    ImportContext::new(meta, "pc").with_project_source(source, AssetPathScope::under(asset_root()))
}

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
    let root = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(root.path()).unwrap();
    for _ in 0..2 {
        assert_eq!(
            cache.get_or_import_bundle(&registry, b"", &ctx).unwrap(),
            (bundle.clone(), false)
        );
    }
    assert_eq!(
        fs::read_dir(root.path().join(".nara/cache"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn contextual_cache_validates_companion_content_metadata_and_identity() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let entry = "assets/models/ship.gltf";
    let companion = "assets/data/mesh.bin";
    add_source(root, entry, SOURCE_ID, COMPOUND, b"gltf");
    add_source(root, companion, DEPENDENCY_ID, "nara.raw", b"ab");
    let directory = DirAssetSource::new(root).unwrap();
    let database = scan(root);
    let meta = sidecar(COMPOUND);
    let source = ProjectAssetSource::new(&directory, &database);
    let ctx = context(&meta, &source);
    let mut registry = ImporterRegistry::new();
    registry
        .register_adapter(COMPOUND, "1", |_, ctx| {
            let id = ctx.resolve_relative_path("../data/mesh.bin")?;
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                ctx.read_dependency_source(id, 2)?,
                vec![AssetProductRef::primary(id)],
            ))
        })
        .unwrap();

    let cache = ImportCache::new(root).unwrap();
    let (initial, hit) = cache
        .get_or_import_bundle(&registry, b"gltf", &ctx)
        .unwrap();
    assert!(!hit);
    assert_eq!(initial.primary().bytes, b"ab");
    let reopened = ImportCache::new(root).unwrap();
    assert_eq!(
        reopened
            .get_or_import_bundle(&registry, b"gltf", &ctx)
            .unwrap(),
        (initial, true)
    );

    fs::write(root.join(companion), b"cd").unwrap();
    let (changed, hit) = reopened
        .get_or_import_bundle(&registry, b"gltf", &ctx)
        .unwrap();
    assert!(!hit);
    assert_eq!(changed.primary().bytes, b"cd");
    let companion_meta = root.join(format!("{companion}.meta"));
    let mut sidecar = fs::read_to_string(&companion_meta).unwrap();
    sidecar.push_str("\n// updated source metadata\n");
    fs::write(&companion_meta, sidecar).unwrap();
    assert_eq!(
        reopened
            .get_or_import_bundle(&registry, b"gltf", &ctx)
            .unwrap(),
        (changed, false)
    );

    fs::rename(root.join(companion), root.join("assets/data/moved.bin")).unwrap();
    fs::rename(companion_meta, root.join("assets/data/moved.bin.meta")).unwrap();
    add_source(root, companion, OTHER_ID, "nara.raw", b"cd");
    assert!(matches!(
        reopened.get_or_import_bundle(&registry, b"gltf", &ctx),
        Err(ImportCacheError::Produce(
            ImportError::ResolveDependency { .. }
        ))
    ));
    let rescanned = scan(root);
    let source = ProjectAssetSource::new(&directory, &rescanned);
    let ctx = context(&meta, &source);
    let (rebound, hit) = reopened
        .get_or_import_bundle(&registry, b"gltf", &ctx)
        .unwrap();
    assert!(!hit);
    assert_eq!(
        rebound.primary().dependencies,
        [AssetProductRef::primary(OTHER_ID.parse().unwrap())]
    );
}

#[test]
fn a_moved_entry_resolves_companions_again_even_if_the_original_input_survives() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let entry = "assets/previous/ship.obj";
    let moved = "assets/current/ship.obj";
    add_source(root, entry, SOURCE_ID, COMPOUND, b"obj");
    add_source(
        root,
        "assets/previous/ship.mtl",
        DEPENDENCY_ID,
        "nara.raw",
        b"previous",
    );
    add_source(
        root,
        "assets/current/ship.mtl",
        OTHER_ID,
        "nara.raw",
        b"current",
    );
    let directory = DirAssetSource::new(root).unwrap();
    let meta = sidecar(COMPOUND);
    let cache = ImportCache::new(root).unwrap();
    let mut registry = ImporterRegistry::new();
    registry
        .register_adapter(COMPOUND, "1", |_, ctx| {
            let id = ctx.resolve_relative_path("ship.mtl")?;
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                ctx.read_dependency_source(id, 64)?,
                vec![],
            ))
        })
        .unwrap();
    let import = || {
        let database = scan(root);
        let source = ProjectAssetSource::new(&directory, &database);
        cache
            .get_or_import_bundle(&registry, b"obj", &context(&meta, &source))
            .unwrap()
    };
    let (before, _) = import();
    assert_eq!(before.primary().bytes, b"previous");
    fs::rename(root.join(entry), root.join(moved)).unwrap();
    fs::rename(
        root.join(format!("{entry}.meta")),
        root.join(format!("{moved}.meta")),
    )
    .unwrap();
    let (after, hit) = import();
    assert!(!hit);
    assert_eq!(after.primary().bytes, b"current");
    assert_eq!(import(), (after, true));
}

#[test]
fn only_explicitly_path_independent_adapters_hit_after_a_move() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let entry = "assets/source.bin";
    let moved = "assets/moved.bin";
    add_source(root, entry, SOURCE_ID, COMPOUND, b"entry");
    let directory = DirAssetSource::new(root).unwrap();
    let meta = sidecar(COMPOUND);
    let cache = ImportCache::new(root).unwrap();
    let mut independent = ImporterRegistry::new();
    independent
        .register_path_independent_adapter(COMPOUND, "1", |bytes, ctx| {
            assert!(ctx.source_path().is_none());
            assert!(ctx.dependency_io().is_none());
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                bytes.to_vec(),
                vec![],
            ))
        })
        .unwrap();
    let mut path_aware = ImporterRegistry::new();
    path_aware
        .register_adapter(COMPOUND, "1", |_, ctx| {
            let path = ctx.source_path().unwrap().as_str();
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                path.as_bytes().to_vec(),
                vec![],
            ))
        })
        .unwrap();
    let import = |registry: &ImporterRegistry| {
        let database = scan(root);
        let source = ProjectAssetSource::new(&directory, &database);
        cache
            .get_or_import_bundle(registry, b"entry", &context(&meta, &source))
            .unwrap()
    };

    let (stock, hit) = import(&independent);
    assert!(!hit);
    assert_eq!(import(&path_aware).0.primary().bytes, entry.as_bytes());
    fs::rename(root.join(entry), root.join(moved)).unwrap();
    fs::rename(
        root.join(format!("{entry}.meta")),
        root.join(format!("{moved}.meta")),
    )
    .unwrap();
    assert_eq!(import(&independent), (stock, true));
    let (adjusted, hit) = import(&path_aware);
    assert!(!hit);
    assert_eq!(adjusted.primary().bytes, moved.as_bytes());
}

#[test]
fn owned_reader_enforces_scope_and_limits_and_missing_companions_skip_publication() {
    fn assert_owned_reader<T: Send + Sync + RefUnwindSafe + 'static>() {}
    assert_owned_reader::<ImportDependencyIo>();

    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    add_source(root, "assets/models/ship.obj", SOURCE_ID, COMPOUND, b"obj");
    add_source(root, "shared/outside.bin", OTHER_ID, "nara.raw", b"outside");
    let directory = DirAssetSource::new(root).unwrap();
    let meta = sidecar(COMPOUND);
    let mut registry = ImporterRegistry::new();
    registry
        .register_adapter(COMPOUND, "1", |_, ctx| {
            let io = ctx.dependency_io().unwrap();
            assert_eq!(io.entry_path(), "models/ship.obj");
            let bytes = match io.read_path("optional.bin", 8) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => b"fallback".to_vec(),
                Err(error) => return Err(ImportError::adapter(error)),
            };
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                bytes,
                vec![],
            ))
        })
        .unwrap();
    let cache = ImportCache::new(root).unwrap();
    let database = ProjectAssetDatabase::scan(
        root,
        &[asset_root(), AssetSourcePath::new("shared").unwrap()],
        AssetScanMode::ReadOnly,
    )
    .unwrap();
    let source = ProjectAssetSource::new(&directory, &database);
    let ctx = context(&meta, &source);
    let io = ctx.dependency_io().unwrap();
    assert_eq!(
        ctx.source_path().unwrap().as_str(),
        "assets/models/ship.obj"
    );
    assert!(
        matches!(ctx.resolve_relative_path("../../shared/outside.bin"), Err(ImportError::ResolveDependency { source, .. }) if source.kind() == io::ErrorKind::PermissionDenied)
    );
    assert!(
        matches!(ctx.read_dependency_source(OTHER_ID.parse().unwrap(), usize::MAX), Err(ImportError::ReadDependency { source, .. }) if source.kind() == io::ErrorKind::PermissionDenied)
    );
    assert_eq!(
        io.read_path("/shared/outside.bin", 8).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        io.read_path("models/ship.obj", 2).unwrap_err().kind(),
        io::ErrorKind::FileTooLarge
    );

    for _ in 0..2 {
        let (bundle, hit) = cache.get_or_import_bundle(&registry, b"obj", &ctx).unwrap();
        assert!(!hit);
        assert_eq!(bundle.primary().bytes, b"fallback");
    }
    assert_eq!(fs::read_dir(root.join(".nara/cache")).unwrap().count(), 0);

    add_source(
        root,
        "assets/optional.bin",
        DEPENDENCY_ID,
        "nara.raw",
        b"present",
    );
    let database = scan(root);
    let source = ProjectAssetSource::new(&directory, &database);
    let ctx = context(&meta, &source);
    let (bundle, hit) = cache.get_or_import_bundle(&registry, b"obj", &ctx).unwrap();
    assert!(!hit);
    assert_eq!(bundle.primary().bytes, b"present");
    assert_eq!(
        cache.get_or_import_bundle(&registry, b"obj", &ctx).unwrap(),
        (bundle, true)
    );

    fs::remove_file(root.join("assets/optional.bin")).unwrap();
    let (absent, hit) = cache.get_or_import_bundle(&registry, b"obj", &ctx).unwrap();
    assert!(!hit);
    assert_eq!(absent.primary().bytes, b"fallback");
}

#[test]
fn a_concurrent_publish_with_older_inputs_is_revalidated_before_reuse() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    add_source(root, "assets/ship.obj", SOURCE_ID, COMPOUND, b"obj");
    add_source(root, "assets/ship.mtl", DEPENDENCY_ID, "nara.raw", b"old");
    let (sample, sampled) = mpsc::channel();
    let (finish, release) = mpsc::channel();
    let release = Mutex::new(release);
    let mut registry = ImporterRegistry::new();
    registry
        .register_adapter(COMPOUND, "1", move |_, ctx| {
            let bytes = ctx
                .dependency_io()
                .unwrap()
                .read_path("ship.mtl", 3)
                .map_err(ImportError::adapter)?;
            if bytes == b"old" {
                sample.send(()).unwrap();
                release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
            }
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                bytes,
                vec![],
            ))
        })
        .unwrap();
    let cache = ImportCache::new(root).unwrap();
    let directory = DirAssetSource::new(root).unwrap();
    let database = scan(root);
    let meta = sidecar(COMPOUND);
    let import = || {
        let source = ProjectAssetSource::new(&directory, &database);
        cache.get_or_import_bundle(&registry, b"obj", &context(&meta, &source))
    };
    thread::scope(|threads| {
        let older = threads.spawn(import);
        sampled.recv_timeout(Duration::from_secs(10)).unwrap();
        let newer = fs::write(root.join("assets/ship.mtl"), b"new").map(|()| import());
        finish.send(()).unwrap();
        let (older, _) = older.join().unwrap().unwrap();
        let (newer, hit) = newer.unwrap().unwrap();
        assert_eq!(older.primary().bytes, b"old");
        assert_eq!(newer.primary().bytes, b"new");
        assert!(!hit);
        assert_eq!(import().unwrap(), (newer.clone(), false));
        assert_eq!(import().unwrap(), (newer, true));
    });
}

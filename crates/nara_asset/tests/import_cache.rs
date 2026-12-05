#![cfg(all(feature = "cook", any(unix, windows)))]

use std::{
    convert::Infallible,
    fs, io,
    panic::RefUnwindSafe,
    path::{Path, PathBuf},
    sync::{Arc, Barrier, Mutex, mpsc},
    thread,
    time::Duration,
};

use nara_asset::{
    AssetImporter, AssetMeta, AssetPathScope, AssetProductRef, AssetScanMode, AssetSourcePath,
    CUSTOM_TAG_BIT, ImportContext, ImportDependencyIo, ImportError, ImportedBundle,
    ImportedProduct, ImportedProductId, ImporterRegistry, NpakEntryKind, ProductCompression,
    ProjectAssetDatabase,
    cook::{
        ContentFingerprint, DependencyFingerprint, ImportCache, ImportCacheError, ImportCacheKey,
    },
    source::{MemoryAssetSource, ProjectAssetSource, asset_id_path},
};
use nara_core::{AssetId, vfs::DirAssetSource};

const SOURCE_ID: &str = "0193a100-1111-7000-8000-000000000001";
const DEPENDENCY_ID: &str = "0193a100-1111-7000-8000-000000000002";
const OTHER_ID: &str = "0193a100-1111-7000-8000-000000000003";
const COMPOUND: &str = "test.compound";
const CACHE_HEADER_BYTES: usize = 4 + blake3::OUT_LEN;
const BUNDLE_CHECKSUM_DOMAIN: &[u8] = b"nara.import-cache.bundle.v1\0";
const EMPTY_MANIFEST_BYTES: usize = 2 * size_of::<u32>();

fn cache_entry(root: &Path) -> PathBuf {
    let mut entries = cache_entries(root);
    let path = entries.next().unwrap();
    assert!(entries.next().is_none());
    path
}

fn cache_entries(root: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(root.join(".nara/cache"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.file_name().unwrap() != ".gc.lock")
}

fn frame_cache_entry(path: &Path, magic: &[u8; 4], domain: &[u8], payload: &[u8]) -> Vec<u8> {
    let filename = path.file_stem().unwrap().to_str().unwrap();
    let key = blake3::Hash::from_hex(filename.strip_prefix("bundle-").unwrap()).unwrap();
    let mut checksum = blake3::Hasher::new();
    checksum.update(domain);
    checksum.update(key.as_bytes());
    checksum.update(payload);
    [magic, checksum.finalize().as_bytes().as_slice(), payload].concat()
}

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
    assert_eq!(cache.read_bundle(key).unwrap(), None);
    assert!(matches!(
        cache.get_or_insert_bundle_with(key, || Err("bad image")),
        Err(ImportCacheError::Produce("bad image"))
    ));
    assert_eq!(cache.read_bundle(key).unwrap(), None);
    let bundle = ImportedBundle::primary_only(
        SOURCE_ID.parse().unwrap(),
        NpakEntryKind::Raw,
        b"output".to_vec(),
        vec![],
    );
    assert_eq!(
        cache
            .get_or_insert_bundle_with(key, || Ok::<_, Infallible>(bundle.clone()))
            .unwrap(),
        bundle
    );
    let reopened = ImportCache::new(root.path()).unwrap();
    let result = reopened
        .get_or_insert_bundle_with::<Infallible>(key, || panic!("a hit must not call the producer"))
        .unwrap();
    assert_eq!(result, bundle);
}

#[test]
fn unstamped_nic1_keys_miss_even_with_a_valid_old_entry() {
    let root = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(root.path()).unwrap();
    let key = ImportCacheKey::new(b"source", b"meta", "v1", "target");
    let bundle = ImportedBundle::primary_only(
        SOURCE_ID.parse().unwrap(),
        NpakEntryKind::Raw,
        b"bytes".to_vec(),
        vec![],
    );
    cache
        .get_or_insert_bundle_with(key, || Ok::<_, Infallible>(bundle.clone()))
        .unwrap();
    let stamped_path = cache_entry(root.path());
    let mut unstamped = blake3::Hasher::new();
    unstamped.update(b"nara.import-cache.key.v1\0");
    for field in [b"source".as_slice(), b"meta", b"v1", b"target"] {
        unstamped.update(&(field.len() as u64).to_le_bytes());
        unstamped.update(field);
    }
    let old_path = stamped_path.with_file_name(format!("bundle-{}.bin", unstamped.finalize()));
    assert_ne!(old_path, stamped_path);
    let bytes = fs::read(&stamped_path).unwrap();
    fs::remove_file(stamped_path).unwrap();
    fs::write(
        &old_path,
        frame_cache_entry(
            &old_path,
            b"NIC1",
            BUNDLE_CHECKSUM_DOMAIN,
            &bytes[CACHE_HEADER_BYTES..],
        ),
    )
    .unwrap();

    assert_eq!(cache.read_bundle(key).unwrap(), None);
    assert_eq!(
        cache
            .get_or_insert_bundle_with(key, || Ok::<_, Infallible>(bundle.clone()))
            .unwrap(),
        bundle
    );
}

#[test]
fn cache_rejects_non_directory_scope() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join(".nara");
    fs::write(&state, b"not a directory").unwrap();
    assert_eq!(
        ImportCache::new(root.path()).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
}

#[test]
fn cache_rejects_corrupt_and_transitional_entries() {
    let root = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(root.path()).unwrap();
    let meta = sidecar("test.bundle");
    let key = ImportCacheKey::new(b"src", b"meta", "v1", "target");
    cache
        .get_or_insert_bundle_with(key, || {
            import_bundle(b"src", &ImportContext::new(&meta, "pc"))
        })
        .unwrap();
    let path = cache_entry(root.path());
    let bytes = fs::read(&path).unwrap();
    let assert_invalid = || {
        assert_eq!(
            cache.read_bundle(key).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    };
    for offset in [0, 4, bytes.len() - 1] {
        let mut corrupted = bytes.clone();
        corrupted[offset] ^= 1;
        fs::write(&path, corrupted).unwrap();
        assert_invalid();
    }

    let payload = &bytes[CACHE_HEADER_BYTES..];
    let mut trailing = payload.to_vec();
    trailing.push(0);
    fs::write(
        &path,
        frame_cache_entry(&path, b"NIC1", BUNDLE_CHECKSUM_DOMAIN, &trailing),
    )
    .unwrap();
    assert_invalid();

    for (domain, payload) in [
        (BUNDLE_CHECKSUM_DOMAIN, &payload[4..]),
        (b"nara.import-cache.bundle.v2\0".as_slice(), payload),
    ] {
        fs::write(&path, frame_cache_entry(&path, b"NIC2", domain, payload)).unwrap();
        assert_invalid();
    }

    let primary = frame_cache_entry(&path, b"NIC1", b"nara.import-cache.payload.v1\0", payload);
    let legacy_filename = path
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .replacen("bundle-", "asset-", 1);
    fs::remove_file(&path).unwrap();
    fs::write(path.with_file_name(legacy_filename), &primary).unwrap();
    assert_eq!(cache.read_bundle(key).unwrap(), None);
    fs::write(&path, primary).unwrap();
    assert_invalid();
}

#[test]
fn explicit_import_replaces_truncated_and_checksum_invalid_entries() {
    let root = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(root.path()).unwrap();
    let key = ImportCacheKey::new(b"source", b"meta", "v1", "target");
    let bundle = ImportedBundle::primary_only(
        SOURCE_ID.parse().unwrap(),
        NpakEntryKind::Raw,
        b"product".to_vec(),
        vec![],
    );
    let produce = || Ok::<_, Infallible>(bundle.clone());
    cache.get_or_insert_bundle_with(key, produce).unwrap();
    let path = cache_entry(root.path());
    let mut corrupted = fs::read(&path).unwrap();
    corrupted[CACHE_HEADER_BYTES] ^= 1;
    for invalid in [b"NIC1".as_slice(), &corrupted] {
        fs::write(&path, invalid).unwrap();
        assert_eq!(
            cache.read_bundle(key).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            cache.get_or_insert_bundle_with(key, produce).unwrap(),
            bundle
        );
        assert_eq!(cache.read_bundle(key).unwrap(), Some(bundle.clone()));
    }
}

#[test]
fn explicit_keys_round_trip_exact_products_after_an_empty_manifest() {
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
    assert_eq!(reopened.read_bundle(key).unwrap(), Some(bundle));
    let path = cache_entry(root.path());
    let bytes = fs::read(&path).unwrap();
    let payload = &bytes[CACHE_HEADER_BYTES..];
    assert_eq!(
        bytes,
        frame_cache_entry(&path, b"NIC1", BUNDLE_CHECKSUM_DOMAIN, payload)
    );
    let (manifest, bundle) = payload.split_at(EMPTY_MANIFEST_BYTES);
    assert_eq!(manifest, &[0; EMPTY_MANIFEST_BYTES]);
    assert_eq!(&bundle[..4], &3u32.to_le_bytes());
    assert_eq!(&bundle[36..52], b"\x0e\0\0\0\0\0\0\0\x02\0\0\0\x07\0\0\0");
}

#[test]
fn nic1_preserves_custom_kinds_and_compression_hints_but_rejects_reserved_tags() {
    let root = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(root.path()).unwrap();
    let key = ImportCacheKey::new(b"source", b"meta", "dialogue.v1", "pc");
    let kind = NpakEntryKind::custom("vendor.dialogue.v1").unwrap();
    let reference = AssetProductRef::primary(SOURCE_ID.parse().unwrap());
    let product = |reference, kind, compression| {
        ImportedProduct::new(reference, kind, b"dialogue".to_vec(), vec![])
            .with_compression(compression)
    };
    let bundle = ImportedBundle::new(
        product(reference, kind, ProductCompression::None),
        [
            ProductCompression::Lz4,
            ProductCompression::Zstd,
            ProductCompression::Auto,
        ]
        .into_iter()
        .enumerate()
        .map(|(index, compression)| {
            let subproduct =
                ImportedProductId::subproduct(uuid::Uuid::from_u128(index as u128 + 1)).unwrap();
            product(
                AssetProductRef::from_asset_id(reference.source_id(), subproduct),
                NpakEntryKind::Custom(CUSTOM_TAG_BIT | 1),
                compression,
            )
        })
        .collect(),
    )
    .unwrap();
    cache
        .get_or_insert_bundle_with(key, || Ok::<_, Infallible>(bundle.clone()))
        .unwrap();
    assert_eq!(cache.read_bundle(key).unwrap(), Some(bundle));

    let path = cache_entry(root.path());
    let bytes = fs::read(&path).unwrap();
    let mut payload = bytes[CACHE_HEADER_BYTES..].to_vec();
    let kind_offset = EMPTY_MANIFEST_BYTES + 4 + 32;
    assert_eq!(
        &payload[kind_offset..kind_offset + 8],
        &kind.to_wire().to_le_bytes()
    );
    for tag in [0u64, 28, 100, CUSTOM_TAG_BIT - 1] {
        payload[kind_offset..kind_offset + 8].copy_from_slice(&tag.to_le_bytes());
        fs::write(
            &path,
            frame_cache_entry(&path, b"NIC1", BUNDLE_CHECKSUM_DOMAIN, &payload),
        )
        .unwrap();
        let error = cache.read_bundle(key).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("unknown import product kind"));
    }
}

#[test]
fn nic1_writer_rejects_invalid_custom_tags_without_publishing() {
    let root = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(root.path()).unwrap();
    let key = ImportCacheKey::new(b"source", b"meta", "dialogue.v1", "pc");
    let reference = AssetProductRef::primary(SOURCE_ID.parse().unwrap());
    let bundle = ImportedBundle::new(
        ImportedProduct::new(
            reference,
            NpakEntryKind::Custom(1),
            b"custom".to_vec(),
            vec![],
        ),
        vec![],
    )
    .unwrap();
    let error = cache
        .get_or_insert_bundle_with(key, || Ok::<_, Infallible>(bundle))
        .unwrap_err();

    assert!(
        matches!(error, ImportCacheError::Io(ref source) if source.kind() == io::ErrorKind::InvalidData)
    );
    assert!(error.to_string().contains("Custom(1)"));
    assert_eq!(cache.read_bundle(key).unwrap(), None);
    assert!(cache_entries(root.path()).next().is_none());
}

#[test]
fn competing_bundle_producers_publish_one_complete_result() {
    let root = tempfile::tempdir().unwrap();
    let meta = sidecar("test.bundle");
    let cache = ImportCache::new(root.path()).unwrap();
    let key = ImportCacheKey::new(b"source", meta.as_ron().as_bytes(), "v1", "pc");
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
    assert_eq!(cache_entries(root.path()).count(), 1);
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
            cache
                .get_or_import_bundle_with_dependencies(&registry, b"", &ctx)
                .unwrap(),
            (bundle.clone(), None, false)
        );
    }
    assert_eq!(cache_entries(root.path()).count(), 0);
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
    let (initial, dependencies, hit) = cache
        .get_or_import_bundle_with_dependencies(&registry, b"gltf", &ctx)
        .unwrap();
    assert!(!hit);
    assert_eq!(initial.primary().bytes, b"ab");
    let files = dependencies.as_ref().unwrap().files();
    assert_eq!(files.len(), 1);
    assert_eq!(
        files[&AssetSourcePath::new(companion).unwrap()],
        DependencyFingerprint {
            id: DEPENDENCY_ID.parse().unwrap(),
            meta: blake3::hash(&fs::read(root.join(format!("{companion}.meta"))).unwrap()),
            content: Some(ContentFingerprint {
                len: 2,
                hash: blake3::hash(b"ab")
            }),
        }
    );
    let path = cache_entry(root);
    let bytes = fs::read(&path).unwrap();
    let payload = &bytes[CACHE_HEADER_BYTES..];
    assert_eq!(
        bytes,
        frame_cache_entry(&path, b"NIC1", BUNDLE_CHECKSUM_DOMAIN, payload)
    );
    assert_eq!(&payload[..4], &1u32.to_le_bytes());

    let key = ImportCacheKey::new(b"gltf", meta.as_ron().as_bytes(), "1", "pc");
    let explicit_root = tempfile::tempdir().unwrap();
    let explicit = ImportCache::new(explicit_root.path()).unwrap();
    explicit
        .get_or_insert_bundle_with(key, || Ok::<_, Infallible>(initial.clone()))
        .unwrap();
    let explicit_path = cache_entry(explicit_root.path());
    fs::write(
        &explicit_path,
        frame_cache_entry(&explicit_path, b"NIC1", BUNDLE_CHECKSUM_DOMAIN, payload),
    )
    .unwrap();
    assert_eq!(
        explicit.read_bundle(key).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );

    let mut corrupt_checksum = bytes.clone();
    corrupt_checksum[4] ^= 1;
    let reopened = ImportCache::new(root).unwrap();
    for malformed in [b"truncated".as_slice(), &corrupt_checksum] {
        fs::write(&path, malformed).unwrap();
        assert_eq!(
            reopened
                .get_or_import_bundle_with_dependencies(&registry, b"gltf", &ctx)
                .unwrap(),
            (initial.clone(), dependencies.clone(), false)
        );
    }
    assert_eq!(
        reopened
            .get_or_import_bundle_with_dependencies(&registry, b"gltf", &ctx)
            .unwrap(),
        (initial, dependencies, true)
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
fn contextual_cache_replaces_a_valid_bundle_for_another_source() {
    let root = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(root.path()).unwrap();
    let meta = sidecar(COMPOUND);
    let ctx = ImportContext::new(&meta, "pc");
    let mut registry = ImporterRegistry::new();
    registry
        .register_adapter(COMPOUND, "1", |bytes, ctx| {
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                bytes.to_vec(),
                vec![],
            ))
        })
        .unwrap();
    cache.get_or_import_bundle(&registry, b"src", &ctx).unwrap();
    let path = cache_entry(root.path());
    let bytes = fs::read(&path).unwrap();
    let mut payload = bytes[CACHE_HEADER_BYTES..].to_vec();
    let other = AssetProductRef::primary(OTHER_ID.parse().unwrap());
    let bundle = &mut payload[EMPTY_MANIFEST_BYTES..];
    bundle[4..36].copy_from_slice(&other.to_bytes());
    fs::write(
        &path,
        frame_cache_entry(&path, b"NIC1", BUNDLE_CHECKSUM_DOMAIN, &payload),
    )
    .unwrap();
    let (bundle, hit) = cache.get_or_import_bundle(&registry, b"src", &ctx).unwrap();
    assert!(!hit);
    assert_eq!(bundle.source_id(), ctx.source_id());
    assert_eq!(
        cache.get_or_import_bundle(&registry, b"src", &ctx).unwrap(),
        (bundle, true)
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
    assert_eq!(cache_entries(root).count(), 0);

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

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
        CacheHitTier, ContentFingerprint, DependencyFingerprint, ImportCache, ImportCacheError,
        ImportCacheKey, ImportCacheOptions, RenameEvidence, SharedDdcConfig, SharedDdcMode,
        prune_shared_ddc,
    },
    source::{MemoryAssetSource, ProjectAssetSource, asset_id_path},
};
use nara_core::{AssetId, ProjectWorkspaceLayout, vfs::DirAssetSource};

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
    fs::read_dir(ProjectWorkspaceLayout::new(root).import_cache_dir())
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
    let dependency = AssetProductRef::new(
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
                AssetProductRef::new(reference.source_id(), subproduct),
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
    for kind in [
        NpakEntryKind::Dialogue,
        NpakEntryKind::Quest,
        NpakEntryKind::VfxEffect3d,
        NpakEntryKind::AiBundle,
        NpakEntryKind::Video,
        NpakEntryKind::Gameplay,
        NpakEntryKind::custom("vendor.dialogue.v1").unwrap(),
    ] {
        let test_bundle = ImportedBundle::primary_only(
            reference.source_id(),
            kind,
            b"narrative".to_vec(),
            vec![],
        );
        let test_key =
            ImportCacheKey::new(&kind.to_wire().to_le_bytes(), b"meta", "narrative.v1", "pc");
        cache
            .get_or_insert_bundle_with(test_key, || Ok::<_, Infallible>(test_bundle.clone()))
            .unwrap();
        assert_eq!(cache.read_bundle(test_key).unwrap(), Some(test_bundle));
    }

    for tag in [0u64, 39, 100, CUSTOM_TAG_BIT - 1] {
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

fn ddc_entries(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("bundle-"))
        })
        .collect()
}

fn counted_compound_registry(calls: Arc<std::sync::atomic::AtomicUsize>) -> ImporterRegistry {
    let mut registry = ImporterRegistry::new();
    registry
        .register_adapter(COMPOUND, "1", move |bytes, ctx| {
            calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let companion = ctx
                .dependency_io()
                .unwrap()
                .read_path("ship.mtl", 64)
                .map_err(ImportError::adapter)?;
            let mut combined = bytes.to_vec();
            combined.push(b'|');
            combined.extend_from_slice(&companion);
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                combined,
                vec![],
            ))
        })
        .unwrap();
    registry
}

#[test]
fn shared_ddc_hits_across_projects_and_promotes_to_l1() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let l2 = tempfile::tempdir().unwrap();
    let ddc_dir = l2.path().join("ddc/nic1");
    let ddc = SharedDdcConfig::read_write(ddc_dir.clone());

    let project_a = tempfile::tempdir().unwrap();
    let project_b = tempfile::tempdir().unwrap();
    for root in [project_a.path(), project_b.path()] {
        add_source(root, "assets/ship.obj", SOURCE_ID, COMPOUND, b"mesh-v1");
        add_source(
            root,
            "assets/ship.mtl",
            DEPENDENCY_ID,
            "nara.raw",
            b"mat-v1",
        );
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let registry = counted_compound_registry(Arc::clone(&calls));
    let meta = sidecar(COMPOUND);

    // Project A misses L1 & L2, runs importer, populates L1 and L2.
    let cache_a = ImportCache::new(project_a.path())
        .unwrap()
        .with_shared_ddc(ddc.clone());
    let dir_a = DirAssetSource::new(project_a.path()).unwrap();
    let db_a = scan(project_a.path());
    let src_a = ProjectAssetSource::new(&dir_a, &db_a);
    let mut stop = || false;
    let mut opts_a = ImportCacheOptions::new(&mut stop);
    let (bundle_a, _, hit_a) = cache_a
        .get_or_import_bundle_bounded(&registry, b"mesh-v1", &context(&meta, &src_a), &mut opts_a)
        .unwrap();
    assert!(!hit_a);
    assert_eq!(opts_a.last_hit_tier, Some(CacheHitTier::Miss));
    assert_eq!(bundle_a.primary().bytes, b"mesh-v1|mat-v1");
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(cache_a.stats().misses, 1);
    assert_eq!(cache_a.stats().l2_writes, 1);
    assert_eq!(ddc_entries(&ddc_dir).len(), 1);

    // Project B has empty L1 -> hits L2 without calling importer -> promotes into Project B's L1.
    let cache_b = ImportCache::new(project_b.path()).unwrap();
    assert_eq!(cache_entries(project_b.path()).count(), 0);
    let dir_b = DirAssetSource::new(project_b.path()).unwrap();
    let db_b = scan(project_b.path());
    let src_b = ProjectAssetSource::new(&dir_b, &db_b);
    let mut stop = || false;
    let mut opts_b = ImportCacheOptions::new(&mut stop).with_shared_ddc(ddc.clone());
    let (bundle_b, _, hit_b) = cache_b
        .get_or_import_bundle_bounded(&registry, b"mesh-v1", &context(&meta, &src_b), &mut opts_b)
        .unwrap();
    assert!(hit_b);
    assert_eq!(opts_b.last_hit_tier, Some(CacheHitTier::L2));
    assert_eq!(bundle_b, bundle_a);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(cache_b.stats().l1_hits, 0);
    assert_eq!(cache_b.stats().l2_hits, 1);
    assert_eq!(cache_b.stats().l2_promotions, 1);
    assert_eq!(cache_entries(project_b.path()).count(), 1);

    // Subsequent run in Project B hits L1 directly (even with L2 removed).
    fs::remove_dir_all(&ddc_dir).unwrap();
    let mut stop = || false;
    let mut opts_b2 = ImportCacheOptions::new(&mut stop).with_shared_ddc(ddc);
    let (bundle_b2, _, hit_b2) = cache_b
        .get_or_import_bundle_bounded(&registry, b"mesh-v1", &context(&meta, &src_b), &mut opts_b2)
        .unwrap();
    assert!(hit_b2);
    assert_eq!(opts_b2.last_hit_tier, Some(CacheHitTier::L1));
    assert_eq!(bundle_b2, bundle_a);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(cache_b.stats().l1_hits, 1);
    assert_eq!(cache_b.stats().l2_hits, 1);
}

#[test]
fn shared_ddc_read_only_reads_without_writing_or_touching_l2() {
    use std::sync::atomic::AtomicUsize;

    let l2 = tempfile::tempdir().unwrap();
    let ddc_dir = l2.path().join("ro-ddc");
    let project_a = tempfile::tempdir().unwrap();
    let project_b = tempfile::tempdir().unwrap();
    for root in [project_a.path(), project_b.path()] {
        add_source(root, "assets/ship.obj", SOURCE_ID, COMPOUND, b"ro-mesh");
        add_source(
            root,
            "assets/ship.mtl",
            DEPENDENCY_ID,
            "nara.raw",
            b"ro-mat",
        );
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let registry = counted_compound_registry(Arc::clone(&calls));
    let meta = sidecar(COMPOUND);

    // ReadOnly on empty L2 misses and does NOT create L2 dir or write entries.
    let cache_a = ImportCache::new(project_a.path())
        .unwrap()
        .with_shared_ddc(SharedDdcConfig::read_only(ddc_dir.clone()));
    let dir_a = DirAssetSource::new(project_a.path()).unwrap();
    let db_a = scan(project_a.path());
    let src_a = ProjectAssetSource::new(&dir_a, &db_a);
    let (bundle_a, hit) = cache_a
        .get_or_import_bundle(&registry, b"ro-mesh", &context(&meta, &src_a))
        .unwrap();
    assert!(!hit);
    assert!(!ddc_dir.exists());
    assert_eq!(cache_a.stats().l2_writes, 0);

    // Populate L2 via ReadWrite, then remove `.gc.lock` and backdate entry to prove ReadOnly
    // neither creates `.gc.lock` nor modifies L2 timestamps or writes new entries.
    fs::remove_dir_all(ProjectWorkspaceLayout::new(project_a.path()).import_cache_dir()).unwrap();
    let cache_rw = ImportCache::new(project_a.path())
        .unwrap()
        .with_shared_ddc(SharedDdcConfig::read_write(ddc_dir.clone()));
    let (_, hit) = cache_rw
        .get_or_import_bundle(&registry, b"ro-mesh", &context(&meta, &src_a))
        .unwrap();
    assert!(!hit);
    let _ = fs::remove_file(ddc_dir.join(".gc.lock"));
    let [l2_file] = <[PathBuf; 1]>::try_from(ddc_entries(&ddc_dir)).unwrap();
    let old_time = std::time::SystemTime::now() - Duration::from_hours(4);
    fs::File::options()
        .write(true)
        .open(&l2_file)
        .unwrap()
        .set_modified(old_time)
        .unwrap();
    let recorded_mtime = fs::metadata(&l2_file).unwrap().modified().unwrap();

    let cache_b = ImportCache::new(project_b.path())
        .unwrap()
        .with_min_touch_interval(Duration::ZERO)
        .with_shared_ddc(SharedDdcConfig::read_only(ddc_dir.clone()));
    let dir_b = DirAssetSource::new(project_b.path()).unwrap();
    let db_b = scan(project_b.path());
    let src_b = ProjectAssetSource::new(&dir_b, &db_b);
    let (bundle_b, hit) = cache_b
        .get_or_import_bundle(&registry, b"ro-mesh", &context(&meta, &src_b))
        .unwrap();
    assert!(hit);
    assert_eq!(bundle_b, bundle_a);
    assert_eq!(cache_b.stats().l2_hits, 1);
    assert!(!ddc_dir.join(".gc.lock").exists());
    assert_eq!(
        fs::metadata(&l2_file).unwrap().modified().unwrap(),
        recorded_mtime
    );

    // Miss on a different asset under ReadOnly must NOT write a second entry into L2.
    let key2 = ImportCacheKey::new(b"other", b"meta", "v1", "pc");
    cache_b
        .get_or_insert_bundle_with(key2, || Ok::<_, Infallible>(bundle_a.clone()))
        .unwrap();
    assert_eq!(ddc_entries(&ddc_dir).len(), 1);
}

#[test]
fn shared_ddc_off_ignores_l2_completely() {
    let l2 = tempfile::tempdir().unwrap();
    let ddc_dir = l2.path().join("off-ddc");
    let project_a = tempfile::tempdir().unwrap();
    let project_b = tempfile::tempdir().unwrap();
    let key = ImportCacheKey::new(b"off-src", b"meta", "v1", "pc");
    let expected = ImportedBundle::primary_only(
        SOURCE_ID.parse().unwrap(),
        NpakEntryKind::Raw,
        b"payload".to_vec(),
        vec![],
    );

    // Populating with Off must not write to L2.
    let cache_off = ImportCache::new(project_a.path())
        .unwrap()
        .with_shared_ddc(SharedDdcConfig::off(ddc_dir.clone()));
    cache_off
        .get_or_insert_bundle_with(key, || Ok::<_, Infallible>(expected.clone()))
        .unwrap();
    assert!(!ddc_dir.exists());

    // Populate L2 via ReadWrite.
    fs::remove_dir_all(ProjectWorkspaceLayout::new(project_a.path()).import_cache_dir()).unwrap();
    ImportCache::new(project_a.path())
        .unwrap()
        .with_shared_ddc(SharedDdcConfig::read_write(ddc_dir.clone()))
        .get_or_insert_bundle_with(key, || Ok::<_, Infallible>(expected.clone()))
        .unwrap();
    assert_eq!(ddc_entries(&ddc_dir).len(), 1);

    // Project B with Off must miss L2 and invoke producer (and per-call Off overrides handle RW).
    let cache_b = ImportCache::new(project_b.path())
        .unwrap()
        .with_shared_ddc(SharedDdcConfig::read_write(ddc_dir.clone()));
    let mut produced = false;
    let mut stop = || false;
    let mut options =
        ImportCacheOptions::new(&mut stop).with_shared_ddc(SharedDdcConfig::off(ddc_dir));
    cache_b
        .get_or_insert_bundle_bounded(
            key,
            || {
                produced = true;
                Ok::<_, Infallible>(expected.clone())
            },
            &mut options,
        )
        .unwrap();
    assert!(produced);
    assert_eq!(options.last_hit_tier, Some(CacheHitTier::Miss));
    assert_eq!(cache_b.stats().l2_hits, 0);
}

#[test]
fn shared_ddc_rejects_corrupt_l2_bundle_and_falls_back_to_fresh_import() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let l2 = tempfile::tempdir().unwrap();
    let ddc = SharedDdcConfig::read_write(l2.path().join("ddc"));
    let project_a = tempfile::tempdir().unwrap();
    let project_b = tempfile::tempdir().unwrap();
    for root in [project_a.path(), project_b.path()] {
        add_source(root, "assets/ship.obj", SOURCE_ID, COMPOUND, b"mesh");
        add_source(root, "assets/ship.mtl", DEPENDENCY_ID, "nara.raw", b"mat");
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let registry = counted_compound_registry(Arc::clone(&calls));
    let meta = sidecar(COMPOUND);

    let cache_a = ImportCache::new(project_a.path())
        .unwrap()
        .with_shared_ddc(ddc.clone());
    let dir_a = DirAssetSource::new(project_a.path()).unwrap();
    let db_a = scan(project_a.path());
    let src_a = ProjectAssetSource::new(&dir_a, &db_a);
    let (expected, hit) = cache_a
        .get_or_import_bundle(&registry, b"mesh", &context(&meta, &src_a))
        .unwrap();
    assert!(!hit);
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    // Tamper with L2 payload byte.
    let [l2_file] = <[PathBuf; 1]>::try_from(ddc_entries(&ddc.dir)).unwrap();
    let mut tampered = fs::read(&l2_file).unwrap();
    let last = tampered.len() - 1;
    tampered[last] ^= 0xff;
    fs::write(&l2_file, &tampered).unwrap();

    // Project B rejects the corrupted L2 entry, runs fresh import, and repairs L2.
    let cache_b = ImportCache::new(project_b.path())
        .unwrap()
        .with_shared_ddc(ddc.clone());
    let dir_b = DirAssetSource::new(project_b.path()).unwrap();
    let db_b = scan(project_b.path());
    let src_b = ProjectAssetSource::new(&dir_b, &db_b);
    let (rebuilt, hit) = cache_b
        .get_or_import_bundle(&registry, b"mesh", &context(&meta, &src_b))
        .unwrap();
    assert!(!hit);
    assert_eq!(rebuilt, expected);
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(cache_b.stats().l2_hits, 0);
    assert_eq!(cache_b.stats().l2_writes, 1);

    // Project C now hits the repaired L2 bundle.
    let project_c = tempfile::tempdir().unwrap();
    add_source(
        project_c.path(),
        "assets/ship.obj",
        SOURCE_ID,
        COMPOUND,
        b"mesh",
    );
    add_source(
        project_c.path(),
        "assets/ship.mtl",
        DEPENDENCY_ID,
        "nara.raw",
        b"mat",
    );
    let cache_c = ImportCache::new(project_c.path())
        .unwrap()
        .with_shared_ddc(ddc);
    let dir_c = DirAssetSource::new(project_c.path()).unwrap();
    let db_c = scan(project_c.path());
    let src_c = ProjectAssetSource::new(&dir_c, &db_c);
    let (from_l2, hit) = cache_c
        .get_or_import_bundle(&registry, b"mesh", &context(&meta, &src_c))
        .unwrap();
    assert!(hit);
    assert_eq!(from_l2, expected);
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(cache_c.stats().l2_hits, 1);
}

#[test]
fn shared_ddc_rejects_mismatched_companion_dependency_manifest() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let l2 = tempfile::tempdir().unwrap();
    let ddc = SharedDdcConfig::read_write(l2.path().join("ddc"));
    let project_a = tempfile::tempdir().unwrap();
    let project_b = tempfile::tempdir().unwrap();
    // Identical primary source + meta, DIFFERENT companion file in Project B.
    add_source(
        project_a.path(),
        "assets/ship.obj",
        SOURCE_ID,
        COMPOUND,
        b"same",
    );
    add_source(
        project_a.path(),
        "assets/ship.mtl",
        DEPENDENCY_ID,
        "nara.raw",
        b"companion-A",
    );
    add_source(
        project_b.path(),
        "assets/ship.obj",
        SOURCE_ID,
        COMPOUND,
        b"same",
    );
    add_source(
        project_b.path(),
        "assets/ship.mtl",
        DEPENDENCY_ID,
        "nara.raw",
        b"companion-B",
    );

    let calls = Arc::new(AtomicUsize::new(0));
    let registry = counted_compound_registry(Arc::clone(&calls));
    let meta = sidecar(COMPOUND);

    let cache_a = ImportCache::new(project_a.path())
        .unwrap()
        .with_shared_ddc(ddc.clone());
    let dir_a = DirAssetSource::new(project_a.path()).unwrap();
    let db_a = scan(project_a.path());
    let src_a = ProjectAssetSource::new(&dir_a, &db_a);
    let (bundle_a, hit_a) = cache_a
        .get_or_import_bundle(&registry, b"same", &context(&meta, &src_a))
        .unwrap();
    assert!(!hit_a);
    assert_eq!(bundle_a.primary().bytes, b"same|companion-A");

    let cache_b = ImportCache::new(project_b.path())
        .unwrap()
        .with_shared_ddc(ddc);
    let dir_b = DirAssetSource::new(project_b.path()).unwrap();
    let db_b = scan(project_b.path());
    let src_b = ProjectAssetSource::new(&dir_b, &db_b);
    let (bundle_b, hit_b) = cache_b
        .get_or_import_bundle(&registry, b"same", &context(&meta, &src_b))
        .unwrap();
    assert!(!hit_b);
    assert_eq!(bundle_b.primary().bytes, b"same|companion-B");
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(cache_b.stats().l2_hits, 0);
}

#[test]
fn shared_ddc_write_failure_does_not_fail_import() {
    let l2 = tempfile::tempdir().unwrap();
    let blocked = l2.path().join("not-a-directory");
    fs::write(&blocked, b"regular file blocking L2").unwrap();
    let ddc = SharedDdcConfig::read_write(blocked.clone());

    let project = tempfile::tempdir().unwrap();
    add_source(
        project.path(),
        "assets/ship.obj",
        SOURCE_ID,
        COMPOUND,
        b"mesh",
    );
    add_source(
        project.path(),
        "assets/ship.mtl",
        DEPENDENCY_ID,
        "nara.raw",
        b"mat",
    );

    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let registry = counted_compound_registry(calls);
    let meta = sidecar(COMPOUND);
    let cache = ImportCache::new(project.path())
        .unwrap()
        .with_shared_ddc(ddc);
    let dir = DirAssetSource::new(project.path()).unwrap();
    let db = scan(project.path());
    let src = ProjectAssetSource::new(&dir, &db);

    let (bundle, hit) = cache
        .get_or_import_bundle(&registry, b"mesh", &context(&meta, &src))
        .unwrap();
    assert!(!hit);
    assert_eq!(bundle.primary().bytes, b"mesh|mat");
    assert_eq!(cache.stats().l2_writes, 0);
    assert_eq!(fs::read(&blocked).unwrap(), b"regular file blocking L2");
    // L1 was still populated cleanly.
    assert_eq!(cache_entries(project.path()).count(), 1);
}

#[test]
fn shared_ddc_bypass_cache_skips_both_l1_and_l2() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let l2 = tempfile::tempdir().unwrap();
    let ddc = SharedDdcConfig::read_write(l2.path().join("ddc"));
    let project = tempfile::tempdir().unwrap();
    add_source(
        project.path(),
        "assets/ship.obj",
        SOURCE_ID,
        COMPOUND,
        b"mesh",
    );
    add_source(
        project.path(),
        "assets/ship.mtl",
        DEPENDENCY_ID,
        "nara.raw",
        b"mat",
    );

    let calls = Arc::new(AtomicUsize::new(0));
    let registry = counted_compound_registry(Arc::clone(&calls));
    let meta = sidecar(COMPOUND);
    let cache = ImportCache::new(project.path())
        .unwrap()
        .with_shared_ddc(ddc.clone());
    let dir = DirAssetSource::new(project.path()).unwrap();
    let db = scan(project.path());
    let src = ProjectAssetSource::new(&dir, &db);

    // Warm both L1 and L2.
    let (_, hit) = cache
        .get_or_import_bundle(&registry, b"mesh", &context(&meta, &src))
        .unwrap();
    assert!(!hit);
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    // Bypass skips both L1 and L2 and invokes importer again.
    let mut stop = || false;
    let mut bypass = ImportCacheOptions::new(&mut stop).with_bypass_cache(true);
    let (_, _, hit) = cache
        .get_or_import_bundle_bounded(&registry, b"mesh", &context(&meta, &src), &mut bypass)
        .unwrap();
    assert!(!hit);
    assert_eq!(bypass.last_hit_tier, Some(CacheHitTier::Miss));
    assert_eq!(calls.load(Ordering::Relaxed), 2);

    // Explicit key bypass also skips both L1 and L2 and replaces the cached value.
    let key = ImportCacheKey::new(b"k", b"m", "v1", "pc");
    let v1 = ImportedBundle::primary_only(
        SOURCE_ID.parse().unwrap(),
        NpakEntryKind::Raw,
        b"v1".to_vec(),
        vec![],
    );
    let v2 = ImportedBundle::primary_only(
        SOURCE_ID.parse().unwrap(),
        NpakEntryKind::Raw,
        b"v2".to_vec(),
        vec![],
    );
    cache
        .get_or_insert_bundle_with(key, || Ok::<_, Infallible>(v1.clone()))
        .unwrap();
    let mut stop = || false;
    let mut bypass = ImportCacheOptions::new(&mut stop).with_bypass_cache(true);
    let updated = cache
        .get_or_insert_bundle_bounded(key, || Ok::<_, Infallible>(v2.clone()), &mut bypass)
        .unwrap();
    assert_eq!(updated, v2);
    assert_eq!(bypass.last_hit_tier, Some(CacheHitTier::Miss));
    assert_eq!(cache.read_bundle(key).unwrap(), Some(v2));
}

#[test]
fn rename_evidence_reads_only_l1_and_never_touches_l2() {
    let l2 = tempfile::tempdir().unwrap();
    let ddc = SharedDdcConfig::read_write(l2.path().join("ddc"));
    let project_a = tempfile::tempdir().unwrap();
    let project_b = tempfile::tempdir().unwrap();
    add_source(
        project_a.path(),
        "assets/ship.obj",
        SOURCE_ID,
        COMPOUND,
        b"mesh",
    );
    add_source(
        project_a.path(),
        "assets/ship.mtl",
        DEPENDENCY_ID,
        "nara.raw",
        b"mat",
    );
    add_source(
        project_b.path(),
        "assets/ship.obj",
        SOURCE_ID,
        COMPOUND,
        b"mesh",
    );
    add_source(
        project_b.path(),
        "assets/ship.mtl",
        DEPENDENCY_ID,
        "nara.raw",
        b"mat",
    );

    let registry = counted_compound_registry(Arc::new(std::sync::atomic::AtomicUsize::new(0)));
    let meta = sidecar(COMPOUND);

    // Populate L1 of Project A and L2.
    let cache_a = ImportCache::new(project_a.path())
        .unwrap()
        .with_shared_ddc(ddc);
    let dir_a = DirAssetSource::new(project_a.path()).unwrap();
    let db_a = scan(project_a.path());
    let src_a = ProjectAssetSource::new(&dir_a, &db_a);
    cache_a
        .get_or_import_bundle(&registry, b"mesh", &context(&meta, &src_a))
        .unwrap();

    let path = AssetSourcePath::new("assets/ship.obj").unwrap();
    let digest = blake3::hash(b"mesh");
    // Project A's L1 has the bundle -> RenameEvidence matches.
    let evidence_a = RenameEvidence::read(project_a.path(), &mut || false).unwrap();
    assert!(evidence_a.matches(&path, b"mesh", digest, &context(&meta, &src_a), &registry));

    // Project B has NO L1 entries (only L2 has it) -> RenameEvidence MUST NOT match.
    let dir_b = DirAssetSource::new(project_b.path()).unwrap();
    let db_b = scan(project_b.path());
    let src_b = ProjectAssetSource::new(&dir_b, &db_b);
    let evidence_b = RenameEvidence::read(project_b.path(), &mut || false).unwrap();
    assert!(!evidence_b.matches(&path, b"mesh", digest, &context(&meta, &src_b), &registry));
}

#[test]
fn shared_ddc_gc_enforces_max_bytes_budget() {
    let l2 = tempfile::tempdir().unwrap();
    let ddc_dir = l2.path().join("gc-ddc");
    let project = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(project.path())
        .unwrap()
        .with_shared_ddc(SharedDdcConfig::read_write(ddc_dir.clone()));

    let now = std::time::SystemTime::now();
    for (idx, payload_byte) in [1u8, 2, 3].into_iter().enumerate() {
        let key = ImportCacheKey::new(&[payload_byte; 64], b"meta", "v1", "pc");
        let bundle = ImportedBundle::primary_only(
            SOURCE_ID.parse().unwrap(),
            NpakEntryKind::Raw,
            vec![payload_byte; 256],
            vec![],
        );
        cache
            .get_or_insert_bundle_with(key, || Ok::<_, Infallible>(bundle))
            .unwrap();
        let path = ddc_dir.join(format!("bundle-{}.bin", {
            let mut entries = ddc_entries(&ddc_dir);
            entries.sort();
            entries
                .into_iter()
                .find(|p| fs::read(p).unwrap().ends_with(&[payload_byte; 8]))
                .unwrap()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .strip_prefix("bundle-")
                .unwrap()
                .strip_suffix(".bin")
                .unwrap()
                .to_owned()
        }));
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(now - Duration::from_secs(100 * (3 - idx as u64)))
            .unwrap();
    }
    let entries_before = ddc_entries(&ddc_dir);
    assert_eq!(entries_before.len(), 3);
    let single_size = fs::metadata(&entries_before[0]).unwrap().len();

    // Enforce budget of 1.5 entries -> must evict 2 oldest, retaining 1.
    let bounded = SharedDdcConfig::new(
        ddc_dir.clone(),
        SharedDdcMode::ReadWrite,
        single_size + single_size / 2,
    );
    let report = bounded.prune().unwrap();
    assert_eq!(report.removed_entries, 2);
    assert_eq!(report.retained_bytes, single_size);
    assert_eq!(ddc_entries(&ddc_dir).len(), 1);

    // ReadOnly config prune is a no-op.
    let ro = SharedDdcConfig::new(ddc_dir.clone(), SharedDdcMode::ReadOnly, 1);
    assert_eq!(ro.prune().unwrap().removed_entries, 0);
    assert_eq!(ddc_entries(&ddc_dir).len(), 1);

    // Direct prune_shared_ddc with max_bytes = 0 removes the final entry.
    let final_report = prune_shared_ddc(
        &ddc_dir,
        nara_asset::cook::ImportCacheGcPolicy {
            max_bytes: 0,
            max_age: None,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(final_report.removed_entries, 1);
    assert_eq!(final_report.retained_bytes, 0);
    assert!(ddc_entries(&ddc_dir).is_empty());
}

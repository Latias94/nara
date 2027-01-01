use std::{fs, sync::atomic::AtomicUsize, thread};

use super::key::{COOKED_PRODUCT_FORMAT_VERSION, NIC1_CODEC_VERSION, hash_field};
use super::*;
use crate::AssetSourcePath;
use crate::{
    NpakEntryKind,
    importer::project_dependencies::{ContentFingerprint, DependencyFingerprint, StemProbe},
};

fn bundle(bytes: &[u8]) -> ImportedBundle {
    ImportedBundle::primary_only(
        "0193a100-1111-7000-8000-000000000001".parse().unwrap(),
        NpakEntryKind::Raw,
        bytes.to_vec(),
        vec![],
    )
}

fn key() -> ImportCacheKey {
    ImportCacheKey::new(b"source", b"meta", "v1", "host")
}

#[test]
fn cache_key_versions_invalidate_existing_nic1_bundles() {
    let project = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(project.path()).unwrap();
    let previous = bundle(b"previous product bytes");
    for (codec, product_format) in [
        (
            b"nara.import-cache.codec.v0".as_slice(),
            Some(COOKED_PRODUCT_FORMAT_VERSION),
        ),
        (NIC1_CODEC_VERSION, None),
    ] {
        let mut hash = blake3::Hasher::new();
        hash.update(b"nara.import-cache.key.v1\0");
        for field in [codec].into_iter().chain(product_format).chain([
            b"source".as_slice(),
            b"meta",
            b"v1",
            b"host",
        ]) {
            hash_field(&mut hash, field);
        }
        let previous_key = ImportCacheKey(hash.finalize());
        cache
            .get_or_insert_bundle_with(previous_key, || Ok::<_, io::Error>(previous.clone()))
            .unwrap();
        assert_eq!(
            cache.read_bundle(previous_key).unwrap().as_ref(),
            Some(&previous)
        );
    }
    assert_eq!(cache.read_bundle(key()).unwrap(), None);
}

#[test]
fn nic1_stem_resolutions_round_trip_and_require_a_fingerprinted_match() {
    let mut manifest = DependencyManifest::default();
    let matched = AssetSourcePath::new("assets/tuning.WESL").unwrap();
    let fingerprint = DependencyFingerprint {
        id: "0193a100-1111-7000-8000-000000000002".parse().unwrap(),
        meta: blake3::hash(b"sidecar"),
        content: Some(ContentFingerprint {
            len: 4,
            hash: blake3::hash(b"code"),
        }),
    };
    manifest.files.insert(matched.clone(), fingerprint);
    manifest.stem_resolutions.insert(
        StemProbe {
            stem: AssetSourcePath::new("assets/tuning").unwrap(),
            extensions: vec!["wesl".into(), "wgsl".into()],
        },
        matched,
    );
    let mut bytes = Vec::new();
    manifest::write(&mut bytes, &manifest).unwrap();
    let mut encoded = bytes.as_slice();
    let mut input = PayloadReader::new(&mut encoded, bytes.len() as u64);
    assert_eq!(manifest::read(&mut input).unwrap(), manifest);
    assert_eq!(input.remaining(), 0);

    manifest.catalogue = Some(blake3::hash(
        b"registered paths including optional companions",
    ));
    bytes.clear();
    manifest::write(&mut bytes, &manifest).unwrap();
    let mut encoded = bytes.as_slice();
    let mut input = PayloadReader::new(&mut encoded, bytes.len() as u64);
    assert_eq!(manifest::read(&mut input).unwrap(), manifest);
    assert_eq!(input.remaining(), 0);
    manifest.files.clear();
    bytes.clear();
    manifest::write(&mut bytes, &manifest).unwrap();
    let error = manifest::read(&mut PayloadReader::new(
        &mut bytes.as_slice(),
        bytes.len() as u64,
    ))
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(
        error
            .to_string()
            .contains("does not identify a recorded companion")
    );
}

#[test]
fn cache_io_stays_on_the_open_directory_after_its_path_is_replaced() {
    let project = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(project.path()).unwrap();
    let mut directory = cache.directory(false).unwrap();
    let path = ProjectWorkspaceLayout::new(project.path()).import_cache_dir();
    let opened = ProjectWorkspaceLayout::new(project.path())
        .derived_dir()
        .join("original");
    fs::rename(&path, &opened).unwrap();
    fs::create_dir(&path).unwrap();

    let key = key();
    let name = key.filename();
    fs::write(path.join(&name), b"replacement directory").unwrap();
    let mut stop = || false;
    let mut options = ImportCacheOptions::unbounded(&mut stop);
    let lock = shared_lock(&directory, &mut options).unwrap();
    let expected = bundle(b"verified directory");
    let stage = Staging::write(&directory, key, &DependencyManifest::default(), &expected).unwrap();
    assert!(fs::read_dir(&opened).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(STAGING_PREFIX)
    }));
    drop(stage);
    assert!(
        fs::read_dir(&opened)
            .unwrap()
            .all(|entry| entry.unwrap().file_name() == LOCK_FILE)
    );

    Staging::write(&directory, key, &DependencyManifest::default(), &expected)
        .unwrap()
        .publish(&name, true)
        .unwrap();
    assert_eq!(
        cache
            .read_explicit(&directory, key, Duration::ZERO, &mut options)
            .unwrap(),
        Some(expected)
    );
    drop(lock);
    assert!(
        directory
            .read_dir()
            .unwrap()
            .iter()
            .any(|entry| entry.name == name.as_str())
    );
    assert!(
        directory
            .remove_file_entry(&name, directory.file_entry(&name).unwrap(), false)
            .unwrap()
    );
    assert_eq!(
        fs::read(path.join(&name)).unwrap(),
        b"replacement directory"
    );
    assert!(!opened.join(&name).exists());
    assert!(!path.join(LOCK_FILE).exists());
}

#[test]
fn corrupt_checksum_is_rejected_before_visiting_dependencies_or_decoding() {
    let project = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(project.path()).unwrap();
    let directory = cache.directory(false).unwrap();
    let key = key();
    let name = key.filename();
    Staging::write(
        &directory,
        key,
        &DependencyManifest::default(),
        &bundle(b"data"),
    )
    .unwrap()
    .publish(&name, false)
    .unwrap();
    let path = ProjectWorkspaceLayout::new(project.path())
        .import_cache_dir()
        .join(name);
    let valid = fs::read(&path).unwrap();
    let mut stop = || false;
    let mut options = ImportCacheOptions::unbounded(&mut stop);
    for offset in [4, 4 + blake3::OUT_LEN] {
        let mut damaged = valid.clone();
        damaged[offset] ^= 1;
        fs::write(&path, damaged).unwrap();
        let error = read_cached(&directory, key, Duration::ZERO, None, &mut options, |_| {
            panic!("corrupt payloads must not visit dependencies")
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("checksum mismatch"));
    }
}

#[test]
fn an_explicit_producer_can_republish_if_the_winner_disappears() {
    let project = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(project.path()).unwrap();
    let directory = cache.directory(false).unwrap();
    let key = key();
    let name = key.filename();
    let winner = bundle(b"winner");
    let local = bundle(b"local");
    Staging::write(&directory, key, &DependencyManifest::default(), &winner)
        .unwrap()
        .publish(&name, false)
        .unwrap();
    let mut staging =
        Staging::write(&directory, key, &DependencyManifest::default(), &local).unwrap();
    assert!(!staging.publish_if_absent(&name).unwrap());
    assert!(
        directory
            .remove_file_entry(&name, directory.file_entry(&name).unwrap(), false)
            .unwrap()
    );
    let mut stop = || false;
    let mut options = ImportCacheOptions::unbounded(&mut stop);
    assert_eq!(
        cache
            .read_explicit(&directory, key, Duration::ZERO, &mut options)
            .unwrap(),
        None
    );
    assert_eq!(
        cache
            .republish_explicit(&directory, key, &mut staging, &mut options)
            .unwrap(),
        None
    );
    assert_eq!(cache.read_bundle(key).unwrap(), Some(local));
}

#[test]
fn full_cache_storage_sweeps_then_retries_once() {
    let project = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(project.path()).unwrap().best_effort();
    let path = ProjectWorkspaceLayout::new(project.path())
        .import_cache_dir()
        .join(key().filename());
    fs::write(&path, b"evictable").unwrap();
    let mut attempts = 0;
    let result = cache
        .publish_with_recovery(&mut ImportCacheOptions::unbounded(&mut || false), |_| {
            assert_eq!(path.exists(), attempts == 0);
            attempts += 1;
            Err::<(), _>(io::ErrorKind::StorageFull.into())
        })
        .unwrap();
    assert_eq!(attempts, 2);
    assert_eq!(result, None);
}

#[test]
fn cache_lock_contention_polls_cancellation() {
    use std::{sync::mpsc, time::Instant};

    let project = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(project.path()).unwrap().best_effort();
    let directory = cache.directory(false).unwrap();
    let lock = coordination_file(&directory).unwrap();
    lock.lock().unwrap();
    let (send, receive) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(move || {
            let started = Instant::now();
            let mut polls = 0;
            let mut stop = || {
                polls += 1;
                polls >= 2 && started.elapsed() >= Duration::from_millis(30)
            };
            let mut options = ImportCacheOptions::unbounded(&mut stop);
            let result = cache.get_or_insert_bundle_bounded::<io::Error>(
                key(),
                || panic!("a cancelled lookup must not call the producer"),
                &mut options,
            );
            let _ = send.send((result, polls));
        });
        let result = receive.recv_timeout(Duration::from_secs(3));
        drop(lock);
        let (result, polls) = result.expect("cache lookup must stop while the lock is held");
        assert!(polls >= 2);
        assert!(
            matches!(result, Err(ImportCacheError::Io(error)) if error.kind() == io::ErrorKind::Interrupted)
        );
    });
}

#[test]
fn bounded_decode_rejects_a_product_before_reading_its_payload() {
    let mut encoded = Vec::new();
    bundle::write(&mut encoded, &bundle(&[42; 4096])).unwrap();
    let product_header_end = encoded.len() - 4096;
    for (max_bytes, max_entries, expected) in
        [(4095, 1, "payload byte budget"), (4096, 0, "entry budget")]
    {
        let mut stop = || false;
        let mut options = ImportCacheOptions::bounded(max_bytes, max_entries, &mut stop);
        let mut header = &encoded[..product_header_end];
        let mut input = PayloadReader::new(&mut header, encoded.len() as u64);
        let error = bundle::read(&mut input, &mut options).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
        assert!(error.to_string().contains(expected), "{error}");
    }
}

#[test]
fn kind_limits_apply_to_primary_and_named_headers_before_payload_io() {
    const LIMIT: usize = 16 * 1024 * 1024;
    let mut stop = || false;
    let mut options = ImportCacheOptions::new(&mut stop);
    let id = bundle(&[]).source_id();
    for kind in [NpakEntryKind::Gameplay, NpakEntryKind::AiBundle] {
        for named in [false, true] {
            let product = if named {
                let reference = crate::AssetProductRef::named(id, "extra").unwrap();
                ImportedBundle::new(
                    bundle(&[]).primary().clone(),
                    vec![crate::ImportedProduct::new(reference, kind, vec![], vec![])],
                )
                .unwrap()
            } else {
                ImportedBundle::primary_only(id, kind, vec![], vec![])
            };
            let mut encoded = Vec::new();
            bundle::write(&mut encoded, &product).unwrap();
            let length = encoded.len() - 4;
            encoded[length..].copy_from_slice(&((LIMIT + 1) as u32).to_le_bytes());
            let mut header = encoded.as_slice();
            let mut input = PayloadReader::new(&mut header, (encoded.len() + LIMIT + 1) as u64);
            let error = bundle::read(&mut input, &mut options).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
            assert_eq!(input.remaining(), (LIMIT + 1) as u64);
        }
        options.check_product_size(kind, LIMIT).unwrap();
    }
    options
        .check_product_size(NpakEntryKind::Raw, LIMIT + 1)
        .unwrap();
    options.product_byte_limit = |_| Some(usize::MAX);
    assert!(
        options
            .check_product_size(NpakEntryKind::AiBundle, LIMIT + 1)
            .is_err()
    );
    options.product_byte_limit = |_| Some(5);
    assert!(
        options
            .check_product_size(NpakEntryKind::Gameplay, 6)
            .is_err()
    );
    options
        .check_product_size(NpakEntryKind::Gameplay, 5)
        .unwrap();
}

#[test]
fn best_effort_cache_keeps_budget_errors_from_cached_and_fresh_bundles() {
    let project = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(project.path()).unwrap().best_effort();
    let mut stop = || false;
    let mut options = ImportCacheOptions::bounded(3, 1, &mut stop);
    let produce = || Ok::<_, io::Error>(bundle(b"data"));
    let error = cache
        .get_or_insert_bundle_bounded(key(), produce, &mut options)
        .unwrap_err();
    assert!(
        matches!(error, ImportCacheError::Io(error) if error.kind() == io::ErrorKind::FileTooLarge)
    );
    assert_eq!(cache.read_bundle(key()).unwrap(), None);

    cache.get_or_insert_bundle_with(key(), produce).unwrap();
    let error = cache
        .get_or_insert_bundle_bounded::<io::Error>(
            key(),
            || panic!("must not reimport"),
            &mut options,
        )
        .unwrap_err();
    assert!(
        matches!(error, ImportCacheError::Io(error) if error.kind() == io::ErrorKind::FileTooLarge)
    );
}

#[test]
fn dependency_only_products_are_charged_before_allocation() {
    let mut encoded = Vec::new();
    bundle::write(&mut encoded, &bundle(&[])).unwrap();
    let count = 4096_u32;
    let start = encoded.len() - 8;
    encoded[start..start + 4].copy_from_slice(&count.to_le_bytes());
    // Advertise the dependencies but supply only the header. The budget must fail before I/O.
    let mut header = encoded.as_slice();
    let mut input = PayloadReader::new(&mut header, encoded.len() as u64 + u64::from(count) * 32);
    let mut stop = || false;
    let mut options = ImportCacheOptions::bounded(4096, 1, &mut stop);
    assert_eq!(
        bundle::read(&mut input, &mut options).unwrap_err().kind(),
        io::ErrorKind::FileTooLarge
    );
    let id = "0193a100-1111-7000-8000-000000000002".parse().unwrap();
    let product = ImportedBundle::primary_only(
        id,
        NpakEntryKind::Raw,
        Vec::new(),
        vec![bundle(&[]).primary().reference],
    );
    options.max_bytes = size_of::<crate::AssetProductRef>() - 1;
    assert_eq!(
        options.check_bundle(&product).unwrap_err().kind(),
        io::ErrorKind::FileTooLarge
    );
    options.max_bytes += 1;
    options.check_bundle(&product).unwrap();
}

#[test]
fn filesystem_errors_do_not_masquerade_as_cancellation_or_admission_failure() {
    let project = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(project.path()).unwrap().best_effort();
    for kind in [io::ErrorKind::Interrupted, io::ErrorKind::FileTooLarge] {
        let mut stop = || false;
        let mut options = ImportCacheOptions::new(&mut stop);
        let outcome = cache
            .publish_with_recovery(&mut options, |_| Err::<(), _>(kind.into()))
            .unwrap();
        assert!(outcome.is_none());
    }
    assert_eq!(cache.publish_failures(), 2);
}

#[test]
fn explicit_keys_reuse_the_uncontended_tier_without_retrying_the_busy_one() {
    for busy_local in [false, true] {
        let project = tempfile::tempdir().unwrap();
        let shared = tempfile::tempdir().unwrap();
        let cache = ImportCache::new(project.path())
            .unwrap()
            .best_effort()
            .with_shared_ddc(SharedDdcConfig::read_write(shared.path().to_owned()));
        let directory = if busy_local {
            cache.directory(true).unwrap()
        } else {
            SourceDirectory::open_root(shared.path()).unwrap()
        };
        let lock = coordination_file(&directory).unwrap();
        lock.try_lock().unwrap();
        let mut stop = || false;
        let mut options = ImportCacheOptions::new(&mut stop);
        options.lock_timeout = Some(Duration::ZERO);
        let mut calls = 0;
        for _ in 0..2 {
            let result = cache
                .get_or_insert_bundle_bounded(
                    key(),
                    || {
                        calls += 1;
                        Ok::<_, io::Error>(bundle(b"data"))
                    },
                    &mut options,
                )
                .unwrap();
            assert_eq!(result.primary().bytes, b"data");
        }
        let stats = cache.stats();
        assert_eq!(calls, 1);
        assert_eq!(stats.l1_hits, usize::from(!busy_local));
        assert_eq!(stats.l2_hits, usize::from(busy_local));
        assert_eq!(stats.l2_writes, usize::from(busy_local));
        assert_eq!(stats.l2_promotions, 0);
        assert_eq!(cache.publish_failures(), 0);
    }
}

#[test]
fn cancellation_during_l2_publication_is_not_a_best_effort_failure() {
    let project = tempfile::tempdir().unwrap();
    let shared = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(project.path())
        .unwrap()
        .best_effort()
        .with_shared_ddc(SharedDdcConfig::read_write(shared.path().to_owned()));
    let path = ProjectWorkspaceLayout::new(project.path())
        .import_cache_dir()
        .join(key().filename());
    let mut stop = || path.exists();
    let mut options = ImportCacheOptions::new(&mut stop);
    let calls = AtomicUsize::new(0);
    let result = cache.get_or_insert_bundle_bounded(
        key(),
        || {
            calls.fetch_add(1, Ordering::Relaxed);
            Ok::<_, io::Error>(bundle(b"data"))
        },
        &mut options,
    );
    assert!(
        matches!(result, Err(ImportCacheError::Io(error)) if error.kind() == io::ErrorKind::Interrupted)
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(cache.stats().l2_writes, 0);
    assert_eq!(cache.publish_failures(), 0);
}

#[test]
fn optional_companion_skips_both_disk_tiers_and_invalidates_real_v1_entries() {
    use crate::{
        AssetMeta, AssetPathScope, AssetScanMode, ProjectAssetDatabase, source::ProjectAssetSource,
    };
    let project = tempfile::tempdir().unwrap();
    let shared = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(project.path())
        .unwrap()
        .with_shared_ddc(SharedDdcConfig::read_write(shared.path().to_owned()));
    let local = ProjectWorkspaceLayout::new(project.path()).import_cache_dir();
    let assets = project.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let id = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let meta = AssetMeta::generated(id, "test.optional").unwrap();
    fs::write(assets.join("entry.bin"), b"source").unwrap();
    fs::write(assets.join("entry.bin.meta"), meta.as_ron()).unwrap();
    let mut registry = ImporterRegistry::new();
    registry
        .register_adapter("test.optional", "1", |_, ctx| {
            let reader = ctx.dependency_io().unwrap();
            let present = reader
                .is_registered("normal.png")
                .map_err(ImportError::adapter)?;
            Ok(bundle(if present { b"present" } else { b"absent" }))
        })
        .unwrap();
    let run = || {
        let root = AssetSourcePath::new("assets").unwrap();
        let database = ProjectAssetDatabase::scan(
            project.path(),
            std::slice::from_ref(&root),
            AssetScanMode::ReadOnly,
        )
        .unwrap();
        let directory = DirAssetSource::new(project.path()).unwrap();
        let source = ProjectAssetSource::new(&directory, &database);
        let ctx = ImportContext::new(&meta, "host")
            .with_project_source(&source, AssetPathScope::under(root));
        cache
            .get_or_import_bundle_with_dependencies(&registry, b"source", &ctx)
            .unwrap()
    };
    for _ in 0..2 {
        let (result, manifest, hit) = run();
        assert!(!hit);
        assert_eq!(result, bundle(b"absent"));
        let manifest = manifest.unwrap();
        assert!(manifest.missing.contains("assets/normal.png"));
        assert!(!manifest.disk_cacheable());
    }
    for dir in [local.as_path(), shared.path()] {
        assert!(!fs::read_dir(dir).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("bundle-")
        }));
    }
    // Reproduce the prior contextual key and the eight-byte empty v1 manifest independently.
    let mut hash = blake3::Hasher::new();
    hash.update(b"nara.import-cache.key.v1\0");
    for field in [
        b"nara.import-cache.codec.v1".as_slice(),
        COOKED_PRODUCT_FORMAT_VERSION,
        b"source",
        meta.as_ron().as_bytes(),
        b"1",
        b"host",
    ] {
        hash_field(&mut hash, field);
    }
    let mut context = blake3::Hasher::new();
    context
        .update(b"nara.import-cache.context-key.v1\0")
        .update(hash.finalize().as_bytes());
    for field in [b"assets/entry.bin".as_slice(), b"assets", b"entry.bin"] {
        hash_field(&mut context, field);
    }
    let legacy = ImportCacheKey(context.finalize());
    let mut payload = vec![0; 8];
    bundle::write(&mut payload, &bundle(b"absent")).unwrap();
    let checksum = legacy.checksum().update(&payload).finalize();
    let encoded = [b"NIC1".as_slice(), checksum.as_bytes(), &payload].concat();
    for dir in [local.as_path(), shared.path()] {
        fs::write(dir.join(legacy.filename()), &encoded).unwrap();
    }
    assert_eq!(cache.read_bundle(legacy).unwrap(), Some(bundle(b"absent")));
    fs::write(assets.join("normal.png"), b"image").unwrap();
    let normal = AssetMeta::generated(
        "0193a100-1111-7000-8000-000000000002".parse().unwrap(),
        "nara.raw",
    )
    .unwrap();
    fs::write(assets.join("normal.png.meta"), normal.as_ron()).unwrap();
    for expected_hit in [false, true] {
        let (result, observed, hit) = run();
        assert_eq!(result, bundle(b"present"));
        assert!(observed.unwrap().files().contains_key("assets/normal.png"));
        assert_eq!(hit, expected_hit);
    }
    let mut current = fs::read_dir(&local)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension().is_some_and(|ext| ext == "bin")
                && path != &local.join(legacy.filename())
        });
    let fresh = current.next().unwrap();
    assert!(current.next().is_none());
    assert!(shared.path().join(fresh.file_name().unwrap()).is_file());
    fs::remove_file(fresh).unwrap();
    assert!(run().2);
    assert_eq!(cache.stats().l2_hits, 1);
}

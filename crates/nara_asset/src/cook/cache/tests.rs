use std::fs;

use super::*;
use crate::NpakEntryKind;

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
fn cooked_product_format_version_invalidates_existing_nic1_bundles() {
    let mut hash = blake3::Hasher::new();
    hash.update(b"nara.import-cache.key.v1\0");
    for field in [
        b"nara.import-cache.codec.v1".as_slice(),
        b"source",
        b"meta",
        b"v1",
        b"host",
    ] {
        hash_field(&mut hash, field);
    }
    let previous_key = ImportCacheKey(hash.finalize());
    let project = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(project.path()).unwrap();
    let previous = bundle(b"previous product bytes");
    cache.publish_explicit(previous_key, &previous).unwrap();

    assert_eq!(cache.read_bundle(previous_key).unwrap(), Some(previous));
    assert_eq!(cache.read_bundle(key()).unwrap(), None);
}

#[test]
fn cache_io_stays_on_the_open_directory_after_its_path_is_replaced() {
    let project = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(project.path()).unwrap();
    let mut directory = cache.directory(false).unwrap();
    let path = project.path().join(".nara/cache");
    let opened = project.path().join(".nara/original");
    fs::rename(&path, &opened).unwrap();
    fs::create_dir(&path).unwrap();

    let key = key();
    let name = key.filename();
    fs::write(path.join(&name), b"replacement directory").unwrap();
    let lock = shared_lock(&directory).unwrap();
    let expected = bundle(b"verified directory");
    let stage = Staging::write(&directory, key, &DependencyManifest::new(), &expected).unwrap();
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

    Staging::write(&directory, key, &DependencyManifest::new(), &expected)
        .unwrap()
        .publish(&name, true)
        .unwrap();
    assert_eq!(
        cache.read_explicit(&directory, key).unwrap(),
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
            .remove_cache_entry(&name, directory.cache_entry(&name).unwrap(), false)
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
        &DependencyManifest::new(),
        &bundle(b"data"),
    )
    .unwrap()
    .publish(&name, false)
    .unwrap();
    let path = project.path().join(".nara/cache").join(name);
    let valid = fs::read(&path).unwrap();
    for offset in [4, 4 + blake3::OUT_LEN] {
        let mut damaged = valid.clone();
        damaged[offset] ^= 1;
        fs::write(&path, damaged).unwrap();
        let error = read_cached(&directory, key, Duration::ZERO, None, |_| {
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
    Staging::write(&directory, key, &DependencyManifest::new(), &winner)
        .unwrap()
        .publish(&name, false)
        .unwrap();
    let mut staging = Staging::write(&directory, key, &DependencyManifest::new(), &local).unwrap();
    assert!(!staging.publish_if_absent(&name).unwrap());
    assert!(
        directory
            .remove_cache_entry(&name, directory.cache_entry(&name).unwrap(), false)
            .unwrap()
    );
    assert_eq!(cache.read_explicit(&directory, key).unwrap(), None);
    assert_eq!(
        cache.republish_explicit(&directory, key, &mut staging),
        None
    );
    assert_eq!(cache.read_bundle(key).unwrap(), Some(local));
}

#[test]
fn full_cache_storage_sweeps_then_retries_once() {
    let project = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(project.path()).unwrap().best_effort();
    let path = project.path().join(".nara/cache").join(key().filename());
    fs::write(&path, b"evictable").unwrap();
    let mut attempts = 0;
    let result = cache
        .publish_with_recovery(|| {
            assert_eq!(path.exists(), attempts == 0);
            attempts += 1;
            Err::<(), _>(io::ErrorKind::StorageFull.into())
        })
        .unwrap();
    assert_eq!(attempts, 2);
    assert_eq!(result, None);
}

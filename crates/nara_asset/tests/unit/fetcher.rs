use super::*;
fn check(fetcher: &dyn AssetFetcher) {
    let uri = "packs/boot";
    assert_eq!(fetcher.fetch_bytes(uri, 5).unwrap(), b"hello");
    assert!(matches!(
        fetcher.fetch_bytes(uri, 4),
        Err(AssetFetchError::TooLarge { .. })
    ));
    assert!(matches!(
        fetcher.fetch_bytes("missing", 10),
        Err(AssetFetchError::NotFound)
    ));
    assert_eq!(fetcher.fetch_range(uri, 1..4, 3).unwrap(), b"ell");
    assert!(matches!(
        fetcher.fetch_range(uri, 1..4, 2),
        Err(AssetFetchError::TooLarge { .. })
    ));
    assert!(matches!(
        fetcher.fetch_range(uri, 3..6, 3),
        Err(AssetFetchError::InvalidRange)
    ));
    assert!(fetcher.fetch_range(uri, 5..5, 0).unwrap().is_empty());
}

#[test]
fn bounded_memory_transport() {
    check(&MemoryAssetFetcher::new(
        [("packs/boot".into(), b"hello".to_vec())].into(),
    ));
}

#[cfg(any(unix, windows))]
#[test]
fn confined_disk_transport() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir_all(root.join("packs")).unwrap();
    std::fs::write(root.join("packs/boot"), b"hello").unwrap();
    let outside = dir.path().join("outside");
    std::fs::write(&outside, b"outside").unwrap();
    let disk = DiskAssetFetcher::new(&root).unwrap();
    check(&disk);
    for path in [
        "../outside",
        "packs/../../outside",
        outside.to_str().unwrap(),
        "/absolute",
        "packs",
    ] {
        assert!(disk.fetch_bytes(path, 32).is_err());
        assert!(disk.fetch_range(path, 0..1, 1).is_err());
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside, root.join("link")).unwrap();
        assert!(disk.fetch_bytes("link", 32).is_err());
    }
}

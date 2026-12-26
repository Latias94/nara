use std::{
    convert::Infallible,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use nara_asset::{
    ImportedBundle, NpakEntryKind,
    cook::{ImportCache, ImportCacheGcPolicy, ImportCacheGcReport, ImportCacheKey},
};
use nara_core::ProjectWorkspaceLayout;

fn entry(directory: &Path, hex: char) -> PathBuf {
    directory.join(format!("bundle-{}.bin", hex.to_string().repeat(64)))
}

fn set_modified(path: &Path, modified: SystemTime) {
    File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
}

#[test]
fn configured_budget_controls_maintenance_and_survives_clone() {
    let root = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(root.path()).unwrap();
    assert_eq!(cache.gc_policy().max_bytes, 512 * 1024 * 1024);
    let directory = ProjectWorkspaceLayout::new(root.path()).import_cache_dir();
    for name in ['a', 'b'] {
        fs::write(entry(&directory, name), [0; 5]).unwrap();
    }
    let cache = cache.with_max_cache_bytes(5);
    let report = cache.clone().prune_configured().unwrap();
    assert_eq!((report.removed_entries, report.retained_bytes), (1, 5));
    assert_eq!(
        cache
            .with_max_cache_bytes(0)
            .prune_configured()
            .unwrap()
            .retained_bytes,
        0
    );
}

#[test]
fn age_then_capacity_collect_oldest_bundles_with_filename_ties() {
    let root = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(root.path()).unwrap();
    let directory = ProjectWorkspaceLayout::new(root.path()).import_cache_dir();
    let now = SystemTime::now();
    for (name, age) in [('f', 180), ('c', 50), ('b', 50), ('a', 10)] {
        let path = entry(&directory, name);
        fs::write(&path, [0; 5]).unwrap();
        set_modified(&path, now - Duration::from_secs(age));
    }
    let staging = directory.join(format!(".nara-cache-{}", "a".repeat(32)));
    fs::write(&staging, [0; 20]).unwrap();
    set_modified(&staging, now - Duration::from_secs(180));
    fs::write(entry(&directory, 'E'), [0; 20]).unwrap();
    fs::write(directory.join("bundle-short.bin"), [0; 20]).unwrap();
    fs::create_dir(entry(&directory, 'd')).unwrap();

    let mut policy = ImportCacheGcPolicy {
        max_age: Some(Duration::from_secs(120)),
        ..Default::default()
    };
    assert_eq!(
        cache.prune(policy).unwrap(),
        ImportCacheGcReport {
            scanned_entries: 8,
            removed_entries: 1,
            reclaimed_bytes: 5,
            retained_bytes: 35,
            skipped_entries: 4,
        }
    );
    assert!(!entry(&directory, 'f').exists());
    policy.max_bytes = 30;
    policy.max_age = None;
    assert_eq!(
        cache.prune(policy).unwrap(),
        ImportCacheGcReport {
            scanned_entries: 7,
            removed_entries: 1,
            reclaimed_bytes: 5,
            retained_bytes: 30,
            skipped_entries: 4,
        }
    );
    assert!(!entry(&directory, 'b').exists());
    assert!(entry(&directory, 'c').is_file());
    assert!(entry(&directory, 'a').is_file());
    assert!(staging.is_file());
    assert!(entry(&directory, 'd').is_dir());
}

#[test]
fn verified_hits_refresh_old_entries_and_throttle_the_next_touch() {
    let root = tempfile::tempdir().unwrap();
    let policy = ImportCacheGcPolicy {
        max_age: Some(Duration::from_hours(2)),
        min_touch_interval: Duration::from_hours(1),
        ..Default::default()
    };
    let cache = ImportCache::new(root.path())
        .unwrap()
        .with_min_touch_interval(policy.min_touch_interval);
    let bundle = ImportedBundle::primary_only(
        "0193a100-1111-7000-8000-000000000001".parse().unwrap(),
        NpakEntryKind::Raw,
        vec![1],
        vec![],
    );
    let key = ImportCacheKey::new(b"src", b"meta", "v1", "target");
    cache
        .get_or_insert_bundle_with(key, || Ok::<_, Infallible>(bundle.clone()))
        .unwrap();
    let directory = ProjectWorkspaceLayout::new(root.path()).import_cache_dir();
    let hot = fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("bundle-")
        })
        .unwrap();
    let idle = entry(&directory, 'e');
    let now = SystemTime::now();
    let expired = now - Duration::from_hours(3);
    fs::copy(&hot, &idle).unwrap();
    set_modified(&hot, expired);
    set_modified(&idle, expired);

    assert_eq!(cache.read_bundle(key).unwrap(), Some(bundle.clone()));
    assert!(fs::metadata(&hot).unwrap().modified().unwrap() >= now);
    set_modified(&hot, now - Duration::from_mins(5));
    let recently_touched = fs::metadata(&hot).unwrap().modified().unwrap();
    assert_eq!(cache.read_bundle(key).unwrap(), Some(bundle));
    assert_eq!(
        fs::metadata(&hot).unwrap().modified().unwrap(),
        recently_touched
    );

    let report = cache.prune(policy).unwrap();
    assert_eq!(report.removed_entries, 1);
    assert!(hot.exists());
    assert!(!idle.exists());
}

#[test]
fn verified_hits_leave_hardlinked_alias_timestamps_untouched() {
    let root = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(root.path())
        .unwrap()
        .with_min_touch_interval(Duration::ZERO);
    let key = ImportCacheKey::new(b"source", b"meta", "v1", "target");
    let bundle = ImportedBundle::primary_only(
        "0193a100-1111-7000-8000-000000000001".parse().unwrap(),
        NpakEntryKind::Raw,
        vec![1],
        vec![],
    );
    cache
        .get_or_insert_bundle_with(key, || Ok::<_, Infallible>(bundle.clone()))
        .unwrap();
    let cached = fs::read_dir(ProjectWorkspaceLayout::new(root.path()).import_cache_dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("bundle-")
        })
        .unwrap();
    let alias = root.path().join("outside-cache.bin");
    fs::hard_link(&cached, &alias).unwrap();
    set_modified(&alias, SystemTime::now() - Duration::from_hours(2));
    let unchanged = fs::metadata(&alias).unwrap().modified().unwrap();
    assert_eq!(cache.read_bundle(key).unwrap(), Some(bundle));
    assert_eq!(fs::metadata(&alias).unwrap().modified().unwrap(), unchanged);
}

#[test]
fn prune_defers_for_readers_and_reclaims_only_inactive_old_staging() {
    let root = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(root.path()).unwrap();
    let directory = ProjectWorkspaceLayout::new(root.path()).import_cache_dir();
    let names = [
        "a".repeat(32),
        "b".repeat(32),
        "c".repeat(32),
        "OLD123".into(),
    ];
    let [active, orphan, recent, short_suffix] =
        names.map(|suffix| directory.join(format!(".nara-cache-{suffix}")));
    for path in [&active, &orphan, &recent, &short_suffix] {
        fs::write(path, b"staging").unwrap();
        if path != &recent {
            set_modified(path, SystemTime::now() - Duration::from_hours(2));
        }
    }
    let stage_lock = File::options()
        .read(true)
        .write(true)
        .open(&active)
        .unwrap();
    stage_lock.try_lock().unwrap();
    let lock = File::create(directory.join(".gc.lock")).unwrap();
    lock.lock_shared().unwrap();
    let policy = ImportCacheGcPolicy {
        max_bytes: 0,
        max_age: None,
        ..Default::default()
    };
    assert_eq!(cache.prune(policy).unwrap(), ImportCacheGcReport::default());
    assert!(orphan.is_file());
    drop(lock);
    let report = cache.prune(policy).unwrap();
    assert_eq!(report.removed_entries, 1);
    assert_eq!(report.skipped_entries, 3);
    assert_eq!((report.retained_bytes, report.reclaimed_bytes), (14, 7));
    assert!(active.is_file() && recent.is_file());
    assert!(!orphan.exists() && short_suffix.is_file());
    drop(stage_lock);
    assert_eq!(cache.prune(policy).unwrap().removed_entries, 1);
    assert!(!active.exists() && recent.is_file());
}

#[cfg(windows)]
#[test]
fn sharing_violation_leaves_bytes_counted_and_gc_continues() {
    use std::os::windows::fs::OpenOptionsExt as _;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

    let root = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(root.path()).unwrap();
    let directory = ProjectWorkspaceLayout::new(root.path()).import_cache_dir();
    let locked = entry(&directory, 'a');
    let eligible = entry(&directory, 'b');
    fs::write(&locked, b"locked").unwrap();
    fs::write(&eligible, b"eligible").unwrap();
    set_modified(&locked, SystemTime::now() - Duration::from_hours(1));
    let handle = File::options()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(&locked)
        .unwrap();
    let report = cache
        .prune(ImportCacheGcPolicy {
            max_bytes: 0,
            max_age: None,
            ..Default::default()
        })
        .unwrap();
    assert_eq!((report.retained_bytes, report.reclaimed_bytes), (6, 8));
    assert_eq!((report.skipped_entries, report.removed_entries), (1, 1));
    assert!(locked.is_file());
    assert!(!eligible.exists());
    drop(handle);
}

#[test]
fn prune_rejects_linked_cache_roots_and_skips_linked_entries() {
    #[cfg(unix)]
    use std::os::unix::fs::{symlink as symlink_dir, symlink as symlink_file};
    #[cfg(windows)]
    use std::os::windows::fs::{symlink_dir, symlink_file};

    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(root.path()).unwrap();
    let layout = ProjectWorkspaceLayout::new(root.path());
    let state = layout.state_dir();
    let derived = layout.derived_dir();
    let directory = layout.import_cache_dir();
    let target = entry(outside.path(), 'a');
    fs::write(&target, b"outside").unwrap();
    let linked_entry = entry(&directory, 'b');
    let link_result = symlink_file(&target, &linked_entry);
    if cfg!(windows) && matches!(&link_result, Err(error) if error.raw_os_error() == Some(1314)) {
        return;
    }
    link_result.unwrap();
    let policy = ImportCacheGcPolicy {
        max_bytes: 0,
        ..Default::default()
    };
    let report = cache.prune(policy).unwrap();
    assert_eq!(report.skipped_entries, 1);
    assert_eq!(report.removed_entries, 0);
    assert!(nara_core::fs::is_link_at(&linked_entry).unwrap());

    fs::rename(&directory, derived.join("original")).unwrap();
    symlink_dir(outside.path(), &directory).unwrap();
    assert_eq!(
        cache.prune(policy).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    fs::rename(&derived, state.join("original-derived")).unwrap();
    symlink_dir(outside.path(), &derived).unwrap();
    assert_eq!(
        cache.prune(policy).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    fs::rename(&state, root.path().join("original-state")).unwrap();
    symlink_dir(outside.path(), &state).unwrap();
    assert_eq!(
        cache.prune(policy).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(fs::read(target).unwrap(), b"outside");
}

#[cfg(target_os = "linux")]
#[test]
fn prune_skips_special_files_without_opening_them() {
    use rustix::fs::{CWD, Mode, mkfifoat};

    let root = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(root.path()).unwrap();
    let fifo = entry(
        &ProjectWorkspaceLayout::new(root.path()).import_cache_dir(),
        'f',
    );
    mkfifoat(CWD, &fifo, Mode::RUSR).unwrap();
    let report = cache
        .prune(ImportCacheGcPolicy {
            max_bytes: 0,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(report.skipped_entries, 1);
    assert_eq!(report.removed_entries, 0);
    assert!(fifo.exists());
}

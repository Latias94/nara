use super::*;

#[test]
fn trash_backups_survive_cleanup_until_editor_finishes() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let local = SafeDir::open_root(project)
        .unwrap()
        .ensure_durable_nested_dir(Layout::LOCAL_COMPONENTS)
        .unwrap();
    let guard = local.lock_file("trash.lock").unwrap();
    guard.lock().unwrap();
    let backup = project.join(".nara/local/trash/operation/asset");
    fs::create_dir_all(backup.parent().unwrap()).unwrap();
    fs::write(&backup, b"asset").unwrap();
    for flags in [
        CleanOptions {
            trash: true,
            ..Default::default()
        },
        CleanOptions {
            local: true,
            ..Default::default()
        },
        CleanOptions {
            all: true,
            ..Default::default()
        },
    ] {
        let summary = run(project, flags).unwrap();
        assert!(
            summary
                .skipped
                .iter()
                .any(|s| s.scope == "trash" && s.reason == "active_lock")
        );
        assert!(backup.exists());
    }
    drop(guard);
    run(
        project,
        CleanOptions {
            trash: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!backup.exists());
}

#[test]
fn replacement_between_plan_and_apply_is_not_removed_or_counted() {
    let root = tempfile::tempdir().unwrap();
    let dir = SafeDir::open_canonical_root(root.path()).unwrap();
    let target = Directory::root(root.path().into(), "cache".into(), "cache", Kind::Cache);
    let path = root.path().join("data");
    fs::write(&path, b"old").unwrap();
    let original = dir.open_file("data").unwrap();
    let snapshot = Snapshot::read(&original).unwrap();
    fs::rename(&path, root.path().join("retired")).unwrap();
    fs::write(&path, b"new").unwrap();
    let mut summary = CleanSummary::default();
    let mut cleaner = Cleaner::new(&mut summary, false);
    assert!(
        !cleaner
            .file(&dir, "data", &target.child("data"), snapshot)
            .unwrap()
    );
    assert_eq!(fs::read(path).unwrap(), b"new");
    assert_eq!(summary.reclaimed_files, 0);
    assert!(!summary.removed_any);
    assert_eq!(summary.skipped[0].reason, "changed");
}

#[cfg(unix)]
#[test]
fn linked_tools_lock_and_nested_escape_are_preserved_in_both_modes() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let layout = Layout::new(root.path());
    let sentinel = outside.path().join("keep");
    fs::write(&sentinel, b"keep").unwrap();
    fs::create_dir_all(layout.tools_lock().parent().unwrap()).unwrap();
    fs::create_dir_all(layout.tool_describe_cache().parent().unwrap()).unwrap();
    fs::create_dir_all(layout.import_cache_dir()).unwrap();
    fs::write(layout.tool_describe_cache(), b"cache").unwrap();
    symlink(&sentinel, layout.tools_lock()).unwrap();
    symlink(outside.path(), layout.import_cache_dir().join("nested")).unwrap();
    for dry_run in [true, false] {
        let report = run(
            root.path(),
            CleanOptions {
                dry_run,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.reclaimed_files, 0);
        assert_eq!(
            report
                .skipped
                .iter()
                .filter(|s| s.reason == "symlink")
                .count(),
            2
        );
        assert_eq!(fs::read(&sentinel).unwrap(), b"keep");
        assert!(layout.tool_describe_cache().exists());
        if dry_run {
            assert!(!layout.state_dir().join("session-cleanup.lock").exists());
        }
    }
}

#[test]
fn a_replacement_directory_is_never_treated_as_the_planned_subtree() {
    let root = tempfile::tempdir().unwrap();
    let mut dir = SafeDir::open_canonical_root(root.path()).unwrap();
    let target = Directory::root(root.path().into(), "cache".into(), "cache", Kind::Cache);
    let path = root.path().join("shard");
    fs::create_dir(&path).unwrap();
    let selection = Selection::new(CleanOptions::default());
    let plan = DirectoryPlan::discover(&mut dir, &target, &selection).unwrap();
    let Candidate::Child(identity) = plan.entries[0].1 else {
        panic!("expected directory")
    };
    fs::rename(&path, root.path().join("retired")).unwrap();
    fs::create_dir(&path).unwrap();
    let mut summary = CleanSummary::default();
    let mut cleaner = Cleaner::new(&mut summary, false);
    cleaner
        .remove_directory(&dir, "shard", &target.child("shard"), identity)
        .unwrap();
    assert!(path.is_dir());
    assert_eq!(summary.skipped[0].reason, "changed");
    assert!(!summary.removed_any);
}

#[cfg(unix)]
#[test]
fn cache_cleanup_preserves_nonportable_names_and_removes_owned_files() {
    let root = tempfile::tempdir().unwrap();
    let cache = Layout::new(root.path()).import_cache_dir();
    fs::create_dir_all(&cache).unwrap();
    for name in ["notes:old", "aux.txt", "data.bin"] {
        fs::write(cache.join(name), b"data").unwrap();
    }
    for dry_run in [true, false] {
        let summary = run(
            root.path(),
            CleanOptions {
                cache: true,
                dry_run,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(summary.reclaimed_files, 1);
        assert_eq!(summary.skipped.len(), 2);
        assert!(summary.skipped.iter().all(|s| s.reason == "unowned"));
        assert_eq!(cache.join("data.bin").exists(), dry_run);
        assert!(cache.join("notes:old").exists() && cache.join("aux.txt").exists());
    }
}

#[cfg(unix)]
#[test]
fn pending_wal_is_detected_before_opening_siblings() {
    let root = tempfile::tempdir().unwrap();
    let layout = Layout::new(root.path());
    for dir in [layout.save_journal_dir(), layout.tx_dir()] {
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("aux.txt"), b"keep").unwrap();
    }
    fs::write(layout.save_journal_pending(), b"pending").unwrap();
    fs::write(layout.tx_lock(), b"").unwrap();
    let mut dir = SafeDir::open_canonical_root(&layout.save_journal_dir()).unwrap();
    let target = Directory::root(
        layout.save_journal_dir(),
        "journal".into(),
        "local",
        Kind::Journal,
    );
    let options = CleanOptions {
        local: true,
        ..Default::default()
    };
    let plan = DirectoryPlan::discover(&mut dir, &target, &Selection::new(options)).unwrap();
    assert!(plan.pending && plan.entries.is_empty());
    let summary = run(root.path(), options).unwrap();
    assert_eq!(
        summary
            .skipped
            .iter()
            .filter(|s| s.reason == "pending_wal")
            .count(),
        2
    );
    assert!(!summary.removed_any);
}

#[cfg(unix)]
#[test]
fn read_only_cache_is_a_permission_error() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let cache = Layout::new(root.path()).import_cache_dir();
    fs::create_dir_all(&cache).unwrap();
    fs::write(cache.join("data.bin"), b"data").unwrap();
    fs::set_permissions(&cache, fs::Permissions::from_mode(0o555)).unwrap();
    // Privileged runners can still unlink files in a read-only directory.
    let privileged = File::create(cache.join("probe")).is_ok();
    let result = run(
        root.path(),
        CleanOptions {
            cache: true,
            ..Default::default()
        },
    );
    if cache.exists() {
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert!(!is_busy_error(
        &io::ErrorKind::PermissionDenied.into(),
        "cache"
    ));
    if !privileged {
        let error = result.unwrap_err();
        assert_eq!(error.source.kind(), io::ErrorKind::PermissionDenied);
        assert!(!error.summary.removed_any);
    }
}

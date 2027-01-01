use super::*;
use TxFaultPoint::*;
use std::fs;

fn fixture() -> (tempfile::TempDir, AuthoringTransaction) {
    let tmp = tempfile::tempdir().unwrap();
    for (path, data) in [
        ("assets/a/x", b"asset".as_slice()),
        ("assets/b/y", b"prev"),
        ("assets/a/x.meta", b"meta"),
        ("src/delete", b"remove"),
        ("src/gen/code", b"original"),
    ] {
        let file = tmp.path().join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, data).unwrap();
    }
    let mut tx = AuthoringTransaction::new(tmp.path()).unwrap();
    for suffix in ["", ".meta"] {
        tx.push(TxOp::MoveFile {
            from_rel_path: format!("assets/a/x{suffix}"),
            to_rel_path: format!("assets/b/y{suffix}"),
            overwrite: true,
        });
    }
    tx.push(TxOp::DeleteFile {
        rel_path: "src/delete".into(),
    });
    for path in ["src/gen/code", "src/new/code"] {
        tx.push(TxOp::WriteFile {
            rel_path: path.into(),
            bytes: b"new".to_vec(),
            overwrite: true,
        });
    }
    (tmp, tx)
}
fn tx_entries(root: &Path) -> Vec<fs::DirEntry> {
    fs::read_dir(ProjectWorkspaceLayout::new(root).tx_dir())
        .unwrap()
        .map(Result::unwrap)
        .filter(|entry| entry.file_name() != ProjectWorkspaceLayout::TX_LOCK_FILE)
        .collect()
}

fn snapshot(root: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut result = std::collections::BTreeMap::new();
    let mut todo = vec![root.to_owned()];
    while let Some(dir) = todo.pop() {
        for item in fs::read_dir(dir).unwrap() {
            let file = item.unwrap().path();
            if file.is_dir() {
                let name = file
                    .strip_prefix(root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .replace('\\', "/");
                if name != ".nara" && name != ".nara/local" && name != ".nara/local/tx" {
                    result.insert(format!("{name}/"), vec![]);
                }
                todo.push(file);
            } else {
                let name = file
                    .strip_prefix(root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .replace('\\', "/");
                if name != ".nara/local/tx/tx.lock" {
                    result.insert(name, fs::read(file).unwrap());
                }
            }
        }
    }
    result
}
#[test]
fn crash_at_each_boundary_restores_whole_generation() {
    for point in [AfterStage, AfterJournalWrite, AfterIntent, BeforeCleanup]
        .into_iter()
        .chain([0, 1, 3, 4, 5].map(AfterBackup))
        .chain([0, 2, 5, 6].map(AfterPayload))
        .chain(
            [TxPhase::Prepared, TxPhase::Committing, TxPhase::Committed].map(BeforeJournalPublish),
        )
        .chain((0..7).map(DuringApplyAt))
        .chain([0, 2, 5, 6].map(BeforePublish))
    {
        let (tmp, tx) = fixture();
        let root = tmp.path();
        let mut expected = snapshot(root);
        FAULT.set(Some(point));
        assert!(
            matches!(tx.commit(),Err(TxError::InjectedFault(p)) if p==format!("{point:?}")),
            "{point:?}"
        );
        let report = recover_pending_transactions(root).unwrap();
        if matches!(
            point,
            BeforeCleanup | DuringApplyAt(6) | BeforeJournalPublish(TxPhase::Committed)
        ) {
            assert_eq!(report.rolled_forward, 1);
            for suffix in ["", ".meta"] {
                let data = expected.remove(&format!("assets/a/x{suffix}")).unwrap();
                expected.insert(format!("assets/b/y{suffix}"), data);
            }
            expected.remove("src/delete");
            expected.insert("src/new/".into(), vec![]);
            for p in ["src/gen/code", "src/new/code"] {
                expected.insert(p.into(), b"new".to_vec());
            }
        } else {
            assert_eq!(report.rolled_back + report.cleaned_orphans, 1);
        }
        assert_eq!(snapshot(root), expected, "{point:?}");
        assert_eq!(tx_entries(root).len(), 0);
        assert_eq!(
            recover_pending_transactions(root).unwrap(),
            TxRecoveryReport::default()
        );
    }
}
#[test]
fn corrupt_backup_blocks_entire_rollback() {
    let (tmp, tx) = fixture();
    FAULT.set(Some(DuringApplyAt(5)));
    tx.commit().unwrap_err();
    let dir = fs::read_dir(ProjectWorkspaceLayout::new(tmp.path()).tx_dir())
        .unwrap()
        .flatten()
        .find(|e| e.path().is_dir())
        .unwrap();
    let backup = dir.path().join("old-1");
    fs::write(&backup, b"bad").unwrap();
    let before = snapshot(tmp.path());
    assert!(recover_pending_transactions(tmp.path()).is_err());
    assert_eq!(snapshot(tmp.path()), before);
    fs::write(backup, b"asset").unwrap();
    assert_eq!(
        recover_pending_transactions(tmp.path())
            .unwrap()
            .rolled_back,
        1
    );
}
#[test]
fn refuses_escapes_overlaps_and_late_collisions() {
    for path in [
        "../outside",
        "/outside",
        "C:/outside",
        ".NARA/tx/anything",
        "src/gen",
        "src/gen/code",
        "SRC/GEN/code",
    ] {
        let (tmp, mut tx) = fixture();
        tx.push(TxOp::WriteFile {
            rel_path: path.into(),
            bytes: vec![],
            overwrite: true,
        });
        assert!(tx.commit().is_err());
        assert!(!tmp.path().join(".nara").exists());
    }
    let (tmp, tx) = fixture();
    let winner = tmp.path().join("assets/b/y.meta");
    assert!(
        tx.commit_with_hook(&mut |_| {
            fs::write(&winner, b"winner")?;
            Ok(())
        })
        .is_err()
    );
    assert_eq!(fs::read(winner).unwrap(), b"winner");
}
#[test]
fn links_cannot_redirect_reads_or_writes() {
    let (tmp, mut tx) = fixture();
    let outside = tempfile::tempdir().unwrap();
    let link = tmp.path().join("alias");
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path(), link).unwrap();
    #[cfg(windows)]
    if let Err(error) = std::os::windows::fs::symlink_dir(outside.path(), link) {
        if error.raw_os_error() == Some(1314) {
            return;
        }
        panic!("{error}");
    }
    tx.push(TxOp::WriteFile {
        rel_path: "alias/file".into(),
        bytes: vec![],
        overwrite: false,
    });
    assert!(tx.commit().is_err());
    assert!(!outside.path().join("file").exists());
}

#[test]
fn ordinary_failures_undo_every_applied_file_before_returning() {
    for point in (0..7)
        .map(DuringApplyAt)
        .chain([BeforePublish(5), BeforeJournalPublish(TxPhase::Committed)])
    {
        let (tmp, tx) = fixture();
        let expected = snapshot(tmp.path());
        IO_FAILURE.set(Some(point));
        assert!(matches!(tx.commit(), Err(TxError::Io(_))), "{point:?}");
        assert_eq!(snapshot(tmp.path()), expected, "{point:?}");
        assert_eq!(tx_entries(tmp.path()).len(), 0);
    }
}
#[test]
fn interrupted_rollback_can_resume_from_immutable_backups() {
    for i in 0..6 {
        let (tmp, tx) = fixture();
        let expected = snapshot(tmp.path());
        FAULT.set(Some(DuringApplyAt(5)));
        tx.commit().unwrap_err();
        FAULT.set(Some(AfterRestore(i)));
        assert!(matches!(
            recover_pending_transactions(tmp.path()),
            Err(TxError::InjectedFault(_))
        ));
        assert_eq!(
            recover_pending_transactions(tmp.path())
                .unwrap()
                .rolled_back,
            1
        );
        assert_eq!(snapshot(tmp.path()), expected);
    }
}
#[test]
fn interrupted_cleanup_collects_unreferenced_stages_without_undoing_commit() {
    let (tmp, tx) = fixture();
    FAULT.set(Some(AfterJournalRemoval));
    assert!(matches!(tx.commit(), Err(TxError::CommittedCleanup { .. })));
    let dir = ProjectWorkspaceLayout::new(tmp.path()).tx_dir();
    fs::write(
        dir.join(".nara-tx-0123456789abcdef0123456789abcdef"),
        b"partial journal",
    )
    .unwrap();
    assert_eq!(
        recover_pending_transactions(tmp.path())
            .unwrap()
            .cleaned_orphans,
        2
    );
    assert_eq!(tx_entries(tmp.path()).len(), 0);
    assert_eq!(fs::read(tmp.path().join("assets/b/y")).unwrap(), b"asset");
    assert!(!tmp.path().join("src/delete").exists());
}

fn interrupted_pair(point: TxFaultPoint) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let mut tx = AuthoringTransaction::new(tmp.path()).unwrap();
    for path in ["a", "b"] {
        tx.push(TxOp::WriteFile {
            rel_path: path.into(),
            bytes: b"ours".to_vec(),
            overwrite: false,
        });
    }
    FAULT.set(Some(point));
    assert!(matches!(tx.commit(), Err(TxError::InjectedFault(_))));
    tmp
}
#[test]
fn recovery_rejects_user_edits_before_any_undo_or_cleanup() {
    for (point, path) in [
        (AfterIntent, "b"),
        (DuringApplyAt(0), "a"),
        (DuringApplyAt(0), "b"),
        (BeforePublish(1), "b"),
    ] {
        let tmp = interrupted_pair(point);
        fs::write(tmp.path().join(path), b"external").unwrap();
        let expected = snapshot(tmp.path());
        assert!(matches!(
            recover_pending_transactions(tmp.path()),
            Err(TxError::Conflict(_))
        ));
        assert_eq!(snapshot(tmp.path()), expected);
    }
}
#[test]
fn cleanup_only_phases_preserve_edits_without_a_lease() {
    for (point, forward) in [(BeforeCleanup, 1), (AfterJournalWrite, 0)] {
        let tmp = interrupted_pair(point);
        fs::write(tmp.path().join("a"), b"external").unwrap();
        if point == BeforeCleanup {
            let before = snapshot(tmp.path());
            assert!(matches!(
                recover_pending_transactions_with_hook(tmp.path(), &mut |_| panic!()),
                Err(TxError::Conflict(_))
            ));
            assert_eq!(snapshot(tmp.path()), before);
            assert_eq!(fs::read(tmp.path().join("a")).unwrap(), b"external");
            fs::write(tmp.path().join("a"), b"ours").unwrap();
        }
        let report = recover_pending_transactions_with_hook(tmp.path(), &mut |_| panic!()).unwrap();
        assert_eq!(report.rolled_forward, forward);
        assert_eq!(report.rolled_back, 1 - forward);
        let expected: &[u8] = if point == BeforeCleanup {
            b"ours"
        } else {
            b"external"
        };
        assert_eq!(fs::read(tmp.path().join("a")).unwrap(), expected);
    }
}
#[test]
fn recovery_lease_covers_all_paths_and_can_veto() {
    let tmp = interrupted_pair(DuringApplyAt(0));
    let expected = snapshot(tmp.path());
    assert!(matches!(
        recover_pending_transactions_with_hook(tmp.path(), &mut |paths| {
            assert_eq!(paths, ["a", "b"]);
            Err(TxError::Hook("busy".into()))
        }),
        Err(TxError::Hook(_))
    ));
    assert_eq!(snapshot(tmp.path()), expected);
    assert_eq!(
        recover_pending_transactions(tmp.path())
            .unwrap()
            .rolled_back,
        1
    );
}
#[test]
fn publish_veto_rolls_back_nested_dirs_but_preserves_existing_ones() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir(tmp.path().join("empty")).unwrap();
    let before = snapshot(tmp.path());
    let mut tx = AuthoringTransaction::new(tmp.path()).unwrap();
    for path in ["empty/new/sub/a", "empty/new/b"] {
        tx.push(TxOp::WriteFile {
            rel_path: path.into(),
            bytes: vec![1],
            overwrite: false,
        });
    }
    let mut calls = 0;
    assert!(matches!(
        tx.commit_with_hooks(&mut |_| Ok(()), &mut || {
            calls += 1;
            if calls == 2 {
                return Err(TxError::Hook("revoked".into()));
            }
            Ok(())
        }),
        Err(TxError::Hook(_))
    ));
    assert_eq!(snapshot(tmp.path()), before);
}
#[test]
fn hard_link_alias_and_same_bytes_replacement_are_conflicts() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::write(root.join("a"), b"data").unwrap();
    fs::hard_link(root.join("a"), root.join("b")).unwrap();
    let tx = AuthoringTransaction::new(root)
        .unwrap()
        .with_op(TxOp::CopyFile {
            from_rel_path: "a".into(),
            to_rel_path: "b".into(),
            overwrite: true,
        });
    assert!(matches!(
        tx.preflight(&mut |_| panic!()),
        Err(TxError::Conflict(_))
    ));
    let tx = AuthoringTransaction::new(root)
        .unwrap()
        .with_op(TxOp::DeleteFile {
            rel_path: "a".into(),
        });
    assert!(matches!(
        tx.commit_with_hooks(&mut |_| Ok(()), &mut || {
            fs::rename(root.join("a"), root.join("old"))?;
            fs::write(root.join("a"), b"data")?;
            Ok(())
        }),
        Err(TxError::Conflict(_))
    ));
    assert_eq!(fs::read(root.join("a")).unwrap(), b"data");
}
#[cfg(unix)]
#[test]
fn move_and_rollback_preserve_unix_modes() {
    use std::os::unix::fs::PermissionsExt;
    let (tmp, tx) = fixture();
    let src = tmp.path().join("assets/a/x");
    let dst = tmp.path().join("assets/b/y");
    fs::set_permissions(&src, fs::Permissions::from_mode(0o751)).unwrap();
    fs::set_permissions(&dst, fs::Permissions::from_mode(0o640)).unwrap();
    FAULT.set(Some(DuringApplyAt(1)));
    tx.commit().unwrap_err();
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dst), 0o751);
    recover_pending_transactions(tmp.path()).unwrap();
    assert_eq!(mode(&src), 0o751);
    assert_eq!(mode(&dst), 0o640);
}

#[test]
fn hook_cannot_replace_an_overwrite_target_or_edit_an_earlier_publish() {
    for edit_first in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("b"), b"prior").unwrap();
        let mut tx = AuthoringTransaction::new(root).unwrap();
        for path in ["a", "b"] {
            tx.push(TxOp::WriteFile {
                rel_path: path.into(),
                bytes: b"our data".to_vec(),
                overwrite: true,
            });
        }
        let mut calls = 0;
        let result = tx.commit_with_hooks(&mut |_| Ok(()), &mut || {
            calls += 1;
            if calls == 2 {
                if edit_first {
                    fs::write(root.join("a"), b"user edit")?;
                    return Err(TxError::Hook("abort".into()));
                }
                fs::rename(root.join("b"), root.join("old"))?;
                fs::write(root.join("b"), b"user edit")?;
            }
            Ok(())
        });
        if edit_first {
            let Err(TxError::Rollback { operation, source }) = result else {
                panic!("expected a failed rollback, got {result:?}");
            };
            assert_eq!(operation, TxError::Hook("abort".into()).to_string());
            assert!(matches!(*source, TxError::Conflict(_)));
        } else {
            assert!(matches!(result, Err(TxError::Conflict(_))), "{result:?}");
            assert!(tx_entries(root).is_empty());
        }
        assert_eq!(
            fs::read(root.join(if edit_first { "a" } else { "b" })).unwrap(),
            b"user edit"
        );
        if edit_first {
            assert_eq!(tx_entries(root).len(), 2);
        } else {
            assert!(!root.join("a").exists());
        }
    }
}
#[test]
fn recovery_keeps_replaced_and_nonempty_directories() {
    for replace in [true, false] {
        let (tmp, tx) = fixture();
        let root = tmp.path();
        FAULT.set(Some(BeforePublish(6)));
        tx.commit().unwrap_err();
        let created = root.join("src/new");
        if replace {
            fs::rename(&created, root.join("saved")).unwrap();
            fs::create_dir(&created).unwrap();
        } else {
            fs::write(created.join("user"), b"keep").unwrap();
        }
        assert_eq!(recover_pending_transactions(root).unwrap().rolled_back, 1);
        assert!(created.is_dir());
        if !replace {
            assert_eq!(fs::read(created.join("user")).unwrap(), b"keep");
        }
    }
}

#[test]
fn committed_journal_verification_failure_preserves_published_generation() {
    let (tmp, tx) = fixture();
    IO_FAILURE.set(Some(VerifyJournalPublish(TxPhase::Committed)));
    let TxError::CommittedSyncUncertain { id, source } = tx.commit().unwrap_err() else {
        panic!("post-rename verification must not trigger rollback");
    };
    assert!(matches!(*source, TxError::Io(_)));
    let path = tmp.path();
    let records = ProjectWorkspaceLayout::new(path).tx_dir();
    let root = SafeDir::open_root(path).unwrap();
    let dir = SafeDir::open_root(&records).unwrap();
    let journal = Journal::read(&root, &dir, &id).unwrap();
    assert_eq!(journal.phase, TxPhase::Committed);
    journal.verify(&root, true).unwrap();
    assert_eq!(
        fs::read(records.join(format!("{id}.backups/old-0"))).unwrap(),
        b"prev"
    );
    drop(dir);
    assert_eq!(
        recover_pending_transactions(path).unwrap().rolled_forward,
        1
    );
    journal.verify(&root, true).unwrap();
    assert!(tx_entries(path).is_empty());
}

#[test]
fn committed_sync_failure_never_rolls_back_and_mismatch_retains_undo() {
    let (tmp, tx) = fixture();
    IO_FAILURE.set(Some(CommittedSync));
    assert!(matches!(
        tx.commit(),
        Err(TxError::CommittedSyncUncertain { .. })
    ));
    let dest = tmp.path().join("assets/b/y");
    assert_eq!(fs::read(&dest).unwrap(), b"asset");
    assert!(!tmp.path().join("assets/a/x").exists());
    fs::write(&dest, b"external").unwrap();
    assert!(matches!(
        recover_pending_transactions(tmp.path()),
        Err(TxError::Conflict(_))
    ));
    assert_eq!(tx_entries(tmp.path()).len(), 2);
    assert_eq!(fs::read(&dest).unwrap(), b"external");
    fs::write(dest, b"asset").unwrap();
    assert_eq!(
        recover_pending_transactions(tmp.path())
            .unwrap()
            .rolled_forward,
        1
    );
    assert!(tx_entries(tmp.path()).is_empty());
}

#[cfg(unix)]
#[test]
fn same_bytes_different_modes_detect_conflicts_and_restore_on_recovery() {
    use std::os::unix::fs::PermissionsExt;
    for moving in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        for (file, mode) in [(&src, 0o751), (&dst, 0o640)] {
            fs::write(file, b"same").unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(mode)).unwrap();
        }
        let op = if moving {
            TxOp::MoveFile {
                from_rel_path: "src".into(),
                to_rel_path: "dst".into(),
                overwrite: true,
            }
        } else {
            TxOp::CopyFile {
                from_rel_path: "src".into(),
                to_rel_path: "dst".into(),
                overwrite: true,
            }
        };
        let tx = AuthoringTransaction::new(tmp.path())
            .unwrap()
            .with_op(op)
            .with_op(TxOp::WriteFile {
                rel_path: "later".into(),
                bytes: vec![1],
                overwrite: false,
            });
        FAULT.set(Some(DuringApplyAt(0)));
        tx.commit().unwrap_err();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dst), 0o751);
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(
            recover_pending_transactions(tmp.path()),
            Err(TxError::Conflict(_))
        ));
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o751)).unwrap();
        assert_eq!(
            recover_pending_transactions(tmp.path())
                .unwrap()
                .rolled_back,
            1
        );
        assert_eq!(mode(&dst), 0o640);
        assert_eq!(mode(&src), 0o751);
    }
}

#[cfg(unix)]
#[test]
fn copy_mode_change_during_hook_conflicts_and_write_preserves_overwrite_mode() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::write(&src, b"same").unwrap();
    fs::set_permissions(&src, fs::Permissions::from_mode(0o751)).unwrap();
    let tx = AuthoringTransaction::new(tmp.path())
        .unwrap()
        .with_op(TxOp::CopyFile {
            from_rel_path: "src".into(),
            to_rel_path: "dst".into(),
            overwrite: false,
        });
    assert!(matches!(
        tx.commit_with_hooks(&mut |_| Ok(()), &mut || {
            fs::set_permissions(&src, fs::Permissions::from_mode(0o640))?;
            Ok(())
        }),
        Err(TxError::Conflict(_))
    ));
    assert!(!tmp.path().join("dst").exists());
    AuthoringTransaction::new(tmp.path())
        .unwrap()
        .with_op(TxOp::WriteFile {
            rel_path: "src".into(),
            bytes: b"overwrite".to_vec(),
            overwrite: true,
        })
        .commit()
        .unwrap();
    assert_eq!(
        fs::metadata(src).unwrap().permissions().mode() & 0o777,
        0o640
    );
}

#[test]
fn restore_failure_wraps_the_original_operation_and_retains_recovery_data() {
    let (tmp, tx) = fixture();
    let original = snapshot(tmp.path());
    IO_FAILURE.set(Some(AfterRestore(0)));
    let mut calls = 0;
    let result = tx.commit_with_hooks(&mut |_| Ok(()), &mut || {
        calls += 1;
        if calls == 2 {
            return Err(TxError::Conflict("second target changed".into()));
        }
        Ok(())
    });
    let Err(TxError::Rollback { operation, source }) = result else {
        panic!("expected a failed rollback, got {result:?}");
    };
    assert!(operation.contains("second target changed"));
    assert!(matches!(*source, TxError::Io(_)));
    assert_eq!(tx_entries(tmp.path()).len(), 2);
    assert_eq!(
        recover_pending_transactions(tmp.path())
            .unwrap()
            .rolled_back,
        1
    );
    assert_eq!(snapshot(tmp.path()), original);
}

#[test]
fn legacy_ron_with_unmasked_modes_recovers_commit_and_interrupted_overwrite() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    for phase in ["Committed", "Committing"] {
        let tmp = tempfile::tempdir().unwrap();
        let tx = ProjectWorkspaceLayout::new(tmp.path()).tx_dir();
        let id = "01929924-1bca-733f-9380-000000000001";
        let dir = tx.join(format!("{id}.backups"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("old-0"), b"old").unwrap();
        let file = tmp.path().join("a");
        fs::write(&file, b"new").unwrap();
        let old = ron::to_string(blake3::hash(b"old").as_bytes()).unwrap();
        let new = ron::to_string(blake3::hash(b"new").as_bytes()).unwrap();
        let second = if phase == "Committing" {
            format!(r#",(path:"b",before:None,after:Some({new}),mode:None)"#)
        } else {
            String::new()
        };
        let body = format!(
            r#"(phase:{phase},entries:[(path:"a",before:Some({old}),after:Some({new}),mode:Some(33184)){second}],created_dirs:[])"#
        );
        let mut bytes = blake3::hash(body.as_bytes()).as_bytes().to_vec();
        bytes.extend(body.as_bytes());
        fs::write(tx.join(format!("{id}.journal")), bytes).unwrap();
        let root = SafeDir::open_root(tmp.path()).unwrap();
        let journal = Journal::read(&root, &SafeDir::open_root(&tx).unwrap(), id).unwrap();
        assert_eq!(journal.entries[0].mode, Some(0o640));
        assert_eq!(
            journal.entries[0].publish_mode,
            file_mode(&File::open(&file).unwrap()).unwrap()
        );
        // A Windows writer had no permission bits in its before snapshot.
        #[cfg(not(unix))]
        {
            let body = body.replace("mode:Some(33184)", "mode:None");
            let mut bytes = blake3::hash(body.as_bytes()).as_bytes().to_vec();
            bytes.extend(body.as_bytes());
            fs::write(tx.join(format!("{id}.journal")), bytes).unwrap();
        }
        recover_pending_transactions(tmp.path()).unwrap();
        if phase == "Committing" {
            assert_eq!(fs::read(&file).unwrap(), b"old");
            #[cfg(unix)]
            assert_eq!(
                fs::metadata(&file).unwrap().permissions().mode() & 0o7777,
                0o640
            );
        } else {
            assert_eq!(fs::read(&file).unwrap(), b"new");
        }
        assert!(tx_entries(tmp.path()).is_empty());
    }
}

#[test]
fn equal_length_edit_with_preserved_timestamp_survives_publish_and_delete() {
    for delete in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let path = root.join("item");
        fs::write(&path, b"prior").unwrap();
        let time = fs::metadata(&path).unwrap().modified().unwrap();
        let mut tx = AuthoringTransaction::new(root).unwrap();
        tx.push(if delete {
            TxOp::DeleteFile {
                rel_path: "item".into(),
            }
        } else {
            TxOp::WriteFile {
                rel_path: "item".into(),
                bytes: b"ours".to_vec(),
                overwrite: true,
            }
        });
        let result = tx.commit_with_hooks(&mut |_| Ok(()), &mut || {
            fs::write(&path, b"other")?;
            fs::File::options()
                .write(true)
                .open(&path)?
                .set_modified(time)?;
            assert_eq!(fs::metadata(&path)?.modified()?, time);
            Ok(())
        });
        assert!(matches!(result, Err(TxError::Conflict(_))), "{result:?}");
        assert_eq!(fs::read(&path).unwrap(), b"other");
    }
}

#[test]
fn parent_replacement_vetoes_create_overwrite_and_delete() {
    for (exists, delete) in [(false, false), (true, false), (true, true)] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let assets = root.join("assets");
        let moved = root.join("moved");
        fs::create_dir(&assets).unwrap();
        if exists {
            fs::write(assets.join("item"), b"original").unwrap();
        }
        let mut tx = AuthoringTransaction::new(root).unwrap();
        let rel_path = "assets/item".into();
        tx.push(if delete {
            TxOp::DeleteFile { rel_path }
        } else {
            TxOp::WriteFile {
                rel_path,
                bytes: b"new".to_vec(),
                overwrite: exists,
            }
        });
        let result = tx.commit_with_hooks(&mut |_| Ok(()), &mut || {
            fs::rename(&assets, &moved)?;
            fs::create_dir(&assets)?;
            Ok(())
        });
        // Windows can prohibit renaming a directory containing an open staging or delete file.
        // Exercise the same identity check after that OS lock has been released.
        #[cfg(windows)]
        if !moved.exists() {
            assert!(
                matches!(result, Err(TxError::Io(ref e)) if matches!(e.raw_os_error(), Some(5 | 32))),
                "{result:?}"
            );
            let tx = AuthoringTransaction::new(root).unwrap();
            let held = tx.root.open_dir("assets").unwrap();
            fs::rename(&assets, &moved).unwrap();
            fs::create_dir(&assets).unwrap();
            assert!(matches!(
                verify_parent(&tx.root, "assets/item", &held),
                Err(TxError::Conflict(_))
            ));
        } else {
            assert!(matches!(result, Err(TxError::Conflict(_))), "{result:?}");
        }
        #[cfg(unix)]
        assert!(matches!(result, Err(TxError::Conflict(_))), "{result:?}");
        assert_eq!(fs::read_dir(&assets).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&moved).unwrap().count(), usize::from(exists));
        if exists {
            assert_eq!(fs::read(moved.join("item")).unwrap(), b"original");
        }
    }
}

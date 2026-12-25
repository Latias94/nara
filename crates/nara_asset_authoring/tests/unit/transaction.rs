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
fn snapshot(root: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut result = std::collections::BTreeMap::new();
    let mut todo = vec![root.to_owned()];
    while let Some(dir) = todo.pop() {
        for item in fs::read_dir(dir).unwrap() {
            let file = item.unwrap().path();
            if file.is_dir() {
                todo.push(file);
            } else {
                let name = file
                    .strip_prefix(root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .replace('\\', "/");
                if name != ".nara/tx.lock" {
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
            for p in ["src/gen/code", "src/new/code"] {
                expected.insert(p.into(), b"new".to_vec());
            }
        } else {
            assert_eq!(report.rolled_back + report.cleaned_orphans, 1);
        }
        assert_eq!(snapshot(root), expected, "{point:?}");
        assert_eq!(fs::read_dir(root.join(".nara/tx")).unwrap().count(), 0);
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
    let dir = fs::read_dir(tmp.path().join(".nara/tx"))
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
        assert_eq!(
            fs::read_dir(tmp.path().join(".nara/tx")).unwrap().count(),
            0
        );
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
    let dir = tmp.path().join(".nara/tx");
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
    assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
    assert_eq!(fs::read(tmp.path().join("assets/b/y")).unwrap(), b"asset");
    assert!(!tmp.path().join("src/delete").exists());
}

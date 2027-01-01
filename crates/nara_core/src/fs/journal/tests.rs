use std::fs;

use super::*;

const SPEC: JournalSpec<'static> = JournalSpec {
    magic: b"TST1",
    pending_name: "pending",
    entries: &[("a.bin", ".a.bak"), ("b.bin", ".b.bak")],
    public_backups: false,
    record_next_digests: true,
};

fn stage_bytes<'a>(dir: &'a SafeDir, data: &[u8]) -> StagedFile<'a> {
    let mut staged = dir.stage_file(false).unwrap();
    staged.file().write_all(data).unwrap();
    staged.file().sync_all().unwrap();
    staged
}

#[test]
fn external_writers_preserve_the_whole_slot_set_on_repeated_recovery() {
    for prior in [false, true] {
        for publish in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = SafeDir::open_root(tmp.path()).unwrap();
            let journal = JournaledDirCommit::new(&dir, SPEC);
            if prior {
                dir.write_atomic("a.bin", b"old", false).unwrap();
            }
            dir.write_atomic("b.bin", b"before", false).unwrap();
            let mut pending = journal
                .begin(Some(&[Some(blake3::hash(b"ours")), None]))
                .unwrap();
            pending
                .publish(1, &mut stage_bytes(&dir, b"new"), true)
                .unwrap();
            if publish {
                pending
                    .publish(0, &mut stage_bytes(&dir, b"ours"), prior)
                    .unwrap();
            }
            drop(pending);
            fs::write(tmp.path().join("a.bin"), b"foreign").unwrap();
            for _ in 0..2 {
                let error = journal.recover().unwrap_err();
                assert!(error.get_ref().unwrap().is::<RecoveryConflict>());
                assert!(journal.has_pending().unwrap());
                for (name, bytes) in [("a.bin", "foreign"), ("b.bin", "new"), (".b.bak", "before")]
                {
                    assert_eq!(fs::read(tmp.path().join(name)).unwrap(), bytes.as_bytes());
                }
                if prior {
                    assert_eq!(fs::read(tmp.path().join(".a.bak")).unwrap(), b"old");
                }
            }
        }
    }
}
#[test]
fn racing_creator_cannot_be_claimed_by_digest() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = SafeDir::open_root(tmp.path()).unwrap();
    let journal = JournaledDirCommit::new(&dir, SPEC);
    let mut pending = journal
        .begin(Some(&[Some(blake3::hash(b"same")), None]))
        .unwrap();
    let mut stage = stage_bytes(&dir, b"same");
    pending
        .record_intent(0, Some(stage.file()), &mut |_| Ok(()))
        .unwrap();
    fs::write(tmp.path().join("a.bin"), b"same").unwrap();
    assert_eq!(
        dir.publish_staging(
            &stage.file().try_clone().unwrap(),
            stage.staging_name(),
            "a.bin",
            false
        )
        .unwrap_err()
        .kind(),
        io::ErrorKind::AlreadyExists
    );
    assert!(
        pending
            .rollback_planned()
            .unwrap_err()
            .get_ref()
            .unwrap()
            .is::<RecoveryConflict>()
    );
    drop(pending);
    assert!(journal.recover().is_err());
    assert!(journal.has_pending().unwrap());
    assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"same");
}
#[test]
fn torn_and_corrupt_records_never_downgrade() {
    for trim in [0, 4] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SafeDir::open_root(tmp.path()).unwrap();
        let journal = JournaledDirCommit::new(&dir, SPEC);
        drop(journal.begin(Some(&[None, None])).unwrap());
        let path = tmp.path().join("pending");
        let mut bytes = fs::read(&path).unwrap();
        if trim == 0 {
            bytes[51] ^= 1;
        } else {
            bytes.truncate(bytes.len() - trim);
        }
        fs::write(&path, bytes).unwrap();
        assert_eq!(
            journal.recover().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(journal.has_pending().unwrap());
    }
}
#[test]
fn prepublication_directory_failures_leave_targets_untouched() {
    for fail in [1, 2] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SafeDir::open_root(tmp.path()).unwrap();
        let journal = JournaledDirCommit::new(&dir, SPEC);
        dir.write_atomic("a.bin", b"before", false).unwrap();
        let mut n = 0;
        let error = journal
            .begin_with_sync(
                Some(&[None, None]),
                |_, _| Ok(()),
                |_, _, e| e,
                |dir| {
                    n += 1;
                    if n == fail {
                        Err(io::ErrorKind::StorageFull.into())
                    } else {
                        dir.sync_entries()
                    }
                },
            )
            .err()
            .unwrap();
        assert_eq!(
            crate::vfs::CommitPhase::from_error(&error),
            crate::vfs::CommitPhase::Unpublished
        );
        assert_eq!(journal.has_pending().unwrap(), fail == 2);
        journal.recover().unwrap();
        assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"before");
    }
}
#[test]
fn directory_sync_failures_preserve_publication_phase() {
    for fail in [1, 2] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SafeDir::open_root(tmp.path()).unwrap();
        let journal = JournaledDirCommit::new(&dir, SPEC);
        let mut pending = journal
            .begin(Some(&[Some(blake3::hash(b"new")), None]))
            .unwrap();
        pending
            .publish(0, &mut stage_bytes(&dir, b"new"), false)
            .unwrap();
        let mut n = 0;

        let err = finish_commit_with(&dir, &SPEC, pending.journal, &mut |_, _, e| e, |d| {
            n += 1;
            if n == fail {
                Err(io::ErrorKind::StorageFull.into())
            } else {
                d.sync_entries()
            }
        })
        .unwrap_err();
        assert_eq!(
            crate::vfs::CommitPhase::from_error(&err),
            crate::vfs::CommitPhase::PublishedDurabilityUnconfirmed
        );
        assert_eq!(journal.has_pending().unwrap(), fail == 1);
        assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"new");
    }
}
#[test]
fn cleanup_failure_after_durable_finish_is_not_a_failed_publication() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = SafeDir::open_root(tmp.path()).unwrap();
    let journal = JournaledDirCommit::new(&dir, SPEC);
    let mut pending = journal
        .begin(Some(&[Some(blake3::hash(b"new")), None]))
        .unwrap();
    pending
        .publish(0, &mut stage_bytes(&dir, b"new"), true)
        .unwrap();
    fs::create_dir(tmp.path().join(".a.bak")).unwrap();
    let outcome = pending
        .finish_outcome_with(|op, index, _| (op, index))
        .unwrap();
    assert!(matches!(
        outcome,
        JournalOutcome::CleanupPending((JournalOp::RemoveBackup, Some(0)))
    ));
    assert!(!journal.has_pending().unwrap());
    assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"new");
    assert!(journal.recover().is_err());
}

#[test]
fn recovery_reports_cleanup_pending_after_recognizing_a_durable_generation() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = SafeDir::open_root(tmp.path()).unwrap();
    let journal = JournaledDirCommit::new(&dir, SPEC);
    {
        let mut pending = journal
            .begin(Some(&[Some(blake3::hash(b"published")), None]))
            .unwrap();
        pending
            .publish(0, &mut stage_bytes(&dir, b"published"), true)
            .unwrap();
    }
    let blocker = tmp.path().join(".b.bak");
    fs::create_dir(&blocker).unwrap();
    assert!(matches!(
        journal
            .recover_outcome_with(|op, index, _| (op, index))
            .unwrap(),
        JournalOutcome::CleanupPending((JournalOp::RemoveBackup, Some(1)))
    ));
    assert!(!journal.has_pending().unwrap());
    fs::remove_dir(blocker).unwrap();
    assert!(matches!(
        journal.recover_outcome_with(|_, _, error| error).unwrap(),
        JournalOutcome::Complete
    ));
    assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"published");
}

#[test]
fn journal_child_creation_never_claims_an_existing_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let root = SafeDir::open_root(tmp.path()).unwrap();
    let made = create_authored_directory(&root, "child").unwrap();
    assert!(create_authored_directory(&root, "child").is_err());
    assert_eq!(
        directory_token(&made).unwrap(),
        directory_token(&root.open_dir("child").unwrap()).unwrap()
    );
}

#[test]
fn commit_and_crash_recovery_roll_back_partial_generation() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = SafeDir::open_root(tmp.path()).unwrap();
    let journal = JournaledDirCommit::new(&dir, SPEC);

    journal
        .commit_staged(
            vec![
                Some(stage_bytes(&dir, b"v1-a")),
                Some(stage_bytes(&dir, b"v1-b")),
            ],
            &[None, None],
        )
        .unwrap();
    assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"v1-a");
    assert_eq!(fs::read(tmp.path().join("b.bin")).unwrap(), b"v1-b");

    let next = [Some(blake3::hash(b"v2-a")), Some(blake3::hash(b"v2-b"))];
    let mut pending = journal.begin(Some(&next)).unwrap();
    let mut partial = stage_bytes(&dir, b"v2-a");
    pending.publish(0, &mut partial, true).unwrap();
    drop(pending);

    assert!(journal.has_pending().unwrap());
    journal.recover().unwrap();
    assert!(!journal.has_pending().unwrap());
    assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"v1-a");
    assert_eq!(fs::read(tmp.path().join("b.bin")).unwrap(), b"v1-b");
}

#[test]
fn begin_rejects_unrecovered_pending_commit_without_destroying_backups() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = SafeDir::open_root(tmp.path()).unwrap();
    let journal = JournaledDirCommit::new(&dir, SPEC);

    journal
        .commit_staged(
            vec![
                Some(stage_bytes(&dir, b"v1-a")),
                Some(stage_bytes(&dir, b"v1-b")),
            ],
            &[None, None],
        )
        .unwrap();

    let next_v2 = [Some(blake3::hash(b"v2-a")), Some(blake3::hash(b"v2-b"))];
    let mut pending = journal.begin(Some(&next_v2)).unwrap();
    let mut partial = stage_bytes(&dir, b"v2-a");
    pending.publish(0, &mut partial, true).unwrap();
    drop(pending);

    assert!(journal.has_pending().unwrap());
    let backup_a = fs::read(tmp.path().join(".a.bak")).unwrap();
    let backup_b = fs::read(tmp.path().join(".b.bak")).unwrap();
    assert_eq!(backup_a, b"v1-a");
    assert_eq!(backup_b, b"v1-b");

    let mut prior_checked = false;
    let err = journal
        .begin_with(
            Some(&[Some(blake3::hash(b"v3-a")), Some(blake3::hash(b"v3-b"))]),
            |_, _| {
                prior_checked = true;
                Ok(())
            },
            |op, slot, error| (op, slot, error.kind()),
        )
        .err()
        .expect("begin_with must fail while a pending commit exists");
    assert_eq!(
        err,
        (JournalOp::OpenJournal, None, io::ErrorKind::AlreadyExists)
    );
    assert!(!prior_checked, "check_prior must not run while pending");

    let err = journal
        .commit_staged(
            vec![
                Some(stage_bytes(&dir, b"v3-a")),
                Some(stage_bytes(&dir, b"v3-b")),
            ],
            &[None, None],
        )
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);

    // Both backups and the pending marker must survive intact for recovery.
    assert_eq!(fs::read(tmp.path().join(".a.bak")).unwrap(), b"v1-a");
    assert_eq!(fs::read(tmp.path().join(".b.bak")).unwrap(), b"v1-b");
    assert!(journal.has_pending().unwrap());

    journal.recover().unwrap();
    assert!(!journal.has_pending().unwrap());
    assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"v1-a");
    assert_eq!(fs::read(tmp.path().join("b.bin")).unwrap(), b"v1-b");
}

#[test]
fn competing_handles_cannot_begin_or_recover_until_finish() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = SafeDir::open_root(tmp.path()).unwrap();
    let other = SafeDir::open_root(tmp.path()).unwrap();
    let contender = JournaledDirCommit::new(&other, SPEC);
    let journal = JournaledDirCommit::new(&dir, SPEC);
    dir.write_atomic("a.bin", b"old", false).unwrap();
    let mut pending = journal
        .begin_with(
            Some(&[None, None]),
            |_, _| {
                assert!(contender.recover().is_err());
                Ok(())
            },
            |_, _, e| e,
        )
        .unwrap();
    pending
        .publish(0, &mut stage_bytes(&dir, b"partial"), true)
        .unwrap();
    assert!(contender.recover().is_err());
    assert!(contender.begin(Some(&[None, None])).is_err());
    assert_eq!(fs::read(tmp.path().join(".a.bak")).unwrap(), b"old");
    pending.rollback_planned().unwrap();
    assert!(contender.recover().is_err());
    pending.finish().unwrap();
    contender.recover().unwrap();
    assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"old");
}

#[test]
fn unowned_backups_survive_cleanup_and_begin() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = SafeDir::open_root(tmp.path()).unwrap();
    let journal = JournaledDirCommit::new(&dir, SPEC);
    dir.write_atomic("a.bin", b"old", false).unwrap();
    let pending = journal.begin(Some(&[None, None])).unwrap();
    dir.write_atomic(".a.bak", b"unrelated", false).unwrap();
    assert!(matches!(
        pending.finish_outcome_with(|_, _, e| e).unwrap(),
        JournalOutcome::CleanupPending(_)
    ));
    assert!(journal.recover().is_err());
    assert!(journal.begin(Some(&[None, None])).is_err());
    assert_eq!(fs::read(tmp.path().join(".a.bak")).unwrap(), b"unrelated");
}

#[test]
fn rejects_invalid_names_before_creating_lock_or_removing_any_file() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = SafeDir::open_root(tmp.path()).unwrap();
    dir.write_atomic("b", b"original", false).unwrap();
    for entries in [
        [("a", "b"), ("b", "c")],
        [("a", "b"), ("c", "B")],
        [("a", "b"), ("A", "c")],
        [("a", "b"), ("pending", "c")],
        [("a", "b"), ("c", "PENDING")],
        [("a", "b"), ("c", "../d")],
        [("a", "b"), ("c", ".nara-journal.lock")],
    ] {
        let journal = JournaledDirCommit::new(
            &dir,
            JournalSpec {
                entries: &entries,
                ..SPEC
            },
        );
        assert_eq!(
            journal.recover().unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            journal.begin(Some(&[None, None])).err().unwrap().kind(),
            io::ErrorKind::InvalidInput
        );
    }
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    assert_eq!(fs::read(tmp.path().join("b")).unwrap(), b"original");
}

#[test]
fn foreign_and_published_files_are_never_transaction_inputs() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = SafeDir::open_root(tmp.path()).unwrap();
    let other = dir.ensure_dir("other").unwrap();
    dir.write_atomic("source", b"old", false).unwrap();
    let journal = JournaledDirCommit::new(&dir, SPEC);
    for input in [
        stage_bytes(&other, b"foreign"),
        dir.open_publish_file("source").unwrap(),
    ] {
        let err = journal
            .commit_staged(vec![None, Some(input)], &[None, None])
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
    assert!(!tmp.path().join("other/b.bin").exists());
    assert!(!tmp.path().join("b.bin").exists());
    assert_eq!(fs::read(tmp.path().join("source")).unwrap(), b"old");
    assert!(!journal.has_pending().unwrap());
}

#[test]
fn all_stages_must_sync_before_any_publication_even_with_known_hashes() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = SafeDir::open_root(tmp.path()).unwrap();
    let journal = JournaledDirCommit::new(&dir, SPEC);
    for known in [None, Some(blake3::hash(b"new"))] {
        let staged = (0..2)
            .map(|_| {
                let mut f = dir.stage_file(false).unwrap();
                f.file().write_all(b"new").unwrap();
                Some(f)
            })
            .collect();
        let mut calls = 0;
        let err = journal
            .commit_with_sync(staged, &[known, known], |f| {
                calls += 1;
                if calls == 2 {
                    return Err(io::ErrorKind::StorageFull.into());
                }
                f.sync_all()
            })
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        assert_eq!(calls, 2);
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
    }
}

#[test]
fn hard_link_aliases_and_foreign_recovery_specs_cannot_claim_backups() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = SafeDir::open_root(tmp.path()).unwrap();
    let journal = JournaledDirCommit::new(&dir, SPEC);
    dir.write_atomic("a.bin", b"before", false).unwrap();
    fs::hard_link(tmp.path().join("a.bin"), tmp.path().join(".b.bak")).unwrap();
    assert_eq!(
        journal.recover().unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(fs::read(tmp.path().join(".b.bak")).unwrap(), b"before");
    fs::remove_file(tmp.path().join(".b.bak")).unwrap();
    drop(journal.begin(Some(&[None, None])).unwrap());
    let other = JournaledDirCommit::new(
        &dir,
        JournalSpec {
            pending_name: "other",
            ..SPEC
        },
    );
    assert!(other.recover().is_err());
    assert!(other.begin(Some(&[None, None])).is_err());
    assert_eq!(fs::read(tmp.path().join(".a.bak")).unwrap(), b"before");
    journal.recover().unwrap();
    assert!(!journal.has_pending().unwrap());
}

#[test]
fn rollback_never_consumes_an_identical_replacement_backup() {
    for planned in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SafeDir::open_root(tmp.path()).unwrap();
        let journal = JournaledDirCommit::new(
            &dir,
            JournalSpec {
                record_next_digests: planned,
                ..SPEC
            },
        );
        dir.write_atomic("a.bin", b"old", false).unwrap();
        drop(journal.begin(planned.then_some(&[None, None])).unwrap());
        dir.write_atomic("a.bin", b"partial", false).unwrap();
        dir.write_atomic(".a.bak", b"old", false).unwrap();
        assert_eq!(
            journal.recover().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"partial");
        assert_eq!(fs::read(tmp.path().join(".a.bak")).unwrap(), b"old");
        assert!(journal.has_pending().unwrap());
    }
}

#[test]
fn interrupted_copy_reserves_only_its_slots_and_cleans_only_owned_stages() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = SafeDir::open_root(tmp.path()).unwrap();
    let journal = JournaledDirCommit::new(&dir, SPEC);
    let mut log = Ownership::create(&dir, &SPEC).unwrap();
    let mut stage = Ownership::stage(&dir, &mut log, 0, false).unwrap();
    let name = stage.staging_name().to_owned();
    stage.file().write_all(b"partial").unwrap();
    // Retain the name across close as a process exit would.
    stage.publish("intermediate", false).unwrap();
    stage.publish(&name, false).unwrap();
    drop((stage, log));
    dir.write_atomic(".stage-unrelated", b"keep", false)
        .unwrap();
    let other = JournaledDirCommit::new(
        &dir,
        JournalSpec {
            pending_name: "peer",
            entries: &[("c", "d")],
            ..SPEC
        },
    );
    other.begin(Some(&[None])).unwrap().finish().unwrap();
    let conflict = JournaledDirCommit::new(
        &dir,
        JournalSpec {
            pending_name: "peer",
            entries: &[("A.bin", "d")],
            ..SPEC
        },
    );
    assert!(conflict.recover().is_err());
    assert!(tmp.path().join(&name).exists());
    journal.recover().unwrap();
    assert!(!tmp.path().join(name).exists());
    assert_eq!(
        fs::read(tmp.path().join(".stage-unrelated")).unwrap(),
        b"keep"
    );
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
}

#[test]
fn rejects_canonical_and_case_aliases_before_publication() {
    for alias in ["e\u{301}", "É"] {
        let entries = [(alias, "backup")];
        let spec = JournalSpec {
            pending_name: "é",
            entries: &entries,
            ..SPEC
        };
        assert_eq!(
            spec.validate_names().unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}

#[cfg(windows)]
#[test]
fn swapped_io_cursors_cannot_move_or_delete_foreign_or_published_files() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = SafeDir::open_root(tmp.path()).unwrap();
    let other = dir.ensure_dir("other").unwrap();
    for published in [false, true] {
        let mut a = stage_bytes(&dir, b"a");
        let mut b = stage_bytes(&other, b"b");
        if published {
            b.publish("keep", false).unwrap();
        }
        std::mem::swap(a.file(), b.file());
        assert!(a.publish("bad", true).is_err());
        assert!(b.remove().is_err());
        let journal = JournaledDirCommit::new(&dir, SPEC);
        assert!(
            journal
                .commit_staged(vec![Some(a), None], &[None, None])
                .is_err()
        );
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
        assert_eq!(
            fs::read_dir(tmp.path().join("other")).unwrap().count(),
            usize::from(published)
        );
    }
    assert_eq!(fs::read(tmp.path().join("other/keep")).unwrap(), b"b");
}

#[test]
fn missing_backup_can_be_refilled_but_not_replaced_after_repair_reservation() {
    for replace in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let dir = SafeDir::open_root(tmp.path()).unwrap();
        let journal = JournaledDirCommit::new(&dir, SPEC);
        dir.write_atomic("a.bin", b"old", false).unwrap();
        let mut pending = journal.begin(Some(&[None, None])).unwrap();
        pending
            .publish(0, &mut stage_bytes(&dir, b"partial"), true)
            .unwrap();
        drop(pending);
        let backup = tmp.path().join(".a.bak");
        fs::remove_file(&backup).unwrap();
        assert_eq!(
            journal.recover().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(fs::metadata(&backup).unwrap().len(), 0);
        if replace {
            dir.write_atomic(".a.bak", b"old", false).unwrap();
            assert!(journal.recover().is_err());
            assert_eq!(fs::read(&backup).unwrap(), b"old");
        } else {
            fs::write(backup, b"old").unwrap();
            journal.recover().unwrap();
            assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"old");
        }
    }
}

#[test]
fn missing_owner_cannot_downgrade_pending_to_digest_only_rollback() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = SafeDir::open_root(tmp.path()).unwrap();
    let journal = JournaledDirCommit::new(&dir, SPEC);
    dir.write_atomic("a.bin", b"old", false).unwrap();
    drop(journal.begin(Some(&[None, None])).unwrap());
    dir.write_atomic("a.bin", b"partial", false).unwrap();
    let owner = fs::read_dir(tmp.path())
        .unwrap()
        .map(Result::unwrap)
        .find(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".nara-journal.owner-")
        })
        .unwrap();
    fs::remove_file(owner.path()).unwrap();
    assert_eq!(
        journal.recover().unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(fs::read(tmp.path().join("a.bin")).unwrap(), b"partial");
    assert_eq!(fs::read(tmp.path().join(".a.bak")).unwrap(), b"old");
}

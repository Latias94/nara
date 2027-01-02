use super::*;
use crate::file::WriteFault;

struct History {
    dir: tempfile::TempDir,
    backend: FileSaveBackend,
    key: SaveSlotKey,
    primary: std::path::PathBuf,
    revision: SaveRevision,
    before: Vec<Vec<u8>>,
}

impl History {
    fn new(count: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let backend =
            FileSaveBackend::in_dir(dir.path()).with_backup_policy(RollingBackupPolicy::new(count));
        let key = SaveSlotKey::new("main").unwrap();
        let store = Store::with_backend(backend.clone());
        let primary = backend.path(&key, ".slot.nsav");
        for checkpoint in 1..=count as u16 + 1 {
            store.save("main", &Progress { checkpoint }).unwrap();
        }
        let revision = backend.load_slot_blocking(&key).unwrap().unwrap().revision;
        let mut before = vec![fs::read(&primary).unwrap()];
        for index in 1..=count {
            let bytes = fs::read(primary.with_added_extension(format!("bak{index}"))).unwrap();
            assert_eq!(
                decode_typed_snapshot::<Progress>(&bytes)
                    .unwrap()
                    .checkpoint,
                (count + 1 - index) as u16
            );
            before.push(bytes);
        }
        Self {
            dir,
            backend,
            key,
            primary,
            revision,
            before,
        }
    }

    fn put(&self) -> SaveCommitRequest {
        SaveCommitRequest::put(
            self.key.clone(),
            Some(self.revision),
            SaveOperationId(100),
            &Progress { checkpoint: 9 },
        )
        .unwrap()
    }

    fn assert_unchanged(&self) {
        assert_eq!(fs::read(&self.primary).unwrap(), self.before[0]);
        for (index, bytes) in self.before.iter().enumerate().skip(1) {
            assert_eq!(
                &fs::read(self.primary.with_added_extension(format!("bak{index}"))).unwrap(),
                bytes
            );
        }
        // The lock is the only entry besides the original snapshots.
        assert_eq!(
            fs::read_dir(self.dir.path()).unwrap().count(),
            self.before.len() + 1
        );
        assert_eq!(
            self.backend
                .inspect_operation_blocking(&self.key, SaveOperationId(100))
                .unwrap(),
            None
        );
    }
}

#[test]
fn failed_delete_publish_keeps_all_generations() {
    let mut history = History::new(3);
    history.backend.fault = Some(WriteFault::Publish);
    let delete = SaveCommitRequest::new(
        history.key.clone(),
        Some(history.revision),
        SaveOperationId(100),
        SaveMutation::Delete,
    );
    assert!(matches!(
        history.backend.commit_blocking(delete),
        Err(SaveError::QuotaExceeded { .. })
    ));
    history.assert_unchanged();
}

#[test]
fn failed_put_publish_and_three_retries_do_not_advance_history() {
    let mut history = History::new(3);
    history.backend.fault = Some(WriteFault::Publish);
    for _ in 0..4 {
        assert!(matches!(
            history.backend.commit_blocking(history.put()),
            Err(SaveError::QuotaExceeded { .. })
        ));
        history.assert_unchanged();
    }
    history.backend.fault = None;
    history.backend.commit_blocking(history.put()).unwrap();
    for index in 1..=3 {
        let bytes = fs::read(history.primary.with_added_extension(format!("bak{index}"))).unwrap();
        assert_eq!(
            decode_typed_snapshot::<Progress>(&bytes)
                .unwrap()
                .checkpoint,
            5 - index
        );
    }
}

#[test]
fn failed_staging_under_a_shrunk_policy_does_not_prune_history() {
    let history = History::new(5);
    let mut backend = history
        .backend
        .clone()
        .with_backup_policy(RollingBackupPolicy::new(2));
    backend.fault = Some(WriteFault::BackupPartial(2));
    assert!(matches!(
        backend.commit_blocking(history.put()),
        Err(SaveError::QuotaExceeded { .. })
    ));
    history.assert_unchanged();
}

#[test]
fn published_primary_with_unpublished_history_uses_newer_embedded_replica() {
    let mut history = History::new(3);
    history.backend.fault = Some(WriteFault::BackupPublish);
    let request = history.put();
    let id = request.operation_id;
    assert!(
        matches!(history.backend.commit_blocking(request), Err(SaveError::Indeterminate {operation_id}) if operation_id == id)
    );
    assert!(matches!(
        history.backend.take_indeterminate_source(id),
        Some(SaveError::QuotaExceeded { .. })
    ));
    assert_eq!(
        history
            .backend
            .inspect_operation_blocking(&history.key, id)
            .unwrap()
            .unwrap()
            .revision
            .revision,
        5
    );
    assert_eq!(
        fs::read(history.primary.with_added_extension("bak1")).unwrap(),
        history.before[1]
    );
    damage_primary_payload(&history.primary);
    let recovered = block_on(history.backend.load_with_recovery(&history.key)).unwrap();
    assert_eq!(recovered.source, SaveRecoverySource::Backup(1));
    assert_eq!(
        decode_typed_snapshot::<Progress>(&recovered.payload)
            .unwrap()
            .checkpoint,
        4
    );
    assert!(matches!(
        recovered.primary_error,
        Some(SaveError::Corrupt { .. })
    ));
}

use std::{
    env, fs,
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use nara_app::tasks::block_on;

use super::memory::Progress;
use nara_save::*;

type Store = SaveStore<FileSaveBackend>;

#[test]
fn overwrite_observes_an_existing_slot_once_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let key = SaveSlotKey::new("progress").unwrap();
    let original = Store::in_dir(dir.path());
    let first = original
        .save(key.as_str(), &Progress { checkpoint: 1 })
        .unwrap();

    let reopened = Store::in_dir(dir.path());
    assert!(matches!(
        reopened.save(key.as_str(), &Progress { checkpoint: 2 }),
        Err(SaveError::Conflict { current_revision: Some(current) }) if current == first.revision
    ));
    let second = reopened
        .overwrite(key.as_str(), &Progress { checkpoint: 2 })
        .unwrap();
    assert_eq!(second.revision.revision, first.revision.revision + 1);

    original.load::<Progress>(key.as_str()).unwrap();
    let third = original
        .save(key.as_str(), &Progress { checkpoint: 3 })
        .unwrap();
    assert!(matches!(
        reopened.overwrite(key.as_str(), &Progress { checkpoint: 4 }),
        Err(SaveError::Conflict { current_revision: Some(current) }) if current == third.revision
    ));
    assert_eq!(
        original.load::<Progress>(key.as_str()).unwrap().checkpoint,
        3
    );
}

#[test]
fn native_delete_publishes_a_tombstone_and_preserves_receipts() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    let key = SaveSlotKey::new("slot").unwrap();
    store.save("slot", &Progress { checkpoint: 1 }).unwrap();
    let first = store.save("slot", &Progress { checkpoint: 2 }).unwrap();
    let deleted = store.delete("slot").unwrap();
    let reopened = Store::in_dir(temp.path());
    let raw = block_on(reopened.backend().load_slot(&key))
        .unwrap()
        .unwrap();
    assert!(raw.is_tombstone());
    assert_eq!(raw.revision, deleted.revision);
    assert_eq!(raw.primary(), None);
    assert_eq!(raw.backup(), None);
    assert_eq!(
        block_on(reopened.inspect_operation_async(&key, first.operation_id)).unwrap(),
        Some(first)
    );
    assert!(
        matches!(reopened.save("slot", &Progress { checkpoint: 3 }), Err(SaveError::Conflict { current_revision: Some(current) }) if current == deleted.revision)
    );
    assert!(matches!(
        reopened.load::<Progress>("slot"),
        Err(SaveError::NotFound(_))
    ));
    assert_eq!(
        reopened
            .save("slot", &Progress { checkpoint: 3 })
            .unwrap()
            .revision
            .revision,
        4
    );
}

const ROUNDS: u16 = 12;
const WORKER_DIR: &str = "NARA_SAVE_CAS_WORKER_DIR";
const WORKER_ID: &str = "NARA_SAVE_CAS_WORKER_ID";

#[test]
fn cross_process_file_lock_serializes_cas() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::in_dir(temp.path());
    let first = store.save("race", &Progress { checkpoint: 0 }).unwrap();
    let executable = env::current_exe().unwrap();
    let (_, test_module) = module_path!().split_once("::").unwrap();
    let worker_test = format!("{test_module}::{}", stringify!(file_lock_worker));
    let mut workers: Vec<_> = (1..=2)
        .map(|identity| {
            Command::new(&executable)
                .args(["--exact", &worker_test])
                .env(WORKER_DIR, temp.path())
                .env(WORKER_ID, identity.to_string())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();

    for round in 1..=ROUNDS {
        for identity in 1..=2 {
            wait_for(&temp.path().join(format!("ready-{round}-{identity}")));
        }
        fs::write(temp.path().join(format!("start-{round}")), []).unwrap();
        let results: Vec<_> = (1..=2)
            .map(|identity| {
                let result = temp.path().join(format!("result-{round}-{identity}"));
                wait_for(&result);
                fs::read_to_string(result).unwrap()
            })
            .collect();
        let winner = results
            .iter()
            .filter_map(|result| result.strip_prefix("win:"))
            .collect::<Vec<_>>();
        let loser = results
            .iter()
            .filter_map(|result| result.strip_prefix("conflict:"))
            .collect::<Vec<_>>();
        assert_eq!(winner, vec![(u64::from(round) + 1).to_string().as_str()]);
        assert_eq!(loser, winner);
    }
    for worker in workers.drain(..) {
        let output = worker.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let key = SaveSlotKey::new("race").unwrap();
    let final_slot = block_on(store.load_async::<Progress>(&key)).unwrap();
    assert_eq!(
        final_slot.revision,
        Some(SaveRevision {
            incarnation: first.revision.incarnation,
            revision: u64::from(ROUNDS) + 1
        })
    );
}

#[test]
fn file_lock_worker() {
    let Some(directory) = env::var_os(WORKER_DIR) else {
        return;
    };
    let directory = Path::new(&directory);
    let identity: u16 = env::var(WORKER_ID).unwrap().parse().unwrap();
    let store = Store::in_dir(directory);
    let key = SaveSlotKey::new("race").unwrap();
    for round in 1..=ROUNDS {
        let snapshot = block_on(store.load_async::<Progress>(&key)).unwrap();
        assert_eq!(snapshot.revision.unwrap().revision, u64::from(round));
        fs::write(directory.join(format!("ready-{round}-{identity}")), []).unwrap();
        wait_for(&directory.join(format!("start-{round}")));
        let attempt = u128::from(round) * 2 + u128::from(identity);
        let result = match store.commit(
            &key,
            snapshot.revision,
            SaveOperationId(attempt),
            &Progress { checkpoint: round },
        ) {
            Ok(receipt) => format!("win:{}", receipt.revision.revision),
            Err(SaveError::Conflict {
                current_revision: Some(current),
            }) => format!("conflict:{}", current.revision),
            unexpected => panic!("unexpected commit result: {unexpected:?}"),
        };
        let completed = directory.join(format!("result-{round}-{identity}"));
        let staging = completed.with_extension("tmp");
        fs::write(&staging, result).unwrap();
        fs::rename(staging, completed).unwrap();
        if round < ROUNDS {
            for other in 1..=2 {
                wait_for(&directory.join(format!("result-{round}-{other}")));
            }
        }
    }
}

fn wait_for(path: &Path) {
    let mut delay = Duration::from_millis(1);
    let deadline = Instant::now() + Duration::from_secs(15);
    while !path.is_file() {
        assert!(
            Instant::now() < deadline,
            "worker did not publish {}",
            path.display()
        );
        thread::park_timeout(delay.min(deadline.saturating_duration_since(Instant::now())));
        delay = Duration::from_millis(2);
    }
}

#[test]
fn blocking_file_save_does_not_deadlock_when_called_from_io_pool_workers() {
    use std::sync::{Arc, Barrier};

    let temp = tempfile::tempdir().unwrap();
    let pool = nara_app::tasks::io_pool();
    let workers = pool.thread_num().max(1);
    let barrier = Arc::new(Barrier::new(workers));
    let mut tasks = Vec::with_capacity(workers);
    for index in 0..workers {
        let dir = temp.path().to_path_buf();
        let barrier = Arc::clone(&barrier);
        tasks.push(pool.spawn(async move {
            barrier.wait();
            let store = Store::in_dir(&dir);
            let slot = format!("worker-{index}");
            let value = Progress {
                checkpoint: index as u16 + 1,
            };
            store.save(&slot, &value).unwrap();
            let loaded: Progress = store.load(&slot).unwrap();
            assert_eq!(loaded, value);
        }));
    }
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let waiter = thread::spawn(move || {
        for task in tasks {
            block_on(task);
        }
        let _ = done_tx.send(());
    });
    done_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("blocking file save deadlocked inside io_pool");
    waiter.join().unwrap();
}

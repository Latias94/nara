#![cfg(any(unix, windows))]

use nara_app::tasks::{IoTaskPool, TaskPoolBuilder, block_on, poll_once};
use nara_reflect::Schema;
use nara_save::{SaveManagerConfig, SaveSlotKey, SaveStore, manager::DesktopSaveSlot};
use std::{
    sync::{Arc, Barrier, mpsc},
    time::Duration,
};

#[derive(Schema, Debug, PartialEq)]
#[schema(crate = "nara_reflect", id = "test.IoProgress", version = 1)]
struct Progress {
    level: u16,
}

fn exercise_worker() {
    let config = SaveManagerConfig::new(
        "d87fca78-dbe2-49e7-980e-a2b3146323ee".parse().unwrap(),
        SaveSlotKey::new("progress").unwrap(),
    );
    let directory = tempfile::tempdir().unwrap();
    let store = || SaveStore::in_dir(directory.path());
    let mut slot = DesktopSaveSlot::with_store_blocking(config.clone(), store());
    slot.checkpoint_blocking(Progress { level: 1 }).unwrap();
    let mut slot = DesktopSaveSlot::with_store(config, store());
    // The load cannot start while all workers are occupied. Dropping a pending
    // async flush must leave the session available to the blocking caller.
    assert!(block_on(poll_once(slot.flush())).is_none());
    slot.flush_blocking().unwrap();
    assert_eq!(slot.snapshot(), Some(&Progress { level: 1 }));
    slot.checkpoint(Progress { level: 2 }).unwrap();
    slot.checkpoint_blocking(Progress { level: 3 }).unwrap();
    assert_eq!(slot.snapshot(), Some(&Progress { level: 3 }));
    slot.delete_blocking().unwrap();
    assert!(!slot.has_pending_write());
    assert_eq!(slot.snapshot(), None);
}

#[test]
fn blocking_saves_progress_with_every_io_worker_occupied() {
    // IoTaskPool is process-global. Give each configuration its own test process.
    const THREADS: &str = "NARA_TEST_SAVE_IO_THREADS";
    let Ok(count) = std::env::var(THREADS) else {
        for count in ["1", "3"] {
            assert!(
                std::process::Command::new(std::env::current_exe().unwrap())
                    .env(THREADS, count)
                    .args([
                        "--exact",
                        "blocking_saves_progress_with_every_io_worker_occupied"
                    ])
                    .status()
                    .unwrap()
                    .success()
            );
        }
        return;
    };
    let count = count.parse().unwrap();
    let pool = IoTaskPool::get_or_init(|| TaskPoolBuilder::new().num_threads(count).build());
    assert_eq!(pool.thread_num(), count);
    let barrier = Arc::new(Barrier::new(count));
    let (tx, rx) = mpsc::channel();
    let tasks: Vec<_> = (0..count)
        .map(|_| {
            let barrier = barrier.clone();
            let tx = tx.clone();
            pool.spawn(async move {
                barrier.wait();
                exercise_worker();
                barrier.wait();
                tx.send(()).unwrap();
            })
        })
        .collect();
    for _ in 0..count {
        rx.recv_timeout(Duration::from_secs(10))
            .expect("I/O pool stalled");
    }
    for task in tasks {
        block_on(task);
    }
}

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
        for count in ["1", "2", "3"] {
            assert!(
                std::process::Command::new(std::env::current_exe().unwrap())
                    .env(THREADS, count)
                    .args([
                        "--exact",
                        "io_pool::blocking_saves_progress_with_every_io_worker_occupied"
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
    // Park one already claimed session per worker. Every blocking caller must
    // drive the pool to poll its session again and execute the nested I/O task.
    let mut sessions = Vec::new();
    for _ in 0..count {
        let (started, rx) = mpsc::channel();
        let gate = Arc::new(AtomicBool::new(false));
        let config = SaveManagerConfig::<Progress>::for_app("test", "nested").unwrap();
        let slot = DesktopSaveSlot::with_store(
            config,
            SaveStore::with_backend(ParkedLoad {
                started,
                gate: gate.clone(),
            }),
        );
        let wake = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        sessions.push((slot, gate, wake));
    }
    let (tx, rx) = mpsc::channel();
    let tasks: Vec<_> = sessions
        .into_iter()
        .map(|(mut slot, gate, wake)| {
            let barrier = barrier.clone();
            let tx = tx.clone();
            pool.spawn(async move {
                barrier.wait();
                gate.store(true, Ordering::Release);
                wake.wake();
                slot.flush_blocking().unwrap();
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

use nara_save::{
    LoadedSaveSlot, SaveBackend, SaveCapabilities, SaveCommitReceipt, SaveCommitRequest, SaveError,
    SaveFuture, SaveOperationId,
};
use std::sync::atomic::{AtomicBool, Ordering};
struct AsyncLoad {
    writable: AtomicBool,
    started: mpsc::Sender<()>,
    release: Arc<Barrier>,
}
impl SaveBackend for AsyncLoad {
    fn capabilities(&self) -> SaveCapabilities {
        SaveCapabilities {
            writable: self.writable.load(Ordering::Acquire),
            ..nara_save::MemorySaveBackend::default().capabilities()
        }
    }
    fn load_slot<'a>(
        &'a self,
        _: &'a SaveSlotKey,
    ) -> SaveFuture<'a, Result<Option<LoadedSaveSlot>, SaveError>> {
        Box::pin(async move {
            let started = self.started.clone();
            let release = self.release.clone();
            nara_app::tasks::io_pool()
                .spawn(async move {
                    started.send(()).unwrap();
                    release.wait();
                })
                .await;
            self.writable.store(false, Ordering::Release);
            Ok(None)
        })
    }
    fn commit(&self, _: SaveCommitRequest) -> SaveFuture<'_, Result<SaveCommitReceipt, SaveError>> {
        unreachable!()
    }
    fn inspect_operation<'a>(
        &'a self,
        _: &'a SaveSlotKey,
        _: SaveOperationId,
    ) -> SaveFuture<'a, Result<Option<SaveCommitReceipt>, SaveError>> {
        unreachable!()
    }
}

#[test]
fn nested_async_load_rejects_queued_writes_on_a_single_worker() {
    // Other integration tests can initialize the global pool with a different size.
    const CHILD: &str = "NARA_TEST_SAVE_SINGLE_WORKER";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .env(CHILD, "1")
            .args([
                "--exact",
                "io_pool::nested_async_load_rejects_queued_writes_on_a_single_worker",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let pool = IoTaskPool::get_or_init(|| TaskPoolBuilder::new().num_threads(1).build());
    assert_eq!(pool.thread_num(), 1);
    for case in 0..4 {
        let (started, rx) = mpsc::channel();
        let release = Arc::new(Barrier::new(2));
        let config = SaveManagerConfig::new(
            "d87fca78-dbe2-49e7-980e-a2b3146323ee".parse().unwrap(),
            SaveSlotKey::new("progress").unwrap(),
        );
        let mut slot = DesktopSaveSlot::with_store(
            config,
            SaveStore::with_backend(AsyncLoad {
                writable: AtomicBool::new(true),
                started,
                release: release.clone(),
            }),
        );
        rx.recv_timeout(Duration::from_secs(5))
            .expect("nested load stalled");
        let value = Progress { level: 7 };
        if case % 2 == 0 {
            slot.checkpoint(Progress { level: 6 }).unwrap()
        } else {
            slot.delete().unwrap()
        }
        release.wait();
        let result = match case {
            0 | 1 => block_on(slot.flush()),
            2 => slot.checkpoint_blocking(value),
            _ => slot.delete_blocking(),
        };
        assert!(matches!(result, Err(SaveError::PermissionDenied)));
        assert!(!slot.has_pending_write());
    }
}

struct ParkedLoad {
    started: mpsc::Sender<std::task::Waker>,
    gate: Arc<AtomicBool>,
}
impl SaveBackend for ParkedLoad {
    fn capabilities(&self) -> SaveCapabilities {
        nara_save::MemorySaveBackend::default().capabilities()
    }
    fn load_slot<'a>(
        &'a self,
        _: &'a SaveSlotKey,
    ) -> SaveFuture<'a, Result<Option<LoadedSaveSlot>, SaveError>> {
        Box::pin(async move {
            std::future::poll_fn(|cx| {
                if self.gate.load(Ordering::Acquire) {
                    std::task::Poll::Ready(())
                } else {
                    self.started.send(cx.waker().clone()).unwrap();
                    std::task::Poll::Pending
                }
            })
            .await;
            nara_app::tasks::io_pool().spawn(async { Ok(None) }).await
        })
    }
    fn inspect_operation<'a>(
        &'a self,
        _: &'a SaveSlotKey,
        _: SaveOperationId,
    ) -> SaveFuture<'a, Result<Option<SaveCommitReceipt>, SaveError>> {
        unreachable!()
    }
    fn commit(&self, _: SaveCommitRequest) -> SaveFuture<'_, Result<SaveCommitReceipt, SaveError>> {
        unreachable!()
    }
}

#[test]
fn same_slot_blocking_writers_share_a_single_worker_without_reentry_deadlock() {
    const CHILD: &str = "NARA_TEST_SLOT_TURN";
    if std::env::var_os(CHILD).is_none() {
        assert!(std::process::Command::new(std::env::current_exe().unwrap())
            .env(CHILD,"1").args(["--exact","io_pool::same_slot_blocking_writers_share_a_single_worker_without_reentry_deadlock"]).status().unwrap().success());
        return;
    }
    struct Backend(ParkedLoad, nara_save::MemorySaveBackend);
    impl SaveBackend for Backend {
        fn capabilities(&self) -> SaveCapabilities {
            self.1.capabilities()
        }
        fn load_slot<'a>(
            &'a self,
            key: &'a SaveSlotKey,
        ) -> SaveFuture<'a, Result<Option<LoadedSaveSlot>, SaveError>> {
            Box::pin(async move {
                self.0.load_slot(key).await?;
                self.1.load_slot(key).await
            })
        }
        fn commit(
            &self,
            request: SaveCommitRequest,
        ) -> SaveFuture<'_, Result<SaveCommitReceipt, SaveError>> {
            self.1.commit(request)
        }
        fn inspect_operation<'a>(
            &'a self,
            key: &'a SaveSlotKey,
            id: SaveOperationId,
        ) -> SaveFuture<'a, Result<Option<SaveCommitReceipt>, SaveError>> {
            self.1.inspect_operation(key, id)
        }
    }
    let pool = IoTaskPool::get_or_init(|| TaskPoolBuilder::new().num_threads(1).build());
    let (started, first) = mpsc::channel();
    let gate = Arc::new(AtomicBool::new(false));
    let store = Arc::new(SaveStore::with_backend(Backend(
        ParkedLoad {
            started,
            gate: gate.clone(),
        },
        Default::default(),
    )));
    let (done, received) = mpsc::channel();
    let launch = |level| {
        let store = store.clone();
        let done = done.clone();
        pool.spawn(async move {
            done.send((level, 0)).unwrap();
            let receipt = store.overwrite("shared", &Progress { level }).unwrap();
            done.send((level, receipt.revision.revision)).unwrap();
        })
    };
    let timeout = Duration::from_secs(5);
    let a = launch(1);
    let wake = first.recv_timeout(timeout).unwrap();
    assert_eq!(received.recv_timeout(timeout).unwrap(), (1, 0));
    let b = launch(2);
    assert_eq!(received.recv_timeout(timeout).unwrap(), (2, 0));
    gate.store(true, Ordering::Release);
    wake.wake();
    let mut results = [
        received.recv_timeout(timeout).unwrap(),
        received.recv_timeout(timeout).unwrap(),
    ];
    results.sort_unstable();
    assert_eq!(results, [(1, 1), (2, 2)]);
    block_on(a);
    block_on(b);
    assert_eq!(store.load::<Progress>("shared").unwrap().level, 2);
}

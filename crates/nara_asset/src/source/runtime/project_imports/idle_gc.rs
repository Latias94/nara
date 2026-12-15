use std::{
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use crate::cook::{ImportCache, ImportCacheGcPolicy};

const IDLE_INTERVAL: Duration = Duration::from_secs(1);

struct Worker {
    sender: SyncSender<()>,
    shutdown: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

#[derive(Default)]
pub(super) struct IdleCacheGc(Mutex<Option<Worker>>);

impl IdleCacheGc {
    pub(super) fn request(&self, cache: &ImportCache) {
        let mut worker = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(active) = worker.as_ref() {
            match active.sender.try_send(()) {
                Ok(()) | Err(TrySendError::Full(())) => return,
                Err(TrySendError::Disconnected(())) => {
                    if let Some(dead) = worker.take() {
                        dead.shutdown.store(true, Ordering::Release);
                        let _ = dead.handle.join();
                    }
                }
            }
        }
        let (sender, receiver) = mpsc::sync_channel(1);
        let shutdown = Arc::new(AtomicBool::new(false));
        let worker_shutdown = Arc::clone(&shutdown);
        let cache = cache.clone();
        if let Ok(handle) = thread::Builder::new()
            .name("nara-import-cache-gc".into())
            .spawn(move || sweep_when_idle(&cache, receiver, &worker_shutdown, IDLE_INTERVAL))
        {
            let _ = sender.try_send(());
            *worker = Some(Worker {
                sender,
                shutdown,
                handle,
            });
        }
    }
}

impl Drop for IdleCacheGc {
    fn drop(&mut self) {
        if let Some(worker) = self
            .0
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            worker.shutdown.store(true, Ordering::Release);
            drop(worker.sender);
            let _ = worker.handle.join();
        }
    }
}

fn sweep_when_idle(
    cache: &ImportCache,
    requests: Receiver<()>,
    shutdown: &AtomicBool,
    idle: Duration,
) {
    let policy = ImportCacheGcPolicy::default();
    while !shutdown.load(Ordering::Acquire) && requests.recv().is_ok() {
        loop {
            if shutdown.load(Ordering::Acquire) {
                return;
            }
            match requests.recv_timeout(idle) {
                Ok(()) => {}
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {
                    if shutdown.load(Ordering::Acquire) {
                        return;
                    }
                    if !matches!(cache.try_prune(policy), Ok(None)) {
                        break;
                    }
                }
            }
        }
    }
}

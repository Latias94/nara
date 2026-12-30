use std::{
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use crate::cook::ImportCache;

const IDLE_INTERVAL: Duration = Duration::from_secs(1);

struct Worker {
    sender: Option<SyncSender<()>>,
    latest: Arc<Mutex<ImportCache>>,
    handle: JoinHandle<()>,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
pub struct IdleCacheGc(Mutex<Option<Worker>>);

impl IdleCacheGc {
    /// Coalesce bursts into a sweep of the most recently requested cache and policy.
    pub fn request(&self, cache: &ImportCache) {
        let mut worker = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(active) = worker.as_ref() {
            let Some(sender) = &active.sender else { return };
            *active.latest.lock().unwrap_or_else(PoisonError::into_inner) = cache.clone();
            match sender.try_send(()) {
                Ok(()) | Err(TrySendError::Full(())) => return,
                Err(TrySendError::Disconnected(())) => {}
            }
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let (sender, receiver) = mpsc::sync_channel(1);
        let latest = Arc::new(Mutex::new(cache.clone()));
        let pending = latest.clone();
        if let Ok(handle) = thread::Builder::new()
            .name("nara-import-cache-gc".into())
            .spawn(move || {
                sweep_when_idle(&pending, receiver, IDLE_INTERVAL, || {
                    stop.load(Ordering::Relaxed)
                })
            })
        {
            let _ = sender.try_send(());
            *worker = Some(Worker {
                sender: Some(sender),
                latest,
                handle,
                cancel,
            });
        }
    }

    /// Request cancellation without waiting for filesystem I/O. New requests are
    /// ignored until poll_close observes completion.
    pub fn stop(&self) {
        if let Some(worker) = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            worker.cancel.store(true, Ordering::Release);
            worker.sender.take();
        }
    }

    /// Reap only a finished thread. Returns false while the worker is still active.
    pub fn poll_close(&self) -> bool {
        let mut worker = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if worker.as_ref().is_some_and(|w| !w.handle.is_finished()) {
            return false;
        }
        if let Some(done) = worker.take() {
            let _ = done.handle.join();
        }
        true
    }
}

impl Drop for IdleCacheGc {
    fn drop(&mut self) {
        self.stop();
    }
}

fn sweep_when_idle(
    latest: &Mutex<ImportCache>,
    requests: Receiver<()>,
    idle: Duration,
    mut stop: impl FnMut() -> bool,
) {
    while requests.recv().is_ok() {
        loop {
            match requests.recv_timeout(idle) {
                Ok(()) => {}
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {
                    let cache = latest
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone();
                    if stop() {
                        return;
                    }
                    if !matches!(cache.try_prune_idle(&mut stop), Ok(None)) {
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use std::{fs, path::Path};

    #[test]
    fn shutdown_cancels_an_active_directory_sweep_and_joins() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ImportCache::new(dir.path())
            .unwrap()
            .with_max_cache_bytes(0);
        let artifact = nara_core::ProjectWorkspaceLayout::new(dir.path())
            .import_cache_dir()
            .join(format!("bundle-{}.bin", "0".repeat(64)));
        fs::write(&artifact, b"evict").unwrap();
        for index in 0..256 {
            fs::write(artifact.with_file_name(format!("ignored-{index}")), []).unwrap();
        }
        let (sender, receiver) = mpsc::sync_channel(1);
        let (entered, started) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let latest = Arc::new(Mutex::new(cache.clone()));
        let active = latest.clone();
        let handle = thread::spawn(move || {
            let mut polls = 0;
            sweep_when_idle(&active, receiver, Duration::ZERO, || {
                polls += 1;
                if polls == 32 {
                    // The worker owns the coordination lock and has started enumeration.
                    entered.send(()).unwrap();
                    let start = Instant::now();
                    while !stop.load(Ordering::Relaxed) && start.elapsed() < Duration::from_secs(5)
                    {
                        thread::yield_now();
                    }
                }
                stop.load(Ordering::Relaxed)
            });
        });
        sender.send(()).unwrap();
        let gc = IdleCacheGc(Mutex::new(Some(Worker {
            sender: Some(sender),
            latest,
            handle,
            cancel,
        })));
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(cache.try_prune(cache.gc_policy()).unwrap().is_none());
        let dropping = Instant::now();
        gc.stop();
        while !gc.poll_close() {
            assert!(dropping.elapsed() < Duration::from_secs(1));
            thread::yield_now();
        }
        drop(gc);
        assert!(dropping.elapsed() < Duration::from_secs(1));
        assert!(artifact.exists());
        assert_eq!(cache.prune_configured().unwrap().removed_entries, 1);
    }

    #[test]
    fn drop_returns_immediately_without_launching_disk_prune() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ImportCache::new(dir.path())
            .unwrap()
            .with_max_cache_bytes(1);
        let cache_dir = nara_core::ProjectWorkspaceLayout::new(dir.path()).import_cache_dir();
        fs::create_dir_all(&cache_dir).unwrap();
        let artifact = cache_dir.join(format!("bundle-{}.bin", "0".repeat(64)));
        fs::write(&artifact, vec![0xAB; 64]).unwrap();

        let gc = IdleCacheGc::default();
        gc.request(&cache);
        let started = Instant::now();
        drop(gc);

        assert!(
            started.elapsed() < Duration::from_millis(500),
            "IdleCacheGc::drop must exit promptly without running a disk sweep"
        );
        assert!(
            artifact.exists(),
            "Drop must not kick off a new prune sweep on shutdown"
        );
        // Confirm the fixture actually triggers pruning when explicitly swept.
        let report = cache.try_prune(cache.gc_policy()).unwrap().unwrap();
        assert_eq!(report.removed_entries, 1);
        assert!(!artifact.exists());
    }

    #[test]
    fn coalesced_requests_use_latest_directory_and_budget() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let first = ImportCache::new(a.path()).unwrap().with_max_cache_bytes(0);
        let second = ImportCache::new(b.path()).unwrap();
        let artifact = |dir: &Path| {
            nara_core::ProjectWorkspaceLayout::new(dir)
                .import_cache_dir()
                .join(format!("bundle-{}.bin", "a".repeat(64)))
        };
        for dir in [a.path(), b.path()] {
            fs::write(artifact(dir), b"x").unwrap();
        }
        let gc = IdleCacheGc::default();
        gc.request(&first);
        gc.request(&second);
        gc.request(&second.with_max_cache_bytes(0));
        let started = Instant::now();
        while artifact(b.path()).exists() {
            assert!(started.elapsed() < Duration::from_secs(5));
            thread::park_timeout(Duration::from_millis(10));
        }
        assert!(artifact(a.path()).exists());
        gc.stop();
        while !gc.poll_close() {
            assert!(started.elapsed() < Duration::from_secs(5));
            thread::yield_now();
        }
    }

    #[test]
    fn drop_detaches_a_worker_blocked_in_io() {
        let dir = tempfile::tempdir().unwrap();
        let latest = Arc::new(Mutex::new(ImportCache::new(dir.path()).unwrap()));
        let (release, blocked) = mpsc::channel();
        let (done, finished) = mpsc::channel();
        let handle = thread::spawn(move || {
            let _ = blocked.recv_timeout(Duration::from_secs(5));
            done.send(()).unwrap();
        });
        let cancel = Arc::new(AtomicBool::new(false));
        let gc = IdleCacheGc(Mutex::new(Some(Worker {
            sender: None,
            latest,
            handle,
            cancel: cancel.clone(),
        })));
        assert!(!gc.poll_close());
        let start = Instant::now();
        drop(gc);
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(cancel.load(Ordering::Acquire));
        release.send(()).unwrap();
        finished.recv_timeout(Duration::from_secs(1)).unwrap();
    }
}

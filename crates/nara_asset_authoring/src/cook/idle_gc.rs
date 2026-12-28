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
    sender: SyncSender<()>,
    handle: JoinHandle<()>,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
pub struct IdleCacheGc(Mutex<Option<Worker>>);

impl IdleCacheGc {
    pub fn request(&self, cache: &ImportCache) {
        let mut worker = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(active) = worker.as_ref() {
            match active.sender.try_send(()) {
                Ok(()) | Err(TrySendError::Full(())) => return,
                Err(TrySendError::Disconnected(())) => {}
            }
        }
        let disconnected = worker.take();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let (sender, receiver) = mpsc::sync_channel(1);
        let cache = cache.clone();
        if let Ok(handle) = thread::Builder::new()
            .name("nara-import-cache-gc".into())
            .spawn(move || {
                sweep_when_idle(&cache, receiver, IDLE_INTERVAL, || {
                    stop.load(Ordering::Relaxed)
                })
            })
        {
            let _ = sender.try_send(());
            *worker = Some(Worker {
                sender,
                handle,
                cancel,
            });
        }
        drop(worker);
        if let Some(dead) = disconnected {
            let _ = dead.handle.join();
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
            worker.cancel.store(true, Ordering::Relaxed);
            drop(worker.sender);
            let _ = worker.handle.join();
        }
    }
}

fn sweep_when_idle(
    cache: &ImportCache,
    requests: Receiver<()>,
    idle: Duration,
    mut stop: impl FnMut() -> bool,
) {
    let policy = cache.gc_policy();
    while requests.recv().is_ok() {
        loop {
            match requests.recv_timeout(idle) {
                Ok(()) => {}
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {
                    if !matches!(cache.try_prune_until(policy, &mut stop), Ok(None)) {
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
    use std::fs;
    use std::time::Instant;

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
        let active = cache.clone();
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
            sender,
            handle,
            cancel,
        })));
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(cache.try_prune(cache.gc_policy()).unwrap().is_none());
        let dropping = Instant::now();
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
}

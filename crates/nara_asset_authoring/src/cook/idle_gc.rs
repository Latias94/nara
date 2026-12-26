use std::{
    sync::{
        Mutex, PoisonError,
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
}

#[derive(Default)]
pub struct IdleCacheGc(Mutex<Option<Worker>>);

impl IdleCacheGc {
    pub fn request(&self, cache: &ImportCache) {
        let mut worker = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(active) = worker.as_ref() {
            match active.sender.try_send(()) {
                Ok(()) | Err(TrySendError::Full(())) => return,
                Err(TrySendError::Disconnected(())) => {
                    if let Some(dead) = worker.take() {
                        let _ = dead.handle.join();
                    }
                }
            }
        }
        let (sender, receiver) = mpsc::sync_channel(1);
        let cache = cache.clone();
        if let Ok(handle) = thread::Builder::new()
            .name("nara-import-cache-gc".into())
            .spawn(move || sweep_when_idle(&cache, receiver, IDLE_INTERVAL))
        {
            let _ = sender.try_send(());
            *worker = Some(Worker { sender, handle });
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
            drop(worker.sender);
            let _ = worker.handle.join();
        }
    }
}

fn sweep_when_idle(cache: &ImportCache, requests: Receiver<()>, idle: Duration) {
    let policy = cache.gc_policy();
    while requests.recv().is_ok() {
        loop {
            match requests.recv_timeout(idle) {
                Ok(()) => {}
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {
                    if !matches!(cache.try_prune(policy), Ok(None)) {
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

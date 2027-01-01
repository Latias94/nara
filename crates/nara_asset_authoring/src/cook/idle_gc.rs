use std::{
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::cook::{
    ImportCache,
    cache::gc::{IdleCursor, IdleProgress},
};

const IDLE_INTERVAL: Duration = Duration::from_secs(1);
// A final sweep is opportunistic. Check the budget between filesystem operations.
const DRAIN_BUDGET: Duration = Duration::from_secs(5);

struct Worker {
    sender: Option<SyncSender<()>>,
    latest: Arc<Mutex<ImportCache>>,
    handle: JoinHandle<()>,
    cancel: Arc<AtomicBool>,
    draining: Arc<OnceLock<Instant>>,
}

impl Worker {
    fn drain(&mut self) {
        self.draining.get_or_init(Instant::now);
        self.sender.take();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // A mount can disappear during enumeration. Start the same cooperative
        // deadline as explicit drain without waiting on directory IO or TLS.
        self.drain();
    }
}

#[derive(Default)]
pub struct IdleCacheGc(Mutex<Option<Worker>>);

impl IdleCacheGc {
    /// Coalesce bursts into a sweep of the most recently requested cache and policy.
    pub fn request(&self, cache: &ImportCache) {
        // Cache handles may close files on drop. Retire them after both locks.
        let _previous;
        let _retired;
        let mut worker = self.worker();
        if let Some(active) = worker.as_ref() {
            let Some(sender) = &active.sender else { return };
            _previous = std::mem::replace(
                &mut *active.latest.lock().unwrap_or_else(PoisonError::into_inner),
                cache.clone(),
            );
            match sender.try_send(()) {
                Ok(()) | Err(TrySendError::Full(())) => return,
                Err(TrySendError::Disconnected(())) => {}
            }
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let draining = Arc::new(OnceLock::<Instant>::new());
        let deadline = draining.clone();
        let (sender, receiver) = mpsc::sync_channel(1);
        let latest = Arc::new(Mutex::new(cache.clone()));
        let pending = latest.clone();
        if let Ok(handle) = thread::Builder::new()
            .name("nara-import-cache-gc".into())
            .spawn(move || {
                sweep_when_idle(&pending, receiver, IDLE_INTERVAL, || {
                    stop.load(Ordering::Acquire)
                        || deadline
                            .get()
                            .is_some_and(|since| since.elapsed() >= DRAIN_BUDGET)
                })
            })
        {
            let _ = sender.try_send(());
            _retired = worker.replace(Worker {
                sender: Some(sender),
                latest,
                handle,
                draining,
                cancel,
            });
        }
    }

    /// Wake the worker for a final bounded sweep, then close. Poll with
    /// [Self::poll_close]. A busy cache is left for the next mount.
    pub fn drain(&self) {
        if let Some(worker) = self.worker().as_mut() {
            worker.drain();
        }
    }

    /// Request cancellation without waiting for filesystem I/O. New requests are
    /// ignored until poll_close observes completion.
    pub fn stop(&self) {
        if let Some(worker) = self.worker().as_mut() {
            worker.cancel.store(true, Ordering::Release);
            worker.drain();
        }
    }

    fn worker(&self) -> std::sync::MutexGuard<'_, Option<Worker>> {
        self.0.lock().unwrap_or_else(|error| {
            // The slot only ever holds a complete worker. Channel disconnection
            // detects worker failure and the next request can replace it.
            self.0.clear_poison();
            error.into_inner()
        })
    }

    /// Poll for completion of the sweep. Thread-local teardown may continue
    /// after is_finished, so joining here could still stall the frame loop.
    pub fn poll_close(&self) -> bool {
        let mut worker = self.worker();
        if worker.as_ref().is_some_and(|w| !w.handle.is_finished()) {
            return false;
        }
        let retired = worker.take();
        drop(worker);
        drop(retired);
        true
    }
}

fn sweep_when_idle(
    latest: &Mutex<ImportCache>,
    requests: Receiver<()>,
    idle: Duration,
    mut stop: impl FnMut() -> bool,
) {
    while requests.recv().is_ok() {
        let mut closing = false;
        'debounce: loop {
            match requests.recv_timeout(idle) {
                Ok(()) => continue,
                Err(RecvTimeoutError::Disconnected) => closing = true,
                Err(RecvTimeoutError::Timeout) => {}
            }
            let cache = latest
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            let mut cursor = IdleCursor::default();
            loop {
                if stop() {
                    return;
                }
                // A failed sweep abandons its cursor. The receiver stays alive so
                // a queued request for another mount can still run.
                let pass = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    cache.try_prune_idle(&mut cursor, &mut stop)
                }));
                match pass {
                    Ok(Ok(IdleProgress::MoreWorkPending)) => continue,
                    Ok(Ok(IdleProgress::Contended)) if !closing => continue 'debounce,
                    _ => {
                        if closing {
                            return;
                        }
                        break;
                    }
                }
            }
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path};

    #[test]
    fn shutdown_cancels_an_active_directory_sweep_and_releases_its_lock() {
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
            draining: Default::default(),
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
    fn interrupted_sweep_keeps_the_next_request_and_releases_the_cache_lock() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ImportCache::new(dir.path())
            .unwrap()
            .with_max_cache_bytes(0);
        let artifact = nara_core::ProjectWorkspaceLayout::new(dir.path())
            .import_cache_dir()
            .join(format!("bundle-{}.bin", "a".repeat(64)));
        fs::write(&artifact, b"unused").unwrap();
        let (sender, receiver) = mpsc::sync_channel(1);
        sender.send(()).unwrap();
        let mut sender = Some(sender);
        let mut checks = 0;
        sweep_when_idle(&Mutex::new(cache.clone()), receiver, Duration::ZERO, || {
            checks += 1;
            if checks == 2 {
                sender.take().unwrap().send(()).unwrap();
                panic!("interrupt enumeration");
            }
            false
        });
        assert!(checks > 2);
        assert!(!artifact.exists());
        assert!(cache.try_prune(cache.gc_policy()).unwrap().is_some());
    }

    #[test]
    fn poisoned_worker_slot_recovers_and_drop_signals_active_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ImportCache::new(dir.path()).unwrap();
        let gc = IdleCacheGc::default();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = gc.0.lock().unwrap();
            panic!("interrupted request");
        }));
        gc.request(&cache);
        assert!(!gc.0.is_poisoned());
        let draining = gc.worker().as_ref().unwrap().draining.clone();
        assert!(draining.get().is_none());
        drop(gc);
        assert!(draining.get().is_some());
    }

    #[test]
    fn drop_returns_immediately_and_worker_drains() {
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
        while artifact.exists() {
            assert!(started.elapsed() < Duration::from_secs(5));
            thread::yield_now();
        }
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
            draining: Default::default(),
            cancel: cancel.clone(),
        })));
        assert!(!gc.poll_close());
        let start = Instant::now();
        drop(gc);
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(!cancel.load(Ordering::Acquire));
        release.send(()).unwrap();
        finished.recv_timeout(Duration::from_secs(1)).unwrap();
    }
    #[test]
    fn drain_visits_bundles_beyond_young_stages_and_the_first_window() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = ImportCache::new(tmp.path())
            .unwrap()
            .with_max_cache_bytes(0);
        let dir = nara_core::ProjectWorkspaceLayout::new(tmp.path()).import_cache_dir();
        for i in 0..513 {
            std::fs::write(dir.join(format!("bundle-{i:064x}.bin")), b"x").unwrap();
            std::fs::write(dir.join(format!(".nara-cache-{i:032x}")), b"x").unwrap();
        }
        let gc = IdleCacheGc::default();
        gc.request(&cache);
        gc.drain();
        let start = std::time::Instant::now();
        while !gc.poll_close() {
            assert!(start.elapsed() < Duration::from_secs(15));
            thread::yield_now();
        }
        assert_eq!(cache.prune_configured().unwrap().removed_entries, 0);
        assert_eq!(cache.prune_configured().unwrap().retained_bytes, 513);
    }
}

use std::{
    sync::{
        Mutex, PoisonError,
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use crate::cook::{ImportCache, ImportCacheGcPolicy};

const IDLE_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(super) struct IdleCacheGc(Mutex<Option<(SyncSender<()>, JoinHandle<()>)>>);

impl IdleCacheGc {
    pub(super) fn request(&self, cache: &ImportCache) {
        let mut worker = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if worker.is_none() {
            let (sender, receiver) = mpsc::sync_channel(1);
            let cache = cache.clone();
            if let Ok(thread) = thread::Builder::new()
                .name("nara-import-cache-gc".into())
                .spawn(move || sweep_when_idle(&cache, receiver, IDLE_INTERVAL))
            {
                *worker = Some((sender, thread));
            }
        }
        if let Some((sender, _)) = worker.as_ref() {
            let _ = sender.try_send(());
        }
    }
}

impl Drop for IdleCacheGc {
    fn drop(&mut self) {
        if let Some((sender, worker)) = self
            .0
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            drop(sender);
            let _ = worker.join();
        }
    }
}

fn sweep_when_idle(cache: &ImportCache, requests: Receiver<()>, idle: Duration) {
    let policy = ImportCacheGcPolicy::default();
    while requests.recv().is_ok() {
        loop {
            match requests.recv_timeout(idle) {
                Ok(()) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    let _ = cache.prune(policy);
                    return;
                }
                Err(RecvTimeoutError::Timeout) => {
                    if !matches!(cache.try_prune(policy), Ok(None)) {
                        break;
                    }
                }
            }
        }
    }
}

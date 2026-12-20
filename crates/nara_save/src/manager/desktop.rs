use std::{sync::Arc, time::Duration};

use nara_app::tasks::{Task, block_on, io_pool, poll_once};
use nara_ecs::Resource;
use nara_reflect::Schema;

use super::{
    RETRY_INTERVAL, SaveManagerConfig, SaveRequestState, SaveSlotStatus, SaveStorageIdentity,
    session::{SaveView, Session},
};
use crate::{
    FileSaveBackend, SaveBackend, SaveCommitReceipt, SaveError, SaveOperationId, SaveSlotKey,
    SaveStore,
};

struct DesktopWork<T, B> {
    task: Task<(Session<T, B>, Result<(), SaveError>)>,
    may_write: bool,
}

/// A typed checkpoint slot driven asynchronously on the I/O task pool so desktop gameplay
/// frames never block on filesystem locks or `fsync`.
///
/// Use [`Self::poll`] each frame (installed automatically by [`crate::manager::SaveAppExt`]) to
/// observe completed loads and writes, or use the explicit `*_blocking` / [`Self::flush_blocking`]
/// helpers from offline tools, shutdown hooks, and synchronous tests.
#[derive(Resource)]
pub struct DesktopSaveSlot<T, B = FileSaveBackend> {
    namespace: Arc<str>,
    role: Arc<str>,
    key: SaveSlotKey,
    backend_name: &'static str,
    has_migration: bool,
    writable: bool,
    pub(super) view: SaveView<T>,
    task: Option<DesktopWork<T, B>>,
    idle: Option<Session<T, B>>,
    queued: Option<(Option<T>, u64)>,
    retry_in: Duration,
}

impl<T: Schema> DesktopSaveSlot<T> {
    pub fn new(config: SaveManagerConfig<T>) -> Result<Self, SaveError> {
        let store = SaveStore::for_app(config.namespace())?;
        Ok(Self::with_store(config, store))
    }
}

impl<T: Schema, B: SaveBackend + Send + Sync + 'static> DesktopSaveSlot<T, B> {
    /// Starts observing the slot on the background I/O pool without blocking the caller.
    /// Load errors and progress are exposed through [`Self::status`] and [`Self::request_state`].
    pub fn with_store(config: SaveManagerConfig<T>, store: SaveStore<B>) -> Self {
        let mut slot = Self::idle(config, store);
        slot.start_work(false);
        slot
    }

    /// Verifies the initial snapshot on the calling thread, including from an I/O worker.
    pub fn try_with_store_blocking(
        config: SaveManagerConfig<T>,
        store: SaveStore<B>,
    ) -> Result<Self, SaveError> {
        let mut slot = Self::idle(config, store);
        let mut session = slot.idle.take().expect("new slot owns the idle session");
        block_on(session.advance(|_| SaveOperationId::generate(), false))?;
        slot.finish_work(session);
        Ok(slot)
    }

    fn idle(config: SaveManagerConfig<T>, store: SaveStore<B>) -> Self {
        let writable = store.backend().capabilities().writable;
        let backend_name = store.backend().backend_name();
        let has_migration = config.migration.is_some();
        let namespace = Arc::clone(&config.namespace);
        let role = Arc::clone(&config.role);
        let key = config.slot.clone();
        Self {
            namespace,
            role,
            key,
            backend_name,
            has_migration,
            writable,
            view: SaveView::default(),
            task: None,
            idle: Some(Session::new_blocking(&config, store)),
            queued: None,
            retry_in: Duration::ZERO,
        }
    }

    /// Creates the slot and blocks until the initial load/migration pass settles.
    /// Prefer [`Self::with_store`] on live game loops to keep startup non-blocking.
    pub fn with_store_blocking(config: SaveManagerConfig<T>, store: SaveStore<B>) -> Self {
        let mut slot = Self::with_store(config, store);
        let _ = slot.flush_blocking();
        slot
    }

    /// Observes completed background I/O and dispatches queued writes or retries without blocking.
    /// Drive with unscaled frame time even during a gameplay pause.
    pub fn poll(&mut self, real_delta: Duration) {
        self.retry_in = self.retry_in.saturating_sub(real_delta);
        if let Some(work) = &mut self.task {
            let Some((session, _result)) = block_on(poll_once(&mut work.task)) else {
                return;
            };
            self.finish_work(session);
        }
        self.start_work(false);
    }

    /// Explicitly blocks until any active background task and queued checkpoint settle.
    /// Intended for graceful shutdown hooks, offline CLI tools, and deterministic tests.
    pub fn flush_blocking(&mut self) -> Result<(), SaveError> {
        let mut last_result = Ok(());
        if let Some(work) = self.task.take() {
            let (session, result) = block_on(work.task);
            self.finish_work(session);
            last_result = result;
        }
        // One forced pass bypasses frame backoff when a newer outer checkpoint is queued
        // or no in-flight task just failed. Session::advance reconciles any unresolved
        // receipt before draining the latest queued checkpoint.
        if self.queued.is_some() || (last_result.is_ok() && self.has_pending_write()) {
            self.start_work(true);
            if let Some(work) = self.task.take() {
                let (session, result) = block_on(work.task);
                self.finish_work(session);
                // Keep the original decode error when the retry confirms quarantine.
                last_result = match (last_result, result) {
                    (
                        Err(error @ SaveError::Corrupt { .. }),
                        Err(SaveError::Quarantined { .. }),
                    ) => Err(error),
                    (_, result) => result,
                };
            }
        }
        last_result?;
        if self.has_pending_write() {
            return Err(SaveError::Aborted);
        }
        Ok(())
    }

    pub fn status(&self) -> &SaveSlotStatus {
        &self.view.status
    }

    /// Observable lifecycle of the most recent write or delete request.
    pub fn request_state(&self) -> &SaveRequestState {
        &self.view.request_state
    }

    /// Durable storage coordinates (namespace, role, backend kind) for diagnostics and telemetry.
    pub fn storage_identity(&self) -> SaveStorageIdentity {
        SaveStorageIdentity {
            namespace: Arc::clone(&self.namespace),
            role: Arc::clone(&self.role),
            backend: self.backend_name,
        }
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    pub fn role(&self) -> &str {
        &self.role
    }

    pub(super) fn has_active_task(&self) -> bool {
        self.task.is_some()
    }

    pub fn has_pending_write(&self) -> bool {
        self.queued.is_some()
            || self.task.as_ref().is_some_and(|work| work.may_write)
            || self.idle.as_ref().is_some_and(Session::has_pending_write)
    }

    pub fn key(&self) -> &SaveSlotKey {
        &self.key
    }

    /// The last verified snapshot, including a merge that has since committed.
    pub fn snapshot(&self) -> Option<&T> {
        self.view.snapshot.as_deref()
    }

    /// Shares the snapshot so consumers can compare its identity across polls.
    pub fn shared_snapshot(&self) -> Option<Arc<T>> {
        self.view.snapshot.clone()
    }

    /// The last confirmed write from this manager, if any.
    pub fn last_receipt(&self) -> Option<SaveCommitReceipt> {
        self.view.receipt
    }

    /// Enqueues a complete snapshot for non-blocking background persistence.
    /// Observe completion via [`Self::request_state`], [`Self::last_receipt`], or [`Self::poll`].
    pub fn checkpoint(&mut self, value: T) -> Result<(), SaveError> {
        self.enqueue(Some(value))
    }

    /// Enqueues a tombstone against the observed slot revision without blocking.
    pub fn delete(&mut self) -> Result<(), SaveError> {
        self.enqueue(None)
    }

    /// Enqueues a checkpoint and blocks until this persistence pass settles.
    pub fn checkpoint_blocking(&mut self, value: T) -> Result<(), SaveError> {
        self.checkpoint(value)?;
        self.flush_blocking()
    }

    /// Enqueues a tombstone and blocks until this persistence pass settles.
    pub fn delete_blocking(&mut self) -> Result<(), SaveError> {
        self.delete()?;
        self.flush_blocking()
    }

    fn enqueue(&mut self, value: Option<T>) -> Result<(), SaveError> {
        if !self.writable {
            self.view.request_state =
                SaveRequestState::Rejected(SaveError::PermissionDenied.to_string());
            return Err(SaveError::PermissionDenied);
        }
        self.queued = Some((value, self.view.reload_generation));
        self.view.request_state = SaveRequestState::Accepted;
        self.start_work(true);
        Ok(())
    }

    fn finish_work(&mut self, mut session: Session<T, B>) {
        self.task = None;
        self.retry_in = RETRY_INTERVAL;
        self.writable = session.store.backend().capabilities().writable;
        let reject_queued = !self.writable && self.queued.take().is_some();
        self.view
            .publish(&self.key, &mut session.view, reject_queued);
        self.idle = Some(session);
    }

    fn start_work(&mut self, force_retry: bool) {
        let Some(session) = &self.idle else {
            return;
        };
        let has_queued = self.queued.is_some();
        let needs_retry = session.needs_retry();
        if !has_queued && (!needs_retry || (!force_retry && !self.retry_in.is_zero())) {
            return;
        }
        let Some(mut session) = self.idle.take() else {
            return;
        };
        match self.queued.take() {
            Some((Some(value), generation)) => {
                session.queue(value, generation != self.view.reload_generation)
            }
            Some((None, generation)) => {
                session.queue_delete(generation != self.view.reload_generation)
            }
            None => {}
        }
        let may_write = session.has_pending_write() || self.has_migration;
        if may_write && self.view.status != SaveSlotStatus::Loading {
            if self.view.status == SaveSlotStatus::Ready {
                self.view.status = SaveSlotStatus::Saving;
            }
            self.view.request_state = SaveRequestState::Writing;
        }
        let task = io_pool().spawn(async move {
            let result = session
                .advance(|_| SaveOperationId::generate(), false)
                .await;
            (session, result)
        });
        self.task = Some(DesktopWork { task, may_write });
    }
}

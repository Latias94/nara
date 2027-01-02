use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use nara_app::tasks::{Task, block_on, io_pool, poll_once};
use nara_ecs::Resource;
use nara_reflect::Schema;

use super::{
    ManagedImportStatus, RETRY_INTERVAL, SaveManagerConfig, SaveRequestState, SaveSlotStatus,
    SaveStorageIdentity,
    session::{SaveView, Session},
};
use crate::{
    FileSaveBackend, SaveBackend, SaveCommitReceipt, SaveError, SaveOperationId, SaveSlotKey,
    SaveStore,
};

type Completed<T, B> = (Session<T, B>, Result<(), SaveError>);

struct DesktopWork<T, B> {
    // Either the worker or a blocking caller takes the session. Async backends may yield.
    pending: Arc<Mutex<Option<Session<T, B>>>>,
    task: Task<Option<Completed<T, B>>>,
    may_write: bool,
    write_request: bool,
}

/// Guards an active background task while it is being polled or awaited.
/// If polling, waiting, or unwrapping the task unwinds (`poisoned_on_drop`), discards the
/// poisoned task and transitions the slot to `session_lost`; otherwise (such as cancelling
/// `flush()`, even during an unrelated outer panic unwind), reattaches the task to the slot.
struct ActiveWorkGuard<'a, T: Schema, B: SaveBackend + Send + Sync + 'static> {
    slot: &'a mut DesktopSaveSlot<T, B>,
    work: Option<DesktopWork<T, B>>,
    poisoned_on_drop: bool,
}

impl<'a, T: Schema, B: SaveBackend + Send + Sync + 'static> ActiveWorkGuard<'a, T, B> {
    fn new(slot: &'a mut DesktopSaveSlot<T, B>, work: DesktopWork<T, B>) -> Self {
        Self {
            slot,
            work: Some(work),
            poisoned_on_drop: false,
        }
    }

    fn work_mut(&mut self) -> &mut DesktopWork<T, B> {
        self.work.as_mut().expect("active work guard holds task")
    }

    fn poll_once(&mut self) -> Option<Completed<T, B>> {
        self.poisoned_on_drop = true;
        let Some(completed) = block_on(poll_once(&mut self.work_mut().task)) else {
            self.poisoned_on_drop = false;
            return None;
        };
        let completed = completed.expect("worker owns session");
        self.poisoned_on_drop = false;
        Some(completed)
    }

    fn wait_blocking(&mut self) -> Completed<T, B> {
        self.poisoned_on_drop = true;
        let completed = crate::wait_for_io(&mut self.work_mut().task).expect("worker owns session");
        self.poisoned_on_drop = false;
        completed
    }

    async fn await_completed(&mut self) -> Completed<T, B> {
        let completed = std::future::poll_fn(|cx| {
            self.poisoned_on_drop = true;
            let poll = std::future::Future::poll(std::pin::Pin::new(&mut self.work_mut().task), cx);
            self.poisoned_on_drop = false;
            poll
        })
        .await;
        self.poisoned_on_drop = true;
        let completed = completed.expect("worker owns session");
        self.poisoned_on_drop = false;
        completed
    }

    fn restore(mut self) {
        if let Some(work) = self.work.take() {
            self.slot.task = Some(work);
        }
    }

    fn take_completed(mut self) -> DesktopWork<T, B> {
        self.work.take().expect("active work guard holds task")
    }
}

impl<T: Schema, B: SaveBackend + Send + Sync + 'static> Drop for ActiveWorkGuard<'_, T, B> {
    fn drop(&mut self) {
        let Some(work) = self.work.take() else {
            return;
        };
        if self.poisoned_on_drop {
            drop(work);
            self.slot.mark_session_lost();
        } else {
            self.slot.task = Some(work);
        }
    }
}

/// Marks the slot as `session_lost` if dropped before being disarmed.
/// Protects post-worker publication where `self.idle` is temporarily `None` and
/// a custom `SaveBackend::capabilities()` could panic before `self.idle` is restored.
struct SessionLostGuard<'a, T: Schema, B: SaveBackend + Send + Sync + 'static> {
    slot: &'a mut DesktopSaveSlot<T, B>,
    armed: bool,
}

impl<'a, T: Schema, B: SaveBackend + Send + Sync + 'static> SessionLostGuard<'a, T, B> {
    fn new(slot: &'a mut DesktopSaveSlot<T, B>) -> Self {
        Self { slot, armed: true }
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl<T: Schema, B: SaveBackend + Send + Sync + 'static> Drop for SessionLostGuard<'_, T, B> {
    fn drop(&mut self) {
        if self.armed {
            self.slot.mark_session_lost();
        }
    }
}

/// A typed checkpoint slot driven asynchronously on the I/O task pool so desktop gameplay
/// frames never block on filesystem locks or `fsync`.
///
/// Use [`Self::poll`] each frame (installed automatically by [`crate::manager::SaveAppExt`]) to
/// observe completed loads and writes, or use the explicit `*_blocking` / [`Self::flush_blocking`]
/// helpers from offline tools, shutdown hooks, and synchronous tests.
#[derive(Resource)]
pub struct DesktopSaveSlot<T, B = FileSaveBackend> {
    pub(super) closing: bool,
    session_lost: bool,
    pub(super) unreported_rejection: Option<SaveError>,
    namespace: Arc<str>,
    role: Arc<str>,
    key: SaveSlotKey,
    backend_name: &'static str,
    has_migration: bool,
    writable: bool,
    pub(super) view: SaveView<T>,
    task: Option<DesktopWork<T, B>>,
    pub(super) idle: Option<Session<T, B>>,
    pub(super) queued: Option<(Option<T>, u64)>,
    pub(super) retry_in: Duration,
}

impl<T: Schema> DesktopSaveSlot<T> {
    pub fn new(config: SaveManagerConfig<T>) -> Result<Self, SaveError> {
        let store = SaveStore::for_app_role(config.namespace(), config.role())?;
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
        slot.run_inline()?;
        Ok(slot)
    }

    fn idle(config: SaveManagerConfig<T>, store: SaveStore<B>) -> Self {
        let writable = store.backend().capabilities().writable;
        let backend_name = store.backend().backend_name();
        let has_migration = config.migration.is_some();
        let namespace = Arc::clone(&config.namespace);
        let role = Arc::clone(&config.role);
        let key = config.slot.clone();
        let mut slot = Self {
            closing: false,
            session_lost: false,
            unreported_rejection: None,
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
        };
        if let Err(error) = slot.check_coordinates() {
            slot.view.request_state = SaveRequestState::Rejected(error.to_string());
            slot.view
                .transition(&slot.key, SaveSlotStatus::Error(error.to_string()));
        }
        slot
    }

    // A mismatched store stays idle, even for the constructors that expose startup
    // failures via status. A dispatched session has already passed this check.
    pub(super) fn check_coordinates(&self) -> Result<(), SaveError> {
        if self.session_lost || (self.idle.is_none() && self.task.is_none()) {
            // An unwinding inline worker lost its session. Do not accept orphan writes.
            return Err(SaveError::Aborted);
        }
        let Some((namespace, role)) = self
            .idle
            .as_ref()
            .and_then(|session| session.store.backend().storage_coordinates())
        else {
            return Ok(());
        };
        if namespace != self.namespace() {
            return Err(SaveError::WrongNamespace {
                expected: self.namespace().to_owned(),
                actual: namespace.to_owned(),
            });
        }
        if role != self.role() {
            return Err(SaveError::WrongSlotRole {
                slot: self.key.as_str().to_owned(),
                expected: role.to_owned(),
                actual: self.role().to_owned(),
            });
        }
        Ok(())
    }

    /// Creates the slot and blocks until the initial load/migration pass settles.
    /// Prefer [`Self::with_store`] on live game loops to keep startup non-blocking.
    pub fn with_store_blocking(config: SaveManagerConfig<T>, store: SaveStore<B>) -> Self {
        let mut slot = Self::idle(config, store);
        let _ = slot.run_inline();
        slot
    }

    /// Observes completed background I/O and dispatches queued writes or retries without blocking.
    /// Drive with unscaled frame time even during a gameplay pause.
    pub fn poll(&mut self, real_delta: Duration) {
        if self.session_lost {
            return;
        }
        self.retry_in = self.retry_in.saturating_sub(real_delta);
        if let Some(work) = self.task.take() {
            let ((session, result), write_request) = {
                let mut guard = ActiveWorkGuard::new(self, work);
                let Some(completed) = guard.poll_once() else {
                    guard.restore();
                    return;
                };
                let write_request = guard.take_completed().write_request;
                (completed, write_request)
            };
            let had_queued = self.queued.is_some();
            let result = self.finish_result(session, result);
            let write_request = write_request || (had_queued && !self.writable);
            if let Err(error) = result
                && write_request
                && matches!(self.request_state(), SaveRequestState::Rejected(_))
            {
                self.unreported_rejection.get_or_insert(error);
            }
        }
        self.start_work(false);
    }

    /// Acknowledge a background quota rejection handled by the caller. This only
    /// retires the deferred flush error. A rejected request still fails close until
    /// replaced, and unrelated failures remain reportable.
    pub fn acknowledge_quota_rejection(&mut self) -> bool {
        self.unreported_rejection
            .take_if(|error| matches!(error, SaveError::QuotaExceeded { .. }))
            .is_some()
    }

    /// Explicitly blocks until any active background task and queued checkpoint settle.
    /// Intended for graceful shutdown hooks, offline CLI tools, and deterministic tests.
    pub fn flush_blocking(&mut self) -> Result<(), SaveError> {
        block_on(self.settle(true))
    }

    /// Waits for background persistence without blocking the executor. Cancelling this
    /// future leaves any active job attached to the slot for the next poll or flush.
    pub async fn flush(&mut self) -> Result<(), SaveError> {
        self.settle(false).await
    }

    async fn settle(&mut self, blocking: bool) -> Result<(), SaveError> {
        self.check_coordinates()?;
        let mut last_result = self.complete_work(blocking).await;
        // One forced pass bypasses frame backoff and reconciles any unresolved receipt.
        if (self.queued.is_some() || (last_result.is_ok() && self.has_pending_write()))
            && let Some(session) = self.prepare_work(true)
        {
            let result = if blocking {
                let (session, result) = self.advance_inline(session);
                self.finish_result(session, result)
            } else {
                self.dispatch(session);
                self.complete_work(false).await
            };
            // Keep the original decode error when the retry confirms quarantine.
            last_result = match (last_result, result) {
                (Err(error @ SaveError::Corrupt { .. }), Err(SaveError::Quarantined { .. })) => {
                    Err(error)
                }
                // A successful queued checkpoint cannot acknowledge the previous rejection.
                (Err(error @ SaveError::QuotaExceeded { .. }), Ok(())) => Err(error),
                (_, result) => result,
            };
        }
        if let Some(error) = self.unreported_rejection.take() {
            return Err(error);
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
        self.enqueue(Some(value))?;
        self.start_work(true);
        Ok(())
    }

    /// Enqueues a tombstone against the observed slot revision without blocking.
    pub fn delete(&mut self) -> Result<(), SaveError> {
        self.enqueue(None)?;
        self.start_work(true);
        Ok(())
    }

    /// Enqueues a checkpoint and blocks until this persistence pass settles.
    pub fn checkpoint_blocking(&mut self, value: T) -> Result<(), SaveError> {
        self.enqueue(Some(value))?;
        self.flush_blocking()
    }

    /// Enqueues a tombstone and blocks until this persistence pass settles.
    pub fn delete_blocking(&mut self) -> Result<(), SaveError> {
        self.enqueue(None)?;
        self.flush_blocking()
    }

    pub(super) fn start_import(&mut self) {
        self.start_work(true);
    }

    fn enqueue(&mut self, value: Option<T>) -> Result<(), SaveError> {
        self.check_coordinates()?;
        if self.closing {
            return Err(SaveError::Closing);
        }
        if self
            .view
            .import
            .as_ref()
            .is_some_and(|(_, status)| status.active())
        {
            return Err(SaveError::SlotBusy);
        }
        if !self.writable {
            if !self.has_pending_write() {
                self.view.request_state =
                    SaveRequestState::Rejected(SaveError::PermissionDenied.to_string());
            }
            return Err(SaveError::PermissionDenied);
        }
        self.queued = Some((value, self.view.reload_generation));
        self.view.last_quota = None;
        self.view.request_state = SaveRequestState::Accepted;
        Ok(())
    }

    fn finish_work(&mut self, mut session: Session<T, B>) -> bool {
        let guard = SessionLostGuard::new(self);
        let writable = session.store.backend().capabilities().writable;
        let slot = &mut *guard.slot;
        slot.task = None;
        slot.retry_in = RETRY_INTERVAL;
        slot.writable = writable;
        let reject_queued =
            !writable && session.pending_operation().is_none() && slot.queued.take().is_some();
        slot.view
            .publish(&slot.key, &mut session.view, reject_queued);
        slot.idle = Some(session);
        guard.disarm();
        reject_queued
    }

    fn finish_result(
        &mut self,
        session: Session<T, B>,
        result: Result<(), SaveError>,
    ) -> Result<(), SaveError> {
        let rejected = self.finish_work(session);
        if rejected {
            result.and(Err(SaveError::PermissionDenied))
        } else {
            result
        }
    }

    fn mark_session_lost(&mut self) {
        self.task = None;
        self.queued = None;
        self.unreported_rejection = None;
        self.session_lost = true;
        let message = SaveError::Aborted.to_string();
        self.view.quota = None;
        if let Some((_, status)) = &mut self.view.import
            && status.active()
        {
            *status = ManagedImportStatus::Rejected(message.clone());
        }
        self.view.request_state = SaveRequestState::Rejected(message.clone());
        self.view
            .transition(&self.key, SaveSlotStatus::Error(message));
    }

    fn advance_inline(&mut self, mut session: Session<T, B>) -> Completed<T, B> {
        // Publish the terminal state before propagating a backend or merge panic.
        // The partially advanced session must never be reused.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            session.direct_blocking = true;
            block_on(session.advance(|_| SaveOperationId::generate(), false))
        }));
        match result {
            Ok(result) => (session, result),
            Err(payload) => {
                self.mark_session_lost();
                std::panic::resume_unwind(payload)
            }
        }
    }

    fn run_inline(&mut self) -> Result<(), SaveError> {
        self.check_coordinates()?;
        let session = self.idle.take().expect("new slot owns the idle session");
        let (session, result) = self.advance_inline(session);
        self.finish_result(session, result)
    }

    async fn complete_work(&mut self, blocking: bool) -> Result<(), SaveError> {
        let Some(work) = self.task.take() else {
            return Ok(());
        };
        let claimed = if blocking {
            work.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
        } else {
            None
        };
        let (session, result) = match claimed {
            Some(session) => {
                // The worker can no longer take this session, even if a codec panics.
                drop(work);
                self.advance_inline(session)
            }
            None => {
                let mut guard = ActiveWorkGuard::new(self, work);
                let completed = if blocking {
                    guard.wait_blocking()
                } else {
                    guard.await_completed().await
                };
                drop(guard.take_completed());
                completed
            }
        };
        self.finish_result(session, result)
    }

    fn start_work(&mut self, force_retry: bool) {
        if let Some(session) = self.prepare_work(force_retry) {
            self.dispatch(session);
        }
    }

    fn prepare_work(&mut self, force_retry: bool) -> Option<Session<T, B>> {
        let session = self.idle.as_ref()?;
        let has_queued = self.queued.is_some();
        let needs_retry = session.needs_retry();
        let retry_due = needs_retry && (force_retry || self.retry_in.is_zero());
        let check_receipt = self.closing && session.needs_receipt_check();
        if !(has_queued || session.refresh_import || retry_due || check_receipt) {
            return None;
        }
        self.check_coordinates().ok()?;
        let mut session = self.idle.take()?;
        match self.queued.take() {
            Some((Some(value), generation)) => {
                session.queue(value, generation != self.view.reload_generation)
            }
            Some((None, generation)) => {
                session.queue_delete(generation != self.view.reload_generation)
            }
            None => {}
        }
        let may_write =
            session.has_pending_write() || (self.has_migration && !session.refresh_import);
        if may_write
            && self.view.status != SaveSlotStatus::Loading
            && session.pending_operation().is_none()
        {
            if self.view.status == SaveSlotStatus::Ready {
                self.view.status = SaveSlotStatus::Saving;
            }
            self.view.request_state = SaveRequestState::Writing;
        }
        Some(session)
    }

    fn dispatch(&mut self, session: Session<T, B>) {
        let may_write =
            session.has_pending_write() || (self.has_migration && !session.refresh_import);
        let write_request = session.is_write_request();
        let pending = Arc::new(Mutex::new(Some(session)));
        let worker = Arc::clone(&pending);
        let task = io_pool().spawn(async move {
            let mut session = worker.lock().unwrap_or_else(|e| e.into_inner()).take()?;
            session.direct_blocking = session.store.backend().supports_direct_blocking();
            let result = session
                .advance(|_| SaveOperationId::generate(), false)
                .await;
            Some((session, result))
        });
        self.task = Some(DesktopWork {
            pending,
            task,
            may_write,
            write_request,
        });
    }
}

#[test]
fn panicking_inline_merge_leaves_no_completed_task_to_poll_twice() {
    for queued in [false, true] {
        check_inline_panic(queued);
    }
}

#[cfg(test)]
fn check_inline_panic(queued: bool) {
    use super::SaveAppExt;
    use crate::{MemorySaveBackend, memory_tests::Progress};
    use nara_app::{App, RuntimeCloseCause, RuntimeInstance};
    let config = SaveManagerConfig::<Progress>::for_app("demo", "progress")
        .unwrap()
        .with_merge(|_: &Progress, _: &Progress| panic!("merge failed"));
    let store = SaveStore::with_backend(MemorySaveBackend::default());
    store.save("progress", &Progress { checkpoint: 1 }).unwrap();
    let mut slot = DesktopSaveSlot::with_store_blocking(config, store);
    let mut session = slot.idle.take().unwrap();
    session.queue(Progress { checkpoint: 2 }, true);
    // Force the blocking caller to claim the queued session before the worker.
    slot.task = Some(DesktopWork {
        pending: Arc::new(Mutex::new(Some(session))),
        task: io_pool().spawn(async { None }),
        may_write: true,
        write_request: true,
    });
    if queued {
        slot.checkpoint(Progress { checkpoint: 3 }).unwrap();
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| slot.flush_blocking()));
    assert!(result.is_err());
    assert!(!slot.has_active_task());
    slot.poll(Duration::MAX);
    assert!(matches!(slot.flush_blocking(), Err(SaveError::Aborted)));
    assert!(matches!(slot.delete(), Err(SaveError::Aborted)));
    assert!(matches!(block_on(slot.flush()), Err(SaveError::Aborted)));
    assert!(matches!(slot.status(), SaveSlotStatus::Error(_)));
    assert!(matches!(
        slot.request_state(),
        SaveRequestState::Rejected(_)
    ));
    assert!(!slot.has_pending_write());

    let mut app = App::new();
    app.register_save_slot_close(|slot: &mut DesktopSaveSlot<Progress, MemorySaveBackend>| {
        Some(slot)
    })
    .unwrap();
    app.insert_resource(slot).unwrap();
    let closing = RuntimeInstance::start(app).unwrap().finish().unwrap_err();
    assert!(
        closing
            .close_evidence()
            .causes()
            .iter()
            .any(|cause| matches!(
                cause,
                RuntimeCloseCause::ParticipantError {
                    code: "save-rejected",
                    ..
                }
            ))
    );
}

#[cfg(test)]
fn assert_session_lost_and_closes_cleanly(
    mut slot: DesktopSaveSlot<crate::memory_tests::Progress, crate::MemorySaveBackend>,
) {
    use super::SaveAppExt;
    use crate::{MemorySaveBackend, memory_tests::Progress};
    use nara_app::{App, RuntimeCloseCause, RuntimeInstance};

    assert!(!slot.has_active_task());
    // Subsequent polls must never double-poll or panic.
    slot.poll(Duration::MAX);
    slot.poll(Duration::ZERO);
    assert!(matches!(slot.flush_blocking(), Err(SaveError::Aborted)));
    assert!(matches!(slot.delete(), Err(SaveError::Aborted)));
    assert!(matches!(block_on(slot.flush()), Err(SaveError::Aborted)));
    assert!(matches!(slot.status(), SaveSlotStatus::Error(_)));
    assert!(matches!(
        slot.request_state(),
        SaveRequestState::Rejected(_)
    ));
    assert!(!slot.has_pending_write());

    let mut app = App::new();
    app.register_save_slot_close(|slot: &mut DesktopSaveSlot<Progress, MemorySaveBackend>| {
        Some(slot)
    })
    .unwrap();
    app.insert_resource(slot).unwrap();
    let closing = RuntimeInstance::start(app).unwrap().finish().unwrap_err();
    assert!(
        closing
            .close_evidence()
            .causes()
            .iter()
            .any(|cause| matches!(
                cause,
                RuntimeCloseCause::ParticipantError {
                    code: "save-rejected",
                    ..
                }
            ))
    );
}

#[test]
fn panicking_background_merge_under_poll_and_flush_blocking_recovers_cleanly() {
    use crate::{MemorySaveBackend, memory_tests::Progress};
    use std::sync::mpsc;

    #[derive(Clone, Copy)]
    enum Mode {
        Poll,
        FlushBlocking,
        AsyncFlush,
    }

    for mode in [Mode::Poll, Mode::FlushBlocking, Mode::AsyncFlush] {
        for queued in [false, true] {
            let (started_tx, started_rx) = mpsc::channel();
            let started_tx = Mutex::new(Some(started_tx));
            let config = SaveManagerConfig::<Progress>::for_app("demo", "progress")
                .unwrap()
                .with_merge(move |_: &Progress, _: &Progress| {
                    if let Some(tx) = started_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    panic!("background merge failed");
                });
            let backend = MemorySaveBackend::default();
            let store = SaveStore::with_backend(backend.clone());
            store.save("progress", &Progress { checkpoint: 1 }).unwrap();
            let mut slot = DesktopSaveSlot::with_store_blocking(config, store);
            // Advance the backing store externally so the next checkpoint triggers `with_merge`
            // on the background `io_pool` worker.
            SaveStore::with_backend(backend)
                .overwrite("progress", &Progress { checkpoint: 2 })
                .unwrap();
            slot.checkpoint(Progress { checkpoint: 3 }).unwrap();
            // Wait until the background worker has claimed the session and entered `with_merge`.
            started_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("background worker should enter merge");
            if queued {
                slot.checkpoint(Progress { checkpoint: 4 }).unwrap();
            }

            let panicked = match mode {
                Mode::Poll => {
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    loop {
                        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            slot.poll(Duration::ZERO);
                        }));
                        if res.is_err() {
                            break true;
                        }
                        assert!(
                            std::time::Instant::now() < deadline,
                            "timed out waiting for background panic via poll"
                        );
                        std::thread::yield_now();
                    }
                }
                Mode::FlushBlocking => {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| slot.flush_blocking()))
                        .is_err()
                }
                Mode::AsyncFlush => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    block_on(slot.flush())
                }))
                .is_err(),
            };
            assert!(panicked);
            assert_session_lost_and_closes_cleanly(slot);
        }
    }
}

#[test]
fn dropping_pending_flush_future_preserves_active_work_for_poll() {
    use crate::{MemorySaveBackend, memory_tests::Progress};
    use std::{
        future::Future,
        sync::mpsc,
        task::{Context, Poll, Waker},
    };

    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let started_tx = Mutex::new(Some(started_tx));
    let release_rx = Mutex::new(release_rx);
    let config = SaveManagerConfig::<Progress>::for_app("demo", "progress")
        .unwrap()
        .with_merge(move |local: &Progress, remote: &Progress| {
            if let Some(tx) = started_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .expect("test should release merge");
            Progress {
                checkpoint: local.checkpoint.max(remote.checkpoint) + 10,
            }
        });
    let backend = MemorySaveBackend::default();
    let store = SaveStore::with_backend(backend.clone());
    store.save("progress", &Progress { checkpoint: 1 }).unwrap();
    let mut slot = DesktopSaveSlot::with_store_blocking(config, store);
    SaveStore::with_backend(backend)
        .overwrite("progress", &Progress { checkpoint: 2 })
        .unwrap();
    slot.checkpoint(Progress { checkpoint: 3 }).unwrap();
    started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("background worker should enter merge");

    {
        let mut flush_future = std::pin::pin!(slot.flush());
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        assert!(matches!(flush_future.as_mut().poll(&mut cx), Poll::Pending));
    }

    // Normal cancellation must reattach the active task to the slot.
    assert!(slot.has_active_task());
    assert!(slot.has_pending_write());

    release_tx.send(()).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while slot.has_active_task() {
        slot.poll(Duration::ZERO);
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for preserved task to settle via poll"
        );
        std::thread::yield_now();
    }

    assert_eq!(slot.status(), &SaveSlotStatus::Ready);
    assert_eq!(slot.snapshot(), Some(&Progress { checkpoint: 13 }));
    assert!(!slot.has_pending_write());
    assert!(slot.last_receipt().is_some());
}

#[test]
fn dropping_pending_flush_future_during_unrelated_unwind_preserves_active_work() {
    use crate::{MemorySaveBackend, memory_tests::Progress};
    use std::{
        future::Future,
        sync::mpsc,
        task::{Context, Poll, Waker},
    };

    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let started_tx = Mutex::new(Some(started_tx));
    let release_rx = Mutex::new(release_rx);
    let config = SaveManagerConfig::<Progress>::for_app("demo", "progress")
        .unwrap()
        .with_merge(move |local: &Progress, remote: &Progress| {
            if let Some(tx) = started_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .expect("test should release merge");
            Progress {
                checkpoint: local.checkpoint.max(remote.checkpoint) + 10,
            }
        });
    let backend = MemorySaveBackend::default();
    let store = SaveStore::with_backend(backend.clone());
    store.save("progress", &Progress { checkpoint: 1 }).unwrap();
    let mut slot = DesktopSaveSlot::with_store_blocking(config, store);
    SaveStore::with_backend(backend)
        .overwrite("progress", &Progress { checkpoint: 2 })
        .unwrap();
    slot.checkpoint(Progress { checkpoint: 3 }).unwrap();
    started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("background worker should enter merge");

    // Dropping a pending `flush()` future during an unrelated outer panic unwind must not
    // poison or discard the healthy in-flight background task.
    let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut flush_future = std::pin::pin!(slot.flush());
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        assert!(matches!(flush_future.as_mut().poll(&mut cx), Poll::Pending));
        panic!("unrelated outer panic");
    }));
    assert!(unwind.is_err());
    assert!(slot.has_active_task());
    assert!(!slot.session_lost);
    assert!(slot.has_pending_write());

    // Polling a healthy pending task inside a Drop hook while unwinding must also keep it intact.
    struct PollOnDrop<'a>(&'a mut DesktopSaveSlot<Progress, MemorySaveBackend>);
    impl Drop for PollOnDrop<'_> {
        fn drop(&mut self) {
            self.0.poll(Duration::ZERO);
        }
    }
    let drop_poll_unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = PollOnDrop(&mut slot);
        panic!("unrelated outer panic before Drop::poll");
    }));
    assert!(drop_poll_unwind.is_err());
    assert!(slot.has_active_task());
    assert!(!slot.session_lost);
    assert!(slot.has_pending_write());

    release_tx.send(()).unwrap();
    slot.flush_blocking().unwrap();
    assert!(!slot.has_active_task());
    assert!(!slot.session_lost);
    assert_eq!(slot.status(), &SaveSlotStatus::Ready);
    assert_eq!(slot.snapshot(), Some(&Progress { checkpoint: 13 }));
    assert!(!slot.has_pending_write());
    assert!(slot.last_receipt().is_some());
}

#[cfg(test)]
#[derive(Clone, Default)]
struct FaultingSaveBackend {
    inner: crate::MemorySaveBackend,
    next_commit: Arc<Mutex<Option<FaultingCommit>>>,
    panic_capabilities_after: Arc<std::sync::atomic::AtomicUsize>,
    panic_capabilities_thread: Arc<Mutex<Option<std::thread::ThreadId>>>,
}

#[cfg(test)]
enum FaultingCommit {
    QuotaExceeded {
        required_bytes: Option<u64>,
        available_bytes: Option<u64>,
    },
    Panic,
    ArmCapabilitiesCountdown(usize),
}

#[cfg(test)]
impl SaveBackend for FaultingSaveBackend {
    fn set_limits(&mut self, limits: crate::SaveLimits) {
        self.inner.set_limits(limits);
    }

    fn backend_name(&self) -> &'static str {
        "faulting-memory"
    }

    fn capabilities(&self) -> crate::SaveCapabilities {
        if self
            .panic_capabilities_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|tid| tid == std::thread::current().id())
        {
            panic!("custom SaveBackend::capabilities panicked on caller thread");
        }
        let mut current = self
            .panic_capabilities_after
            .load(std::sync::atomic::Ordering::SeqCst);
        while current > 0 {
            match self.panic_capabilities_after.compare_exchange_weak(
                current,
                current - 1,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            ) {
                Ok(1) => panic!("custom SaveBackend::capabilities panicked in finish_work"),
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
        self.inner.capabilities()
    }

    fn load_slot<'a>(
        &'a self,
        key: &'a SaveSlotKey,
    ) -> crate::SaveFuture<'a, Result<Option<crate::LoadedSaveSlot>, SaveError>> {
        self.inner.load_slot(key)
    }

    fn commit(
        &self,
        request: crate::SaveCommitRequest,
    ) -> crate::SaveFuture<'_, Result<SaveCommitReceipt, SaveError>> {
        let fault = self
            .next_commit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        match fault {
            Some(FaultingCommit::QuotaExceeded {
                required_bytes,
                available_bytes,
            }) => Box::pin(async move {
                Err(SaveError::QuotaExceeded {
                    required_bytes,
                    available_bytes,
                })
            }),
            Some(FaultingCommit::Panic) => {
                Box::pin(async move { panic!("backend commit panicked during import") })
            }
            Some(FaultingCommit::ArmCapabilitiesCountdown(calls)) => {
                let countdown = Arc::clone(&self.panic_capabilities_after);
                let inner = self.inner.clone();
                Box::pin(async move {
                    let receipt = inner.commit(request).await?;
                    countdown.store(calls, std::sync::atomic::Ordering::SeqCst);
                    Ok(receipt)
                })
            }
            None => self.inner.commit(request),
        }
    }

    fn inspect_operation<'a>(
        &'a self,
        key: &'a SaveSlotKey,
        operation_id: SaveOperationId,
    ) -> crate::SaveFuture<'a, Result<Option<SaveCommitReceipt>, SaveError>> {
        self.inner.inspect_operation(key, operation_id)
    }
}

#[test]
fn worker_panic_during_import_after_quota_clears_stale_state() {
    use super::{ManagedImportPolicy, ManagedImportRequest, SaveFailure, SaveLifecycleEvent};
    use crate::{MemorySaveBackend, VerifiedExport, memory_tests::Progress};

    let export_store = SaveStore::with_backend(MemorySaveBackend::default());
    export_store
        .save("progress", &Progress { checkpoint: 99 })
        .unwrap();
    let export_key = SaveSlotKey::new("progress").unwrap();
    let import_bytes = match export_store
        .export_verified_blocking::<Progress>(&export_key)
        .unwrap()
    {
        VerifiedExport::Snapshot { bytes, .. } => bytes,
        other => panic!("expected verified snapshot export, got {other:?}"),
    };

    let config = SaveManagerConfig::<Progress>::for_app("demo", "progress").unwrap();
    let backend = FaultingSaveBackend::default();
    let mut slot =
        DesktopSaveSlot::with_store_blocking(config, SaveStore::with_backend(backend.clone()));
    assert_eq!(slot.drain_events().count(), 1);

    // First induce a background QuotaExceeded rejection observed via `poll()`, populating
    // `unreported_rejection` and `view.quota`.
    *backend.next_commit.lock().unwrap() = Some(FaultingCommit::QuotaExceeded {
        required_bytes: Some(4096),
        available_bytes: Some(1024),
    });
    slot.checkpoint(Progress { checkpoint: 1 }).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while slot.has_active_task() {
        slot.poll(Duration::ZERO);
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for quota rejection"
        );
        std::thread::yield_now();
    }
    assert!(slot.unreported_rejection.is_some());
    assert_eq!(slot.view.quota, Some((Some(4096), Some(1024))));
    let quota_events: Vec<_> = slot.drain_events().collect();
    assert!(matches!(
        quota_events.as_slice(),
        [SaveLifecycleEvent::Failed(
            _,
            SaveFailure {
                quota_exceeded: true,
                required_bytes: Some(4096),
                available_bytes: Some(1024),
                ..
            }
        )]
    ));

    // Next admit a verified import whose background worker panics.
    *backend.next_commit.lock().unwrap() = Some(FaultingCommit::Panic);
    let import_id = SaveOperationId(42);
    slot.try_import_verified(ManagedImportRequest {
        expected_revision: slot.observed_revision(),
        operation_id: import_id,
        bytes: import_bytes,
        policy: ManagedImportPolicy::RequireUnchanged,
    })
    .unwrap();
    assert_eq!(
        slot.import_status(import_id),
        Some(&ManagedImportStatus::Import)
    );

    let panicked =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| block_on(slot.flush()))).is_err();
    assert!(panicked);

    let expected_message = SaveError::Aborted.to_string();
    assert!(slot.session_lost);
    assert!(!slot.has_active_task());
    assert!(!slot.has_pending_write());
    assert!(slot.unreported_rejection.is_none());
    assert!(!slot.acknowledge_quota_rejection());
    assert!(slot.view.quota.is_none());

    let import_status = slot
        .import_status(import_id)
        .expect("aborted import status should remain observable");
    assert!(!import_status.active());
    assert_eq!(
        import_status,
        &ManagedImportStatus::Rejected(expected_message.clone())
    );

    let events: Vec<_> = slot.drain_events().collect();
    assert!(
        matches!(
            events.as_slice(),
            [SaveLifecycleEvent::Failed(
                key,
                SaveFailure {
                    quota_exceeded: false,
                    required_bytes: None,
                    available_bytes: None,
                    status: SaveSlotStatus::Error(status_msg),
                    request_state: SaveRequestState::Rejected(req_msg),
                }
            )] if key.as_str() == "progress"
                && status_msg == &expected_message
                && req_msg == &expected_message
        ),
        "unexpected lifecycle events after worker panic: {events:?}"
    );
    assert!(matches!(slot.flush_blocking(), Err(SaveError::Aborted)));
    assert!(matches!(
        slot.checkpoint(Progress { checkpoint: 2 }),
        Err(SaveError::Aborted)
    ));
}

#[test]
fn panicking_capabilities_in_finish_work_marks_session_lost() {
    use super::{SaveFailure, SaveLifecycleEvent};
    use crate::memory_tests::Progress;

    #[derive(Clone, Copy)]
    enum Mode {
        Poll,
        FlushBlocking,
        AsyncFlush,
    }

    for mode in [Mode::Poll, Mode::FlushBlocking, Mode::AsyncFlush] {
        for queued in [false, true] {
            let config = SaveManagerConfig::<Progress>::for_app("demo", "progress").unwrap();
            let backend = FaultingSaveBackend::default();
            let mut slot = DesktopSaveSlot::with_store_blocking(
                config,
                SaveStore::with_backend(backend.clone()),
            );
            assert_eq!(slot.drain_events().count(), 1);

            match mode {
                Mode::Poll | Mode::AsyncFlush => {
                    // The worker executes on `io_pool` (a different thread), so `Session::advance`
                    // succeeds and only `finish_work()` on the calling thread panics.
                    *backend.panic_capabilities_thread.lock().unwrap() =
                        Some(std::thread::current().id());
                }
                Mode::FlushBlocking => {
                    // After `commit()` succeeds, `Session::advance` queries `capabilities()` twice
                    // and `finish_work()` performs the 3rd query right before restoring `self.idle`.
                    *backend.next_commit.lock().unwrap() =
                        Some(FaultingCommit::ArmCapabilitiesCountdown(3));
                }
            }

            slot.checkpoint(Progress { checkpoint: 1 }).unwrap();
            if queued {
                slot.checkpoint(Progress { checkpoint: 2 }).unwrap();
            }

            let panicked = match mode {
                Mode::Poll => {
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    loop {
                        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            slot.poll(Duration::ZERO);
                        }));
                        if res.is_err() {
                            break true;
                        }
                        assert!(
                            std::time::Instant::now() < deadline,
                            "timed out waiting for capabilities panic via poll"
                        );
                        std::thread::yield_now();
                    }
                }
                Mode::FlushBlocking => {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| slot.flush_blocking()))
                        .is_err()
                }
                Mode::AsyncFlush => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    block_on(slot.flush())
                }))
                .is_err(),
            };
            assert!(panicked);

            // Disarm faults before asserting post-panic recovery behavior.
            *backend.panic_capabilities_thread.lock().unwrap() = None;
            backend
                .panic_capabilities_after
                .store(0, std::sync::atomic::Ordering::SeqCst);

            // Confirm the worker/inline commit actually completed and the panic occurred in
            // `finish_work()` before `self.idle = Some(session)`.
            assert_eq!(
                SaveStore::with_backend(backend.inner.clone())
                    .load::<Progress>("progress")
                    .unwrap(),
                Progress { checkpoint: 1 }
            );

            assert!(slot.session_lost);
            assert!(slot.idle.is_none());
            assert!(!slot.has_active_task());
            assert!(!slot.has_pending_write());
            slot.poll(Duration::MAX);
            assert!(matches!(slot.status(), SaveSlotStatus::Error(_)));
            assert!(matches!(
                slot.request_state(),
                SaveRequestState::Rejected(_)
            ));
            assert!(matches!(slot.flush_blocking(), Err(SaveError::Aborted)));
            assert!(matches!(block_on(slot.flush()), Err(SaveError::Aborted)));
            assert!(matches!(slot.delete(), Err(SaveError::Aborted)));

            let events: Vec<_> = slot.drain_events().collect();
            assert!(
                matches!(
                    events.as_slice(),
                    [SaveLifecycleEvent::Failed(
                        _,
                        SaveFailure {
                            quota_exceeded: false,
                            status: SaveSlotStatus::Error(_),
                            request_state: SaveRequestState::Rejected(_),
                            ..
                        }
                    )]
                ),
                "expected clean Failed lifecycle event after capabilities panic, got {events:?}"
            );
        }
    }
}

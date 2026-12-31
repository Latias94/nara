use std::{sync::Arc, time::Duration};

use nara_app::tasks::{Task, block_on, io_pool, poll_once};
use nara_ecs::Resource;
use nara_reflect::Schema;
#[cfg(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"))]
use web_sys::{
    js_sys::{Function, Reflect, global},
    wasm_bindgen::{JsCast, JsValue},
};

use super::{
    RETRY_INTERVAL, SaveManagerConfig, SaveRequestState, SaveSlotStatus, SaveStorageIdentity,
    StartupDeadline,
    session::{SaveView, Session},
};
use crate::{SaveBackend, SaveCommitReceipt, SaveError, SaveOperationId, SaveSlotKey, SaveStore};

#[cfg(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"))]
use crate::ResilientWebSaveBackend;

/// Operation IDs belong to the same storage lifetime as the backend.
pub trait ManagedBackend: SaveBackend + Send + Sync + 'static {
    fn operation_id(&self) -> Result<SaveOperationId, SaveError>;
    fn storage_coordinates(&self) -> Option<(&str, &str)> {
        None
    }
    fn write_unavailable_reason(&self) -> Option<&SaveError> {
        None
    }
    /// Refresh a failed quota probe without changing the selected storage.
    fn retry_access(&mut self) -> crate::SaveFuture<'_, Result<(), SaveError>> {
        Box::pin(async { Err(SaveError::PermissionDenied) })
    }
    fn changed(&self) -> bool {
        false
    }
}

impl ManagedBackend for crate::MemorySaveBackend {
    fn operation_id(&self) -> Result<SaveOperationId, SaveError> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map(|n| SaveOperationId(n.into()))
            .map_err(|_| SaveError::RevisionExhausted)
    }
}

#[cfg(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"))]
impl ManagedBackend for crate::IndexedDbSaveBackend {
    fn storage_coordinates(&self) -> Option<(&str, &str)> {
        Some(self.coordinates())
    }
    fn write_unavailable_reason(&self) -> Option<&SaveError> {
        Self::write_unavailable_reason(self)
    }
    fn retry_access(&mut self) -> crate::SaveFuture<'_, Result<(), SaveError>> {
        Box::pin(Self::retry_access(self))
    }
    fn operation_id(&self) -> Result<SaveOperationId, SaveError> {
        self.new_operation_id()
    }
}
#[cfg(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"))]
impl ManagedBackend for ResilientWebSaveBackend {
    fn storage_coordinates(&self) -> Option<(&str, &str)> {
        self.namespace().zip(self.role())
    }
    fn write_unavailable_reason(&self) -> Option<&SaveError> {
        Self::write_unavailable_reason(self)
    }
    fn retry_access(&mut self) -> crate::SaveFuture<'_, Result<(), SaveError>> {
        Box::pin(Self::retry_access(self))
    }
    fn operation_id(&self) -> Result<SaveOperationId, SaveError> {
        self.new_operation_id()
    }
    fn changed(&self) -> bool {
        self.take_change_hint()
    }
}

type Reopen<T, B> = fn(SaveManagerConfig<T>, Arc<str>, Option<B>) -> Work<T, B>;

// Only an open failure has no session to return. Keep the session even on
// failed access probes and indeterminate migrations.
type Completed<T, B> = Result<(Session<T, B>, Result<(), SaveError>), SaveError>;

struct Work<T, B> {
    task: Task<Completed<T, B>>,
    may_write: bool,
    request: u64,
}

/// An IndexedDB slot driven by a single browser-main-thread worker at a time.
#[derive(Resource)]
pub struct WebSaveSlot<T, B = super::PlatformBackend> {
    config: SaveManagerConfig<T>,
    role: Arc<str>,
    backend_name: &'static str,
    startup: Option<StartupDeadline>,
    pub(super) closing: bool,
    write_wait: super::WriteWait,
    pub(super) view: SaveView<T>,
    task: Option<Work<T, B>>,
    pub(super) idle: Option<Session<T, B>>,
    pub(super) queued: Option<(Option<T>, u64)>,
    pub(super) retry_in: Duration,
    open_error: Option<SaveError>,
    rejected_write: bool,
    reopen: Option<Reopen<T, B>>,
}

#[cfg(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"))]
impl<T: Schema> WebSaveSlot<T> {
    /// Starts loading in the background using the role configured on `config` (default `"game"`).
    pub fn new(config: SaveManagerConfig<T>) -> Result<Self, SaveError> {
        let role = Arc::clone(&config.role);
        Ok(Self::with_role(config, role))
    }

    /// Opens and retries browser storage for the given role while retaining queued checkpoints.
    pub fn with_role(config: SaveManagerConfig<T>, role: impl Into<Arc<str>>) -> Self {
        Self::start(config, role.into(), None)
    }

    /// Uses an explicitly selected browser backend, for example a custom role.
    /// Rejects persistent backends opened for a different namespace with [`SaveError::WrongNamespace`].
    pub fn with_backend(
        config: SaveManagerConfig<T>,
        backend: ResilientWebSaveBackend,
    ) -> Result<Self, SaveError> {
        if let Some(actual) = backend.namespace()
            && actual != config.namespace()
        {
            return Err(SaveError::WrongNamespace {
                expected: config.namespace().to_owned(),
                actual: actual.to_owned(),
            });
        }
        let role: Arc<str> = backend
            .role()
            .map(Arc::from)
            .unwrap_or_else(|| Arc::clone(&config.role));
        let backend = backend.bind_fallback(config.namespace.clone(), role.clone())?;
        Ok(Self::start(config, role, Some(backend)))
    }

    fn start(
        config: SaveManagerConfig<T>,
        role: Arc<str>,
        backend: Option<ResilientWebSaveBackend>,
    ) -> Self {
        let backend_name = backend
            .as_ref()
            .map_or("indexeddb", SaveBackend::backend_name);
        let task = Self::open(config.clone(), role.clone(), backend);
        Self {
            startup: Some(StartupDeadline(config.startup_timeout)),
            config,
            role,
            backend_name,
            view: SaveView::default(),
            task: Some(task),
            idle: None,
            queued: None,
            retry_in: Duration::ZERO,
            closing: false,
            write_wait: super::WriteWait::default(),
            open_error: None,
            rejected_write: false,
            reopen: Some(Self::open),
        }
    }

    fn open(
        config: SaveManagerConfig<T>,
        role: Arc<str>,
        backend: Option<ResilientWebSaveBackend>,
    ) -> Work<T, ResilientWebSaveBackend> {
        let may_write = config.migration.is_some();
        let task = io_pool().spawn_local(async move {
            let backend = match backend {
                Some(backend) => backend,
                None => ResilientWebSaveBackend::open_namespace(config.namespace(), &role).await?,
            };
            let reason = backend.write_unavailable_reason().cloned();
            let mut session = Session::new(&config, SaveStore::with_backend(backend));
            session.set_read_only_reason(reason);
            let result = session
                .advance(ResilientWebSaveBackend::new_operation_id, false)
                .await;
            Ok((session, result))
        });
        Work {
            task,
            may_write,
            request: 0,
        }
    }
}

#[cfg(not(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown")))]
impl<T: Schema> WebSaveSlot<T> {
    pub fn new(config: SaveManagerConfig<T>) -> Result<Self, SaveError> {
        let mut session = Session::new(
            &config,
            SaveStore::with_backend(crate::MemorySaveBackend::default()),
        );
        block_on(session.advance(ManagedBackend::operation_id, false))?;
        Ok(Self::loaded(config, session))
    }
}

impl<T: Schema, B: ManagedBackend> WebSaveSlot<T, B> {
    pub(super) async fn verified(
        config: SaveManagerConfig<T>,
        store: SaveStore<B>,
    ) -> Result<Self, SaveError> {
        let reason = store.backend().write_unavailable_reason().cloned();
        let mut session = Session::new(&config, store);
        session.set_read_only_reason(reason);
        session.advance(ManagedBackend::operation_id, false).await?;
        Ok(Self::loaded(config, session))
    }

    fn loaded(config: SaveManagerConfig<T>, mut session: Session<T, B>) -> Self {
        let mut view = SaveView::default();
        view.publish(&config.slot, &mut session.view, false);
        Self {
            role: config.role.clone(),
            config,
            backend_name: session.store.backend().backend_name(),
            startup: None,
            view,
            task: None,
            idle: Some(session),
            queued: None,
            retry_in: Duration::ZERO,
            closing: false,
            write_wait: super::WriteWait::default(),
            open_error: None,
            rejected_write: false,
            reopen: None,
        }
    }

    /// Re-probe a quota-limited backend and reload this slot's baseline before accepting writes.
    pub async fn retry_access(&mut self) -> Result<(), SaveError> {
        if self.closing {
            return Err(SaveError::Closing);
        }
        if self.task.is_some()
            || self.queued.is_some()
                && !self
                    .idle
                    .as_ref()
                    .is_some_and(Session::suspended_checkpoint)
        {
            return Err(SaveError::SlotBusy);
        }
        let work = if let Some(error) = &self.open_error {
            let Some(reopen) = self
                .reopen
                .filter(|_| matches!(error, SaveError::QuotaExceeded { .. }))
            else {
                return Err(error.clone());
            };
            reopen(self.config.clone(), self.role.clone(), None)
        } else {
            let session = self.idle.as_ref().ok_or(SaveError::SlotBusy)?;
            if session.unsupported_database_version {
                return Err(SaveError::UnsupportedDatabaseVersion);
            }
            let probe = match session
                .read_only_reason
                .as_ref()
                .or_else(|| session.store.backend().write_unavailable_reason())
            {
                Some(SaveError::QuotaExceeded { .. }) => true,
                Some(error) => return Err(error.clone()),
                None if !session.store.backend().capabilities().writable => {
                    return Err(SaveError::PermissionDenied);
                }
                None => false,
            };
            if session.has_pending_write() && !(probe && session.suspended_checkpoint()) {
                return Err(SaveError::SlotBusy);
            }
            let may_write = session.has_pending_write() || self.config.migration.is_some();
            let mut session = self.idle.take().ok_or(SaveError::SlotBusy)?;
            let task = io_pool().spawn_local(async move {
                if probe {
                    if let Err(error) = session.store.backend_mut().retry_access().await {
                        session.unsupported_database_version =
                            matches!(error, SaveError::UnsupportedDatabaseVersion);
                        if matches!(
                            error,
                            SaveError::QuotaExceeded { .. }
                                | SaveError::PermissionDenied
                                | SaveError::UnsupportedDatabaseVersion
                        ) {
                            session.set_read_only_reason(Some(error.clone()));
                        }
                        session.view.capabilities = Some(session.store.backend().capabilities());
                        session.view.quota = super::session::quota_details(&error);
                        session.view.status = SaveSlotStatus::from_error(&error);
                        return Ok((session, Err(error)));
                    }
                    session.set_read_only_reason(None);
                }
                // A suspended submission goes through receipt and revision checks
                // before any replay. Its operation ID is retained by the session.
                let result = session.advance(ManagedBackend::operation_id, true).await;
                Ok((session, result))
            });
            Work {
                task,
                may_write,
                request: self.write_wait.request,
            }
        };
        // Dropping this waiter leaves the complete operation attached for poll/close.
        let work = self.task.insert(work);
        let completed = (&mut work.task).await;
        let result = match &completed {
            Ok((session, result)) => result
                .clone()
                .and_then(|()| session.read_only_reason.clone().map_or(Ok(()), Err)),
            Err(error) => Err(error.clone()),
        };
        self.finish_work(completed);
        result
    }

    /// Observes completed I/O and drives retries. Drive with unscaled frame time.
    /// A startup timeout releases input while the original read continues. Queued checkpoints
    /// remain buffered until the worker obtains a valid baseline and can reconcile them.
    pub fn poll(&mut self, real_delta: Duration) {
        self.write_wait.advance(real_delta);
        self.retry_in = self.retry_in.saturating_sub(real_delta);
        if let Some(work) = &mut self.task {
            let Some(result) = block_on(poll_once(&mut work.task)) else {
                if let Some(deadline) = &mut self.startup
                    && deadline.expired(real_delta)
                {
                    self.view.transition(
                        &self.config.slot,
                        SaveSlotStatus::ReadOnly(
                            "Save storage is still loading. Saving will resume after recovery."
                                .into(),
                        ),
                    );
                    self.startup = None;
                }
                return;
            };
            self.finish_work(result);
        }
        if let Some(error) = &self.open_error {
            // Opening has no submitted transaction. A queued checkpoint cannot
            // obtain a baseline during shutdown, so settle it explicitly.
            if self.closing && self.queued.is_some() {
                self.reject_open(error.to_string());
            } else if !self.closing
                && Self::retryable_open(error)
                && self.retry_in.is_zero()
                && let Some(reopen) = self.reopen
            {
                self.task = Some(reopen(self.config.clone(), self.role.clone(), None));
            }
            return;
        }
        self.start_write();
    }

    fn finish_work(&mut self, result: Completed<T, B>) {
        let request = self.task.take().expect("completed work").request;
        self.startup = None;
        self.retry_in = RETRY_INTERVAL;
        match result {
            Ok((mut session, _)) => {
                self.backend_name = session.store.backend().backend_name();
                let writable = session.read_only_reason.is_none()
                    && !session.unsupported_database_version
                    && session.store.backend().capabilities().writable;
                let reject_queued = !writable
                    && session.pending_operation().is_none()
                    && self.queued.take().is_some();
                if reject_queued {
                    self.write_wait.complete(self.write_wait.request);
                } else if !session.has_pending_write() {
                    self.write_wait.complete(request);
                }
                // Rejections before dispatch only exist in the outer view. An
                // opening failure, by contrast, can be cleared by a refresh.
                if self.rejected_write && session.pending_operation().is_none() {
                    session
                        .view
                        .request_state
                        .clone_from(&self.view.request_state);
                }
                self.view
                    .publish(&self.config.slot, &mut session.view, reject_queued);
                self.rejected_write |= reject_queued;
                self.idle = Some(session);
                self.open_error = None;
            }
            Err(error) => {
                if !Self::retryable_open(&error) || (self.closing && self.queued.is_some()) {
                    self.reject_open(error.to_string());
                } else if self.queued.is_some() {
                    self.view.request_state = SaveRequestState::Retrying {
                        reason: error.to_string(),
                    };
                }
                self.view.quota = super::session::quota_details(&error);
                self.view
                    .transition(&self.config.slot, SaveSlotStatus::from_error(&error));
                self.open_error = Some(error);
            }
        }
    }

    fn reject_open(&mut self, reason: String) {
        self.rejected_write |= self.queued.is_some();
        self.queued = None;
        self.write_wait.complete(self.write_wait.request);
        self.view.request_state = SaveRequestState::Rejected(reason);
    }

    fn retryable_open(error: &SaveError) -> bool {
        matches!(
            error,
            SaveError::Aborted
                | SaveError::Blocked
                | SaveError::InitializationTimedOut
                | SaveError::VersionChange
        )
    }

    /// Host wait budget only. An expired wait never cancels or retries a transaction.
    /// Continue polling to observe its eventual commit or abort.
    pub fn write_wait_timed_out(&self, budget: Duration) -> bool {
        self.write_wait.timed_out(budget)
    }

    /// True when a permission or database-version decision prevents quota recovery.
    /// Transient probe errors leave the slot eligible for another access attempt.
    pub fn access_denied(&self) -> bool {
        matches!(
            self.open_error,
            Some(SaveError::PermissionDenied | SaveError::UnsupportedDatabaseVersion)
        ) || self.idle.as_ref().is_some_and(|session| {
            session.unsupported_database_version
                || matches!(session.read_only_reason, Some(SaveError::PermissionDenied))
        })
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
            namespace: Arc::clone(&self.config.namespace),
            role: Arc::clone(&self.role),
            backend: self.backend_name,
        }
    }

    pub fn namespace(&self) -> &str {
        self.config.namespace()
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
        &self.config.slot
    }

    /// The last verified snapshot, available while a newer checkpoint writes.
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

    /// Enqueues a complete checkpoint. A newer snapshot supersedes any queued snapshot whose
    /// write has yet to start. The active operation retains its request until recovery settles.
    pub fn checkpoint(&mut self, value: T) -> Result<(), SaveError> {
        self.enqueue(Some(value))
    }

    /// Queues a tombstone. The snapshot clears when polling confirms the commit.
    pub fn delete(&mut self) -> Result<(), SaveError> {
        self.enqueue(None)
    }

    pub(super) fn start_import(&mut self) {
        self.rejected_write = false;
        self.write_wait.accept();
        self.retry_in = Duration::ZERO;
        self.start_write();
    }

    fn enqueue(&mut self, value: Option<T>) -> Result<(), SaveError> {
        if self.closing {
            return Err(SaveError::Closing);
        }
        if matches!(self.open_error, Some(SaveError::UnsupportedDatabaseVersion))
            || self
                .idle
                .as_ref()
                .is_some_and(|s| s.unsupported_database_version)
        {
            let error = SaveError::UnsupportedDatabaseVersion;
            if !self.has_pending_write() {
                self.rejected_write = true;
                self.view.request_state = SaveRequestState::Rejected(error.to_string());
            }
            return Err(error);
        }
        if self
            .view
            .import
            .as_ref()
            .is_some_and(|(_, status)| status.active())
        {
            return Err(SaveError::SlotBusy);
        }
        if let Some(session) = &self.idle
            && (session.read_only_reason.is_some()
                || !session.store.backend().capabilities().writable)
        {
            let error = session
                .read_only_reason
                .as_ref()
                .or_else(|| session.store.backend().write_unavailable_reason())
                .cloned()
                .unwrap_or(SaveError::PermissionDenied);
            if !self.has_pending_write() {
                self.rejected_write = true;
                self.view.request_state = SaveRequestState::Rejected(error.to_string());
            }
            return Err(error);
        }
        if self.task.is_none()
            && self.idle.is_none()
            && !self.open_error.as_ref().is_some_and(Self::retryable_open)
        {
            if let Some(error) = &self.open_error {
                self.rejected_write = true;
                self.view.request_state = SaveRequestState::Rejected(error.to_string());
                return Err(error.clone());
            }
            let message = match &self.view.status {
                SaveSlotStatus::Error(message) | SaveSlotStatus::ReadOnly(message) => {
                    message.clone()
                }
                _ => "Save storage is unavailable.".into(),
            };
            self.rejected_write = true;
            self.view.request_state = SaveRequestState::Rejected(message.clone());
            return Err(SaveError::Backend {
                location: self.config.slot.location(),
                message,
            });
        }
        self.rejected_write = false;
        self.write_wait.accept();
        self.queued = Some((value, self.view.reload_generation));
        self.view.last_quota = None;
        self.view.request_state = SaveRequestState::Accepted;
        self.start_write();
        Ok(())
    }

    fn start_write(&mut self) {
        let Some(session) = &self.idle else { return };
        if session.unsupported_database_version || session.suspended_checkpoint() {
            return;
        }
        let refresh = session.store.backend().changed() || session.refresh_import;
        let has_write = self.queued.is_some() || session.needs_retry();
        if !(self.closing && session.needs_receipt_check())
            && !refresh
            && self.queued.is_none()
            && (!has_write || !self.retry_in.is_zero())
        {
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
        if has_write && session.pending_operation().is_none() {
            if self.view.status == SaveSlotStatus::Ready {
                self.view.status = SaveSlotStatus::Saving;
            }
            self.view.request_state = SaveRequestState::Writing;
        }
        let may_write = session.has_pending_write()
            || (self.config.migration.is_some() && !session.refresh_import);
        let task = io_pool().spawn_local(async move {
            let result = session.advance(ManagedBackend::operation_id, refresh).await;
            Ok((session, result))
        });
        self.task = Some(Work {
            task,
            may_write,
            request: self.write_wait.request,
        });
    }
}

#[cfg(all(feature = "web-save", target_arch = "wasm32", target_os = "unknown"))]
/// Displays or clears a save notice through the optional browser boot HUD hook.
pub fn notify_web_save_status(message: Option<&str>) {
    let global = global();
    if let Ok(callback) = Reflect::get(&global, &JsValue::from_str("__nara_on_save_status"))
        && let Ok(callback) = callback.dyn_into::<Function>()
    {
        let message = message.map_or(JsValue::NULL, JsValue::from_str);
        let _ = callback.call1(&global, &message);
    }
}

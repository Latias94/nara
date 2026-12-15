use std::{sync::Arc, time::Duration};

use bevy_ecs::resource::Resource;
use nara_app::tasks::{Task, block_on, io_pool, poll_once};
use nara_reflect::Schema;
use web_sys::{
    js_sys::{Function, Reflect, global},
    wasm_bindgen::{JsCast, JsValue},
};

use super::{
    RETRY_INTERVAL, SaveManagerConfig, SaveRequestState, SaveSlotStatus, SaveStorageIdentity,
    StartupDeadline,
    session::{SaveView, Session},
};
use crate::{
    ResilientWebSaveBackend, SaveBackend, SaveCommitReceipt, SaveError, SaveSlotKey, SaveStore,
};

type WebSession<T> = Session<T, ResilientWebSaveBackend>;
struct Work<T> {
    task: Task<Result<WebSession<T>, SaveError>>,
    may_write: bool,
}

/// An IndexedDB slot driven by a single browser-main-thread worker at a time.
#[derive(Resource)]
pub struct WebSaveSlot<T> {
    config: SaveManagerConfig<T>,
    role: Arc<str>,
    backend_name: &'static str,
    startup: Option<StartupDeadline>,
    view: SaveView<T>,
    task: Option<Work<T>>,
    idle: Option<WebSession<T>>,
    queued: Option<(Option<T>, u64)>,
    retry_in: Duration,
    retry_open: bool,
}

impl<T: Schema + Clone> WebSaveSlot<T> {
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
            retry_open: false,
        }
    }

    fn open(
        config: SaveManagerConfig<T>,
        role: Arc<str>,
        backend: Option<ResilientWebSaveBackend>,
    ) -> Work<T> {
        let may_write = config.migration.is_some();
        let task = io_pool().spawn_local(async move {
            let backend = match backend {
                Some(backend) => backend,
                None => ResilientWebSaveBackend::open_namespace(config.namespace(), &role).await?,
            };
            let reason = backend.write_unavailable_reason().map(ToString::to_string);
            let mut session = Session::new(&config, SaveStore::with_backend(backend));
            session.set_read_only_reason(reason);
            let _ = session
                .advance(ResilientWebSaveBackend::new_operation_id, false)
                .await;
            Ok(session)
        });
        Work { task, may_write }
    }

    /// Observes completed I/O and drives retries. Drive with unscaled frame time.
    /// A startup timeout releases input while the original read continues. Queued checkpoints
    /// remain buffered until the worker obtains a valid baseline and can reconcile them.
    pub fn poll(&mut self, real_delta: Duration) {
        self.retry_in = self.retry_in.saturating_sub(real_delta);
        if let Some(work) = &mut self.task {
            let Some(result) = block_on(poll_once(&mut work.task)) else {
                if let Some(deadline) = &mut self.startup
                    && deadline.expired(real_delta)
                {
                    self.view.status = SaveSlotStatus::ReadOnly(
                        "Save storage is still loading. Saving will resume after recovery.".into(),
                    );
                    self.startup = None;
                }
                return;
            };
            self.task = None;
            self.startup = None;
            self.retry_in = RETRY_INTERVAL;
            match result {
                Ok(session) => {
                    self.backend_name = session.store.backend().backend_name();
                    let writable = session.store.backend().capabilities().writable;
                    self.view = session.view.clone();
                    if !writable && self.queued.take().is_some() {
                        let reason = match &self.view.status {
                            SaveSlotStatus::ReadOnly(msg) | SaveSlotStatus::Error(msg) => {
                                msg.clone()
                            }
                            _ => SaveError::PermissionDenied.to_string(),
                        };
                        self.view.request_state = SaveRequestState::Rejected(reason);
                    }
                    self.idle = Some(session);
                    self.retry_open = false;
                }
                Err(error) => {
                    self.retry_open = matches!(
                        error,
                        SaveError::Aborted
                            | SaveError::Blocked
                            | SaveError::InitializationTimedOut
                            | SaveError::VersionChange
                    );
                    self.view.status = SaveSlotStatus::from_error(&error);
                    if !self.retry_open {
                        // Drop queued writes when startup failed permanently so callers do not
                        // wait forever on `has_pending_write()`.
                        self.queued = None;
                        self.view.request_state = SaveRequestState::Rejected(error.to_string());
                    } else if self.queued.is_some() {
                        self.view.request_state = SaveRequestState::Retrying {
                            reason: error.to_string(),
                        };
                    }
                }
            }
        }
        if self.retry_open && self.retry_in.is_zero() {
            self.task = Some(Self::open(self.config.clone(), self.role.clone(), None));
        }
        self.start_write();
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

    fn enqueue(&mut self, value: Option<T>) -> Result<(), SaveError> {
        if self
            .idle
            .as_ref()
            .is_some_and(|session| !session.store.backend().capabilities().writable)
        {
            self.view.request_state =
                SaveRequestState::Rejected(SaveError::PermissionDenied.to_string());
            return Err(SaveError::PermissionDenied);
        }
        if self.task.is_none() && self.idle.is_none() && !self.retry_open {
            let message = match &self.view.status {
                SaveSlotStatus::Error(message) | SaveSlotStatus::ReadOnly(message) => {
                    message.clone()
                }
                _ => "Save storage is unavailable.".into(),
            };
            self.view.request_state = SaveRequestState::Rejected(message.clone());
            return Err(SaveError::Backend {
                location: self.config.slot.location(),
                message,
            });
        }
        self.queued = Some((value, self.view.reload_generation));
        self.view.request_state = SaveRequestState::Accepted;
        self.start_write();
        Ok(())
    }

    fn start_write(&mut self) {
        let Some(session) = &self.idle else { return };
        let refresh = session.store.backend().take_change_hint();
        let has_write = self.queued.is_some() || session.needs_retry();
        if !refresh && self.queued.is_none() && (!has_write || !self.retry_in.is_zero()) {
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
        if has_write {
            if self.view.status == SaveSlotStatus::Ready {
                self.view.status = SaveSlotStatus::Saving;
            }
            self.view.request_state = SaveRequestState::Writing;
        }
        let may_write = session.has_pending_write() || self.config.migration.is_some();
        let task = io_pool().spawn_local(async move {
            let _ = session
                .advance(ResilientWebSaveBackend::new_operation_id, refresh)
                .await;
            Ok(session)
        });
        self.task = Some(Work { task, may_write });
    }
}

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

use std::{
    cell::Cell,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use nara_app::{App, PluginError};
use nara_core::DocumentId;
use nara_ecs::Resource;
use send_wrapper::SendWrapper;
use web_sys::{
    BroadcastChannel, MessageEvent, StorageManager,
    js_sys::{
        Reflect,
        futures::{JsFuture, spawn_local},
    },
    wasm_bindgen::{JsCast, JsValue, closure::Closure},
};

use super::{LockedBackend, WebSaveBackendKind};
use crate::indexed_db::WebSaveLimits;
use crate::{
    IndexedDbSaveBackend, LoadedSaveSlot, SaveBackend, SaveCapabilities, SaveCommitReceipt,
    SaveCommitRequest, SaveError, SaveFuture, SaveOperationId, SaveSlotKey,
};

const CHANGE_NOTICE: &str = "nara.save.changed.v1";

/// The storage kind for the installed browser save role. The backend resource reports
/// write capability and the reason if its startup write probe failed.
#[derive(Debug, Clone, Resource)]
pub enum WebSaveStatus {
    IndexedDb,
    MemoryFallback { reason: SaveError },
}

impl WebSaveStatus {
    pub fn kind(&self) -> WebSaveBackendKind {
        match self {
            Self::IndexedDb => WebSaveBackendKind::IndexedDb,
            Self::MemoryFallback { .. } => WebSaveBackendKind::MemoryFallback,
        }
    }

    pub fn fallback_reason(&self) -> Option<&SaveError> {
        match self {
            Self::IndexedDb => None,
            Self::MemoryFallback { reason } => Some(reason),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WebSaveInstallError {
    #[error(transparent)]
    Open(#[from] SaveError),
    #[error(transparent)]
    Install(#[from] PluginError),
}

/// Probes IndexedDB and installs the backend and its status as ECS resources.
/// Call from the browser main thread before running the app. For additional roles, open
/// a `ResilientWebSaveBackend` explicitly and keep it in a game-owned resource.
pub async fn install_web_save_backend(
    app: &mut App,
    project: DocumentId,
    role: &str,
) -> Result<WebSaveStatus, WebSaveInstallError> {
    ResilientWebSaveBackend::open(project, role)
        .await?
        .install(app)
        .map_err(WebSaveInstallError::from)
}

/// Browser save storage scoped to a stable project ID and role.
///
/// Startup checks IndexedDB read and write access. Clones share the selected backend,
/// write access and limits for their lifetime. Use this resource on the browser main thread.
#[derive(Debug, Resource)]
pub struct ResilientWebSaveBackend {
    selected: LockedBackend<IndexedDbSaveBackend>,
    limits: WebSaveLimits,
    namespace: Option<Arc<str>>,
    role: Option<Arc<str>>,
    changes: Option<Arc<SendWrapper<ChangeChannel>>>,
    generation: Arc<AtomicU64>,
    seen_generation: AtomicU64,
}

impl Clone for ResilientWebSaveBackend {
    fn clone(&self) -> Self {
        Self {
            selected: self.selected.clone(),
            limits: self.limits.clone(),
            namespace: self.namespace.clone(),
            role: self.role.clone(),
            changes: self.changes.clone(),
            generation: self.generation.clone(),
            seen_generation: AtomicU64::new(self.seen_generation.load(Ordering::Relaxed)),
        }
    }
}

impl ResilientWebSaveBackend {
    /// Opens IndexedDB for the given role. Permission and quota failures during the write
    /// probe leave readable storage accessible and disable writes on the returned backend.
    /// Retry a blocked open after the other connection closes. Use `retry_access` after freeing quota.
    /// An incompatible database version or corrupt database metadata fails the open.
    pub async fn open(project: DocumentId, role: &str) -> Result<Self, SaveError> {
        Self::open_namespace(&project.to_string(), role).await
    }

    pub(crate) async fn open_namespace(namespace: &str, role: &str) -> Result<Self, SaveError> {
        let backend = IndexedDbSaveBackend::for_namespace(namespace, role)?
            .probe()
            .await?;
        if backend.capabilities().writable {
            request_persistence();
        }
        let generation = Arc::new(AtomicU64::default());
        let changes =
            ChangeChannel::open(&format!("nara.save.{namespace}:{role}"), generation.clone())
                .map(|channel| Arc::new(SendWrapper::new(channel)));
        Ok(Self {
            limits: backend.limits.clone(),
            selected: LockedBackend::IndexedDb(backend),
            namespace: Some(Arc::from(namespace)),
            role: Some(Arc::from(role)),
            changes,
            generation,
            seen_generation: AtomicU64::default(),
        })
    }

    /// Retain the selected database, limits, namespace and change channel across a retry.
    pub async fn retry_access(&mut self) -> Result<(), SaveError> {
        let LockedBackend::IndexedDb(db) = &mut self.selected else {
            return Err(SaveError::PermissionDenied);
        };
        db.retry_access().await?;
        request_persistence();
        Ok(())
    }

    /// Creates an empty, session-only store by explicit host choice. The host supplies the
    /// reason, which is available through `fallback_reason`. Managed slots bind their clones
    /// to the configured namespace and role. Direct access stays in a separate, unbound store.
    #[must_use]
    pub fn memory_fallback(reason: SaveError) -> Self {
        Self {
            selected: LockedBackend::memory_fallback(reason),
            limits: WebSaveLimits::default(),
            namespace: None,
            role: None,
            changes: None,
            generation: Arc::new(AtomicU64::default()),
            seen_generation: AtomicU64::default(),
        }
    }

    pub(crate) fn bind_fallback(
        mut self,
        namespace: Arc<str>,
        role: Arc<str>,
    ) -> Result<Self, SaveError> {
        if let LockedBackend::MemoryFallback { backend, .. } = &mut self.selected {
            SaveSlotKey::validate_component(&role)?;
            backend.bind_coordinates(namespace.clone(), role.clone());
            self.namespace = Some(namespace);
            self.role = Some(role);
        }
        Ok(self)
    }

    /// The project or application namespace this backend is bound to, if any.
    pub fn namespace(&self) -> Option<&str> {
        self.namespace.as_deref()
    }

    /// The storage role this backend is bound to, if any.
    pub fn role(&self) -> Option<&str> {
        self.role.as_deref()
    }

    /// Installs this backend and its status as resources before the app runs.
    pub fn install(self, app: &mut App) -> Result<WebSaveStatus, PluginError> {
        let status = self.status();
        let world = app.world_mut()?;
        world.insert_resource(self);
        world.insert_resource(status.clone());
        Ok(status)
    }

    pub fn kind(&self) -> WebSaveBackendKind {
        self.selected.kind()
    }

    pub fn fallback_reason(&self) -> Option<&SaveError> {
        self.selected.fallback_reason()
    }

    /// The typed cause when IndexedDB is readable but the startup probe could not write.
    pub fn write_unavailable_reason(&self) -> Option<&SaveError> {
        match &self.selected {
            LockedBackend::IndexedDb(backend) => backend.write_unavailable_reason(),
            LockedBackend::MemoryFallback { .. } => None,
        }
    }

    pub fn status(&self) -> WebSaveStatus {
        self.fallback_reason()
            .map_or(WebSaveStatus::IndexedDb, |reason| {
                WebSaveStatus::MemoryFallback {
                    reason: reason.clone(),
                }
            })
    }

    /// Observes a coalesced reread hint independently for each clone. Reload the relevant
    /// slots to obtain their revisions. A browser without BroadcastChannel can still save.
    pub fn take_change_hint(&self) -> bool {
        let generation = self.generation.load(Ordering::Relaxed);
        self.seen_generation.swap(generation, Ordering::Relaxed) != generation
    }

    // Memory handles share records but have per-handle limits. Snapshot the shared
    // policy once per operation, without holding a lock across user codecs or I/O.
    fn fallback_snapshot(&self, backend: &crate::MemorySaveBackend) -> crate::MemorySaveBackend {
        let mut snapshot = backend.clone();
        snapshot.set_limits(self.limits.get());
        snapshot
    }

    pub fn new_operation_id(&self) -> Result<SaveOperationId, SaveError> {
        self.selected
            .new_operation_id(IndexedDbSaveBackend::new_operation_id)
    }
}

impl SaveBackend for ResilientWebSaveBackend {
    fn set_limits(&mut self, limits: crate::SaveLimits) {
        self.limits.set(limits);
    }

    fn backend_name(&self) -> &'static str {
        match self.kind() {
            WebSaveBackendKind::IndexedDb => "indexeddb",
            WebSaveBackendKind::MemoryFallback => "memory-fallback",
        }
    }

    fn capabilities(&self) -> SaveCapabilities {
        self.selected.backend().capabilities()
    }

    fn load_slot<'a>(
        &'a self,
        key: &'a SaveSlotKey,
    ) -> SaveFuture<'a, Result<Option<LoadedSaveSlot>, SaveError>> {
        match &self.selected {
            LockedBackend::IndexedDb(backend) => backend.load_slot(key),
            LockedBackend::MemoryFallback { backend, .. } => {
                Box::pin(async move { self.fallback_snapshot(backend).load_slot(key).await })
            }
        }
    }

    fn commit(
        &self,
        request: SaveCommitRequest,
    ) -> SaveFuture<'_, Result<SaveCommitReceipt, SaveError>> {
        match &self.selected {
            LockedBackend::IndexedDb(backend) => {
                let generation = self.generation.clone();
                let changes = self.changes.clone();
                let on_commit = Box::new(move || {
                    generation.fetch_add(1, Ordering::Relaxed);
                    if let Some(changes) = changes {
                        let _ = changes
                            .channel
                            .post_message(&JsValue::from_str(CHANGE_NOTICE));
                    }
                });
                backend.commit_notifying(request, Some(on_commit))
            }
            LockedBackend::MemoryFallback { backend, .. } => Box::pin(async move {
                let receipt = self.fallback_snapshot(backend).commit(request).await?;
                self.generation.fetch_add(1, Ordering::Relaxed);
                Ok(receipt)
            }),
        }
    }

    fn inspect_operation<'a>(
        &'a self,
        key: &'a SaveSlotKey,
        operation_id: SaveOperationId,
    ) -> SaveFuture<'a, Result<Option<SaveCommitReceipt>, SaveError>> {
        self.selected.backend().inspect_operation(key, operation_id)
    }
}

#[derive(Debug)]
struct ChangeChannel {
    channel: BroadcastChannel,
    _listener: Closure<dyn FnMut(MessageEvent)>,
}

impl ChangeChannel {
    fn open(name: &str, generation: Arc<AtomicU64>) -> Option<Self> {
        let channel = BroadcastChannel::new(name).ok()?;
        let listener = Closure::<dyn FnMut(MessageEvent)>::own_assert_unwind_safe(
            move |event: MessageEvent| {
                if event.data().as_string().as_deref() == Some(CHANGE_NOTICE) {
                    generation.fetch_add(1, Ordering::Relaxed);
                }
            },
        );
        channel.set_onmessage(Some(listener.as_ref().unchecked_ref()));
        Some(Self {
            channel,
            _listener: listener,
        })
    }
}

impl Drop for ChangeChannel {
    fn drop(&mut self) {
        self.channel.set_onmessage(None);
        self.channel.close();
    }
}

fn request_persistence() {
    thread_local! {
        static REQUESTED: Cell<bool> = const { Cell::new(false) };
    }
    if REQUESTED.with(|requested| requested.replace(true)) {
        return;
    }
    if let Some(window) = web_sys::window()
        && let Ok(storage) =
            Reflect::get(window.navigator().as_ref(), &JsValue::from_str("storage"))
        && let Ok(storage) = storage.dyn_into::<StorageManager>()
        && let Ok(promise) = storage.persist()
    {
        spawn_local(async move {
            let _ = JsFuture::from(promise).await;
        });
    }
}

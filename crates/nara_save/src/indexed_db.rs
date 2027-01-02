use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    future::{Future, poll_fn},
    pin::pin,
    rc::{Rc, Weak},
    sync::{Arc, Mutex},
    task::{Poll, Waker},
};

use nara_core::DocumentId;
use web_sys::{
    DomException, Event, EventTarget, IdbDatabase, IdbObjectStore, IdbOpenDbRequest, IdbRequest,
    IdbTransaction, IdbTransactionMode, Window,
    js_sys::{Function, Object, Reflect, Uint8Array, futures::spawn_local},
    wasm_bindgen::{JsCast, JsValue, closure::Closure},
};

use super::{
    LoadedSaveSlot, SaveBackend, SaveCapabilities, SaveCommitReceipt, SaveCommitRequest,
    SaveDurability, SaveError, SaveFuture, SaveLocation, SaveOperationId, SavePersistence,
    SaveSlotKey, SaveSlotRecord,
};

#[cfg(test)]
#[path = "resilient_web/browser_tests.rs"]
pub(crate) mod browser_tests;

const STORE: &str = "slots";
const INCARNATION_KEY: &str = "@incarnation";
const PROBE_KEY: &str = "@probe";
const DB_VERSION: u32 = 1;
const PROBE_TIMEOUT_MS: i32 = 5_000;

#[derive(Debug, Clone, Default)]
pub(super) struct WebSaveLimits(Arc<Mutex<crate::SaveLimits>>);

impl WebSaveLimits {
    pub(super) fn get(&self) -> crate::SaveLimits {
        *self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn set(&self, limits: crate::SaveLimits) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = limits.bounded();
    }
}

// IndexedDB reports no byte counts for quota errors. Stable references let callers
// retain a borrowed diagnostic even while another handle retries the write probe.
fn write_failure(error: &SaveError) -> Option<&'static SaveError> {
    match error {
        SaveError::PermissionDenied => Some(&SaveError::PermissionDenied),
        SaveError::UnsupportedDatabaseVersion => Some(&SaveError::UnsupportedDatabaseVersion),
        SaveError::QuotaExceeded { .. } => Some(&SaveError::QuotaExceeded {
            required_bytes: None,
            available_bytes: None,
        }),
        _ => None,
    }
}

#[derive(Debug, Default)]
struct WriteAccessState {
    failure: Option<&'static SaveError>,
    epoch: u64,
}

/// Transactional browser storage scoped to an application or project namespace and role.
///
/// Clones share write access and size limits. Each operation snapshots its limits before I/O.
/// A completed transaction does not prove cross-session persistence. Browsers can give an
/// embedded game transient or partitioned storage, so the default capability is `Unknown`.
#[derive(Debug, Clone)]
pub struct IndexedDbSaveBackend {
    pub(super) limits: WebSaveLimits,
    database: String,
    namespace: String,
    role: SaveSlotKey,
    persistence: SavePersistence,
    write_unavailable: Arc<Mutex<WriteAccessState>>,
}

impl IndexedDbSaveBackend {
    pub fn new(project: DocumentId, role: &str) -> Result<Self, SaveError> {
        Self::for_namespace(&project.to_string(), role)
    }

    pub(super) fn for_namespace(namespace: &str, role: &str) -> Result<Self, SaveError> {
        Ok(Self {
            limits: WebSaveLimits::default(),
            database: format!("nara.save.{namespace}"),
            namespace: namespace.to_owned(),
            role: SaveSlotKey::component(role)?,
            persistence: SavePersistence::Unknown,
            write_unavailable: Arc::default(),
        })
    }

    /// Marks storage as ephemeral when the host knows the browsing context is transient.
    #[must_use]
    pub fn with_ephemeral_storage(mut self) -> Self {
        self.persistence = SavePersistence::Ephemeral;
        self
    }

    pub fn new_operation_id(&self) -> Result<SaveOperationId, SaveError> {
        let location = self.location();
        random_bytes(&location).map(|bytes| SaveOperationId(u128::from_le_bytes(bytes)))
    }

    pub(super) async fn probe(self) -> Result<Self, SaveError> {
        self.refresh_access().await?;
        Ok(self)
    }

    async fn refresh_access(&self) -> Result<(), SaveError> {
        let start_epoch = self
            .write_unavailable
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .epoch;
        let location = self.location();
        let deadline = ProbeDeadline::start(web_sys::window().ok_or(SaveError::PermissionDenied)?)
            .map_err(|error| js_error(&location, error))?;
        let reason = {
            let mut probe = pin!(self.probe_access(location));
            let mut expired = pin!(deadline.expired.wait());
            poll_fn(|context| match probe.as_mut().poll(context) {
                Poll::Ready(result) => Poll::Ready(result),
                Poll::Pending => expired
                    .as_mut()
                    .poll(context)
                    .map(|()| Err(SaveError::InitializationTimedOut)),
            })
            .await?
        };
        self.update_access_after_probe(start_epoch, reason.as_ref().and_then(write_failure));
        Ok(())
    }

    pub async fn retry_access(&mut self) -> Result<(), SaveError> {
        if let Some(reason) = self.write_unavailable_reason()
            && !matches!(reason, SaveError::QuotaExceeded { .. })
        {
            return Err(reason.clone());
        }
        self.refresh_access()
            .await
            .inspect_err(|error| self.latch_failure(error))?;
        self.write_unavailable_reason().cloned().map_or(Ok(()), Err)
    }

    fn latch_failure(&self, error: &SaveError) {
        if let Some(reason) = write_failure(error) {
            let mut state = self
                .write_unavailable
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if matches!(state.failure, None | Some(SaveError::QuotaExceeded { .. })) {
                state.failure = Some(reason);
                state.epoch = state.epoch.wrapping_add(1);
            }
        }
    }

    fn update_access_after_probe(&self, start_epoch: u64, failure: Option<&'static SaveError>) {
        let mut state = self
            .write_unavailable
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // A concurrent operation may have latched a failure (including a fresh
        // QuotaExceeded or a permanent error) while this probe was in flight.
        if !matches!(state.failure, None | Some(SaveError::QuotaExceeded { .. })) {
            return;
        }
        let permanent = failure.is_some_and(|e| !matches!(e, SaveError::QuotaExceeded { .. }));
        if state.epoch == start_epoch || permanent {
            state.failure = failure;
            state.epoch = state.epoch.wrapping_add(1);
        }
    }

    async fn probe_access(&self, location: SaveLocation) -> Result<Option<SaveError>, SaveError> {
        let limits = self.limits.get();
        let database = open_database(&self.database, DB_VERSION, &location).await?;
        self.transact_open(
            database.clone(),
            PROBE_KEY,
            Transaction::Read,
            limits,
            |_, _, _, _| Ok(()),
        )
        .await?;

        let write = async {
            self.new_operation_id()?;
            self.transact_open(
                database,
                PROBE_KEY,
                Transaction::Probe,
                limits,
                move |store, _, _, _| {
                    let key = JsValue::from_str(PROBE_KEY);
                    store
                        .put_with_key(&JsValue::TRUE, &key)
                        .and_then(|_| store.delete(&key))
                        .map_err(|error| js_error(&location, error))?;
                    Ok(())
                },
            )
            .await
        }
        .await;
        match write {
            Ok(()) => Ok(None),
            Err(error @ (SaveError::PermissionDenied | SaveError::QuotaExceeded { .. })) => {
                Ok(Some(error))
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn coordinates(&self) -> (&str, &str) {
        (&self.namespace, self.role.as_str())
    }

    pub(super) fn write_unavailable_reason(&self) -> Option<&SaveError> {
        self.write_unavailable
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .failure
    }

    fn location(&self) -> SaveLocation {
        SaveLocation::Slot(self.database.clone())
    }

    fn slot_name(&self, key: &SaveSlotKey) -> String {
        format!("{}:{}", self.role.as_str(), key.as_str())
    }

    async fn transact<T: 'static>(
        &self,
        slot_name: &str,
        mode: Transaction,
        limits: crate::SaveLimits,
        visit: impl FnOnce(
            &IdbObjectStore,
            Option<SaveSlotRecord>,
            u64,
            SaveDurability,
        ) -> Result<T, SaveError>
        + 'static,
    ) -> Result<T, SaveError> {
        let database = open_database(&self.database, DB_VERSION, &self.location()).await?;
        self.transact_open(database, slot_name, mode, limits, visit)
            .await
    }

    async fn transact_open<T: 'static>(
        &self,
        database: Rc<Database>,
        slot_name: &str,
        mode: Transaction,
        limits: crate::SaveLimits,
        visit: impl FnOnce(
            &IdbObjectStore,
            Option<SaveSlotRecord>,
            u64,
            SaveDurability,
        ) -> Result<T, SaveError>
        + 'static,
    ) -> Result<T, SaveError> {
        let writable = !matches!(mode, Transaction::Read);
        let (operation_id, on_commit) = match mode {
            Transaction::Commit {
                operation_id,
                on_commit,
            } => (Some(operation_id), on_commit),
            Transaction::Read | Transaction::Probe => (None, None),
        };
        let notify_on_commit = on_commit.is_some();
        let location = self.location();
        let transaction = open_transaction(&database.0, writable)
            .map_err(|error| store_error(&location, error))?;
        let durability = transaction_durability(&transaction);
        let store = transaction
            .object_store(STORE)
            .map_err(|error| store_error(&location, error))?;
        let incarnation = store
            .get(&JsValue::from_str(INCARNATION_KEY))
            .map_err(|error| js_error(&location, error))?;
        let slot = store
            .get(&JsValue::from_str(slot_name))
            .map_err(|error| js_error(&location, error))?;

        let completion = Rc::new(Completion::default());
        let outcome = Rc::new(RefCell::new(None));
        let version_changed = Rc::new(Cell::new(false));
        let slot_location = SaveLocation::Slot(format!("{}/{slot_name}", self.database));

        let handlers = [
            Listener::new(&slot, "success", {
                let transaction = transaction.clone();
                let slot = slot.clone();
                let outcome = outcome.clone();
                let mut visit = Some(visit);
                move |_| {
                    let Some(visit) = visit.take() else {
                        return;
                    };
                    let result = read_record(&incarnation, &slot, &slot_location, limits).and_then(
                        |(incarnation, record)| visit(&store, record, incarnation, durability),
                    );
                    let failed = result.is_err();
                    *outcome.borrow_mut() = Some(result);
                    if failed {
                        let _ = transaction.abort();
                    }
                }
            })?,
            Listener::new(&transaction, "complete", {
                let completion = completion.clone();
                let outcome = outcome.clone();
                let mut on_commit = on_commit;
                move |_| {
                    let result = outcome
                        .borrow_mut()
                        .take()
                        .unwrap_or_else(|| Err(unknown_outcome(operation_id)));
                    if result.is_ok()
                        && let Some(notify) = on_commit.take()
                    {
                        notify();
                    }
                    completion.finish(result);
                }
            })?,
            Listener::new(&transaction, "abort", {
                let completion = completion.clone();
                let transaction = transaction.clone();
                let version_changed = version_changed.clone();
                move |_| {
                    let error = outcome
                        .borrow_mut()
                        .take()
                        .and_then(Result::err)
                        .or_else(|| version_changed.get().then_some(SaveError::VersionChange))
                        .or_else(|| {
                            transaction
                                .error()
                                .map(|error| js_error(&location, error.into()))
                        })
                        .unwrap_or(SaveError::Aborted);
                    completion.finish(Err(error));
                }
            })?,
            Listener::new(&database.0, "versionchange", {
                let transaction = transaction.clone();
                let database = database.0.clone();
                move |_| {
                    version_changed.set(true);
                    database.close();
                    let _ = transaction.abort();
                }
            })?,
            Listener::new(&database.0, "close", {
                let completion = completion.clone();
                move |_| completion.finish(Err(unknown_outcome(operation_id)))
            })?,
        ];
        if notify_on_commit {
            // Once a browser transaction is active, it can commit after its caller stops
            // waiting. The transaction task holds the completion listener through that event.
            let result = Rc::new(Completion::default());
            let target = result.clone();
            spawn_local(async move {
                let _transaction = (database, handlers);
                target.finish(completion.wait().await);
            });
            result.wait().await
        } else {
            let _handlers = handlers;
            completion.wait().await
        }
    }

    pub(super) fn commit_notifying(
        &self,
        request: SaveCommitRequest,
        on_commit: Option<Box<dyn FnOnce()>>,
    ) -> SaveFuture<'_, Result<SaveCommitReceipt, SaveError>> {
        Box::pin(async move {
            if let Some(reason) = self.write_unavailable_reason() {
                return Err(reason.clone());
            }
            let operation = request.operation_id;
            let limits = self.limits.get();
            let prepared = request.prepare_for(limits)?;
            let slot_name = self.slot_name(prepared.key());
            let slot = JsValue::from_str(&slot_name);
            let location = prepared.key().location();
            let verified = if prepared.may_rotate_primary() {
                self.transact(&slot_name, Transaction::Read, limits, |_, record, _, _| {
                    Ok(record)
                })
                .await
                .inspect_err(|error| self.latch_failure(error))?
                .as_ref()
                .map(|record| prepared.verify_previous(record))
                .transpose()?
                .flatten()
            } else {
                None
            };
            self.transact(
                &slot_name,
                Transaction::Commit {
                    operation_id: operation,
                    on_commit,
                },
                limits,
                move |store, mut record, incarnation, durability| {
                    let receipt = SaveSlotRecord::apply_verified(
                        &mut record,
                        incarnation,
                        prepared,
                        durability,
                        verified,
                    )?;
                    let encoded = record.ok_or(SaveError::Aborted)?.encode();
                    let bytes = Uint8Array::from(encoded.as_slice());
                    store
                        .put_with_key(&bytes, &slot)
                        .map_err(|error| js_error(&location, error))?;
                    Ok(receipt)
                },
            )
            .await
            .inspect_err(|error| self.latch_failure(error))
        })
    }
}

enum Transaction {
    Read,
    Probe,
    Commit {
        operation_id: SaveOperationId,
        on_commit: Option<Box<dyn FnOnce()>>,
    },
}

struct ProbeDeadline {
    window: Window,
    handle: i32,
    expired: Rc<Completion<()>>,
    _listener: Closure<dyn FnMut()>,
}

impl ProbeDeadline {
    fn start(window: Window) -> Result<Self, JsValue> {
        let expired = Rc::new(Completion::default());
        let listener = Closure::<dyn FnMut()>::own_assert_unwind_safe({
            let expired = expired.clone();
            move || expired.finish(())
        });
        let handle = window.set_timeout_with_callback_and_timeout_and_arguments_0(
            listener.as_ref().unchecked_ref(),
            PROBE_TIMEOUT_MS,
        )?;
        Ok(Self {
            window,
            handle,
            expired,
            _listener: listener,
        })
    }
}

impl Drop for ProbeDeadline {
    fn drop(&mut self) {
        self.window.clear_timeout_with_handle(self.handle);
    }
}

impl SaveBackend for IndexedDbSaveBackend {
    fn set_limits(&mut self, limits: crate::SaveLimits) {
        self.limits.set(limits);
    }
    fn backend_name(&self) -> &'static str {
        "indexeddb"
    }

    fn capabilities(&self) -> SaveCapabilities {
        SaveCapabilities {
            writable: self.write_unavailable_reason().is_none(),
            durability: SaveDurability::Unknown,
            cross_session_persistence: self.persistence,
        }
    }

    fn load_slot<'a>(
        &'a self,
        key: &'a SaveSlotKey,
    ) -> SaveFuture<'a, Result<Option<LoadedSaveSlot>, SaveError>> {
        Box::pin(async move {
            let location = key.location();
            let capabilities = self.capabilities();
            let limits = self.limits.get();
            self.transact(
                &self.slot_name(key),
                Transaction::Read,
                limits,
                move |_, record, incarnation, _| {
                    Ok(Some(match record {
                        Some(record) => record
                            .into_loaded(capabilities, location)
                            .with_limits(limits),
                        None => LoadedSaveSlot::empty(incarnation, capabilities, location),
                    }))
                },
            )
            .await
        })
    }

    fn commit(
        &self,
        request: SaveCommitRequest,
    ) -> SaveFuture<'_, Result<SaveCommitReceipt, SaveError>> {
        self.commit_notifying(request, None)
    }

    fn inspect_operation<'a>(
        &'a self,
        key: &'a SaveSlotKey,
        operation_id: SaveOperationId,
    ) -> SaveFuture<'a, Result<Option<SaveCommitReceipt>, SaveError>> {
        Box::pin(async move {
            self.transact(
                &self.slot_name(key),
                Transaction::Read,
                self.limits.get(),
                move |_, record, _, _| {
                    Ok(record.and_then(|record| record.inspect_operation(operation_id)))
                },
            )
            .await
        })
    }
}

fn read_record(
    incarnation: &IdbRequest,
    slot: &IdbRequest,
    location: &SaveLocation,
    limits: crate::SaveLimits,
) -> Result<(u64, Option<SaveSlotRecord>), SaveError> {
    let incarnation = incarnation
        .result()
        .map_err(|error| js_error(location, error))?;
    let bytes = incarnation
        .dyn_into::<Uint8Array>()
        .ok()
        .filter(|bytes| bytes.length() == 8)
        .ok_or_else(|| corrupt(location, "invalid database incarnation"))?;
    let mut incarnation = [0; 8];
    bytes.copy_to(&mut incarnation);
    let incarnation = u64::from_le_bytes(incarnation);

    let value = slot.result().map_err(|error| js_error(location, error))?;
    if value.is_undefined() {
        return Ok((incarnation, None));
    }
    let bytes = value
        .dyn_into::<Uint8Array>()
        .map_err(|_| corrupt(location, "invalid IndexedDB slot record"))?;
    if bytes.length() as usize > SaveSlotRecord::max_encoded_bytes(limits) {
        return Err(SaveError::ContainerTooLarge(location.clone()));
    }
    let record = SaveSlotRecord::decode_with_limits(&bytes.to_vec(), location.clone(), limits)?;
    if record.revision().incarnation != incarnation {
        return Err(corrupt(
            location,
            "slot belongs to a different database incarnation",
        ));
    }
    Ok((incarnation, Some(record)))
}

fn open_transaction(database: &IdbDatabase, write: bool) -> Result<IdbTransaction, JsValue> {
    if !write {
        return database.transaction_with_str_and_mode(STORE, IdbTransactionMode::Readonly);
    }
    let transaction: Function =
        Reflect::get(database, &JsValue::from_str("transaction"))?.dyn_into()?;
    let options = Object::new();
    Reflect::set(
        &options,
        &JsValue::from_str("durability"),
        &JsValue::from_str("strict"),
    )?;
    transaction
        .call3(
            database,
            &JsValue::from_str(STORE),
            &JsValue::from_str("readwrite"),
            &options,
        )?
        .dyn_into()
}

fn transaction_durability(transaction: &IdbTransaction) -> SaveDurability {
    match Reflect::get(transaction, &JsValue::from_str("durability"))
        .ok()
        .and_then(|value| value.as_string())
        .as_deref()
    {
        Some("strict") => SaveDurability::Strict,
        Some("relaxed") => SaveDurability::Relaxed,
        _ => SaveDurability::Unknown,
    }
}

fn unknown_outcome(operation_id: Option<SaveOperationId>) -> SaveError {
    operation_id.map_or(SaveError::Aborted, |operation_id| {
        SaveError::Indeterminate { operation_id }
    })
}

struct Database(IdbDatabase);

impl Drop for Database {
    fn drop(&mut self) {
        self.0.close();
    }
}

type OpenResult = Result<Rc<Database>, SaveError>;
type OpenKey = (String, u32);

thread_local! {
    static OPENING: RefCell<HashMap<OpenKey, Rc<PendingOpen>>> = RefCell::default();
}

async fn open_database(name: &str, version: u32, location: &SaveLocation) -> OpenResult {
    let key = (name.to_owned(), version);
    let pending = OPENING.with_borrow(|opening| opening.get(&key).cloned());
    let pending = match pending {
        Some(pending) => pending,
        None => {
            let pending = Rc::new(start_open(&key, location)?);
            OPENING.with_borrow_mut(|opening| opening.insert(key, pending.clone()));
            pending
        }
    };
    if pending.blocked.get() {
        return Err(SaveError::Blocked);
    }
    let completion = Rc::new(Completion::default());
    pending
        .waiters
        .borrow_mut()
        .retain(|waiter| waiter.strong_count() != 0);
    pending
        .waiters
        .borrow_mut()
        .push(Rc::downgrade(&completion));
    drop(pending);
    completion.wait().await
}

fn start_open(key: &OpenKey, location: &SaveLocation) -> Result<PendingOpen, SaveError> {
    let factory = web_sys::window()
        .ok_or(SaveError::PermissionDenied)?
        .indexed_db()
        .map_err(|error| js_error(location, error))?
        .ok_or(SaveError::PermissionDenied)?;
    let request = factory
        .open_with_u32(&key.0, key.1)
        .map_err(|error| js_error(location, error))?;
    let upgrade_error = Rc::new(RefCell::new(None));
    let listeners = [
        Listener::new(&request, "error", {
            let key = key.clone();
            let upgrade_error = upgrade_error.clone();
            let request = request.clone();
            let location = location.clone();
            move |_| {
                let error = upgrade_error
                    .borrow_mut()
                    .take()
                    .or_else(|| match request.error() {
                        Ok(Some(error)) => Some(js_error(&location, error.into())),
                        Err(error) => Some(js_error(&location, error)),
                        Ok(None) => None,
                    });
                finish_open(&key, Err(error.unwrap_or(SaveError::Aborted)));
            }
        })?,
        Listener::new(&request, "blocked", {
            let key = key.clone();
            move |_| {
                if let Some(pending) = OPENING.with_borrow(|opening| opening.get(&key).cloned()) {
                    pending.blocked.set(true);
                    pending.notify(Err(SaveError::Blocked));
                }
            }
        })?,
        Listener::new(&request, "upgradeneeded", {
            let location = location.clone();
            let mut abort_listener = None;
            move |event| {
                let Some(request) = event_open_request(&event) else {
                    return;
                };
                let Some(transaction) = request.transaction() else {
                    upgrade_error.replace(Some(SaveError::Aborted));
                    return;
                };
                let result = upgrade_database(&event, &request, &location).and_then(|()| {
                    Listener::new(&transaction, "abort", {
                        let transaction = transaction.clone();
                        let location = location.clone();
                        let upgrade_error = upgrade_error.clone();
                        move |_| {
                            if let Some(error) = transaction.error() {
                                upgrade_error.replace(Some(js_error(&location, error.into())));
                            }
                        }
                    })
                });
                match result {
                    Ok(listener) => {
                        let _ = abort_listener.insert(listener);
                    }
                    Err(error) => {
                        *upgrade_error.borrow_mut() = Some(error);
                        let _ = transaction.abort();
                    }
                }
            }
        })?,
        Listener::new(&request, "success", {
            let key = key.clone();
            let location = location.clone();
            move |event| {
                let database = event_open_request(&event)
                    .ok_or(SaveError::Aborted)
                    .and_then(|request| database_result(&request, &location))
                    .map(|database| Rc::new(Database(database)));
                finish_open(&key, database);
            }
        })?,
    ];
    Ok(PendingOpen {
        blocked: Cell::new(false),
        waiters: RefCell::default(),
        _listeners: listeners,
    })
}

fn finish_open(key: &OpenKey, result: OpenResult) {
    if let Some(pending) = OPENING.with_borrow_mut(|opening| opening.remove(key)) {
        pending.notify(result);
    }
}

fn event_open_request(event: &Event) -> Option<IdbOpenDbRequest> {
    event.target()?.dyn_into().ok()
}

fn database_result(
    request: &IdbOpenDbRequest,
    location: &SaveLocation,
) -> Result<IdbDatabase, SaveError> {
    request
        .result()
        .and_then(JsCast::dyn_into)
        .map_err(|error| js_error(location, error))
}

/// Version 1 establishes the store and incarnation. Later upgrades retain both.
fn upgrade_database(
    event: &Event,
    request: &IdbOpenDbRequest,
    location: &SaveLocation,
) -> Result<(), SaveError> {
    let old_version = Reflect::get(event, &JsValue::from_str("oldVersion"))
        .map_err(|error| js_error(location, error))?
        .as_f64()
        .ok_or_else(|| corrupt(location, "missing IndexedDB upgrade version"))?;

    if old_version == 0.0 {
        initialize_database(request, location)?;
    }
    Ok(())
}

fn initialize_database(
    request: &IdbOpenDbRequest,
    location: &SaveLocation,
) -> Result<(), SaveError> {
    let incarnation: [u8; 8] = random_bytes(location)?;
    let store = database_result(request, location)?
        .create_object_store(STORE)
        .map_err(|error| js_error(location, error))?;
    store
        .put_with_key(
            &Uint8Array::from(incarnation.as_slice()),
            &JsValue::from_str(INCARNATION_KEY),
        )
        .map_err(|error| js_error(location, error))?;
    Ok(())
}

pub(super) fn random_bytes<const SIZE: usize>(
    location: &SaveLocation,
) -> Result<[u8; SIZE], SaveError> {
    let mut bytes = [0; SIZE];
    web_sys::window()
        .ok_or(SaveError::PermissionDenied)?
        .crypto()
        .and_then(|crypto| crypto.get_random_values_with_u8_array(&mut bytes))
        .map_err(|error| js_error(location, error))?;
    Ok(bytes)
}

struct Listener {
    target: EventTarget,
    name: &'static str,
    handler: Closure<dyn FnMut(Event)>,
}

impl Listener {
    fn new(
        target: &EventTarget,
        name: &'static str,
        handler: impl FnMut(Event) + 'static,
    ) -> Result<Self, SaveError> {
        let handler = Closure::wrap(Box::new(handler) as Box<dyn FnMut(Event)>);
        target
            .add_event_listener_with_callback(name, handler.as_ref().unchecked_ref())
            .map_err(|error| js_error(&SaveLocation::Slot(STORE.into()), error))?;
        Ok(Self {
            target: target.clone(),
            name,
            handler,
        })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self
            .target
            .remove_event_listener_with_callback(self.name, self.handler.as_ref().unchecked_ref());
    }
}

/// An open request cannot be cancelled. Keep its upgrade and late-close handlers attached
/// when the future drops early, including when another connection blocks the request.
struct PendingOpen {
    blocked: Cell<bool>,
    waiters: RefCell<Vec<Weak<Completion<OpenResult>>>>,
    _listeners: [Listener; 4],
}

impl PendingOpen {
    fn notify(&self, result: OpenResult) {
        let waiters = self.waiters.take();
        for waiter in waiters.into_iter().filter_map(|waiter| waiter.upgrade()) {
            waiter.finish(result.clone());
        }
    }
}

struct Completion<T> {
    finished: Cell<bool>,
    value: RefCell<Option<T>>,
    waker: RefCell<Option<Waker>>,
}

impl<T> Default for Completion<T> {
    fn default() -> Self {
        Self {
            finished: Cell::new(false),
            value: RefCell::new(None),
            waker: RefCell::new(None),
        }
    }
}

impl<T> Completion<T> {
    fn finish(&self, value: T) {
        if !self.finished.replace(true) {
            self.value.replace(Some(value));
            if let Some(waker) = self.waker.take() {
                waker.wake();
            }
        }
    }

    async fn wait(&self) -> T {
        poll_fn(|context| match self.value.take() {
            Some(value) => Poll::Ready(value),
            None => {
                self.waker.replace(Some(context.waker().clone()));
                Poll::Pending
            }
        })
        .await
    }
}

fn corrupt(location: &SaveLocation, reason: &'static str) -> SaveError {
    SaveError::Corrupt {
        path: location.clone(),
        reason,
    }
}

fn store_error(location: &SaveLocation, error: JsValue) -> SaveError {
    if error
        .dyn_ref::<DomException>()
        .is_some_and(|exception| exception.name() == "NotFoundError")
    {
        return corrupt(location, "missing IndexedDB slots store");
    }
    js_error(location, error)
}

fn js_error(location: &SaveLocation, error: JsValue) -> SaveError {
    let exception = error.dyn_ref::<DomException>();
    match exception.map(DomException::name).as_deref() {
        Some("QuotaExceededError") => SaveError::QuotaExceeded {
            required_bytes: None,
            available_bytes: None,
        },
        Some("SecurityError" | "NotAllowedError" | "ReadOnlyError") => SaveError::PermissionDenied,
        Some("AbortError" | "InvalidStateError") => SaveError::Aborted,
        Some("VersionError") => SaveError::UnsupportedDatabaseVersion,
        _ => SaveError::Backend {
            location: location.clone(),
            message: exception.map_or_else(|| format!("{error:?}"), DomException::message),
        },
    }
}

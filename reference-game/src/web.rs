use std::sync::{Arc, Mutex};

use nara::{
    ecs::bevy_ecs::error::Result as SystemResult,
    prelude::{App, First, PluginError, Resource, Schema, World},
    save::{
        IndexedDbSaveBackend, LoadedSave, LoadedSaveSlot, SaveBackend, SaveCommitReceipt,
        SaveCommitRequest, SaveError, SaveOperationId, SaveRevision, SaveSlotKey,
    },
    tasks::io_pool,
};

use crate::campaign::{Campaign, PROGRESS_SLOT, SaveSnapshot};

const PROJECT_ID: &str = "93ed26c5-a753-4c36-a39f-a17f33201102";

type RestoredSlots = (Option<WebSaveStore>, Option<WebSaveStore>);

#[derive(Resource)]
pub(super) struct PendingSaves(Arc<Mutex<Option<RestoredSlots>>>);

pub(super) fn restore_saves(app: &mut App) -> Result<(), PluginError> {
    let restored = Arc::new(Mutex::new(None));
    app.insert_resource(PendingSaves(restored.clone()))?;
    app.add_systems(First, apply_restored_saves)?;
    io_pool()
        .spawn_local(async move {
            let progress = open_slot("campaign", PROGRESS_SLOT).await;
            let settings = open_slot("settings", "settings").await;
            if let Ok(mut restored) = restored.lock() {
                *restored = Some((progress, settings));
            }
        })
        .detach();
    Ok(())
}

async fn open_slot(role: &str, slot: &str) -> Option<WebSaveStore> {
    match WebSaveStore::open(role, slot).await {
        Ok(store) => Some(store),
        Err(error) => {
            eprintln!("Night Relay could not open its {slot} save: {error}");
            None
        }
    }
}

fn apply_restored_saves(world: &mut World) -> SystemResult {
    let Some((progress, settings)) = world
        .get_resource::<PendingSaves>()
        .and_then(|restored| restored.0.lock().ok()?.take())
    else {
        return Ok(());
    };
    world.remove_resource::<PendingSaves>();
    if let Some(store) = progress {
        let progress = store.load_with_backup::<SaveSnapshot>(PROGRESS_SLOT);
        let snapshot = match progress {
            Ok(loaded) => {
                if loaded.recovered {
                    eprintln!("Night Relay recovered progress from its backup save");
                }
                Some(loaded.value)
            }
            Err(SaveError::NotFound(_)) => Some(SaveSnapshot::default()),
            Err(error) => {
                eprintln!("Night Relay could not load progress: {error}");
                None
            }
        };
        if let Some(snapshot) = snapshot {
            world
                .resource_mut::<Campaign>()
                .restore_web(store, snapshot);
        }
    }
    super::settings::install(world, settings)
}

/// Bridges the game's synchronous ECS checkpoints with the browser's asynchronous commits.
/// Startup consumes a preloaded snapshot. Each slot serializes writes and keeps its last receipt's
/// revision. A newer queued checkpoint can replace one that has yet to start.
#[derive(Clone)]
pub(crate) struct WebSaveStore {
    backend: IndexedDbSaveBackend,
    key: SaveSlotKey,
    state: Arc<Mutex<SlotState>>,
}

struct SlotState {
    initial: Option<LoadedSaveSlot>,
    revision: Option<SaveRevision>,
    writing: bool,
    pending: Option<SaveCommitRequest>,
    unresolved: Option<SaveCommitRequest>,
    needs_reload: bool,
    conflict: Option<LoadedSaveSlot>,
    receipt: Option<SaveCommitReceipt>,
    error: Option<String>,
}

impl WebSaveStore {
    async fn open(role: &str, slot: &str) -> Result<Self, SaveError> {
        let project = PROJECT_ID
            .parse()
            .map_err(|_| SaveError::InvalidAppId(PROJECT_ID.into()))?;
        let backend = IndexedDbSaveBackend::new(project, role)?;
        let key = SaveSlotKey::new(slot)?;
        let mut initial = backend.load_slot(&key).await?;
        if initial.as_ref().is_some_and(LoadedSaveSlot::is_empty) {
            let operation_id = backend.new_operation_id()?;
            match backend
                .import_legacy_local_storage("night-relay", &key, operation_id)
                .await
            {
                Ok(None) => {}
                Ok(Some(_)) | Err(SaveError::Conflict { .. }) => {
                    initial = backend.load_slot(&key).await?;
                }
                Err(error @ SaveError::Indeterminate { .. }) => {
                    backend
                        .inspect_operation(&key, operation_id)
                        .await?
                        .ok_or(error)?;
                    initial = backend.load_slot(&key).await?;
                }
                Err(error) => {
                    eprintln!("Night Relay could not import its legacy {slot} save: {error}")
                }
            }
        }
        let revision = initial.as_ref().map(|slot| slot.revision);
        Ok(Self {
            backend,
            key,
            state: Arc::new(Mutex::new(SlotState {
                initial,
                revision,
                writing: false,
                pending: None,
                unresolved: None,
                needs_reload: false,
                conflict: None,
                receipt: None,
                error: None,
            })),
        })
    }

    pub(crate) fn load_with_backup<T: Schema>(
        &self,
        slot: &str,
    ) -> Result<LoadedSave<T>, SaveError> {
        self.check_slot(slot)?;
        let raw = self
            .state
            .lock()
            .map_err(|_| SaveError::Aborted)?
            .initial
            .take()
            .ok_or_else(|| SaveError::NotFound(self.key.location()))?;
        raw.decode()?.require_value(&self.key)
    }

    /// Queues an encoded checkpoint. Acknowledgement comes from the worker's commit receipt.
    pub(crate) fn save<T: Schema>(
        &self,
        slot: &str,
        value: &T,
    ) -> Result<SaveOperationId, SaveError> {
        self.check_slot(slot)?;
        let operation_id = self.backend.new_operation_id()?;
        let mut state = self.state.lock().map_err(|_| SaveError::Aborted)?;
        if let Some(conflict) = &state.conflict {
            return Err(SaveError::Conflict {
                current_revision: Some(conflict.revision),
            });
        }
        state.pending = Some(SaveCommitRequest::put(
            self.key.clone(),
            None,
            operation_id,
            value,
        )?);
        drop(state);
        self.retry()?;
        Ok(operation_id)
    }

    pub(crate) fn receipt(&self, operation_id: SaveOperationId) -> Option<SaveCommitReceipt> {
        self.state
            .lock()
            .ok()?
            .receipt
            .filter(|receipt| receipt.operation_id == operation_id)
    }

    pub(crate) fn error(&self) -> Option<String> {
        self.state.lock().ok()?.error.clone()
    }

    pub(crate) fn take_conflict<T: Schema>(
        &self,
    ) -> Result<Option<LoadedSave<Option<T>>>, SaveError> {
        let mut state = self.state.lock().map_err(|_| SaveError::Aborted)?;
        let Some(raw) = &state.conflict else {
            return Ok(None);
        };
        let loaded = raw.decode()?;
        state.conflict = None;
        state.pending = None;
        state.error = None;
        Ok(Some(loaded))
    }

    pub(crate) fn retry(&self) -> Result<(), SaveError> {
        let mut state = self.state.lock().map_err(|_| SaveError::Aborted)?;
        if state.writing || state.conflict.is_some() {
            return Ok(());
        }
        state.writing = true;
        state.error = None;
        drop(state);
        let writer = self.clone();
        io_pool()
            .spawn_local(async move {
                if let Err(error) = writer.write_checkpoints().await {
                    if let Ok(mut state) = writer.state.lock() {
                        state.writing = false;
                        state.error = Some(error.to_string());
                    }
                    eprintln!(
                        "Night Relay could not save {}: {error}",
                        writer.key.as_str()
                    );
                }
            })
            .detach();
        Ok(())
    }

    async fn write_checkpoints(&self) -> Result<(), SaveError> {
        loop {
            let (unresolved, needs_reload) = {
                let state = self.state.lock().map_err(|_| SaveError::Aborted)?;
                (
                    state
                        .unresolved
                        .as_ref()
                        .map(|request| request.operation_id),
                    state.needs_reload,
                )
            };
            if let Some(operation_id) = unresolved {
                let receipt = self
                    .backend
                    .inspect_operation(&self.key, operation_id)
                    .await?
                    .ok_or(SaveError::Indeterminate { operation_id })?;
                let mut state = self.state.lock().map_err(|_| SaveError::Aborted)?;
                state.unresolved = None;
                state.revision = Some(receipt.revision);
                state.receipt = Some(receipt);
            }
            if needs_reload {
                let raw = self
                    .backend
                    .load_slot(&self.key)
                    .await?
                    .ok_or(SaveError::Aborted)?;
                let mut state = self.state.lock().map_err(|_| SaveError::Aborted)?;
                state.revision = Some(raw.revision);
                state.needs_reload = false;
                state.conflict = Some(raw);
                return Err(SaveError::Conflict {
                    current_revision: state.revision,
                });
            }
            let request = {
                let mut state = self.state.lock().map_err(|_| SaveError::Aborted)?;
                let Some(mut request) = state.pending.take() else {
                    state.writing = false;
                    return Ok(());
                };
                request.expected_revision = state.revision;
                request
            };
            let result = self.backend.commit(request.clone()).await;
            let mut state = self.state.lock().map_err(|_| SaveError::Aborted)?;
            match result {
                Ok(receipt) => {
                    state.revision = Some(receipt.revision);
                    state.receipt = Some(receipt);
                }
                Err(SaveError::Indeterminate { .. } | SaveError::OperationAlreadyCommitted(_)) => {
                    state.unresolved = Some(request);
                }
                Err(SaveError::Conflict { .. }) => {
                    state.pending.get_or_insert(request);
                    state.needs_reload = true;
                }
                Err(error) => {
                    state.pending.get_or_insert(request);
                    return Err(error);
                }
            }
        }
    }

    fn check_slot(&self, slot: &str) -> Result<(), SaveError> {
        if slot != self.key.as_str() {
            return Err(SaveError::InvalidSlot(slot.to_owned()));
        }
        Ok(())
    }
}

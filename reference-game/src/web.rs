use std::sync::{Arc, Mutex};

use nara::{
    asset::{
        AssetProductRef, SegmentBudgetConfig, SegmentCancellation, load_asset_sync,
        web::{wasm_bindgen, wasm_bindgen_futures},
    },
    ecs::bevy_ecs::error::Result as SystemResult,
    prelude::{App, First, PluginError, RealTime, Resource, RuntimeAssetSource, Schema, World},
    save::{
        LoadedSave, LoadedSaveSlot, ResilientWebSaveBackend, SaveBackend, SaveCommitReceipt,
        SaveCommitRequest, SaveError, SaveLocation, SaveOperationId, SaveRevision, SaveSlotKey,
    },
    scene::{SceneAsset, SceneManager},
    tasks::io_pool,
};

use super::web_save_startup::InitialSave;
use crate::campaign::{Campaign, PROGRESS_SLOT, PendingSector, SaveSnapshot};

// An explicit bindgen start suppresses the desktop binary's synchronous main on Web.
#[wasm_bindgen::prelude::wasm_bindgen(start)]
pub fn init_web() {}

#[wasm_bindgen::prelude::wasm_bindgen]
pub async fn nara_segmented_start() -> Result<(), wasm_bindgen::JsValue> {
    async {
        RuntimeAssetSource::preload_web(SegmentBudgetConfig::default()).await?;
        let mut app = super::web_app()?;
        app.insert_resource(SceneFetch::default())?;
        app.add_systems(First, request_pending_scene)?;
        app.run()?;
        Ok::<(), Box<dyn std::error::Error>>(())
    }
    .await
    .map_err(|error| wasm_bindgen::JsValue::from_str(&error.to_string()))
}

type FetchResult = Arc<Mutex<Option<Result<(), String>>>>;

#[derive(Default, Resource)]
struct SceneFetch {
    target: Option<PendingSector>,
    active: Option<(SegmentCancellation, FetchResult)>,
}

impl Drop for SceneFetch {
    fn drop(&mut self) {
        if let Some((cancel, _)) = &self.active {
            cancel.cancel();
        }
    }
}

fn request_pending_scene(world: &mut World) -> SystemResult {
    let target = world.resource::<Campaign>().pending;
    let mut fetch = world.resource_mut::<SceneFetch>();
    if fetch.target != target {
        // Dropping the old state cancels an outstanding request if its scene was superseded.
        *fetch = SceneFetch {
            target,
            active: None,
        };
        let Some(pending) = target else { return Ok(()) };
        let reference = AssetProductRef::primary(pending.sector.asset()?);
        let cancel = SegmentCancellation::default();
        let result = FetchResult::default();
        fetch.active = Some((cancel.clone(), result.clone()));
        let source = world.resource::<RuntimeAssetSource>().clone();
        io_pool()
            .spawn_local(async move {
                let fetched = source.request_product(reference, &cancel).await;
                *result.lock().unwrap() = Some(fetched.map_err(|error| error.to_string()));
            })
            .detach();
        return Ok(());
    }
    let Some(pending) = target else { return Ok(()) };
    let Some(result) = fetch
        .active
        .as_ref()
        .and_then(|(_, result)| result.lock().unwrap().take())
    else {
        return Ok(());
    };
    fetch.active = None;
    // SceneManager may already have tried its resident read. Retry that same slot after GET.
    if let Err(error) = result.and_then(|()| {
        let id = pending.sector.asset().map_err(|error| error.to_string())?;
        load_asset_sync::<SceneAsset>(world, id)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }) {
        world
            .resource_mut::<SceneManager>()
            .despawn_scene(pending.instance);
        let message = format!(
            "Could not enter Sector {}: {error}",
            pending.sector.number()
        );
        eprintln!("Night Relay: {message}");
        let mut campaign = world.resource_mut::<Campaign>();
        campaign.pending = None;
        campaign.switch_failure = Some(message);
    }
    Ok(())
}

const PROJECT_ID: &str = "93ed26c5-a753-4c36-a39f-a17f33201102";

#[wasm_bindgen::prelude::wasm_bindgen(
    inline_js = "export function show_save_status(message) { globalThis.__nara_on_save_status?.(message); }"
)]
extern "C" {
    fn show_save_status(message: &str);
}

#[derive(Clone, Copy)]
enum SaveRole {
    Progress,
    Settings,
}

impl SaveRole {
    const ALL: [Self; 2] = [Self::Progress, Self::Settings];

    fn store(self) -> (&'static str, &'static str) {
        match self {
            Self::Progress => ("campaign", PROGRESS_SLOT),
            Self::Settings => ("settings", "settings"),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Progress => "Progress",
            Self::Settings => "Settings",
        }
    }
}

type RestoredSlots = [InitialSave<Result<WebSaveStore, SaveError>>; 2];

#[derive(Resource)]
pub(super) struct PendingSaves;

#[derive(Resource)]
struct SaveRestoration {
    slots: Arc<Mutex<RestoredSlots>>,
    notices: [Option<String>; 2],
}

pub(super) fn restore_saves(app: &mut App) -> Result<(), PluginError> {
    let slots = Arc::new(Mutex::new([InitialSave::Loading, InitialSave::Loading]));
    app.insert_resource(PendingSaves)?;
    app.insert_resource(SaveRestoration {
        slots: slots.clone(),
        notices: [None, None],
    })?;
    app.add_systems(First, apply_restored_saves)?;
    for role in SaveRole::ALL {
        let slots = slots.clone();
        io_pool()
            .spawn_local(async move {
                let (namespace, slot) = role.store();
                let result = WebSaveStore::open(namespace, slot).await;
                if let Ok(mut slots) = slots.lock() {
                    slots[role as usize].complete(result);
                }
            })
            .detach();
    }
    Ok(())
}

fn apply_restored_saves(world: &mut World) -> SystemResult {
    if !world.contains_resource::<SaveRestoration>() {
        return Ok(());
    }
    let complete = world.resource_scope(|world, mut restoration: nara::ecs::Mut<SaveRestoration>| {
        let elapsed = world.resource::<RealTime>().elapsed;
        let (results, waiting, recovering) = {
            let mut slots = restoration.slots.lock().map_err(|_| SaveError::Aborted)?;
            let results = slots.each_mut().map(|slot| slot.take(elapsed));
            let waiting = slots.iter().any(InitialSave::blocks_input);
            let recovering = slots.each_ref().map(InitialSave::pending_recovery);
            (results, waiting, recovering)
        };
        if !waiting {
            world.remove_resource::<PendingSaves>();
        }
        let mut notice_changed = false;
        for ((role, result), recovering) in SaveRole::ALL.into_iter().zip(results).zip(recovering) {
            let label = role.label();
            let notice = &mut restoration.notices[role as usize];
            if let Some((result, after_timeout)) = result {
                *notice = match result.and_then(|store| apply_save(world, store, role, after_timeout)) {
                    Ok(true) => Some(format!("{label} storage is session-only.")),
                    Ok(false) => None,
                    Err(error) => {
                        eprintln!("Night Relay could not restore {label}: {error}");
                        Some(format!("{label} could not be loaded. Saving is unavailable for this session."))
                    }
                };
                notice_changed = true;
            } else if recovering && notice.is_none() {
                *notice = Some(format!("{label} is still loading. Saving will resume after recovery."));
                notice_changed = true;
            }
        }
        if notice_changed {
            let message = restoration.notices.iter().filter_map(Option::as_deref).collect::<Vec<_>>().join(" ");
            show_save_status(&message);
        }
        Ok::<_, SaveError>(!waiting && !recovering.into_iter().any(|slot| slot))
    })?;
    if complete {
        world.remove_resource::<SaveRestoration>();
    }
    Ok(())
}

fn apply_save(
    world: &mut World,
    store: WebSaveStore,
    role: SaveRole,
    after_timeout: bool,
) -> Result<bool, SaveError> {
    let ephemeral = store.backend.fallback_reason().is_some();
    match role {
        SaveRole::Progress => {
            let snapshot = match store.load_with_backup::<SaveSnapshot>(PROGRESS_SLOT) {
                Ok(loaded) => {
                    if loaded.recovered {
                        eprintln!("Night Relay recovered progress from its backup save");
                    }
                    loaded.value
                }
                Err(SaveError::NotFound(_)) => SaveSnapshot::default(),
                Err(error) => return Err(error),
            };
            world
                .resource_mut::<Campaign>()
                .restore_web(store, snapshot);
        }
        SaveRole::Settings => {
            super::settings::restore_web(world, store, after_timeout).map_err(|error| {
                SaveError::Backend {
                    location: SaveLocation::Slot("settings".into()),
                    message: error.to_string(),
                }
            })?
        }
    }
    Ok(ephemeral)
}

/// Bridges the game's synchronous ECS checkpoints with the browser's asynchronous commits.
/// Startup consumes a preloaded snapshot. Each slot serializes writes and keeps its last receipt's
/// revision. A newer queued checkpoint can replace one that has yet to start.
#[derive(Clone)]
pub(crate) struct WebSaveStore {
    backend: ResilientWebSaveBackend,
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
        let backend = ResilientWebSaveBackend::open(project, role).await?;
        let key = SaveSlotKey::new(slot)?;
        let mut initial = backend.load_slot(&key).await?;
        if backend.fallback_reason().is_none()
            && initial.as_ref().is_some_and(LoadedSaveSlot::is_empty)
        {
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
            if needs_reload || self.backend.take_change_hint() {
                let raw = self
                    .backend
                    .load_slot(&self.key)
                    .await?
                    .ok_or(SaveError::Aborted)?;
                let mut state = self.state.lock().map_err(|_| SaveError::Aborted)?;
                if needs_reload || state.revision != Some(raw.revision) {
                    state.revision = Some(raw.revision);
                    state.needs_reload = false;
                    state.conflict = Some(raw);
                    return Err(SaveError::Conflict {
                        current_revision: state.revision,
                    });
                }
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
